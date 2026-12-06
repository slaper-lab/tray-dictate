use earshot::{Detector, FRAME_SIZE, SAMPLE_RATE};
use speexdsp_resampler::State as Resampler;
use std::time::Duration;

const START_FRAMES: u8 = 3;
const PREROLL_MS: usize = 350;

pub(super) struct Activity {
    detector: Box<Detector>,
    resampler: Option<Resampler>,
    frame: [f32; FRAME_SIZE],
    filled: usize,
    frames: usize,
    consecutive: u8,
    first: Option<usize>,
    last: usize,
}

impl Activity {
    pub(super) fn new(rate: usize) -> Result<Self, String> {
        let resampler = if rate == SAMPLE_RATE {
            None
        } else {
            let mut filter = Resampler::new(1, rate, SAMPLE_RATE, 3)
                .map_err(|e| format!("Cannot initialize voice detection: {e:?}"))?;
            filter.skip_zeros();
            Some(filter)
        };
        Ok(Self {
            detector: Detector::default_boxed(),
            resampler,
            frame: [0.0; FRAME_SIZE],
            filled: 0,
            frames: 0,
            consecutive: 0,
            first: None,
            last: 0,
        })
    }

    pub(super) fn push(&mut self, mut samples: &[f32]) {
        while !samples.is_empty() {
            let output = &mut self.frame[self.filled..];
            let (consumed, produced) = if let Some(filter) = &mut self.resampler {
                let Ok(progress) = filter.process_float(0, samples, output) else {
                    return;
                };
                progress
            } else {
                let count = samples.len().min(output.len());
                output[..count].copy_from_slice(&samples[..count]);
                (count, count)
            };
            if consumed == 0 && produced == 0 {
                break;
            }
            samples = &samples[consumed..];
            self.filled += produced;
            if self.filled == FRAME_SIZE {
                let voiced = self.detector.predict(self.frame.as_slice()).is_voice();
                self.mark_frame(voiced);
                self.filled = 0;
            }
        }
    }

    fn mark_frame(&mut self, voiced: bool) {
        self.frames += 1;
        self.consecutive = if voiced {
            (self.consecutive + 1).min(START_FRAMES)
        } else {
            0
        };
        if self.consecutive == START_FRAMES {
            self.first
                .get_or_insert(self.frames - usize::from(START_FRAMES));
            self.last = self.frames;
        }
    }

    pub(super) fn speech(&self) -> Option<Duration> {
        self.first.map(|_| {
            Duration::from_secs_f64(
                (self.frames - self.last) as f64 * FRAME_SIZE as f64 / SAMPLE_RATE as f64,
            )
        })
    }

    pub(super) fn preroll_start(&self, input_rate: usize) -> Option<usize> {
        self.first.map(|first| {
            let onset = first * FRAME_SIZE * input_rate / SAMPLE_RATE;
            onset.saturating_sub(input_rate * PREROLL_MS / 1000)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_noise_does_not_start_a_take_or_reset_its_silence() {
        let mut activity = Activity::new(SAMPLE_RATE).unwrap();
        for voiced in [true, true, false, true, true] {
            activity.mark_frame(voiced);
        }
        assert_eq!(activity.speech(), None);
        activity.mark_frame(true);
        assert_eq!(activity.speech(), Some(Duration::ZERO));
        for voiced in [false, true, false] {
            activity.mark_frame(voiced);
        }
        assert_eq!(activity.speech(), Some(Duration::from_millis(48)));
    }
}
