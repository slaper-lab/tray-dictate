mod activity;

use activity::Activity;
use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    Device, FromSample, SampleFormat, SizedSample, Stream, StreamConfig,
};
use speexdsp_resampler::State as Resampler;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
    },
    time::Duration,
};

pub const RATE: usize = 16_000;
pub const MAX_SECONDS: usize = 5 * 60;
pub const PHRASE_SECONDS: usize = 8;
pub const WAVEFORM_BARS: usize = 44;

#[derive(Clone)]
pub struct Clip {
    pub samples: Vec<f32>,
    pub rate: usize,
}

impl Clip {
    pub fn resample(mut self, rate: usize) -> Result<Self, String> {
        if self.rate == rate || self.samples.is_empty() {
            self.rate = rate;
            return Ok(self);
        }
        let mut filter = Resampler::new(1, self.rate, rate, 5)
            .map_err(|e| format!("Cannot initialize the microphone resampler: {e:?}"))?;
        let length = (self.samples.len() * rate).div_ceil(self.rate);
        let mut output = vec![0.0; length];
        // Flush the filter delay so that the last syllable survives releasing the hotkey.
        filter.skip_zeros();
        self.samples
            .resize(self.samples.len() + filter.get_input_latency(), 0.0);
        let (_, written) = filter
            .process_float(0, &self.samples, &mut output)
            .map_err(|e| format!("Cannot resample the recording: {e:?}"))?;
        output.truncate(written);
        Ok(Self {
            samples: output,
            rate,
        })
    }
}

pub enum AudioUpdate {
    Preview(Clip),
    Finished(Clip),
}

#[derive(Default)]
struct Captured {
    samples: Vec<f32>,
    activity: Option<Activity>,
}

// One decoder consumes snapshots of the latest phrase; slow inference cannot
// create a queue of obsolete previews.
pub struct AudioFeed {
    captured: Mutex<Captured>,
    changed: Condvar,
    pub stopped: AtomicBool,
    pub rate: usize,
}

impl AudioFeed {
    pub fn new(rate: usize) -> Self {
        Self {
            captured: Mutex::new(Captured::default()),
            changed: Condvar::new(),
            stopped: AtomicBool::new(false),
            rate,
        }
    }

    fn for_recording(rate: usize, detect_speech: bool) -> Result<Arc<Self>, String> {
        let mut feed = Self::new(rate);
        if detect_speech {
            feed.captured.get_mut().unwrap().activity = Some(Activity::new(rate)?);
        }
        Ok(Arc::new(feed))
    }

    pub fn append<T: SizedSample>(&self, data: &[T], channels: usize) -> bool
    where
        f32: FromSample<T>,
    {
        let mut captured = self.captured.lock().unwrap();
        let Captured {
            samples: mono,
            activity,
        } = &mut *captured;
        let limit = self.rate * MAX_SECONDS;
        let before = mono.len();
        if before == limit || self.stopped.load(Ordering::Acquire) {
            return false;
        }
        mono.extend(
            data.chunks_exact(channels)
                .take(limit - before)
                .map(|frame| {
                    frame.iter().map(|&v| v.to_sample::<f32>()).sum::<f32>() / channels as f32
                }),
        );
        if let Some(activity) = activity {
            activity.push(&mono[before..]);
        }
        // Wake at most ten times a second, rather than on every hardware buffer.
        let tick = (self.rate / 10).max(1);
        if mono.len() / tick != before / tick {
            self.changed.notify_one();
        }
        mono.len() == limit
    }

    pub fn close(&self) {
        let _captured = self.captured.lock().unwrap();
        self.stopped.store(true, Ordering::Release);
        self.changed.notify_one();
    }

    pub fn discard(&self) {
        let mut captured = self.captured.lock().unwrap();
        captured.samples.clear();
        self.stopped.store(true, Ordering::Release);
        self.changed.notify_one();
    }

    pub fn time_since_speech(&self) -> Option<Duration> {
        self.captured.lock().unwrap().activity.as_ref()?.speech()
    }

    pub fn keep_preroll(&self) {
        let mut captured = self.captured.lock().unwrap();
        if let Some(start) = captured
            .activity
            .as_ref()
            .and_then(|activity| activity.preroll_start(self.rate))
        {
            let start = start.min(captured.samples.len());
            captured.samples.drain(..start);
        }
    }

    pub fn waveform(&self) -> (usize, [f32; WAVEFORM_BARS]) {
        let captured = self.captured.lock().unwrap();
        let samples = &captured.samples;
        let frames_per_bar = (self.rate * 40 / 1000).max(1);
        let frames = samples.len();
        let complete = frames / frames_per_bar * frames_per_bar;
        let fraction = (frames - complete) as f32 / frames_per_bar as f32;
        let start = complete.saturating_sub((WAVEFORM_BARS + 1) * frames_per_bar);
        let mut levels = [0.0; WAVEFORM_BARS + 1];
        for (level, chunk) in levels
            .iter_mut()
            .rev()
            .zip(samples[start..complete].rchunks_exact(frames_per_bar))
        {
            let power =
                chunk.iter().map(|sample| sample * sample).sum::<f32>() / chunk.len() as f32;
            *level = ((10.0 * power.log10() + 55.0) / 45.0).clamp(0.0, 1.0);
        }
        // Interpolate between adjacent buckets as the recording advances.
        let bars = std::array::from_fn(|i| levels[i] + (levels[i + 1] - levels[i]) * fraction);
        (frames / self.rate, bars)
    }

    pub fn next(&self, phrase_start: usize, last_end: usize) -> AudioUpdate {
        let stride = self.rate * 3 / 2;
        let window_end = phrase_start + self.rate * PHRASE_SECONDS;
        let mut captured = self
            .changed
            .wait_while(self.captured.lock().unwrap(), |capture| {
                capture.samples.len() < (last_end + stride).min(window_end)
                    && !self.stopped.load(Ordering::Acquire)
            })
            .unwrap();
        let samples = &mut captured.samples;
        if self.stopped.load(Ordering::Acquire) {
            return AudioUpdate::Finished(Clip {
                samples: std::mem::take(samples),
                rate: self.rate,
            });
        }
        let end = samples.len().min(window_end);
        AudioUpdate::Preview(Clip {
            samples: samples[phrase_start..end].to_vec(),
            rate: self.rate,
        })
    }
}

pub struct Recording {
    stream: Option<Stream>,
    active: Arc<Mutex<InputFeed>>,
    pub feed: Arc<AudioFeed>,
}

struct InputFeed {
    take: u64,
    feed: Arc<AudioFeed>,
}

impl Recording {
    pub fn start(
        take: u64,
        detect_speech: bool,
        ended: impl Fn(u64, Result<(), String>) + Send + Clone + 'static,
    ) -> Result<Self, String> {
        let device = cpal::default_host()
            .default_input_device()
            .ok_or("No default microphone. Choose a microphone in Windows Settings → System → Sound → Input, then try again.")?;
        let config = device.default_input_config().map_err(|e| e.to_string())?;
        let feed = AudioFeed::for_recording(config.sample_rate() as usize, detect_speech)?;
        let active = Arc::new(Mutex::new(InputFeed {
            take,
            feed: feed.clone(),
        }));
        let format = config.sample_format();
        let config = config.into();
        // WASAPI exposes these PCM formats, depending on the device's mix format.
        let stream = match format {
            SampleFormat::F32 => input::<f32>(&device, config, &active, ended),
            SampleFormat::F64 => input::<f64>(&device, config, &active, ended),
            SampleFormat::I16 => input::<i16>(&device, config, &active, ended),
            SampleFormat::I24 => input::<cpal::I24>(&device, config, &active, ended),
            SampleFormat::I32 => input::<i32>(&device, config, &active, ended),
            SampleFormat::I64 => input::<i64>(&device, config, &active, ended),
            SampleFormat::U8 => input::<u8>(&device, config, &active, ended),
            other => return Err(format!("Unsupported microphone sample format: {other}")),
        }.map_err(|e| format!("Cannot open the microphone: {e}. Check Windows microphone access for desktop apps."))?;
        stream
            .play()
            .map_err(|e| format!("Cannot start recording: {e}"))?;
        Ok(Self {
            stream: Some(stream),
            active,
            feed,
        })
    }

    pub fn rollover(&mut self, take: u64) -> Result<(), String> {
        let feed = AudioFeed::for_recording(self.feed.rate, true)?;
        // The callback holds this lock while delivering each packet. After
        // switching feeds, no callback can append to the completed take.
        *self.active.lock().unwrap() = InputFeed {
            take,
            feed: feed.clone(),
        };
        self.feed.close();
        self.feed = feed;
        Ok(())
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        // Stop callbacks before handing the complete take to the worker.
        drop(self.stream.take());
        self.feed.close();
    }
}

fn input<T: SizedSample>(
    device: &Device,
    config: StreamConfig,
    active: &Arc<Mutex<InputFeed>>,
    ended: impl Fn(u64, Result<(), String>) + Send + Clone + 'static,
) -> Result<Stream, cpal::Error>
where
    f32: FromSample<T>,
{
    let input = active.clone();
    let errors = active.clone();
    let channels = usize::from(config.channels);
    let failed = ended.clone();
    device.build_input_stream(
        config,
        move |data: &[T], _| {
            let reached_limit = {
                let active = input.lock().unwrap();
                active.feed.append(data, channels).then_some(active.take)
            };
            if let Some(take) = reached_limit {
                ended(take, Ok(()));
            }
        },
        move |e| match e.kind() {
            // These are notifications from a stream which is still running.
            cpal::ErrorKind::Xrun
            | cpal::ErrorKind::DeviceChanged
            | cpal::ErrorKind::RealtimeDenied => {}
            _ => {
                let take = errors.lock().unwrap().take;
                failed(take, Err(format!("Microphone stopped: {e}")));
            }
        },
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampling_keeps_duration_and_the_end_of_the_recording() {
        for rate in [8_000, 16_000, 44_100, 48_000] {
            let mut samples = vec![0.0; rate];
            samples[rate - rate / 100..].fill(0.5);
            let pcm = Clip { samples, rate }.resample(RATE).unwrap().samples;
            assert_eq!(pcm.len(), RATE);
            assert!(pcm[RATE - 40] > 0.45);
        }
    }

    #[test]
    fn rolling_over_closes_the_previous_take_and_routes_new_frames_to_the_next() {
        let feed = AudioFeed::for_recording(RATE, true).unwrap();
        let active = Arc::new(Mutex::new(InputFeed {
            take: 1,
            feed: feed.clone(),
        }));
        let mut recording = Recording {
            stream: None,
            active: active.clone(),
            feed: feed.clone(),
        };
        active.lock().unwrap().feed.append(&[0.25f32], 1);
        recording.rollover(2).unwrap();
        let AudioUpdate::Finished(first) = feed.next(0, 0) else {
            panic!("the first take is still open");
        };
        assert_eq!(first.samples, [0.25]);
        {
            let input = active.lock().unwrap();
            assert_eq!(input.take, 2);
            assert!(!input.feed.stopped.load(Ordering::Acquire));
            input.feed.append(&[0.5f32], 1);
        }
        let feed = recording.feed.clone();
        drop(recording);
        let AudioUpdate::Finished(second) = feed.next(0, 0) else {
            panic!("the second take is still open");
        };
        assert_eq!(second.samples, [0.5]);
    }

    #[test]
    fn waveform_scrolls_and_interpolates_a_loud_bucket_into_silence() {
        let feed = AudioFeed::new(RATE);
        let bucket = RATE * 40 / 1000;
        assert_eq!(feed.waveform().1, [0.0; WAVEFORM_BARS]);

        feed.append(&vec![0.5; bucket], 1);
        feed.append(&vec![0.0; bucket], 1);
        let (_, loud) = feed.waveform();
        assert_eq!(&loud[WAVEFORM_BARS - 2..], &[0.0, 1.0]);

        let half_bucket = vec![0.0; bucket / 2];
        feed.append(&half_bucket, 1);
        let (_, moving) = feed.waveform();
        assert_eq!(&moving[WAVEFORM_BARS - 2..], &[0.5, 0.5]);

        feed.append(&half_bucket, 1);
        let (_, shifted) = feed.waveform();
        assert_eq!(&shifted[WAVEFORM_BARS - 2..], &[1.0, 0.0]);
    }

    #[test]
    #[ignore = "checks the system input and briefly opens the microphone if present"]
    fn microphone_supplies_frames_or_reports_no_input() {
        let has_input = cpal::default_host().default_input_device().is_some();
        let attempt = Recording::start(0, true, |_, _| {});
        if !has_input {
            assert!(matches!(attempt, Err(error) if error.contains("No default microphone")));
            return;
        }
        let recording = attempt.unwrap();
        let feed = recording.feed.clone();
        // Bluetooth hands-free devices can take seconds to deliver their first buffer.
        let (frames, _) = feed
            .changed
            .wait_timeout_while(
                feed.captured.lock().unwrap(),
                std::time::Duration::from_secs(8),
                |capture| capture.samples.len() < feed.rate / 10,
            )
            .unwrap();
        drop(frames);
        drop(recording);
        let AudioUpdate::Finished(clip) = feed.next(0, 0) else {
            panic!("capture still open")
        };
        assert!(clip.samples.len() >= clip.rate / 10);
    }
}
