# Tray Dictate

Offline microphone dictation for Windows 10/11 x64 (AVX2). The Rust tray app uses
Windows audio capture and [whisper.cpp](https://github.com/ggml-org/whisper.cpp)
through `whisper-rs`. Standard dictation needs no Python installation, GPU,
account, or network connection.

1. Run **`dist\tray-dictate.exe`** from the supplied folder. The single **Settings**
   window contains the processor, model, language, and both global shortcuts. Save or
   close it; click the tray icon (under **^** if hidden) to reopen it.
2. Click a text field and press **Append** (default **Ctrl+Alt+Space**) to keep
   dictating into the current message, or **New dictation** (default
   **Ctrl+Alt+Shift+Space**) to start a separate message.
   The popup shows a live draft and a scrolling microphone waveform without
   taking keyboard focus. Words can change as more audio arrives.
3. Recording finishes after **5 seconds of silence** following speech by default.
   Either shortcut or the popup’s **Finish** button stops the microphone and
   pauses voice activation while Whisper finishes the take. Press a shortcut
   again to start recording immediately, even if the previous take is still being
   transcribed.
   If the original window still has focus after a shortcut-started take, the new
   speech is typed there once. The clipboard changes only when you use **Copy**.
4. Edit the text in the popup. **Ctrl+S** saves that version when history is
   enabled. **Copy** copies the text and closes the popup. Press **Esc** or click
   the **Esc** button to close it. Clicking away also hides it. Use either
   dictation shortcut to bring it back; Tray Dictate stays in the notification
   area and has no taskbar or Alt+Tab entry.
5. **Add voice** also appends; **New dictation** in Settings or the tray starts a
   separate message. **Regenerate** decodes the latest recording again.
   **Translate** uses the language set in Settings.

At the top of **Settings**, use **Dictation → Auto-stop after silence** to enter
the number of seconds or adjust it with the arrows. Use `0` to turn automatic
stopping off. When enabled, a take with no speech is discarded after 15 seconds.
Enable **Voice activation in popup** to start appending by speaking while the
popup is visible, even when the text editor has focus. Use the tray’s
**Show transcript** to open it before the first take. Voice activation pauses when
the popup is hidden, minimized, or covered, and when History or Settings is open.
After each pause, the microphone listens for the next phrase while Whisper
transcribes the previous one. Results append in recording order. If four takes
are pending, automatic listening pauses until Whisper makes room. A hotkey can
still start a manual take. While waiting for speech, either dictation shortcut
pauses listening. Press it again to record manually or reopen from the tray to
resume automatic listening.
The popup also stops waiting after 15 seconds without speech. **Esc** cancels the
take still being recorded. Clicking away finishes that take in the background
and stops listening for the next one.

### Audio enhancement, debug playback and history

Under **Settings → Audio enhancement**, enable **DeepFilterNet** (noise reduction)
and/or **GTCRN** (a neural denoiser). If the tools are missing, run
`.\setup-enhancement.ps1` from the app folder. If you move the folder after
setup, rerun the script to recreate its Python environment at the new path.

DeepFilterNet's **Noise reduction limit** runs from 0 dB (no reduction) to
100 dB (unlimited reduction). For voices that sound thin or distorted, start
at **20 dB** with **Post-filter** off; lower it further if needed. The optional
post-filter adds suppression, with a default strength of `0.02` when enabled.

GTCRN is a small neural speech denoiser (sherpa-onnx, Apache-2.0). It replaces the
earlier VoiceFixer option, which was removed. When both are enabled, the order is
**original → DeepFilterNet → GTCRN → 16 kHz Whisper input → text**. Drafts use the
original microphone audio, and enhancement runs after you stop speaking.

Audio playback is for debugging only. Turn on **Debug audio playback** in Settings;
the tray menu then shows **Debug audio...** for each stage of the current take.

When **Enable transcript history** is on, every transcription, regeneration,
translation and manual save is appended to
`%APPDATA%\TrayDictate\history.jsonl`, one JSON object per line with the time,
action, language and text. **History** in the popup or Settings opens a searchable
window with full-text previews and **Copy transcript**. Turning history off
disables these controls and new saves. Existing entries are available again when
you re-enable history.

Translation uses an offline CTranslate2 build of Meta's M2M-100 418M model (MIT),
installed by `setup-enhancement.ps1`. It runs on CPU and needs no network access.

The caption popup has no visible scroll bar. Scroll the text with the mouse
wheel, or click the finished text and use Page Up and Page Down.

### Choose CPU, Vulkan or CUDA

In **Settings → Transcription processor**, choose **CPU**, **GPU (Vulkan)** or
**NVIDIA CUDA** and click **Save changes**. Both live captions and the final
pass use your choice. Vulkan needs a compatible Vulkan 1.2+ graphics driver.
CUDA needs an NVIDIA driver, the x64 Visual C++ Redistributable, and the
CUDA 11.8 DLLs beside the executable. The CUDA build supports the GTX 1060;
the first take on a new CUDA installation can be slower while the driver
prepares kernels. CPU works without either GPU runtime.

### Change the model, language or shortcuts

In **Settings**, choose a model, then **Save changes**
for an installed model or **Download & use** for a new one. Downloads are optional
and show their size and progress. Canceling or failing a download keeps the previous
model selected. A saved choice applies to the next recording without a restart.

| Multilingual model | Download | When to use it |
| --- | ---: | --- |
| Tiny Q5_1 | 31 MiB | Fastest live captions on CPU |
| Base Q5_1 | 57 MiB (included) | A balance of speed and recognition quality |
| Small Q5_1 | 182 MiB | More accurate recognition if Base misses words; slower drafts |
| Large v3 Turbo Q5_0 | 548 MiB | A larger model when more compute time and memory are available |
| Large v3 Q5_0 | 1032 MiB | Highest-quality multilingual model; slower and needs more memory |

Models download from the [whisper.cpp model repository](https://huggingface.co/ggerganov/whisper.cpp)
to `%LOCALAPPDATA%\TrayDictate\models` and are verified with SHA-256. **Browse…**
also accepts a local whisper.cpp GGML `.bin` file; saved custom files stay in the
picker. `faster-whisper` model directories use a different format.

Leave **Language** as `auto` or enter a code such as `en`, `es` or `uk` to skip
language detection. To rebind, click **Append shortcut** or **New dictation shortcut**, press the new keys
(a single function key such as **F9** works), and save. Existing settings in
`%APPDATA%\TrayDictate\settings.json` are preserved on upgrade.

Tray Dictate uses the default input in **Windows Settings → System → Sound →
Input**. If Windows reports no microphone, connect or enable one there and try
the shortcut again; restarting the app is unnecessary.

The microphone closes while idle unless the visible popup is waiting for voice
activation. One background decoder shares the loaded weights between live
drafts and final passes across consecutive takes, then releases them. Five-minute
recordings finish automatically. Typing does not change
the clipboard. If you switch windows or an editor does not accept simulated
typing, the result is still available in the popup. Transcripts are kept in
memory for the current session.

## Footprint and speed

The x64 executable is about 2.4 MiB. The optional GPU backend adds about
54 MiB; the bundled Base model is another 57 MiB. CPU mode can run with just
the executable and an installed model.

With multilingual Base and automatic language detection on an i5-9400F, an
11-second recording fed at microphone speed produced its first draft at about
4 seconds and five updates before stop. Caption latency depends on CPU, model,
language detection and speech; typing waits for the final pass. On a GeForce
GTX 1060 3GB, both Base and Large v3 Turbo produced live captions and the
final transcript for the same recording using Vulkan.

On an i5-9400F, both backends recognized all 22 words of the same 11-second
[JFK recording](https://github.com/ggml-org/whisper.cpp/blob/master/samples/jfk.wav);
punctuation differed. This full-recording benchmark predates live captions.
These are medians of three runs, including model loading
from disk, with four CPU threads, automatic language detection and greedy decoding:

| Backend | Local model files | Load + transcribe |
| --- | ---: | ---: |
| Tray Dictate, whisper.cpp Base Q5_1 | 57 MiB | 4.84 s |
| faster-whisper 1.2.1, multilingual Base, INT8 compute | 141 MiB | 2.06 s |

The native backend was chosen for its smaller standalone installation and low
idle memory. The speed results apply to this CPU and recording.

## Build

Use Rust 1.95 or later for `x86_64-pc-windows-msvc`, Visual Studio C++ Build Tools with
the Windows SDK and CMake, and a Windows LLVM installation (`libclang.dll` is
needed only at build time). Set `LIBCLANG_PATH` if LLVM is in a custom directory.
For the portable package, install the x64 Vulkan SDK with a compatible `glslc`
(Vulkan 1.4.328 headers and shaderc 2025.5 work); point `VULKAN_SDK` at the SDK.
`cargo build --release --locked` alone builds the CPU-capable executable.

```powershell
.\build.ps1
# To include the optional NVIDIA runtime:
.\build.ps1 -Cuda
```

The script builds the app and Vulkan DLLs from the same locked whisper.cpp
source, downloads and verifies the default model once, and places the
portable app in `dist\`. Only that folder is needed to run it.
