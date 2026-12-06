use super::{compose, Event};
use crate::{
    audio::AudioFeed,
    desktop::Events,
    enhancement::Tools,
    gpu, models,
    settings::{Dictation, Settings},
    speech,
};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread::{self, JoinHandle},
};

pub(super) struct Take {
    pub id: u64,
    pub feed: Arc<AudioFeed>,
    // The first take after editing supplies the editor value. Later queued
    // takes use the latest successful result, including across failed takes.
    pub editor_text: Option<String>,
    pub action: Dictation,
}

pub(super) struct Transcriber {
    sender: mpsc::Sender<Take>,
    thread: JoinHandle<()>,
}

fn prepare(settings: &Settings) -> Result<(PathBuf, Option<Tools>), String> {
    gpu::adapter(settings.processor)?;
    let model = settings.model_path()?;
    if models::validate_file(&model).is_err()
        || models::preset(&settings.model).is_some_and(|preset| !preset.installed())
    {
        return Err(format!(
            "Model unavailable:\n{}\n\nDownload a model from the list or browse to a local whisper.cpp .bin file.",
            model.display()
        ));
    }
    Ok((model, Tools::installed(settings)?))
}

impl Transcriber {
    pub fn start(
        settings: &Settings,
        events: Events,
        canceled: Arc<AtomicBool>,
    ) -> Result<Self, String> {
        let settings = settings.clone();
        let (sender, queue) = mpsc::channel::<Take>();
        let thread = thread::Builder::new()
            .name("transcription".into())
            .spawn(move || {
                let Ok(first) = queue.recv() else { return };
                let (model, enhancement) = match prepare(&settings) {
                    Ok(input) => input,
                    Err(error) => {
                        events.send(Event::TranscriberUnavailable(first.id, error));
                        return;
                    }
                };
                let tools = enhancement.as_ref().map(|tools| (tools, canceled.as_ref()));
                let mut decoder = None;
                let mut context = String::new();
                for take in std::iter::once(first).chain(queue) {
                    if canceled.load(Ordering::Acquire) {
                        break;
                    }
                    if let Some(text) = take.editor_text {
                        context = text;
                    }
                    let prefix = if take.action == Dictation::Append {
                        context.as_str()
                    } else {
                        ""
                    };
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        speech::listen_reusing(
                            speech::Request {
                                model: &model,
                                language: &settings.language,
                                processor: settings.processor,
                                context: prefix,
                                debug_audio: settings.debug_audio,
                            },
                            &mut decoder,
                            &take.feed,
                            tools,
                            |update| {
                                events.send(match update {
                                    speech::Update::Draft(text) => {
                                        Event::Draft(take.id, compose(prefix, &text))
                                    }
                                    speech::Update::Processing(stage) => {
                                        Event::Processing(take.id, stage)
                                    }
                                    speech::Update::Audio(audio) => Event::StageAudio(take.id, audio),
                                });
                            },
                        )
                    }))
                    .unwrap_or_else(|_| {
                        decoder = None;
                        Err("Transcription stopped unexpectedly. Try again or choose another model.".into())
                    });
                    let prefix = prefix.to_owned();
                    if let Ok(result) = &result {
                        context = compose(&prefix, &result.text);
                    }
                    events.send(Event::Transcript(take.id, prefix, result));
                }
            })
            .map_err(|e| format!("Cannot start transcription: {e}"))?;
        Ok(Self { sender, thread })
    }

    pub fn submit(&self, take: Take) -> Result<(), String> {
        self.sender
            .send(take)
            .map_err(|_| "The transcription worker stopped unexpectedly.".into())
    }

    pub fn stop(self) {
        drop(self.sender);
        let _ = self.thread.join();
    }
}
