use crate::{
    audio::{Clip, MAX_SECONDS},
    settings::{DeepFilterSettings, Settings},
};
use hound::{SampleFormat, WavReader, WavSpec, WavWriter};
use std::{
    env, fs, io,
    io::{Cursor, Seek, Write},
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::Media::Audio::{
    PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT, SND_SYNC,
};
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Original,
    DeepFilter,
    Neural,
    Whisper,
}

impl Stage {
    pub const ALL: [Self; 4] = [
        Self::Original,
        Self::DeepFilter,
        Self::Neural,
        Self::Whisper,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Original => "Original recording",
            Self::DeepFilter => "After DeepFilterNet",
            Self::Neural => "After GTCRN",
            Self::Whisper => "Whisper input",
        }
    }
}

pub struct StageAudio {
    pub stage: Stage,
    wav: Arc<Vec<u8>>,
}

impl StageAudio {
    pub fn new(stage: Stage, clip: &Clip) -> Result<Self, String> {
        let mut wav = Cursor::new(Vec::new());
        write_wav(&mut wav, clip).map_err(|e| format!("Cannot prepare {}: {e}", stage.label()))?;
        Ok(Self {
            stage,
            wav: Arc::new(wav.into_inner()),
        })
    }
}

#[derive(Default)]
pub struct Playback(Option<Arc<Vec<u8>>>);

impl Playback {
    pub fn play(&mut self, audio: &StageAudio) -> Result<(), String> {
        self.stop();
        let wav = Arc::clone(&audio.wav);
        if unsafe {
            PlaySoundW(
                wav.as_ptr().cast(),
                std::ptr::null_mut(),
                SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
            )
        } == 0
        {
            return Err("Windows could not play the recording.".into());
        }
        // With SND_MEMORY the bytes must outlive asynchronous playback.
        self.0 = Some(wav);
        Ok(())
    }

    pub fn stop(&mut self) {
        if self.0.is_some() {
            unsafe {
                PlaySoundW(std::ptr::null(), std::ptr::null_mut(), SND_SYNC);
            }
            self.0.take();
        }
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.stop();
    }
}

fn write_wav(output: impl Write + Seek, clip: &Clip) -> hound::Result<()> {
    let mut writer = WavWriter::new(
        output,
        WavSpec {
            channels: 1,
            sample_rate: clip.rate as u32,
            bits_per_sample: 16,
            sample_format: SampleFormat::Int,
        },
    )?;
    let mut frames = writer.get_i16_writer(clip.samples.len() as u32);
    for &sample in &clip.samples {
        frames.write_sample((sample.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16);
    }
    frames.flush()?;
    writer.finalize()
}

fn read_wav(path: &Path, stage: Stage) -> Result<Clip, String> {
    let error = |e: hound::Error| format!("Cannot read {} audio: {e}", stage.label());
    let mut reader = WavReader::open(path).map_err(error)?;
    let spec = reader.spec();
    let rate = spec.sample_rate as usize;
    if spec.channels != 1
        || !(8_000..=96_000).contains(&rate)
        || !(1..=(rate * (MAX_SECONDS + 2)) as u32).contains(&reader.duration())
    {
        return Err(format!("{} returned an invalid mono WAV.", stage.label()));
    }
    let samples = match spec.sample_format {
        SampleFormat::Int => {
            let scale = (1u64 << (spec.bits_per_sample - 1)) as f32;
            reader
                .samples::<i32>()
                .map(|value| value.map(|v| v as f32 / scale))
                .collect::<Result<Vec<_>, _>>()
        }
        SampleFormat::Float => reader.samples::<f32>().collect(),
    }
    .map_err(error)?;
    Ok(Clip { samples, rate })
}

pub struct Tools {
    root: PathBuf,
    deep_filter: Option<DeepFilterSettings>,
    neural: bool,
}

const PYTHON: &str = "venv/Scripts/python.exe";
const DENOISER_MODEL: &str = "gtcrn_simple.onnx";

pub enum Progress {
    Processing(&'static str),
    Audio(StageAudio),
}

impl Tools {
    pub fn installed(settings: &Settings) -> Result<Option<Self>, String> {
        let deep_filter = settings
            .deep_filter_enabled()
            .then_some(settings.deep_filter);
        let neural = settings.neural_denoiser;
        if deep_filter.is_none() && !neural {
            return Ok(None);
        }
        let root = env::current_exe()
            .map_err(|e| e.to_string())?
            .with_file_name("enhancement");
        if deep_filter.is_some() && !root.join("deep-filter.exe").is_file() {
            return Err("DeepFilterNet is not installed. Run setup-enhancement.ps1 or turn off DeepFilterNet in Settings.".into());
        }
        if neural && (!root.join(PYTHON).is_file() || !root.join(DENOISER_MODEL).is_file()) {
            return Err(
                "GTCRN is not installed. Run setup-enhancement.ps1 or turn off GTCRN in Settings."
                    .into(),
            );
        }
        Ok(Some(Self {
            root,
            deep_filter,
            neural,
        }))
    }

    pub fn process(
        &self,
        original: Clip,
        canceled: &AtomicBool,
        debug_audio: bool,
        mut progress: impl FnMut(Progress),
    ) -> Result<Clip, String> {
        let work = tempfile::Builder::new()
            .prefix("tray-dictate-")
            .tempdir()
            .map_err(|e| format!("Cannot create temporary workspace for audio enhancement: {e}"))?;
        let mut input = work.path().join("take.wav");
        let mut clip = if self.deep_filter.is_some() {
            original.resample(48_000)?
        } else {
            original
        };
        let file = fs::File::create(&input).map_err(|e| e.to_string())?;
        write_wav(std::io::BufWriter::new(file), &clip).map_err(|e| e.to_string())?;

        if let Some(options) = self.deep_filter {
            let output = work.path().join("filtered");
            fs::create_dir(&output).map_err(|e| e.to_string())?;
            let mut command = Command::new(self.root.join("deep-filter.exe"));
            command
                .arg("-D")
                .arg("--atten-lim-db")
                .arg(options.attenuation_db.to_string())
                .arg("-o")
                .arg(&output)
                .arg(&input);
            if options.post_filter {
                command
                    .arg("--pf")
                    .arg("--pf-beta")
                    .arg(options.post_filter_beta.to_string());
            }
            progress(Progress::Processing("DeepFilterNet"));
            run(
                &mut command,
                "DeepFilterNet",
                &work.path().join("deep-filter.log"),
                canceled,
            )?;
            input = output.join("take.wav");
            clip = read_wav(&input, Stage::DeepFilter)?;
            if debug_audio {
                progress(Progress::Audio(StageAudio::new(Stage::DeepFilter, &clip)?));
            }
        }

        if self.neural {
            progress(Progress::Processing("GTCRN denoising"));
            let restored = work.path().join("denoised.wav");
            run(
                Command::new(self.root.join(PYTHON))
                    .arg("-I")
                    .arg("-X")
                    .arg("utf8")
                    .arg("-c")
                    .arg(include_str!("../assets/denoise.py"))
                    .arg(self.root.join(DENOISER_MODEL))
                    .arg(&input)
                    .arg(&restored),
                "GTCRN",
                &work.path().join("gtcrn.log"),
                canceled,
            )?;
            clip = read_wav(&restored, Stage::Neural)?;
            if debug_audio {
                progress(Progress::Audio(StageAudio::new(Stage::Neural, &clip)?));
            }
        }
        Ok(clip)
    }
}

pub(crate) fn run(
    command: &mut Command,
    tool: &str,
    log: &Path,
    canceled: &AtomicBool,
) -> Result<(), String> {
    let process_error = |e: io::Error| format!("Cannot run {tool}: {e}");
    let job = unsafe {
        let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if handle.is_null() {
            return Err(process_error(io::Error::last_os_error()));
        }
        let job = OwnedHandle::from_raw_handle(handle);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            handle,
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&limits).cast(),
            std::mem::size_of_val(&limits) as u32,
        ) == 0
        {
            return Err(process_error(io::Error::last_os_error()));
        }
        job
    };
    let stderr = fs::File::create(log).map_err(|e| e.to_string())?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(process_error)?;
    if unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) } == 0 {
        let error = io::Error::last_os_error();
        // A very short-lived process can exit before it is assigned to the job.
        if child.try_wait().ok().flatten().is_none() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(process_error(error));
        }
    }
    let deadline = Instant::now() + Duration::from_secs(900);
    loop {
        if let Some(status) = child.try_wait().map_err(process_error)? {
            if status.success() {
                return Ok(());
            }
            let tail = fs::read_to_string(log).unwrap_or_default();
            let detail = tail
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("");
            return Err(format!("{tool} failed ({status}). {detail}"));
        }
        if canceled.load(Ordering::Acquire) || Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{tool} stopped before completing."));
        }
        thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires the DeepFilterNet runtime beside the test executable"]
    fn deep_filter_only_applies_the_saved_attenuation_and_post_filter() {
        let mut noise = 42u32;
        let original = Clip {
            rate: 48_000,
            samples: (0..96_000)
                .map(|_| {
                    noise = noise.wrapping_mul(1664525).wrapping_add(1013904223);
                    (noise as i32 as f32 / i32::MAX as f32) * 0.08
                })
                .collect(),
        };
        let measure = |attenuation_db, post_filter| {
            let settings = Settings {
                deep_filter: DeepFilterSettings {
                    enabled: Some(true),
                    attenuation_db,
                    post_filter,
                    post_filter_beta: 0.04,
                },
                ..Default::default()
            };
            let tools = Tools::installed(&settings).unwrap().unwrap();
            let mut stages = Vec::new();
            let output = tools
                .process(
                    original.clone(),
                    &AtomicBool::new(false),
                    true,
                    |progress| {
                        if let Progress::Audio(audio) = progress {
                            stages.push(audio.stage);
                        }
                    },
                )
                .unwrap();
            assert_eq!(stages, [Stage::DeepFilter]);
            assert_eq!(output.rate, original.rate);
            output.samples.iter().map(|s| s * s).sum::<f32>() / output.samples.len() as f32
        };
        let dry = measure(0, false);
        let filtered = measure(20, true);
        assert!(filtered < dry * 0.8, "{filtered} vs {dry}");
    }
}
