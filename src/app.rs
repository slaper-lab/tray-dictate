mod transcriber;

use crate::{
    audio::Recording,
    desktop::{self, Binding, Icon, Window},
    enhancement::{Playback, Stage, StageAudio, Tools},
    gpu, history, models,
    settings::{Dictation, Settings, Shortcut},
    speech, translation,
};
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};
use transcriber::{Take, Transcriber};

const NO_SPEECH_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_PENDING_TAKES: usize = 4;

pub enum Event {
    Toggle(i32, usize),
    Menu,
    ShowCaption,
    CloseCaption,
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
    SaveTranscript,
    OpenHistory,
    ReloadHistory,
    SearchHistory,
    SelectHistory,
    CopyHistory,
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
    TranscriberUnavailable(u64, String),
    Transcript(u64, String, Result<speech::Transcript, String>),
    Regenerated(Result<speech::Transcript, String>),
    Translated(String, Result<String, String>),
}

enum Phase {
    Idle,
    Armed(Capture),
    Recording(Capture),
    Refining(&'static str),
}

struct Capture {
    microphone: Recording,
    opened: Instant,
    automatic: bool,
}

struct PendingTake {
    id: u64,
    target: usize,
    action: Dictation,
    discarded: bool,
    audio: Vec<StageAudio>,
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
    bindings: Vec<Binding>,
    window: Window,
    settings: Settings,
    phase: Phase,
    transcriber: Option<Transcriber>,
    pending: VecDeque<PendingTake>,
    take: u64,
    target: usize,
    voice_paused: bool,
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
        bindings: Vec::new(),
        phase: Phase::Idle,
        transcriber: None,
        pending: VecDeque::new(),
        take: 0,
        target: 0,
        voice_paused: false,
        message: None,
        download: None,
        audio: Vec::new(),
        playback: Playback::default(),
        canceled: Arc::new(AtomicBool::new(false)),
    };
    let mut startup_errors: Vec<_> = load_error.into_iter().collect();
    for (index, (_, shortcut)) in app.settings.shortcuts().enumerate() {
        match app.window.bind(shortcut, index as i32 + 1) {
            Ok(binding) => app.bindings.push(binding),
            Err(error) => startup_errors.push(error),
        }
    }
    if !app.refresh(true) {
        return Err("Cannot add Tray Dictate to the Windows notification area.".into());
    }
    app.window.settings(&app.settings);
    if !startup_errors.is_empty() {
        app.window.alert(&startup_errors.join("\n\n"));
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
        if let Err(error) = app.sync_voice_activation() {
            app.window.notify(&error);
        }
        if matches!(app.phase, Phase::Idle) && app.pending.is_empty() {
            app.stop_transcriber();
        }
    }
    Ok(())
}

impl App {
    fn editable(&self) -> bool {
        self.pending.is_empty() && matches!(self.phase, Phase::Idle | Phase::Armed(_))
    }

    fn stop_transcriber(&mut self) {
        if let Some(worker) = self.transcriber.take() {
            worker.stop();
        }
    }

    fn shortcut_registered(&self, shortcut: Shortcut) -> bool {
        self.bindings
            .iter()
            .any(|binding| shortcut.same_keys(binding.shortcut))
    }

    fn shortcut_action(&self, id: i32) -> Option<Dictation> {
        let binding = self.bindings.iter().find(|binding| binding.id == id)?;
        self.settings
            .shortcuts()
            .find_map(|(action, shortcut)| shortcut.same_keys(binding.shortcut).then_some(action))
    }

    fn indicator(&self) -> (Icon, String) {
        match self.phase {
            Phase::Idle if !self.pending.is_empty() => {
                (Icon::Working, "Finishing transcript…".into())
            }
            Phase::Idle if self.bindings.is_empty() => {
                (Icon::Ready, "Choose a shortcut in Settings".into())
            }
            Phase::Idle => {
                let labels: Vec<_> = self
                    .settings
                    .shortcuts()
                    .filter(|&(_, shortcut)| self.shortcut_registered(shortcut))
                    .map(|(action, shortcut)| {
                        let action = match action {
                            Dictation::Append => "Append",
                            Dictation::New => "New",
                        };
                        format!("{action}: {}", shortcut.label())
                    })
                    .collect();
                (Icon::Ready, labels.join(" · "))
            }
            Phase::Armed(_) if !self.pending.is_empty() => (
                Icon::Working,
                "Waiting for speech · Transcribing previous audio".into(),
            ),
            Phase::Armed(_) => (Icon::Ready, "Voice activation · Waiting for speech".into()),
            Phase::Recording(_) => (
                Icon::Recording,
                "Listening · Press Finish or a shortcut".into(),
            ),
            Phase::Refining(status) => (Icon::Working, status.into()),
        }
    }

    fn refresh(&self, add: bool) -> bool {
        let (icon, status) = self.indicator();
        let meter_active = matches!(self.phase, Phase::Armed(_) | Phase::Recording(_));
        self.window
            .set_history_enabled(self.settings.history_enabled);
        self.window
            .status(icon, &status, self.download.is_some(), meter_active);
        self.window
            .icon(icon, &format!("Tray Dictate · {status}"), add)
    }

    fn handle(&mut self, event: Event) -> Result<(), String> {
        let idle = self.editable();
        match event {
            Event::Toggle(id, target) => {
                if let Some(action) = self.shortcut_action(id) {
                    self.use_shortcut(self.window.external_target(target), action);
                }
            }
            Event::RecordButton => self.toggle(0, Dictation::New),
            Event::RecordFromSettings if idle && self.download.is_none() => {
                if let Err(error) = self.start_from_settings() {
                    self.window.alert(&error);
                }
            }
            Event::RecordFromSettings if matches!(self.phase, Phase::Recording(_)) => {
                self.stop_recording()
            }
            Event::ShowCaption
                if !idle || self.message.is_some() || self.settings.voice_activation =>
            {
                self.voice_paused = false;
                self.window.show_caption(self.target);
            }
            Event::CloseCaption => {
                self.window.close_caption();
                if matches!(self.phase, Phase::Recording(_)) {
                    self.cancel_take("Voice recording canceled");
                }
            }
            Event::MeterTick => self.meter_tick()?,
            Event::Menu => {
                let (icon, status) = self.indicator();
                if let Some(choice) = self.window.menu(
                    &status,
                    icon,
                    !idle || self.message.is_some() || self.settings.voice_activation,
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
            Event::OpenHistory if self.settings.history_enabled => self.window.show_history()?,
            Event::ReloadHistory if self.window.history.visible() => {
                self.window.history.reload()?
            }
            Event::SearchHistory => self.window.history.search(),
            Event::SelectHistory => self.window.history.update_preview(),
            Event::CopyHistory
                if self.settings.history_enabled && self.window.history.visible() =>
            {
                if let Some(text) = self.window.history.selected_text() {
                    self.window.copy_text(text)?;
                    self.window.history.status("Copied to clipboard.");
                }
            }
            Event::SaveTranscript
                if idle && self.settings.history_enabled && self.message.is_some() =>
            {
                let text = self.window.caption_value();
                if text.trim().is_empty() {
                    self.window.caption_title("Enter text before saving");
                    return Ok(());
                }
                let message = self.message.as_mut().unwrap();
                history::append("saved", &message.language, &text)?;
                message.text = text;
                self.history_changed();
                self.window.caption_title("Saved to history");
            }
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
                self.start(0, Dictation::Append)?
            }
            Event::AddVoice if matches!(self.phase, Phase::Recording(_)) => self.stop_recording(),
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
                self.voice_paused |= result.is_err();
                self.window.notify(&match result {
                    Ok(()) => "Five-minute limit reached. Transcribing the recording.".into(),
                    Err(error) => format!("{error}. Transcribing the audio captured so far."),
                });
                self.finish();
            }
            Event::MicrophoneEnded(id, result)
                if id == self.take && matches!(self.phase, Phase::Armed(_)) =>
            {
                self.pause_voice_activation("Voice activation paused");
                if let Err(error) = result {
                    self.window.notify(&error);
                }
            }
            Event::Draft(id, text)
                if id == self.take && matches!(self.phase, Phase::Recording(_)) =>
            {
                self.window.caption_text(&text, false, false);
                self.window.caption_recording();
            }
            Event::Processing(id, stage) => {
                if self
                    .pending
                    .front()
                    .is_some_and(|take| take.id == id && !take.discarded)
                {
                    if matches!(self.phase, Phase::Idle) {
                        self.window.caption_title(&format!("PROCESSING · {stage}"));
                    }
                    self.window.audio_status(&format!("{stage} is processing…"));
                }
            }
            Event::StageAudio(id, audio) => {
                if let Some(take) = self
                    .pending
                    .front_mut()
                    .filter(|take| take.id == id && !take.discarded)
                {
                    take.audio.push(audio);
                }
            }
            Event::Transcript(id, prefix, result) => {
                if let Some(take) = self.pending.pop_front_if(|take| take.id == id) {
                    self.complete_take(take, prefix, result);
                }
            }
            Event::TranscriberUnavailable(id, error)
                if self.pending.front().is_some_and(|take| take.id == id) =>
            {
                self.pending.clear();
                self.pause_voice_activation("Transcription unavailable");
                self.stop_transcriber();
                self.restore_caption("Transcription unavailable");
                self.window.settings(&self.settings);
                self.window.alert(&error);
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

    fn complete_take(
        &mut self,
        take: PendingTake,
        prefix: String,
        result: Result<speech::Transcript, String>,
    ) {
        if take.discarded {
            self.restore_caption("Voice recording canceled");
            self.refresh(false);
            return;
        }
        self.playback.stop();
        self.window.playback_available(false);
        self.audio = take.audio;
        for stage in Stage::ALL {
            self.window
                .stage_available(stage, self.audio.iter().any(|audio| audio.stage == stage));
        }
        match result {
            Ok(result) => {
                if self.settings.debug_audio {
                    self.window
                        .audio_status("Audio stages for the latest completed take.");
                }
                let text = compose(&prefix, &result.text);
                self.save_history("dictation", &result.language, &text);
                self.message = Some(Message {
                    text,
                    language: result.language,
                    prefix,
                    samples: result.samples,
                });
                self.restore_caption("Transcript");
                if take.target != 0 && !desktop::type_into(take.target, &result.text) {
                    self.window.notify("Your transcript is ready. Use Copy in the popup or reopen it from the tray.");
                }
            }
            Err(error) => {
                self.window.audio_status(&error);
                if self.message.is_none() && self.editable() {
                    self.window.caption_title("Dictation stopped");
                    self.window.caption_text(&error, false, false);
                } else {
                    self.restore_caption("Previous transcript");
                }
                self.window.notify(&error);
            }
        }
        self.refresh(false);
    }

    fn displayed_message(&self) -> &str {
        if self
            .pending
            .iter()
            .any(|take| take.action == Dictation::New && !take.discarded)
        {
            ""
        } else {
            self.message
                .as_ref()
                .map_or("", |message| message.text.as_str())
        }
    }

    fn restore_caption(&self, title: &str) {
        let text = self.displayed_message();
        let editable = self.editable() && self.message.is_some();
        match self.phase {
            Phase::Recording(_) => {
                self.window
                    .caption_text(&compose(text, "Listening for speech…"), false, false);
                self.window.caption_title("Listening");
                self.window.caption_recording();
            }
            _ => {
                self.window.caption_text(text, editable, editable);
                let title = match self.phase {
                    Phase::Armed(_) => self.armed_title(),
                    _ if !self.pending.is_empty() => self.waiting_title(),
                    _ => title,
                };
                self.window.caption_title(title);
            }
        }
    }

    fn save_history(&self, action: &str, language: &str, text: &str) {
        if !self.settings.history_enabled {
            return;
        }
        match history::append(action, language, text) {
            Ok(()) => self.history_changed(),
            Err(error) => self.window.notify(&error),
        }
    }

    fn history_changed(&self) {
        if self.window.history.visible() {
            self.window.events().send(Event::ReloadHistory);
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
        self.stop_transcriber();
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
        self.stop_transcriber();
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
        if updated != self.settings || self.bindings.len() != updated.shortcuts().count() {
            self.apply_settings(updated)?;
        }
        self.window.hide();
        self.start(0, Dictation::New)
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
        // Keep existing registrations by chord, even if the user swaps their
        // actions. New registrations roll back together on a conflict or save error.
        let mut added: Vec<Binding> = Vec::new();
        for (_, shortcut) in updated.shortcuts() {
            if !self.shortcut_registered(shortcut) {
                let id = (1..=4)
                    .find(|id| {
                        self.bindings
                            .iter()
                            .chain(&added)
                            .all(|binding| binding.id != *id)
                    })
                    .expect("at most two current and two new shortcuts");
                added.push(self.window.bind(shortcut, id)?);
            }
        }
        updated.save()?;
        self.stop_transcriber();
        self.bindings.retain(|binding| {
            updated
                .shortcuts()
                .any(|(_, shortcut)| shortcut.same_keys(binding.shortcut))
        });
        self.bindings.extend(added);
        self.settings = updated;
        self.voice_paused = false;
        self.window.hide();
        self.refresh(false);
        Ok(())
    }

    fn use_shortcut(&mut self, target: usize, action: Dictation) {
        match self.phase {
            Phase::Armed(_) => {
                self.pause_voice_activation("Voice activation paused · Press again to record");
            }
            Phase::Refining(_) if !self.window.caption_exposed() => {
                self.window.show_caption(target)
            }
            _ => self.toggle(target, action),
        }
    }

    fn toggle(&mut self, target: usize, action: Dictation) {
        match self.phase {
            Phase::Idle | Phase::Armed(_) if self.download.is_some() => self
                .window
                .notify("Finish or cancel the model download before recording."),
            Phase::Idle | Phase::Armed(_) => {
                if let Err(error) = self.start(target, action) {
                    self.window.alert(&error);
                }
            }
            Phase::Recording(_) => self.stop_recording(),
            Phase::Refining(_) => self.window.notify("Finish the current action first."),
        }
    }

    fn open_capture(&mut self, automatic: bool) -> Result<Capture, String> {
        let take = self.take.wrapping_add(1);
        let events = self.window.events();
        let detect = automatic || self.settings.silence_seconds != 0;
        let microphone = Recording::start(take, detect, move |take, reason| {
            events.send(Event::MicrophoneEnded(take, reason))
        })?;
        self.take = take;
        Ok(Capture {
            microphone,
            opened: Instant::now(),
            automatic,
        })
    }

    fn start(&mut self, target: usize, action: Dictation) -> Result<(), String> {
        if matches!(self.phase, Phase::Armed(_)) {
            self.pause_voice_activation("Voice activation paused");
        }
        let capture = self.open_capture(false)?;
        self.ensure_transcriber()?;
        self.start_take(target, action, capture)
    }

    fn ensure_transcriber(&mut self) -> Result<(), String> {
        if self.transcriber.is_none() {
            self.transcriber = Some(Transcriber::start(
                &self.settings,
                self.window.events(),
                self.canceled.clone(),
            )?);
        }
        Ok(())
    }

    fn start_take(
        &mut self,
        target: usize,
        action: Dictation,
        capture: Capture,
    ) -> Result<(), String> {
        let editor_text = if self.pending.is_empty() {
            Some(self.message.as_mut().map_or_else(String::new, |message| {
                message.text = self.window.caption_value();
                message.text.trim_end().to_owned()
            }))
        } else {
            None
        };
        let displayed = if action == Dictation::Append {
            self.displayed_message().trim_end()
        } else {
            ""
        };
        let draft = compose(displayed, "Listening for speech…");
        let take = Take {
            id: self.take,
            feed: capture.microphone.feed.clone(),
            editor_text,
            action,
        };
        if let Err(error) = self.transcriber.as_ref().unwrap().submit(take) {
            self.stop_transcriber();
            return Err(error);
        }
        self.pending.push_back(PendingTake {
            id: self.take,
            target,
            action,
            discarded: false,
            audio: Vec::new(),
        });
        self.playback.stop();
        self.audio.clear();
        self.window.reset_audio();
        self.voice_paused = false;
        let automatic = capture.automatic;
        self.phase = Phase::Recording(capture);
        self.window
            .caption_title("Listening · Finish or press a shortcut");
        self.window.caption_text(&draft, false, false);
        self.window.caption_recording();
        if !automatic {
            self.target = target;
            self.window.show_caption(target);
        }
        self.refresh(false);
        Ok(())
    }

    fn stop_recording(&mut self) {
        self.voice_paused = true;
        self.finish();
    }

    fn finish(&mut self) {
        {
            let Phase::Recording(mut capture) = std::mem::replace(&mut self.phase, Phase::Idle)
            else {
                return;
            };
            if self.can_arm_voice() {
                let next = self.take.wrapping_add(1);
                match capture.microphone.rollover(next) {
                    Ok(()) => {
                        self.take = next;
                        capture.opened = Instant::now();
                        capture.automatic = true;
                        self.phase = Phase::Armed(capture);
                    }
                    Err(error) => {
                        self.voice_paused = true;
                        self.window.notify(&error);
                    }
                }
            }
            // If the stream did not roll over, drop it before updating the UI.
        }
        self.window.caption_editable(false);
        self.window
            .caption_title(if matches!(self.phase, Phase::Armed(_)) {
                self.armed_title()
            } else {
                self.waiting_title()
            });
        self.refresh(false);
    }

    fn voice_activation_allowed(&self) -> bool {
        self.settings.voice_activation
            && !self.voice_paused
            && self.pending.len() < MAX_PENDING_TAKES
            && self.download.is_none()
            && !self.window.voice_activation_blocked()
    }

    fn can_arm_voice(&self) -> bool {
        self.voice_activation_allowed() && self.window.caption_exposed()
    }

    fn waiting_title(&self) -> &'static str {
        if self.settings.voice_activation
            && !self.voice_paused
            && self.pending.len() >= MAX_PENDING_TAKES
        {
            "Transcription queue full · Waiting to listen again"
        } else {
            "Transcribing…"
        }
    }

    fn armed_title(&self) -> &'static str {
        if self.pending.is_empty() {
            "Voice activation · Start speaking"
        } else {
            "Start speaking · Transcribing previous audio"
        }
    }

    fn sync_voice_activation(&mut self) -> Result<(), String> {
        let exposed = self.settings.voice_activation && self.window.caption_exposed();
        if !exposed {
            self.voice_paused = false;
        }
        let can_arm = exposed && self.voice_activation_allowed();
        match &self.phase {
            Phase::Armed(_) if !can_arm => {
                self.phase = Phase::Idle;
                self.window.caption_title(if exposed {
                    "Voice activation paused"
                } else {
                    "Voice input"
                });
                self.refresh(false);
            }
            Phase::Recording(capture)
                if !self.window.caption_visible() || (capture.automatic && !exposed) =>
            {
                self.stop_recording();
            }
            Phase::Idle if can_arm => match self.open_capture(true) {
                Ok(capture) => {
                    self.phase = Phase::Armed(capture);
                    self.window.caption_title(self.armed_title());
                    self.refresh(false);
                }
                Err(error) => {
                    self.pause_voice_activation("Voice activation unavailable");
                    return Err(error);
                }
            },
            _ => {}
        }
        Ok(())
    }

    fn pause_voice_activation(&mut self, title: &str) {
        self.voice_paused = true;
        self.phase = Phase::Idle;
        self.window.caption_title(title);
        self.refresh(false);
    }

    fn cancel_take(&mut self, title: &str) {
        if let Phase::Recording(capture) = &self.phase {
            capture.microphone.feed.discard();
            if let Some(take) = self.pending.back_mut().filter(|take| take.id == self.take) {
                take.discarded = true;
            }
        }
        self.pause_voice_activation(title);
        self.restore_caption(title);
    }

    fn meter_tick(&mut self) -> Result<(), String> {
        match &self.phase {
            Phase::Armed(capture) if self.can_arm_voice() => {
                if capture.microphone.feed.time_since_speech().is_some() {
                    self.start_from_voice()?;
                } else if capture.opened.elapsed() >= NO_SPEECH_TIMEOUT {
                    self.pause_voice_activation("No speech · Reopen the popup to listen");
                } else {
                    let (seconds, waveform) = capture.microphone.feed.waveform();
                    self.window.meter(seconds, waveform, self.armed_title());
                }
            }
            Phase::Recording(capture) => {
                let timeout = Duration::from_secs(u64::from(self.settings.silence_seconds));
                let since_speech = capture.microphone.feed.time_since_speech();
                if (!timeout.is_zero() || capture.automatic)
                    && since_speech.is_none()
                    && capture.opened.elapsed() >= NO_SPEECH_TIMEOUT
                {
                    self.cancel_take("No speech heard");
                } else if !timeout.is_zero()
                    && since_speech.is_some_and(|silence| silence >= timeout)
                {
                    self.finish();
                } else {
                    let (seconds, waveform) = capture.microphone.feed.waveform();
                    self.window.meter(seconds, waveform, "Listening");
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn start_from_voice(&mut self) -> Result<(), String> {
        let Phase::Armed(capture) = std::mem::replace(&mut self.phase, Phase::Idle) else {
            return Ok(());
        };
        let result = self.ensure_transcriber().and_then(|()| {
            capture.microphone.feed.keep_preroll();
            self.start_take(0, Dictation::Append, capture)
        });
        if result.is_err() {
            self.pause_voice_activation("Voice activation paused");
        }
        result
    }
}
