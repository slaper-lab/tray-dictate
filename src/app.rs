use crate::{
    audio::Recording,
    desktop::{self, Binding, Icon, Window},
    enhancement::{Playback, Stage, StageAudio, Tools},
    gpu, history, models,
    settings::Settings,
    speech, translation,
};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
};

pub enum Event {
    Toggle(i32, usize),
    Menu,
    ShowCaption,
    MeterTick,
    RecordButton,
    RecordFromSettings,
    Settings,
    CloseSettings,
    Browse,
    ModelSelected,
    ProcessorSelected,
    EnhancementSelected,
    Save,
    DownloadProgress(u32),
    DownloadDone(Result<(), String>),
    Copy,
    OpenHistory,
    AddVoice,
    Regenerate,
    Translate,
    ShowAudio,
    PlayAudio(Stage),
    StopAudio,
    Quit,
    RestoreIcon,
    MicrophoneEnded(u64, Result<(), String>),
    Draft(u64, String),
    Processing(u64, &'static str),
    StageAudio(u64, StageAudio),
    Transcript(u64, String, Result<speech::Transcript, String>),
    Regenerated(Result<speech::Transcript, String>),
    Translated(String, Result<String, String>),
}

enum Phase {
    Idle,
    Recording(Recording),
    Transcribing,
    Refining(&'static str),
}

struct Message {
    text: String,
    language: String,
    prefix: String,
    samples: Arc<Vec<f32>>,
}

fn compose(prefix: &str, spoken: &str) -> String {
    if prefix.is_empty() {
        spoken.to_owned()
    } else {
        format!("{prefix}\r\n{spoken}")
    }
}

struct Download {
    settings: Settings,
    cancel: Arc<AtomicBool>,
}

struct App {
    // Unregister the shortcut before destroying its owner window.
    binding: Option<Binding>,
    window: Window,
    settings: Settings,
    phase: Phase,
    take: u64,
    target: usize,
    message: Option<Message>,
    download: Option<Download>,
    audio: Vec<StageAudio>,
    playback: Playback,
    canceled: Arc<AtomicBool>,
}

pub fn run() -> Result<(), String> {
    let Some(_instance) = desktop::single_instance()? else {
        return Ok(());
    };
    #[cfg(target_arch = "x86_64")]
    if !std::is_x86_feature_detected!("avx2") {
        return Err("This build of Tray Dictate requires an x64 processor with AVX2.".into());
    }
    let (sender, pending) = mpsc::channel();
    let window = Window::new(sender)?;
    let loaded = Settings::load();
    let load_error = loaded.as_ref().err().cloned();
    let mut app = App {
        window,
        settings: loaded.unwrap_or_default(),
        binding: None,
        phase: Phase::Idle,
        take: 0,
        target: 0,
        message: None,
        download: None,
        audio: Vec::new(),
        playback: Playback::default(),
        canceled: Arc::new(AtomicBool::new(false)),
    };
    let binding = app.window.bind(app.settings.shortcut, 1);
    let startup_error = load_error.or_else(|| binding.as_ref().err().cloned());
    app.binding = binding.ok();
    if !app.refresh(true) {
        return Err("Cannot add Tray Dictate to the Windows notification area.".into());
    }
    app.window.settings(&app.settings);
    if let Some(error) = startup_error {
        app.window.alert(&error);
    }

    while app.window.dispatch()? {
        for event in pending.try_iter() {
            if matches!(event, Event::Quit) {
                app.canceled.store(true, Ordering::Release);
                return Ok(());
            }
            if let Err(error) = app.handle(event) {
                app.window.notify(&error);
            }
        }
    }
    Ok(())
}

impl App {
    fn indicator(&self) -> (Icon, String) {
        let key = self.settings.shortcut.label();
        match self.phase {
            Phase::Idle if self.binding.is_none() => {
                (Icon::Ready, "Choose a shortcut in Settings".into())
            }
            Phase::Idle => (Icon::Ready, format!("Ready · {key} to record")),
            Phase::Recording(_) => (Icon::Recording, format!("Listening · {key} to finish")),
            Phase::Transcribing => (Icon::Working, "Finishing transcript…".into()),
            Phase::Refining(status) => (Icon::Working, status.into()),
        }
    }

    fn refresh(&self, add: bool) -> bool {
        let (icon, status) = self.indicator();
        self.window.status(icon, &status, self.download.is_some());
        self.window
            .icon(icon, &format!("Tray Dictate · {status}"), add)
    }

    fn handle(&mut self, event: Event) -> Result<(), String> {
        let idle = matches!(self.phase, Phase::Idle);
        match event {
            Event::Toggle(id, target) if self.binding.as_ref().is_some_and(|b| b.id == id) => {
                self.toggle(self.window.external_target(target));
            }
            Event::RecordButton => self.toggle(0),
            Event::RecordFromSettings if idle && self.download.is_none() => {
                if let Err(error) = self.start_from_settings() {
                    self.window.alert(&error);
                }
            }
            Event::RecordFromSettings if matches!(self.phase, Phase::Recording(_)) => self.finish(),
            Event::ShowCaption if !idle || self.message.is_some() => {
                self.window.show_caption(self.target)
            }
            Event::MeterTick => {
                if let Phase::Recording(mic) = &self.phase {
                    let (seconds, level) = mic.feed.input_level();
                    self.window
                        .meter(seconds, level, &self.settings.shortcut.label());
                }
            }
            Event::Menu => {
                let (icon, status) = self.indicator();
                if let Some(choice) = self.window.menu(
                    &status,
                    icon,
                    !idle || self.message.is_some(),
                    self.settings.debug_audio && !self.audio.is_empty(),
                ) {
                    self.window.events().send(choice);
                }
            }
            Event::Settings => self.window.settings(&self.settings),
            Event::CloseSettings => {
                if let Some(job) = &self.download {
                    job.cancel.store(true, Ordering::Release);
                }
                self.window.hide();
            }
            Event::Browse if idle && self.download.is_none() => self.window.browse(),
            Event::ModelSelected if self.download.is_none() => self.window.model_info(),
            Event::ProcessorSelected if idle && self.download.is_none() => {
                self.window.processor_info()
            }
            Event::EnhancementSelected => self.window.enhancement_controls(),
            Event::Save if idle && self.download.is_none() => {
                if let Err(e) = self.save_settings() {
                    self.window.alert(&e);
                }
            }
            Event::DownloadProgress(percent) => {
                if let Some(job) = &self.download {
                    self.window
                        .progress(&models::name(&job.settings.model), percent);
                }
            }
            Event::DownloadDone(result) => {
                if let Some(job) = self.download.take() {
                    self.window.download_ui(false);
                    self.refresh(false);
                    if !job.cancel.load(Ordering::Acquire) {
                        if let Err(e) = result.and_then(|()| self.apply_settings(job.settings)) {
                            self.window.alert(&e);
                        }
                    }
                }
            }
            Event::OpenHistory => history::open()?,
            Event::Copy if idle && self.message.is_some() => {
                let text = self.window.caption_value();
                if text.trim().is_empty() {
                    return Ok(());
                }
                self.window.copy_text(&text)?;
                self.message.as_mut().unwrap().text = text;
                self.window.close_caption();
            }
            Event::AddVoice if idle && self.message.is_some() && self.download.is_none() => {
                self.start(0, true)?
            }
            Event::Regenerate if idle && self.message.is_some() => self.regenerate()?,
            Event::Translate if idle && self.message.is_some() => self.translate()?,
            Event::ShowAudio if self.settings.debug_audio => {
                self.window.expand_audio(true);
                self.window.show_caption(self.target);
            }
            Event::PlayAudio(stage) => {
                if let Some(audio) = self.audio.iter().find(|audio| audio.stage == stage) {
                    if let Err(error) = self.playback.play(audio) {
                        self.window.audio_status(&error);
                    } else {
                        self.window.playback_available(true);
                    }
                }
            }
            Event::StopAudio => {
                self.playback.stop();
                self.window.playback_available(false);
            }
            Event::RestoreIcon => {
                self.refresh(true);
            }
            Event::MicrophoneEnded(id, result)
                if id == self.take && matches!(self.phase, Phase::Recording(_)) =>
            {
                self.window.notify(&match result {
                    Ok(()) => "Five-minute limit reached. Transcribing the recording.".into(),
                    Err(error) => format!("{error}. Transcribing the audio captured so far."),
                });
                self.finish();
            }
            Event::Draft(id, text)
                if id == self.take && matches!(self.phase, Phase::Recording(_)) =>
            {
                self.window.caption_text(&text, false, false);
            }
            Event::Processing(id, stage) if id == self.take && !idle => {
                self.window.caption_title(&format!("PROCESSING · {stage}"));
                self.window.audio_status(&format!("{stage} is processing…"));
            }
            Event::StageAudio(id, audio) if id == self.take => {
                self.window.stage_available(audio.stage, true);
                self.audio.push(audio);
            }
            Event::Transcript(id, prefix, result) if id == self.take && !idle => {
                self.phase = Phase::Idle;
                self.refresh(false);
                match result {
                    Ok(result) => {
                        let status = match (
                            self.settings.deep_filter_enabled(),
                            self.settings.neural_denoiser,
                        ) {
                            (true, true) => "All four audio stages are ready.",
                            (true, false) => "DeepFilterNet ready. GTCRN was off.",
                            (false, true) => "GTCRN ready. DeepFilterNet was off.",
                            (false, false) => {
                                "Enhancement off. Original and Whisper input are ready."
                            }
                        };
                        self.window.audio_status(status);
                        self.message = Some(Message {
                            text: compose(&prefix, &result.text),
                            language: result.language,
                            prefix,
                            samples: result.samples,
                        });
                        if let Some(message) = &self.message {
                            self.save_history("dictation", &message.language, &message.text);
                        }
                        self.show_message("Transcript", false);
                        self.copy_result();
                        if self.target != 0 && !desktop::type_into(self.target, &result.text) {
                            self.window.notify("Your transcript is ready. Use Copy in the popup or reopen it from the tray.");
                        }
                    }
                    Err(error) => {
                        self.window.audio_status(&error);
                        if self.message.is_none() {
                            self.window.caption_title("Dictation stopped");
                            self.window.caption_text(&error, false, false);
                        } else {
                            self.show_message("Previous transcript", false);
                        }
                        self.window.notify(&error);
                    }
                }
            }
            Event::Regenerated(result) => {
                self.phase = Phase::Idle;
                self.refresh(false);
                match result {
                    Ok(result) => {
                        let message = self.message.as_mut().unwrap();
                        message.text = compose(&message.prefix, &result.text);
                        message.language = result.language;
                        let (language, text) = (message.language.clone(), message.text.clone());
                        self.save_history("regenerated", &language, &text);
                        self.show_message("Regenerated transcript", true);
                        self.copy_result();
                    }
                    Err(error) => self.restore_editing(&error),
                }
            }
            Event::Translated(language, result) => {
                self.phase = Phase::Idle;
                self.refresh(false);
                match result {
                    Ok(text) => {
                        let message = self.message.as_mut().unwrap();
                        message.text = text.replace("\r\n", "\n").replace('\n', "\r\n");
                        message.language = language.clone();
                        let text = message.text.clone();
                        self.save_history("translated", &language, &text);
                        self.show_message("Translation", true);
                    }
                    Err(error) => self.restore_editing(&error),
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn save_history(&self, action: &str, language: &str, text: &str) {
        if let Err(error) = history::append(action, language, text) {
            self.window.notify(&error);
        }
    }

    fn show_message(&self, title: &str, keep_undo: bool) {
        if let Some(message) = &self.message {
            if keep_undo {
                self.window.replace_caption_value(&message.text);
            } else {
                self.window.caption_text(&message.text, true, true);
            }
            self.window.caption_title(title);
        }
    }

    fn copy_result(&self) {
        if let Some(message) = &self.message {
            if let Err(error) = self.window.copy_text(&message.text) {
                self.window.notify(&error);
            }
        }
    }

    fn restore_editing(&self, error: &str) {
        self.window.caption_editable(true);
        self.window.caption_title("Transcript");
        self.window.notify(error);
    }

    fn begin_refining(&mut self, status: &'static str) {
        self.phase = Phase::Refining(status);
        self.window.caption_title(status);
        self.window.caption_editable(false);
        self.refresh(false);
    }

    fn regenerate(&mut self) -> Result<(), String> {
        let message = self.message.as_mut().unwrap();
        message.text = self.window.caption_value();
        let prompt = message.prefix.clone();
        let samples = Arc::clone(&message.samples);
        let model = self.settings.model_path()?;
        let language = self.settings.language.clone();
        let processor = self.settings.processor;
        let events = self.window.events();
        thread::Builder::new()
            .name("regenerate".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(|| {
                    speech::regenerate(
                        speech::Request {
                            model: &model,
                            language: &language,
                            processor,
                            context: &prompt,
                            debug_audio: false,
                        },
                        samples,
                    )
                })
                .unwrap_or_else(|_| Err("Could not regenerate the transcript.".into()));
                events.send(Event::Regenerated(result));
            })
            .map_err(|error| format!("Could not start regeneration: {error}"))?;
        self.begin_refining("Regenerating…");
        Ok(())
    }

    fn translate(&mut self) -> Result<(), String> {
        let message = self.message.as_mut().unwrap();
        message.text = self.window.caption_value();
        if message.text.trim().is_empty() {
            return Ok(());
        }
        let target = self.settings.translation_language.clone();
        if message.language == target {
            self.window.caption_title("Already in the target language");
            return Ok(());
        }
        let text = message.text.clone();
        let language = message.language.clone();
        let canceled = Arc::clone(&self.canceled);
        let events = self.window.events();
        thread::Builder::new()
            .name("translation".into())
            .spawn(move || {
                let result = translation::translate(&text, &language, &target, &canceled);
                events.send(Event::Translated(target, result));
            })
            .map_err(|error| format!("Could not start translation: {error}"))?;
        self.begin_refining("Translating…");
        Ok(())
    }

    fn selected_settings(&self) -> Result<Settings, String> {
        let updated = self.window.read_settings(&self.settings)?;
        updated.validate()?;
        gpu::adapter(updated.processor)?;
        Tools::installed(&updated)?;
        Ok(updated)
    }

    fn start_from_settings(&mut self) -> Result<(), String> {
        let updated = self.selected_settings()?;
        if models::preset(&updated.model).is_some_and(|p| !p.installed()) {
            return Err(
                "Use Download & use to install this model before starting dictation.".into(),
            );
        }
        if updated != self.settings || self.binding.is_none() {
            self.apply_settings(updated)?;
        }
        self.window.hide();
        self.start(0, false)
    }

    fn save_settings(&mut self) -> Result<(), String> {
        let updated = self.selected_settings()?;
        if let Some(preset) = models::preset(&updated.model).filter(|p| !p.installed()) {
            let cancel = Arc::new(AtomicBool::new(false));
            let flag = cancel.clone();
            let events = self.window.events();
            thread::Builder::new()
                .name("model-download".into())
                .spawn(move || {
                    let result =
                        preset.install(&flag, |pct| events.send(Event::DownloadProgress(pct)));
                    events.send(Event::DownloadDone(result));
                })
                .map_err(|e| format!("Cannot start download: {e}"))?;
            self.download = Some(Download {
                settings: updated,
                cancel,
            });
            self.window.download_ui(true);
            self.window.progress(preset.name, 0);
            self.refresh(false);
            return Ok(());
        }
        self.apply_settings(updated)
    }

    fn apply_settings(&mut self, updated: Settings) -> Result<(), String> {
        models::validate_file(&updated.model_path()?)?;
        // Reserve the new combination first. On a conflict or failed disk write
        // the temporary registration drops and the previous one remains active.
        let mut replacement = None;
        if !self
            .binding
            .as_ref()
            .is_some_and(|b| b.shortcut == updated.shortcut)
        {
            let id = if self.binding.as_ref().is_some_and(|b| b.id == 1) {
                2
            } else {
                1
            };
            replacement = Some(self.window.bind(updated.shortcut, id)?);
        }
        updated.save()?;
        if replacement.is_some() {
            self.binding = replacement;
        }
        self.settings = updated;
        self.window.hide();
        self.refresh(false);
        Ok(())
    }

    fn toggle(&mut self, target: usize) {
        match self.phase {
            Phase::Idle if self.download.is_some() => self
                .window
                .notify("Finish or cancel the model download before recording."),
            Phase::Idle => {
                if let Err(error) = self.start(target, false) {
                    self.window.alert(&error);
                }
            }
            Phase::Recording(_) => self.finish(),
            Phase::Transcribing | Phase::Refining(_) => {
                self.window.notify("Finish the current action first.")
            }
        }
    }

    fn start(&mut self, target: usize, append: bool) -> Result<(), String> {
        let processor = self.settings.processor;
        if let Err(error) = gpu::adapter(processor) {
            self.window.settings(&self.settings);
            return Err(error);
        }
        let model = self.settings.model_path()?;
        if models::validate_file(&model).is_err()
            || models::preset(&self.settings.model).is_some_and(|p| !p.installed())
        {
            self.window.settings(&self.settings);
            return Err(format!("Model unavailable:\n{}\n\nDownload a model from the list or browse to a local whisper.cpp .bin file.", model.display()));
        }
        let enhancement = Tools::installed(&self.settings)?;
        if let Some(message) = &mut self.message {
            message.text = self.window.caption_value();
        }
        let prefix = self
            .message
            .as_ref()
            .filter(|_| append)
            .map_or_else(String::new, |message| message.text.trim_end().to_owned());
        let debug_audio = self.settings.debug_audio;
        self.take = self.take.wrapping_add(1);
        let take = self.take;
        let events = self.window.events();
        let microphone =
            Recording::start(move |reason| events.send(Event::MicrophoneEnded(take, reason)))?;
        let feed = microphone.feed.clone();
        let language = self.settings.language.clone();
        let events = self.window.events();
        let canceled = Arc::clone(&self.canceled);
        let draft_prefix = prefix.clone();
        thread::Builder::new()
            .name("transcription".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(|| {
                    let tools = enhancement.as_ref().map(|tools| (tools, canceled.as_ref()));
                    speech::listen(
                        speech::Request {
                            model: &model,
                            language: &language,
                            processor,
                            context: &draft_prefix,
                            debug_audio,
                        },
                        &feed,
                        tools,
                        |update| {
                            events.send(match update {
                                speech::Update::Draft(text) => {
                                    Event::Draft(take, compose(&draft_prefix, &text))
                                }
                                speech::Update::Processing(stage) => Event::Processing(take, stage),
                                speech::Update::Audio(audio) => Event::StageAudio(take, audio),
                            });
                        },
                    )
                })
                .unwrap_or_else(|_| {
                    Err(
                        "Transcription stopped unexpectedly. Try again or choose another model."
                            .into(),
                    )
                });
                events.send(Event::Transcript(take, draft_prefix, result));
            })
            .map_err(|e| format!("Cannot start transcription: {e}"))?;
        self.target = target;
        self.playback.stop();
        self.audio.clear();
        self.window.reset_audio();
        self.phase = Phase::Recording(microphone);
        self.window.caption_title(&format!(
            "Listening · {} to finish",
            self.settings.shortcut.label()
        ));
        self.window
            .caption_text(&compose(&prefix, "Listening for speech…"), false, false);
        self.window.show_caption(target);
        self.refresh(false);
        Ok(())
    }

    fn finish(&mut self) {
        // Closing capture wakes the existing decoder for one full-quality final pass.
        self.phase = Phase::Transcribing;
        self.window.caption_title("Transcribing…");
        self.refresh(false);
    }
}
