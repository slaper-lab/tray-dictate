use crate::audio::{AudioFeed, AudioUpdate, Clip, PHRASE_SECONDS, RATE};
use crate::enhancement::{Progress, Stage, StageAudio, Tools};
use crate::{gpu, settings::Processor};
use std::{
    ffi::c_void,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
};
use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperState,
};

pub(crate) struct Decoder<'a> {
    context: WhisperContext,
    state: Option<WhisperState>,
    final_params: FullParams<'a, 'static>,
    preview_params: FullParams<'a, 'static>,
    detect_preview_language: bool,
}

impl<'a> Decoder<'a> {
    fn open(
        model: &Path,
        language: &'a str,
        processor: Processor,
        retry: bool,
    ) -> Result<Self, String> {
        let mut options = WhisperContextParameters::default();
        let adapter = gpu::adapter(processor)?;
        options
            .use_gpu(adapter.is_some())
            .gpu_device(adapter.map_or(0, |device| device.whisper_index))
            .flash_attn(true);
        let context = WhisperContext::new_with_params(model, options).map_err(|e| {
            format!(
                "Cannot load {}: {e}. Choose another transcription model.",
                model.display()
            )
        })?;
        let auto = language == "auto" && context.is_multilingual();
        let parameters = |strategy| {
            let mut params = FullParams::new(strategy);
            params.set_n_threads(
                thread::available_parallelism()
                    .map_or(1, |n| n.get())
                    .min(4) as i32,
            );
            if auto {
                params.set_language(None);
            } else if context.is_multilingual() {
                params.set_language(Some(language));
            }
            params.set_translate(false);
            params.set_suppress_nst(true);
            params.set_print_progress(false);
            params.set_print_realtime(false);
            params.set_print_timestamps(false);
            params.set_print_special(false);
            params
        };
        let mut preview_params = parameters(SamplingStrategy::Greedy { best_of: 1 });
        preview_params.set_single_segment(true);
        preview_params.set_no_context(true);
        preview_params.set_temperature_inc(0.0);
        let final_params = parameters(SamplingStrategy::BeamSearch {
            beam_size: if retry { 5 } else { 3 },
            patience: -1.0,
        });
        Ok(Self {
            context,
            state: None,
            final_params,
            preview_params,
            detect_preview_language: auto,
        })
    }

    fn decode(
        &mut self,
        pcm: &[f32],
        stop_preview: Option<&AtomicBool>,
        context: &str,
    ) -> Result<(String, String), String> {
        let mut params = if let Some(stop) = stop_preview {
            let mut p = self.preview_params.clone();
            // Keep the encoder shape stable across drafts with enough padding for
            // timestamp decoding. A preview covers at most eight seconds.
            p.set_audio_ctx(512.min(self.context.n_audio_ctx()));
            // An unfinished phrase can make Whisper repeat words until its context is full.
            // Bound speculative output by the audio we've heard; finals keep the full context.
            p.set_max_tokens((12 + pcm.len() * 8 / RATE) as i32);
            // full() is synchronous. The flag belongs to the feed, which outlives this call.
            unsafe {
                p.set_abort_callback(Some(abort_preview));
                p.set_abort_callback_user_data(std::ptr::from_ref(stop).cast_mut().cast());
            }
            p
        } else {
            // Reset preview context (including any aborted computation) while keeping the weights.
            self.state.take();
            self.final_params.clone()
        };
        if !context.is_empty() {
            let start = context
                .char_indices()
                .rev()
                .nth(480)
                .map_or(0, |(i, c)| i + c.len_utf8());
            let prompt = context[start..].replace('\0', " ");
            params.set_initial_prompt(&prompt);
        }
        let padded;
        let pcm = if pcm.len() < RATE + RATE / 10 {
            let mut samples = pcm.to_vec();
            samples.resize(RATE + RATE / 10, 0.0);
            padded = samples;
            padded.as_slice()
        } else {
            pcm
        };
        if self.state.is_none() {
            self.state = Some(self.context.create_state().map_err(|e| e.to_string())?);
        }
        let state = self.state.as_mut().unwrap();
        state
            .full(params, pcm)
            .map_err(|e| format!("Transcription failed: {e}"))?;
        let mut text = String::new();
        for segment in state.as_iter() {
            if stop_preview.is_some() {
                let mut log_prob = 0.0;
                let mut tokens = 0;
                for index in 0..segment.n_tokens() {
                    if let Some(token) = segment.get_token(index) {
                        if token.token_id() < self.context.token_eot() {
                            log_prob += token.token_probability().max(f32::MIN_POSITIVE).ln();
                            tokens += 1;
                        }
                    }
                }
                if tokens == 0
                    || log_prob / (tokens as f32) < -1.15
                    || segment.no_speech_probability() > 0.75
                {
                    continue;
                }
            }
            text.push_str(&segment.to_str_lossy().map_err(|e| e.to_string())?);
        }
        let mut text = text.trim().to_owned();
        let language = whisper_rs::get_lang_str(state.full_lang_id_from_state()).unwrap_or("en");
        if stop_preview.is_some() && !plausible_draft(&text) {
            text.clear();
        }
        if stop_preview.is_some()
            && self.detect_preview_language
            && pcm.len() >= RATE * 2
            && !text.is_empty()
        {
            self.preview_params.set_language(Some(language));
            self.detect_preview_language = false;
        }
        Ok((text, language.to_owned()))
    }

    fn reset_preview(&mut self, language: &'a str) {
        self.state.take();
        self.detect_preview_language = language == "auto" && self.context.is_multilingual();
        if self.detect_preview_language {
            self.preview_params.set_language(None);
        }
    }
}

unsafe extern "C" fn abort_preview(data: *mut c_void) -> bool {
    (*data.cast::<AtomicBool>()).load(Ordering::Acquire)
}

fn energy(frame: &[f32]) -> f32 {
    frame.iter().map(|x| x * x).sum::<f32>() / frame.len() as f32
}

fn plausible_draft(text: &str) -> bool {
    let chars: Vec<_> = text.chars().filter(|c| !c.is_whitespace()).collect();
    if chars.is_empty()
        || chars.iter().filter(|c| c.is_alphanumeric()).count() * 2 < chars.len()
        || text.contains('\u{fffd}')
    {
        return false;
    }
    let words: Vec<_> = text
        .split_whitespace()
        .map(|word| {
            word.trim_matches(|c: char| !c.is_alphanumeric())
                .to_lowercase()
        })
        .filter(|word| !word.is_empty())
        .collect();
    // Whisper can loop on a short phrase until it hits the token limit.
    for width in 1..=8 {
        if words
            .windows(width * 3)
            .any(|w| w[..width] == w[width..2 * width] && w[..width] == w[2 * width..])
        {
            return false;
        }
    }
    // Scripts without word separators can loop too; ignore single-character emphasis.
    !(3..=12).any(|width| {
        chars
            .windows(width * 4)
            .any(|w| w.chunks_exact(width).all(|part| part == &w[..width]))
    })
}

// Keep revising the current phrase. A half-second pause or a full window commits
// its draft to the preview history; the final pass still sees the original, uncut take.
fn phrase_end(clip: &Clip) -> Option<usize> {
    let mut quiet = 0;
    let mut end = 0;
    let mut pause = None;
    let mut speech = false;
    for frame in clip.samples.chunks((clip.rate / 50).max(1)) {
        end += frame.len();
        if energy(frame) < 0.000_009 {
            quiet += frame.len();
            if speech && quiet >= clip.rate / 2 {
                pause = Some(end - quiet / 2);
                speech = false;
            }
        } else {
            quiet = 0;
            speech = true;
        }
    }
    pause.or_else(|| (end >= clip.rate * PHRASE_SECONDS).then_some(end))
}

pub enum Update {
    Draft(String),
    Processing(&'static str),
    Audio(StageAudio),
}

pub struct Request<'a, 'b> {
    pub model: &'a Path,
    pub language: &'a str,
    pub processor: Processor,
    pub context: &'b str,
    pub debug_audio: bool,
}

#[derive(Debug)]
pub struct Transcript {
    pub text: String,
    pub language: String,
    pub samples: Arc<Vec<f32>>,
}

pub fn regenerate(request: Request<'_, '_>, samples: Arc<Vec<f32>>) -> Result<Transcript, String> {
    let mut decoder = Decoder::open(request.model, request.language, request.processor, true)?;
    final_transcript(&mut decoder, samples, request.context)
}

fn final_transcript(
    decoder: &mut Decoder<'_>,
    samples: Arc<Vec<f32>>,
    context: &str,
) -> Result<Transcript, String> {
    let (text, language) = decoder.decode(&samples, None, context)?;
    if text.is_empty() {
        Err("No speech recognized.".into())
    } else {
        Ok(Transcript {
            text,
            language,
            samples,
        })
    }
}

#[cfg(test)]
fn listen(
    request: Request<'_, '_>,
    feed: &AudioFeed,
    enhancement: Option<(&Tools, &AtomicBool)>,
    update: impl FnMut(Update),
) -> Result<Transcript, String> {
    listen_reusing(request, &mut None, feed, enhancement, update)
}

pub(crate) fn listen_reusing<'a>(
    request: Request<'a, '_>,
    decoder: &mut Option<Decoder<'a>>,
    feed: &AudioFeed,
    enhancement: Option<(&Tools, &AtomicBool)>,
    mut update: impl FnMut(Update),
) -> Result<Transcript, String> {
    let Request {
        model,
        language,
        processor,
        context,
        debug_audio,
    } = request;
    if let Some(decoder) = decoder.as_mut() {
        decoder.reset_preview(language);
    }
    let mut committed = String::new();
    let mut displayed = String::new();
    let mut last_phrase = String::new();
    let mut start = 0;
    let mut seen = 0;
    let mut preview_failed = false;
    let original = loop {
        let mut clip = match feed.next(start, seen) {
            AudioUpdate::Finished(clip) => break clip,
            AudioUpdate::Preview(clip) => clip,
        };
        let boundary = phrase_end(&clip);
        if let Some(end) = boundary {
            clip.samples.truncate(end);
        }
        seen = start + clip.samples.len();
        if boundary.is_some() {
            start = seen;
        }
        if preview_failed
            || feed.stopped.load(Ordering::Acquire)
            || !clip
                .samples
                .chunks((clip.rate / 50).max(1))
                .any(|frame| energy(frame) > 0.000_009)
        {
            continue;
        }
        let draft = (|| {
            let pcm = clip.resample(RATE)?.samples;
            if decoder.is_none() {
                *decoder = Some(Decoder::open(model, language, processor, false)?);
            }
            let prompt = if committed.is_empty() {
                context
            } else {
                &committed
            };
            decoder
                .as_mut()
                .unwrap()
                .decode(&pcm, Some(&feed.stopped), prompt)
        })();
        if feed.stopped.load(Ordering::Acquire) {
            continue;
        }
        let text = match draft {
            Ok((text, _)) => text,
            Err(_) => {
                preview_failed = true;
                continue;
            }
        };
        if !text.is_empty() {
            last_phrase = text;
        }
        let draft = if last_phrase.is_empty() {
            committed.clone()
        } else if committed.is_empty() {
            last_phrase.clone()
        } else {
            format!("{committed} {last_phrase}")
        };
        if draft != displayed {
            displayed.clone_from(&draft);
            update(Update::Draft(draft.clone()));
        }
        if boundary.is_some() {
            committed = draft;
            last_phrase.clear();
        }
    };
    if debug_audio && !original.samples.is_empty() {
        update(Update::Audio(StageAudio::new(Stage::Original, &original)?));
    }
    if !original
        .samples
        .chunks((original.rate / 50).max(1))
        .any(|frame| energy(frame) > 0.000_000_25)
    {
        return Err("No speech heard. Check your microphone and try again.".into());
    }
    let input = if let Some((tools, canceled)) = enhancement {
        // Release the preview state before running the enhancement utilities.
        if let Some(decoder) = decoder.as_mut() {
            decoder.state.take();
        }
        tools.process(original, canceled, debug_audio, |progress| {
            update(match progress {
                Progress::Processing(stage) => Update::Processing(stage),
                Progress::Audio(audio) => Update::Audio(audio),
            })
        })?
    } else {
        original
    }
    .resample(RATE)?;
    if debug_audio {
        update(Update::Audio(StageAudio::new(Stage::Whisper, &input)?));
    }
    update(Update::Processing("Whisper"));
    if decoder.is_none() {
        *decoder = Some(Decoder::open(model, language, processor, false)?);
    }
    let decoder = decoder.as_mut().unwrap();
    let result = final_transcript(decoder, Arc::new(input.samples), context);
    decoder.state.take();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    #[test]
    fn silent_microphone_never_loads_the_model() {
        let feed = AudioFeed::new(48_000);
        feed.append(&vec![0f32; 48_000], 1);
        feed.close();
        let error = listen(
            Request {
                model: Path::new("absent.bin"),
                language: "auto",
                processor: Processor::Cpu,
                context: "",
                debug_audio: true,
            },
            &feed,
            None,
            |update| assert!(matches!(update, Update::Audio(_))),
        )
        .unwrap_err();
        assert!(error.contains("No speech heard"));
    }

    #[test]
    fn rejects_looping_or_broken_drafts_and_keeps_normal_multilingual_text() {
        for draft in [
            "What you can do, what you can do, what you can do.",
            "I can hear you. !--*/&//�",
            "今天很好今天很好今天很好今天很好",
            "/// %$& !!!",
        ] {
            assert!(!plausible_draft(draft), "{draft}");
        }
        for draft in [
            "Ask what you can do for your country.",
            "Я говорив українською кілька секунд.",
            "これは短いテストです。",
            "No, no, I meant tomorrow.",
        ] {
            assert!(plausible_draft(draft), "{draft}");
        }
    }

    #[test]
    #[ignore = "requires TRAY_DICTATE_TEST_MODEL and TRAY_DICTATE_TEST_WAV (whisper.cpp JFK recording)"]
    fn emits_revisable_words_before_stop_and_one_complete_final() {
        replay(Processor::Cpu);
    }

    #[test]
    #[ignore = "requires the packaged Vulkan DLLs, a GPU, and the same JFK fixture as the CPU test"]
    fn gpu_emits_live_and_final_words() {
        println!(
            "GPU adapter: {}",
            gpu::adapter(Processor::Vulkan).unwrap().unwrap().name
        );
        replay(Processor::Vulkan);
    }

    #[test]
    #[ignore = "requires the packaged Vulkan and CUDA DLLs, a compatible GPU and the JFK fixture"]
    fn cuda_transcribes_after_vulkan_has_loaded() {
        let vulkan = gpu::adapter(Processor::Vulkan).unwrap().unwrap();
        let cuda = gpu::adapter(Processor::Cuda).unwrap().unwrap();
        assert_ne!(vulkan.whisper_index, cuda.whisper_index);
        println!(
            "CUDA adapter: {}, Whisper GPU index {}",
            cuda.name, cuda.whisper_index
        );
        replay(Processor::Cuda);
    }

    #[test]
    #[ignore = "requires setup-enhancement.ps1, a Vulkan GPU, and the JFK test fixtures"]
    fn enhances_in_order_and_transcribes_the_restored_audio() {
        let tools = Tools::installed(&crate::settings::Settings {
            neural_denoiser: true,
            ..Default::default()
        })
        .unwrap()
        .unwrap();
        let model = std::env::var("TRAY_DICTATE_TEST_MODEL").unwrap();
        let (rate, samples) = fixture();
        let feed = AudioFeed::new(rate);
        feed.append(&samples, 1);
        feed.close();
        let mut stages = Vec::new();
        let clock = Instant::now();
        let final_text = listen(
            Request {
                model: Path::new(&model),
                language: "en",
                processor: Processor::Vulkan,
                context: "",
                debug_audio: true,
            },
            &feed,
            Some((&tools, &AtomicBool::new(false))),
            |update| match update {
                Update::Audio(audio) => stages.push(audio.stage),
                Update::Processing(stage) => {
                    println!("{:.2}s: {stage}", clock.elapsed().as_secs_f32())
                }
                Update::Draft(_) => unreachable!(),
            },
        )
        .unwrap();
        println!("{:.2}s: {}", clock.elapsed().as_secs_f32(), final_text.text);
        assert_eq!(
            stages,
            [
                Stage::Original,
                Stage::DeepFilter,
                Stage::Neural,
                Stage::Whisper
            ]
        );
        assert!(final_text.text.to_lowercase().contains("for your country"));
    }

    fn fixture() -> (usize, Vec<i16>) {
        let mut wav =
            hound::WavReader::open(std::env::var("TRAY_DICTATE_TEST_WAV").unwrap()).unwrap();
        let spec = wav.spec();
        assert_eq!((spec.channels, spec.bits_per_sample), (1, 16));
        (
            spec.sample_rate as usize,
            wav.samples().collect::<Result<_, _>>().unwrap(),
        )
    }

    fn replay(processor: Processor) {
        let model = std::env::var("TRAY_DICTATE_TEST_MODEL").unwrap();
        let (rate, audio) = fixture();
        let feed = Arc::new(AudioFeed::new(rate));
        let input = feed.clone();
        let clock = Instant::now();
        let worker = thread::spawn(move || {
            let mut drafts = Vec::new();
            let result = listen(
                Request {
                    model: Path::new(&model),
                    language: "auto",
                    processor,
                    context: "",
                    debug_audio: false,
                },
                &input,
                None,
                |update| {
                    if let Update::Draft(text) = update {
                        drafts.push((clock.elapsed(), text));
                    }
                },
            );
            (result, drafts)
        });
        let mut frames = 0;
        for chunk in audio.chunks(rate / 10) {
            frames += chunk.len();
            let due = Duration::from_secs_f64(frames as f64 / rate as f64);
            thread::sleep(due.saturating_sub(clock.elapsed()));
            feed.append(chunk, 1);
        }
        let stopped = clock.elapsed();
        feed.close();
        let (result, drafts) = worker.join().unwrap();
        let text = result.unwrap().text.to_lowercase();
        for (when, draft) in &drafts {
            println!("Draft at {:.2}s: {draft}", when.as_secs_f32());
        }
        println!("Stopped at {:.2}s; final: {text}", stopped.as_secs_f32());
        assert!(
            drafts.iter().filter(|(when, _)| *when < stopped).count() >= 2,
            "Expected at least two live drafts from the bundled Base model"
        );
        assert!(text.contains("what your country can do for you"));
        assert!(text.contains("what you can do for your country"));
        assert_eq!(text.matches("my fellow americans").count(), 1);
    }
}
