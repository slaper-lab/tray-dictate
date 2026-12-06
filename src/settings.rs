use serde::{Deserialize, Serialize};
use std::{env, fs, io, path::PathBuf};
use windows_sys::Win32::UI::{
    Controls::{HOTKEYF_ALT, HOTKEYF_CONTROL, HOTKEYF_EXT, HOTKEYF_SHIFT},
    Input::KeyboardAndMouse::*,
};

pub const DEFAULT_MODEL: &str = "ggml-base-q5_1.bin";
pub const DEFAULT_NEW_SHORTCUT: Shortcut =
    Shortcut(((HOTKEYF_CONTROL | HOTKEYF_ALT | HOTKEYF_SHIFT) << 8) as u16 | VK_SPACE);
pub const MAX_SILENCE_SECONDS: u16 = 60;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Dictation {
    Append,
    New,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Processor {
    #[default]
    Cpu,
    #[serde(alias = "gpu")]
    Vulkan,
    Cuda,
}

impl Processor {
    pub fn label(self) -> &'static str {
        match self {
            Self::Cpu => "CPU",
            Self::Vulkan => "Vulkan",
            Self::Cuda => "CUDA",
        }
    }
}

// The standard Windows shortcut picker stores the virtual key in its low byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shortcut(pub u16);

impl Shortcut {
    pub fn same_keys(self, other: Self) -> bool {
        self.key() == other.key() && self.modifiers() == other.modifiers()
    }

    pub fn key(self) -> u32 {
        u32::from(self.0 & 0xff)
    }

    pub fn modifiers(self) -> u32 {
        let flags = u32::from(self.0 >> 8);
        let mut modifiers = 0;
        for (picker_flag, registration_flag) in [
            (HOTKEYF_CONTROL, MOD_CONTROL),
            (HOTKEYF_ALT, MOD_ALT),
            (HOTKEYF_SHIFT, MOD_SHIFT),
        ] {
            if flags & picker_flag != 0 {
                modifiers |= registration_flag;
            }
        }
        modifiers
    }

    fn validate(self) -> Result<(), String> {
        let key = self.key() as u16;
        if key == VK_F12 {
            return Err("Windows reserves F12 for the debugger. Choose another shortcut.".into());
        }
        if key == 0 || (self.modifiers() == 0 && !(VK_F1..=VK_F24).contains(&key)) {
            return Err("Use Ctrl, Alt or Shift with a key, or a function key such as F9.".into());
        }
        Ok(())
    }

    pub fn label(self) -> String {
        let mut parts = Vec::new();
        for (flag, name) in [
            (MOD_CONTROL, "Ctrl"),
            (MOD_ALT, "Alt"),
            (MOD_SHIFT, "Shift"),
        ] {
            if self.modifiers() & flag != 0 {
                parts.push(name.to_owned());
            }
        }
        let mut scan = unsafe { MapVirtualKeyW(self.key(), MAPVK_VK_TO_VSC) } << 16;
        if u32::from(self.0 >> 8) & HOTKEYF_EXT != 0 {
            scan |= 1 << 24;
        }
        let mut name = [0u16; 64];
        let len = unsafe { GetKeyNameTextW(scan as i32, name.as_mut_ptr(), name.len() as i32) };
        parts.push(if len > 0 {
            String::from_utf16_lossy(&name[..len as usize])
        } else {
            format!("Key {}", self.key())
        });
        parts.join("+")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeepFilterSettings {
    // Until the settings are saved again, inherit the old single enable switch.
    pub enabled: Option<bool>,
    pub attenuation_db: u8,
    pub post_filter: bool,
    pub post_filter_beta: f32,
}

impl Default for DeepFilterSettings {
    fn default() -> Self {
        Self {
            enabled: None,
            attenuation_db: 20,
            post_filter: false,
            post_filter_beta: 0.02,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub shortcut: Shortcut,
    #[serde(default)]
    pub new_shortcut: Option<Shortcut>,
    pub silence_seconds: u16,
    pub voice_activation: bool,
    pub history_enabled: bool,
    pub model: PathBuf,
    pub language: String,
    pub processor: Processor,
    pub custom_models: Vec<PathBuf>,
    #[serde(alias = "enhance_audio", alias = "voice_fixer")]
    pub neural_denoiser: bool,
    pub deep_filter: DeepFilterSettings,
    pub translation_language: String,
    pub debug_audio: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            shortcut: Shortcut(((HOTKEYF_CONTROL | HOTKEYF_ALT) << 8) as u16 | VK_SPACE),
            new_shortcut: Some(DEFAULT_NEW_SHORTCUT),
            silence_seconds: 5,
            voice_activation: false,
            history_enabled: true,
            model: DEFAULT_MODEL.into(),
            language: "auto".into(),
            processor: Processor::Cpu,
            custom_models: Vec::new(),
            neural_denoiser: false,
            deep_filter: DeepFilterSettings::default(),
            translation_language: "en".into(),
            debug_audio: false,
        }
    }
}

impl Settings {
    fn file() -> Result<PathBuf, String> {
        let root = env::var_os("APPDATA").ok_or("Windows didn't provide an AppData directory.")?;
        Ok(PathBuf::from(root)
            .join("TrayDictate")
            .join("settings.json"))
    }

    pub fn load() -> Result<Self, String> {
        let path = Self::file()?;
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(format!("Cannot read {}: {e}", path.display())),
        };
        let settings = Self::decode(&bytes)
            .map_err(|e| format!("Invalid settings in {}: {e}", path.display()))?;
        settings.validate()?;
        Ok(settings)
    }

    fn decode(bytes: &[u8]) -> Result<Self, serde_json::Error> {
        let profile: serde_json::Value = serde_json::from_slice(bytes)?;
        let legacy = profile.get("new_shortcut").is_none();
        let mut settings: Self = serde_json::from_value(profile)?;
        if legacy && !settings.shortcut.same_keys(DEFAULT_NEW_SHORTCUT) {
            settings.new_shortcut = Some(DEFAULT_NEW_SHORTCUT);
        }
        Ok(settings)
    }

    pub fn validate(&self) -> Result<(), String> {
        self.shortcut.validate()?;
        if let Some(shortcut) = self.new_shortcut {
            shortcut.validate()?;
            if self.shortcut.same_keys(shortcut) {
                return Err("Choose different shortcuts for Append and New dictation.".into());
            }
        }
        if self.silence_seconds > MAX_SILENCE_SECONDS {
            return Err(format!(
                "Stop after silence must be between 0 and {MAX_SILENCE_SECONDS} seconds."
            ));
        }
        if self.language != "auto"
            && (self.language.contains('\0') || whisper_rs::get_lang_id(&self.language).is_none())
        {
            return Err("Use a Whisper language code such as en, es or uk, or enter auto.".into());
        }
        if self.model.as_os_str().is_empty() {
            return Err("Choose a whisper.cpp GGML model file.".into());
        }
        if self.deep_filter.attenuation_db > 100 {
            return Err("DeepFilterNet noise reduction must be between 0 and 100 dB.".into());
        }
        if !(0.0..=1.0).contains(&self.deep_filter.post_filter_beta) {
            return Err("DeepFilterNet post-filter strength must be between 0 and 1.".into());
        }
        if !crate::translation::supports(&self.translation_language) {
            return Err("Enter a supported translation language code, such as en, ru, uk, de, fr, es, or zh.".into());
        }
        Ok(())
    }

    pub fn deep_filter_enabled(&self) -> bool {
        self.deep_filter.enabled.unwrap_or(self.neural_denoiser)
    }

    pub fn shortcuts(&self) -> impl Iterator<Item = (Dictation, Shortcut)> {
        [
            (Dictation::Append, Some(self.shortcut)),
            (Dictation::New, self.new_shortcut),
        ]
        .into_iter()
        .filter_map(|(action, shortcut)| shortcut.map(|shortcut| (action, shortcut)))
    }

    pub fn model_path(&self) -> Result<PathBuf, String> {
        crate::models::resolve(&self.model)
    }

    pub fn save(&self) -> Result<(), String> {
        let path = Self::file()?;
        let temp = path.with_extension("tmp");
        let bytes = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        fs::create_dir_all(path.parent().unwrap())
            .and_then(|()| fs::write(&temp, bytes))
            .and_then(|()| fs::rename(&temp, &path))
            .map_err(|e| format!("Cannot save {}: {e}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_settings_keep_their_shortcut_and_use_cpu() {
        let old = br#"{"shortcut":120,"model":"custom.bin","language":"uk"}"#;
        let mut settings = Settings::decode(old).unwrap();
        assert_eq!(settings.processor, Processor::Cpu);
        assert_eq!(settings.shortcut, Shortcut(VK_F9));
        assert_eq!(settings.new_shortcut, Some(DEFAULT_NEW_SHORTCUT));
        assert!(settings.history_enabled);
        settings.processor = serde_json::from_str("\"gpu\"").unwrap();
        assert_eq!(settings.processor, Processor::Vulkan);
        let saved: Settings =
            serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(saved.processor, Processor::Vulkan);
        assert_eq!(saved.model, PathBuf::from("custom.bin"));
        assert_eq!(saved.language, "uk");
    }

    #[test]
    fn new_shortcut_migration_does_not_take_the_existing_append_keys() {
        let old = format!(r#"{{"shortcut":{}}}"#, DEFAULT_NEW_SHORTCUT.0);
        let settings = Settings::decode(old.as_bytes()).unwrap();
        assert_eq!(settings.shortcut, DEFAULT_NEW_SHORTCUT);
        assert_eq!(settings.new_shortcut, None);
        assert!(settings.validate().is_ok());

        let settings =
            Settings::decode(br#"{"new_shortcut":null,"history_enabled":false}"#).unwrap();
        assert_eq!(settings.new_shortcut, None);
        assert!(!settings.history_enabled);
    }

    #[test]
    fn shortcut_picker_flags_register_the_intended_keys() {
        let shortcut = Settings::default().shortcut;
        assert_eq!(shortcut.key(), u32::from(VK_SPACE));
        assert_eq!(shortcut.modifiers(), MOD_CONTROL | MOD_ALT);
        assert!(Shortcut(VK_F9).validate().is_ok());
        assert!(Shortcut(VK_F12).validate().is_err());
        assert!(Shortcut(u16::from(b'A')).validate().is_err());
    }

    #[test]
    fn legacy_enhancement_migrates_and_stages_can_be_saved_independently() {
        let mut settings: Settings = serde_json::from_str(r#"{"enhance_audio":true}"#).unwrap();
        assert!(settings.deep_filter_enabled() && settings.neural_denoiser);
        assert_eq!(settings.deep_filter.attenuation_db, 20);
        assert!(!settings.deep_filter.post_filter);
        settings.deep_filter.enabled = Some(false);
        let saved: Settings =
            serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert!(!saved.deep_filter_enabled() && saved.neural_denoiser);
        assert!(!Settings::default().deep_filter_enabled());
    }
}
