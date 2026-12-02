# Tray Dictate: How it works

Tray Dictate is a native Windows desktop app written in Rust. It uses Win32 for the
tray icon, global hotkey, dialogs, clipboard, and simulated keyboard input. `cpal`
captures microphone audio, and `whisper-rs` calls `whisper.cpp` for local speech
recognition. The interface uses native controls and GDI drawing. Python is used
only for the optional GTCRN denoiser and offline translator.

## From recording to text

1. **Start recording.** The global hotkey starts capture from the default Windows
   microphone. The popup appears without taking keyboard focus. A background
   worker uses short sections of the original audio to produce live drafts.
2. **Finish recording.** Press the hotkey again. If enabled, DeepFilterNet runs
   first, then GTCRN. The resulting audio is resampled to **16 kHz** for the final
   Whisper pass. The app automatically copies the final text and saves it in
   history. If the original window still has focus, the app also types the result
   there once.
3. **Review the result.** Edit the text in the popup. **Copy** copies the current
   edit and closes the popup. Clicking away minimizes it; **Alt+Tab** or the
   tray’s **Show transcript** command can bring it back.
4. **Continue or revise the message.** **Add voice** appends another recording to
   the current text and gives Whisper the recent text from that message as a
   prompt. Starting a fresh dictation does not reuse the previous message.
   **Regenerate** reruns recognition on the most recent recording with a wider
   search and preserves the earlier text. **Translate** translates the current
   editor text into the target language in Settings using a local M2M-100 model.

## File structure

| File or folder | Purpose |
| --- | --- |
| [`src/main.rs`](src/main.rs) | Application entry point. |
| [`src/app.rs`](src/app.rs) | Recording state, event handling, background jobs, and coordination between the popup, clipboard, and history. |
| [`assets/app.rc`](assets/app.rc) | Layout, labels, and control IDs for Settings and the voice popup. |
| [`src/desktop.rs`](src/desktop.rs) | Win32 window procedures, tray menu, global hotkey, popup styling, focus behavior, clipboard, and simulated typing. |
| [`src/audio.rs`](src/audio.rs) | Microphone capture, mono audio buffer, and resampling. |
| [`src/speech.rs`](src/speech.rs) | Whisper configuration, live drafts, final transcription, context prompts, and regeneration. |
| [`src/models.rs`](src/models.rs) | Model presets, filenames, sizes, download URLs, and SHA-256 verification. |
| [`src/gpu.rs`](src/gpu.rs) | Optional Vulkan and CUDA backends and adapter selection. |
| [`src/enhancement.rs`](src/enhancement.rs), [`assets/denoise.py`](assets/denoise.py) | Audio processing order, DeepFilterNet command-line arguments, GTCRN inference, and debug playback. The older `assets/restore_audio.py` is no longer called. |
| [`src/translation.rs`](src/translation.rs), [`assets/translate.py`](assets/translate.py) | Supported translation languages and local M2M-100 inference through CTranslate2. |
| [`src/settings.rs`](src/settings.rs), [`src/history.rs`](src/history.rs) | Settings defaults and validation, and persistent text history. |
| [`Cargo.toml`](Cargo.toml), [`build.rs`](build.rs) | Rust dependencies and compilation of Windows resources. |
| [`build.ps1`](build.ps1), [`setup-enhancement.ps1`](setup-enhancement.ps1) | Portable release packaging and installation of the optional offline denoising and translation tools. |
| `target/`, `dist/` | Cargo build output and the packaged app, respectively. |

## How the Windows interface is wired

`build.rs` compiles `assets/app.rc` into the executable. The resource file
defines **dialog 100** for Settings and **dialog 300** for the voice popup.
Each control has a numeric ID shared by the resource file and `desktop.rs`.

For example, **Translate** is control **312**. When Windows reports a click,
`desktop.rs` queues `Event::Translate`. The app loop in `app.rs` starts a
background worker and updates the popup when the result arrives. This keeps
model inference off the UI thread. To change a button’s label or layout, edit
`assets/app.rc`; to change its action, follow the event in `desktop.rs` and
`app.rs`. The popup’s colors, rounded buttons, and waveform are drawn in
`desktop.rs`.

## Where to change parameters

| Parameter | Where to change it |
| --- | --- |
| Hotkey, transcription language, Whisper model, and CPU/Vulkan/CUDA | **Settings**. The microphone device itself is the Windows default input. |
| DeepFilterNet noise reduction limit, post-filter, and post-filter strength | **Settings → Audio enhancement**. Defaults are **20 dB**, post-filter **off**, and strength **0.02**. |
| GTCRN and debug audio playback | **Settings**. When debug playback is enabled, use **Debug audio…** in the tray menu. |
| Translation target | **Settings → Translate to**. Enter a language code such as `en`, `ru`, or `uk`. |
| Default settings for new profiles | `Settings::default` and `DeepFilterSettings::default` in `src/settings.rs`. |
| Maximum recording length and live draft window | `MAX_SECONDS` (**5 minutes per take**) and `PHRASE_SECONDS` (**8 seconds**) in `src/audio.rs`. |
| Whisper search and prompt size | `src/speech.rs`: the final pass uses beam size **3**, Regenerate uses **5**, and the prompt uses up to **480 recent characters**. |

## Data and builds

- `%APPDATA%\TrayDictate\settings.json` stores the saved profile. Changes made
  through the Settings window apply without rebuilding.
- `%APPDATA%\TrayDictate\history.jsonl` stores successful dictations,
  regenerations, and translations, one JSON object per line. Use **Open history**
  in the tray menu to view it. History stores text only. The app does not use
  saved history as a prompt for new messages.
- `%LOCALAPPDATA%\TrayDictate\models` stores downloaded Whisper models. The
  bundled Base model is beside the executable. `dist\enhancement\` holds the
  optional audio and translation runtimes.
- `dist\tray-dictate.exe` is the packaged app. Changes to Rust, Windows
  resources, or the embedded Python scripts require a rebuild. From the project
  folder, run this in PowerShell to keep CUDA in the package:

  ```powershell
  powershell -NoProfile -ExecutionPolicy Bypass -File .\build.ps1 -Cuda
  ```
