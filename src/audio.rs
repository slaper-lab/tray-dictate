use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    Device, FromSample, SampleFormat, SizedSample, Stream, StreamConfig,
};
use speexdsp_resampler::State as Resampler;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Condvar, Mutex,
};

pub const RATE: usize = 16_000;
pub const MAX_SECONDS: usize = 5 * 60;
pub const PHRASE_SECONDS: usize = 8;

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

// The audio callback only adds mono frames. One decoder consumes snapshots of
// the latest phrase; slow inference cannot create a queue of obsolete previews.
pub struct AudioFeed {
    samples: Mutex<Vec<f32>>,
    changed: Condvar,
    pub stopped: AtomicBool,
    pub rate: usize,
}

impl AudioFeed {
    pub fn new(rate: usize) -> Self {
        Self {
            samples: Mutex::new(Vec::new()),
            changed: Condvar::new(),
            stopped: AtomicBool::new(false),
            rate,
        }
    }

    pub fn append<T: SizedSample>(&self, data: &[T], channels: usize) -> bool
    where
        f32: FromSample<T>,
    {
        let mut mono = self.samples.lock().unwrap();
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
        // Wake at most ten times a second, rather than on every hardware buffer.
        let tick = (self.rate / 10).max(1);
        if mono.len() / tick != before / tick {
            self.changed.notify_one();
        }
        mono.len() == limit
    }

    pub fn close(&self) {
        let _samples = self.samples.lock().unwrap();
        self.stopped.store(true, Ordering::Release);
        self.changed.notify_one();
    }

    pub fn input_level(&self) -> (usize, u32) {
        let samples = self.samples.lock().unwrap();
        let recent = &samples[samples.len().saturating_sub(self.rate / 10)..];
        let power = recent.iter().map(|s| s * s).sum::<f32>() / recent.len().max(1) as f32;
        let decibels = 10.0 * power.log10();
        let level = ((decibels + 60.0) * 100.0 / 60.0).clamp(0.0, 100.0);
        (samples.len() / self.rate, level as u32)
    }

    pub fn next(&self, phrase_start: usize, last_end: usize) -> AudioUpdate {
        let stride = self.rate * 3 / 2;
        let window_end = phrase_start + self.rate * PHRASE_SECONDS;
        let mut samples = self
            .changed
            .wait_while(self.samples.lock().unwrap(), |s| {
                s.len() < (last_end + stride).min(window_end)
                    && !self.stopped.load(Ordering::Acquire)
            })
            .unwrap();
        if self.stopped.load(Ordering::Acquire) {
            return AudioUpdate::Finished(Clip {
                samples: std::mem::take(&mut *samples),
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
    pub feed: Arc<AudioFeed>,
}

impl Recording {
    pub fn start(
        ended: impl Fn(Result<(), String>) + Send + Clone + 'static,
    ) -> Result<Self, String> {
        let device = cpal::default_host()
            .default_input_device()
            .ok_or("No default microphone. Choose a microphone in Windows Settings → System → Sound → Input, then try again.")?;
        let config = device.default_input_config().map_err(|e| e.to_string())?;
        let rate = config.sample_rate() as usize;
        let feed = Arc::new(AudioFeed::new(rate));
        let format = config.sample_format();
        let config = config.into();
        // WASAPI exposes these PCM formats, depending on the device's mix format.
        let stream = match format {
            SampleFormat::F32 => input::<f32>(&device, config, &feed, ended),
            SampleFormat::F64 => input::<f64>(&device, config, &feed, ended),
            SampleFormat::I16 => input::<i16>(&device, config, &feed, ended),
            SampleFormat::I24 => input::<cpal::I24>(&device, config, &feed, ended),
            SampleFormat::I32 => input::<i32>(&device, config, &feed, ended),
            SampleFormat::I64 => input::<i64>(&device, config, &feed, ended),
            SampleFormat::U8 => input::<u8>(&device, config, &feed, ended),
            other => return Err(format!("Unsupported microphone sample format: {other}")),
        }.map_err(|e| format!("Cannot open the microphone: {e}. Check Windows microphone access for desktop apps."))?;
        stream
            .play()
            .map_err(|e| format!("Cannot start recording: {e}"))?;
        Ok(Self {
            stream: Some(stream),
            feed,
        })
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
    feed: &Arc<AudioFeed>,
    ended: impl Fn(Result<(), String>) + Send + Clone + 'static,
) -> Result<Stream, cpal::Error>
where
    f32: FromSample<T>,
{
    let feed = Arc::clone(feed);
    let channels = usize::from(config.channels);
    let failed = ended.clone();
    device.build_input_stream(
        config,
        move |data: &[T], _| {
            if feed.append(data, channels) {
                ended(Ok(()));
            }
        },
        move |e| match e.kind() {
            // These are notifications from a stream which is still running.
            cpal::ErrorKind::Xrun
            | cpal::ErrorKind::DeviceChanged
            | cpal::ErrorKind::RealtimeDenied => {}
            _ => failed(Err(format!("Microphone stopped: {e}"))),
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
    #[ignore = "checks the system input and briefly opens the microphone if present"]
    fn microphone_supplies_frames_or_reports_no_input() {
        let has_input = cpal::default_host().default_input_device().is_some();
        let attempt = Recording::start(|_| {});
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
                feed.samples.lock().unwrap(),
                std::time::Duration::from_secs(8),
                |s| s.len() < feed.rate / 10,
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
