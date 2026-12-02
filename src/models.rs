use crate::settings::Settings;
use sha2::{Digest, Sha256};
use std::{
    env,
    ffi::c_void,
    fs::{self, File},
    io::{self, Read, Write},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    ptr::null,
    sync::atomic::{AtomicBool, Ordering},
};
use windows_sys::{
    core::w,
    Win32::{Networking::WinInet::*, Storage::FileSystem::FILE_SHARE_DELETE},
};

pub struct Preset {
    pub name: &'static str,
    pub file: &'static str,
    pub note: &'static str,
    pub bytes: u64,
    hash: &'static str,
}

pub const PRESETS: &[Preset] = &[
    Preset {
        name: "Tiny",
        file: "ggml-tiny-q5_1.bin",
        note: "Fastest captions on CPU",
        bytes: 32_152_673,
        hash: "818710568da3ca15689e31a743197b520007872ff9576237bda97bd1b469c3d7",
    },
    Preset {
        name: "Base",
        file: "ggml-base-q5_1.bin",
        note: "Balanced speed and accuracy",
        bytes: 59_707_625,
        hash: "422f1ae452ade6f30a004d7e5c6a43195e4433bc370bf23fac9cc591f01a8898",
    },
    Preset {
        name: "Small",
        file: "ggml-small-q5_1.bin",
        note: "Higher accuracy; slower captions",
        bytes: 190_085_487,
        hash: "ae85e4a935d7a567bd102fe55afc16bb595bdb618e11b2fc7591bc08120411bb",
    },
    Preset {
        name: "Large v3 Turbo",
        file: "ggml-large-v3-turbo-q5_0.bin",
        note: "Fast multilingual model",
        bytes: 574_041_195,
        hash: "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2",
    },
    Preset {
        name: "Large v3 (full)",
        file: "ggml-large-v3-q5_0.bin",
        note: "Quality-first; slower and needs more memory",
        bytes: 1_081_140_203,
        hash: "d75795ecff3f83b5faa89d1900604ad8c780abd5739fae406de19f23ecd98ad1",
    },
];

pub fn preset(model: &Path) -> Option<&'static Preset> {
    PRESETS.iter().find(|p| model == Path::new(p.file))
}

pub fn name(model: &Path) -> String {
    preset(model).map(|p| p.name.to_owned()).unwrap_or_else(|| {
        model
            .file_name()
            .unwrap_or(model.as_os_str())
            .to_string_lossy()
            .into_owned()
    })
}

fn cache() -> Result<PathBuf, String> {
    Ok(
        PathBuf::from(env::var_os("LOCALAPPDATA").ok_or("Windows didn't provide LocalAppData.")?)
            .join("TrayDictate")
            .join("models"),
    )
}

pub fn resolve(model: &Path) -> Result<PathBuf, String> {
    let beside_exe = env::current_exe()
        .map_err(|e| e.to_string())?
        .with_file_name(model);
    if let Some(p) = preset(model) {
        if !p.installed_at(&beside_exe) {
            let cached = cache()?.join(p.file);
            if p.installed_at(&cached) {
                return Ok(cached);
            }
        }
    }
    Ok(beside_exe)
}

pub fn choices(settings: &Settings) -> Vec<PathBuf> {
    let mut items: Vec<_> = PRESETS.iter().map(|p| PathBuf::from(p.file)).collect();
    for model in settings.custom_models.iter().chain([&settings.model]) {
        if !items.contains(model) {
            items.push(model.clone());
        }
    }
    items
}

pub fn validate_file(path: &Path) -> Result<(), String> {
    let mut header = [0u8; 4];
    File::open(path)
        .and_then(|mut f| f.read_exact(&mut header))
        .map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    if u32::from_le_bytes(header) != 0x67676d6c {
        return Err(format!(
            "{} is not a whisper.cpp GGML model. Choose a ggml-*.bin file.",
            path.display()
        ));
    }
    Ok(())
}

impl Preset {
    pub fn mib(&self) -> u64 {
        self.bytes.div_ceil(1024 * 1024)
    }

    fn installed_at(&self, path: &Path) -> bool {
        fs::metadata(path).is_ok_and(|m| m.len() == self.bytes) && validate_file(path).is_ok()
    }

    pub fn installed(&self) -> bool {
        resolve(Path::new(self.file)).is_ok_and(|path| self.installed_at(&path))
    }

    pub fn install(
        &self,
        cancel: &AtomicBool,
        mut progress: impl FnMut(u32),
    ) -> Result<(), String> {
        if self.installed() {
            return Ok(());
        }
        let dir = cache()?;
        fs::create_dir_all(&dir).map_err(|e| format!("Cannot create {}: {e}", dir.display()))?;
        let destination = dir.join(self.file);
        // Only verified, complete files have a .bin name. A retry after an abrupt exit
        // truncates the interrupted transfer, without disturbing the selected model.
        let partial = destination.with_extension("bin.part");
        // Deny other writers (including a second Windows login) but allow atomic rename.
        let mut out = File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .share_mode(FILE_SHARE_DELETE)
            .open(&partial)
            .map_err(|e| format!("Cannot start a model download in {}: {e}", dir.display()))?;
        let url = format!("https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/{}?download=true", self.file);
        let download = || -> Result<(), String> {
            let session = InternetHandle::new(unsafe {
                InternetOpenW(
                    w!("Tray Dictate/0.3"),
                    INTERNET_OPEN_TYPE_PRECONFIG,
                    null(),
                    null(),
                    0,
                )
            })?;
            let timeout: u32 = 15_000;
            for opt in [
                INTERNET_OPTION_CONNECT_TIMEOUT,
                INTERNET_OPTION_RECEIVE_TIMEOUT,
            ] {
                unsafe {
                    InternetSetOptionW(session.0, opt, std::ptr::from_ref(&timeout).cast(), 4);
                }
            }
            let url: Vec<_> = url.encode_utf16().chain([0]).collect();
            let request = InternetHandle::new(unsafe {
                InternetOpenUrlW(
                    session.0,
                    url.as_ptr(),
                    null(),
                    0,
                    INTERNET_FLAG_RELOAD
                        | INTERNET_FLAG_NO_CACHE_WRITE
                        | INTERNET_FLAG_NO_COOKIES
                        | INTERNET_FLAG_NO_UI,
                    0,
                )
            })?;
            let mut status = 0u32;
            let mut len = 4u32;
            let ok = unsafe {
                HttpQueryInfoW(
                    request.0,
                    HTTP_QUERY_STATUS_CODE | HTTP_QUERY_FLAG_NUMBER,
                    std::ptr::from_mut(&mut status).cast(),
                    &mut len,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(format!(
                    "Cannot read the download response: {}",
                    io::Error::last_os_error()
                ));
            }
            if status != 200 {
                return Err(format!("Model download returned HTTP {status}."));
            }
            let mut hash = Sha256::new();
            let mut total = 0u64;
            let mut previous = 0;
            let mut buffer = vec![0u8; 64 * 1024];
            loop {
                if cancel.load(Ordering::Acquire) {
                    return Err("Download canceled.".into());
                }
                let mut count = 0u32;
                if unsafe {
                    InternetReadFile(
                        request.0,
                        buffer.as_mut_ptr().cast(),
                        buffer.len() as u32,
                        &mut count,
                    )
                } == 0
                {
                    return Err(format!(
                        "Download interrupted: {}",
                        io::Error::last_os_error()
                    ));
                }
                if count == 0 {
                    break;
                }
                total += u64::from(count);
                if total > self.bytes {
                    return Err("Model download exceeded its expected size.".into());
                }
                let data = &buffer[..count as usize];
                out.write_all(data).map_err(|e| e.to_string())?;
                hash.update(data);
                let percent = (100 * total / self.bytes) as u32;
                if percent != previous {
                    progress(percent);
                    previous = percent;
                }
            }
            if total != self.bytes || format!("{:x}", hash.finalize()) != self.hash {
                return Err("Model verification failed. Retry the download.".into());
            }
            out.sync_all().map_err(|e| e.to_string())?;
            if cancel.load(Ordering::Acquire) {
                return Err("Download canceled.".into());
            }
            fs::rename(&partial, destination).map_err(|e| e.to_string())
        }();
        if download.is_err() {
            let _ = fs::remove_file(partial);
        }
        download
    }
}

struct InternetHandle(*mut c_void);

impl InternetHandle {
    fn new(handle: *mut c_void) -> Result<Self, String> {
        if handle.is_null() {
            Err(format!(
                "Cannot download the model: {}",
                io::Error::last_os_error()
            ))
        } else {
            Ok(Self(handle))
        }
    }
}

impl Drop for InternetHandle {
    fn drop(&mut self) {
        unsafe {
            InternetCloseHandle(self.0);
        }
    }
}
