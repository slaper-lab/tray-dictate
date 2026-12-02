use crate::settings::Processor;
use std::{
    env,
    ffi::CStr,
    io,
    os::windows::ffi::OsStrExt,
    ptr::null_mut,
    sync::{Mutex, OnceLock},
};
use whisper_rs::whisper_rs_sys as ggml;
use windows_sys::Win32::{
    Foundation::FreeLibrary,
    System::LibraryLoader::{
        GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
        LOAD_LIBRARY_SEARCH_SYSTEM32,
    },
};

pub struct Adapter {
    pub name: String,
    pub whisper_index: i32,
}

pub fn adapter(processor: Processor) -> Result<Option<&'static Adapter>, String> {
    static VULKAN: OnceLock<Result<Adapter, String>> = OnceLock::new();
    static CUDA: OnceLock<Result<Adapter, String>> = OnceLock::new();
    static REGISTRY: Mutex<()> = Mutex::new(());
    let (cache, file) = match processor {
        Processor::Cpu => return Ok(None),
        Processor::Vulkan => (&VULKAN, c"ggml-vulkan.dll"),
        Processor::Cuda => (&CUDA, c"ggml-cuda.dll"),
    };
    cache
        .get_or_init(|| {
            let _guard = REGISTRY.lock().unwrap();
            load(processor, file)
        })
        .as_ref()
        .map(Some)
        .map_err(Clone::clone)
}

fn load(processor: Processor, file: &CStr) -> Result<Adapter, String> {
    // Load by absolute wide path, resolving dependencies from the app and System32.
    let path = env::current_exe()
        .map_err(|e| e.to_string())?
        .with_file_name(file.to_str().unwrap());
    let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let label = processor.label();
    unsafe {
        let module = LoadLibraryExW(
            wide.as_ptr(),
            null_mut(),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
        );
        if module.is_null() {
            return Err(format!(
                "{label} unavailable: {}. Keep the {} runtime DLLs beside Tray Dictate and check your graphics driver.",
                io::Error::last_os_error(), label
            ));
        }
        let backend = if processor == Processor::Cuda {
            // The upstream Windows CUDA build exports its registration function
            // instead of the optional ggml_backend_init plugin entry point.
            let reg = GetProcAddress(module, c"ggml_backend_cuda_reg".as_ptr().cast())
                .map(|entry| {
                    let init: unsafe extern "C" fn() -> ggml::ggml_backend_reg_t =
                        std::mem::transmute(entry);
                    init()
                })
                .unwrap_or(null_mut());
            // ggml_backend_reg starts with its C int API version.
            let cpu = ggml::ggml_backend_dev_by_type(
                ggml::ggml_backend_dev_type_GGML_BACKEND_DEVICE_TYPE_CPU,
            );
            let cpu_reg = ggml::ggml_backend_dev_backend_reg(cpu);
            if reg.is_null() || reg.cast::<i32>().read() != cpu_reg.cast::<i32>().read() {
                FreeLibrary(module);
                null_mut()
            } else {
                ggml::ggml_backend_register(reg);
                // The registry keeps the device pointers for the life of the app.
                reg
            }
        } else {
            let reg = ggml::ggml_backend_load(file.as_ptr());
            FreeLibrary(module);
            reg
        };
        if !backend.is_null() {
            // Whisper counts only GPU/IGPU devices across all loaded backends.
            // Device zero might belong to the other backend after switching.
            let mut whisper_index = 0;
            for i in 0..ggml::ggml_backend_dev_count() {
                let dev = ggml::ggml_backend_dev_get(i);
                if matches!(
                    ggml::ggml_backend_dev_type(dev),
                    ggml::ggml_backend_dev_type_GGML_BACKEND_DEVICE_TYPE_GPU
                        | ggml::ggml_backend_dev_type_GGML_BACKEND_DEVICE_TYPE_IGPU
                ) {
                    if ggml::ggml_backend_dev_backend_reg(dev) == backend {
                        return Ok(Adapter {
                            name: CStr::from_ptr(ggml::ggml_backend_dev_description(dev))
                                .to_string_lossy()
                                .into_owned(),
                            whisper_index,
                        });
                    }
                    whisper_index += 1;
                }
            }
        }
    }
    Err(format!("No compatible {label} adapter was found. Choose another processor or update your graphics driver."))
}
