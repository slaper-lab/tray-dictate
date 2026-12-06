mod history_window;

use crate::{
    app::Event,
    audio::WAVEFORM_BARS,
    enhancement::Stage,
    gpu, models,
    settings::{DeepFilterSettings, Processor, Settings, Shortcut, MAX_SILENCE_SECONDS},
};
use history_window::HistoryWindow;
use std::{
    cell::Cell,
    io,
    mem::size_of,
    os::windows::io::{FromRawHandle, OwnedHandle},
    path::PathBuf,
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc::Sender,
        OnceLock,
    },
};
use windows_sys::{
    core::w,
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::{
            DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData},
            LibraryLoader::GetModuleHandleW,
            Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE},
            Ole::CF_UNICODETEXT,
            Threading::CreateMutexW,
        },
        UI::{
            Controls::{
                Dialogs::*, InitCommonControlsEx, BST_CHECKED, DRAWITEMSTRUCT,
                EM_GETFIRSTVISIBLELINE, EM_GETLINECOUNT, EM_LINESCROLL, EM_REPLACESEL,
                EM_SETREADONLY, EM_SETSEL, HKM_GETHOTKEY, HKM_SETHOTKEY, ICC_HOTKEY_CLASS,
                ICC_PROGRESS_CLASS, ICC_UPDOWN_CLASS, INITCOMMONCONTROLSEX, ODS_DISABLED,
                ODS_FOCUS, ODS_SELECTED, PBM_SETPOS, UDM_SETPOS32, UDM_SETRANGE32,
            },
            Input::KeyboardAndMouse::*,
            Shell::*,
            WindowsAndMessaging::*,
        },
    },
};

const PICKER: i32 = 101;
const MODEL: i32 = 102;
const BROWSE: i32 = 103;
const LANGUAGE: i32 = 104;
const MODEL_INFO: i32 = 105;
const PROGRESS: i32 = 106;
const CPU: i32 = 107;
const GPU: i32 = 108;
const PROCESSOR_INFO: i32 = 109;
const DEEP_FILTER: i32 = 110;
const CUDA: i32 = 111;
const GTCRN: i32 = 112;
const ATTENUATION: i32 = 113;
const POST_FILTER: i32 = 114;
const POST_BETA: i32 = 115;
const ATTENUATION_LABEL: i32 = 116;
const POST_BETA_LABEL: i32 = 117;
const TRANSLATION_LANGUAGE: i32 = 118;
const DEBUG_AUDIO: i32 = 119;
const SETTINGS_HISTORY: i32 = 120;
const NEW_PICKER: i32 = 121;
const SILENCE_SECONDS: i32 = 122;
const VOICE_ACTIVATION: i32 = 123;
const ENABLE_HISTORY: i32 = 124;
const SILENCE_SPINNER: i32 = 125;
const PROCESSORS: [(i32, Processor); 3] = [
    (CPU, Processor::Cpu),
    (GPU, Processor::Vulkan),
    (CUDA, Processor::Cuda),
];
const STATUS_ICON: i32 = 201;
const STATUS: i32 = 202;
const RECORD: i32 = 205;
const INPUT_LEVEL: i32 = 209;
const METER_TIMER: usize = 1;
const CAPTION_TIMER: usize = 2;
const CAPTION_TITLE: i32 = 301;
const CAPTION_TEXT: i32 = 302;
const COPY: i32 = 303;
const ADD_VOICE: i32 = 304;
const AUDIO_STATUS: i32 = 305;
const ORIGINAL: i32 = 306;
const WHISPER_INPUT: i32 = 309;
const STOP_AUDIO: i32 = 310;
const REGENERATE: i32 = 311;
const TRANSLATE: i32 = 312;
const HISTORY: i32 = 314;
const TRANSCRIPT_ACTIONS: [i32; 4] = [ADD_VOICE, REGENERATE, TRANSLATE, COPY];
const COMPOSER_BACKGROUND: u32 = 0x00252424;
const TEXT_BACKGROUND: u32 = 0x00302e2e;
const TRAY_MESSAGE: u32 = WM_APP + 1;
const OPEN_SETTINGS: u32 = WM_APP + 2;
const CLICK_AWAY: u32 = WM_APP + 3;
const NIN_KEYSELECT: u32 = NIN_SELECT | 1; // Shell's keyboard activation notification.
static TASKBAR_CREATED: OnceLock<u32> = OnceLock::new();
static CAPTION_WINDOW: AtomicUsize = AtomicUsize::new(0);

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

// Win32's MAKEINTRESOURCEW passes a numeric resource ID in place of a string pointer.
fn resource(id: u16) -> *const u16 {
    std::ptr::without_provenance(usize::from(id))
}

fn fill(buffer: &mut [u16], text: &str) {
    let capacity = buffer.len() - 1;
    for (dst, src) in buffer[..capacity].iter_mut().zip(text.encode_utf16()) {
        *dst = src;
    }
}

pub fn show_error(error: &str) {
    unsafe {
        MessageBoxW(
            null_mut(),
            wide(error).as_ptr(),
            w!("Tray Dictate"),
            MB_OK | MB_ICONERROR,
        );
    }
}

pub fn single_instance() -> Result<Option<OwnedHandle>, String> {
    unsafe {
        let mutex = CreateMutexW(null(), 0, w!("Local\\TrayDictate.Singleton"));
        if mutex.is_null() {
            return Err(io::Error::last_os_error().to_string());
        }
        let exists = GetLastError() == ERROR_ALREADY_EXISTS;
        let handle = OwnedHandle::from_raw_handle(mutex);
        if exists {
            let other = FindWindowW(w!("#32770"), w!("Tray Dictate settings"));
            if !other.is_null() {
                let mut pid = 0;
                GetWindowThreadProcessId(other, &mut pid);
                AllowSetForegroundWindow(pid);
                PostMessageW(other, OPEN_SETTINGS, 0, 0);
            }
            return Ok(None);
        }
        Ok(Some(handle))
    }
}

#[derive(Clone)]
pub struct Events {
    sender: Sender<Event>,
    window: usize,
}

impl Events {
    pub fn send(&self, event: Event) {
        if self.sender.send(event).is_ok() {
            unsafe {
                PostMessageW(self.window as HWND, WM_NULL, 0, 0);
            }
        }
    }
}

// The dialog procedure only queues events. Modal Windows calls (e.g. the model
// picker) can dispatch messages reentrantly without borrowing application state.
unsafe extern "system" fn dialog_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> isize {
    let event = match msg {
        WM_INITDIALOG => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, lp);
            return 1;
        }
        WM_CLOSE => Event::CloseSettings,
        WM_TIMER if wp == METER_TIMER => Event::MeterTick,
        WM_COMMAND => match (wp & 0xffff) as i32 {
            IDOK => Event::Save,
            BROWSE => Event::Browse,
            MODEL if (wp >> 16) as u32 == CBN_SELCHANGE => Event::ModelSelected,
            CPU | GPU | CUDA if wp >> 16 == 0 => Event::ProcessorSelected,
            DEEP_FILTER | POST_FILTER if wp >> 16 == 0 => Event::EnhancementSelected,
            RECORD => Event::RecordFromSettings,
            SETTINGS_HISTORY => Event::OpenHistory,
            IDCANCEL => Event::CloseSettings,
            _ => return 0,
        },
        WM_HOTKEY => {
            let target = GetForegroundWindow();
            if (target == hwnd && GetFocus() == GetDlgItem(hwnd, PICKER))
                || (target != hwnd && GetAncestor(target, GA_ROOTOWNER) == hwnd)
            {
                return 0;
            }
            Event::Toggle(wp as i32, target as usize)
        }
        TRAY_MESSAGE => match (lp as u32 & 0xffff, lp as usize >> 16 != 0) {
            (WM_CONTEXTMENU, true) | (WM_RBUTTONUP, false) => Event::Menu,
            (NIN_SELECT | NIN_KEYSELECT, true) | (WM_LBUTTONUP, _) | (NIN_BALLOONUSERCLICK, _) => {
                Event::Settings
            }
            _ => return 0,
        },
        OPEN_SETTINGS => Event::Settings,
        id if TASKBAR_CREATED.get() == Some(&id) => Event::RestoreIcon,
        WM_DESTROY => {
            PostQuitMessage(0);
            return 1;
        }
        _ => return 0,
    };
    queue(hwnd, event)
}

unsafe fn queue(hwnd: HWND, event: Event) -> isize {
    // The Box in Window outlives both dialogs, including their destruction messages.
    let sender = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Sender<Event>;
    if let Some(sender) = sender.as_ref() {
        let _ = sender.send(event);
        PostMessageW(hwnd, WM_NULL, 0, 0);
    }
    1
}

unsafe extern "system" fn caption_mouse_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0
        && matches!(
            wp as u32,
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
        )
    {
        let hwnd = CAPTION_WINDOW.load(Ordering::Relaxed) as HWND;
        if !hwnd.is_null() && IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0 {
            let hook = &*(lp as *const MSLLHOOKSTRUCT);
            let hit = WindowFromPoint(hook.pt);
            if hit != hwnd && IsChild(hwnd, hit) == 0 {
                PostMessageW(hwnd, CLICK_AWAY, 0, 0);
            }
        }
    }
    CallNextHookEx(null_mut(), code, wp, lp)
}

unsafe extern "system" fn caption_keyboard_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 && wp as u32 == WM_KEYDOWN {
        let key = &*(lp as *const KBDLLHOOKSTRUCT);
        if key.vkCode == u32::from(VK_ESCAPE) {
            let hwnd = CAPTION_WINDOW.load(Ordering::Relaxed) as HWND;
            let foreground = GetForegroundWindow();
            if !hwnd.is_null()
                && IsWindowVisible(hwnd) != 0
                && IsIconic(hwnd) == 0
                && !foreground.is_null()
                && foreground != hwnd
                && foreground == GetPropW(hwnd, w!("TrayDictate.CaptionForeground"))
            {
                // The editor owns keyboard focus while dictating; let it receive Esc too.
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
        }
    }
    CallNextHookEx(null_mut(), code, wp, lp)
}

fn caption_command(id: i32) -> Option<Event> {
    match id {
        COPY => Some(Event::Copy),
        ADD_VOICE => Some(Event::AddVoice),
        REGENERATE => Some(Event::Regenerate),
        TRANSLATE => Some(Event::Translate),
        IDCANCEL => Some(Event::CloseCaption),
        HISTORY => Some(Event::OpenHistory),
        STOP_AUDIO => Some(Event::StopAudio),
        ORIGINAL..=WHISPER_INPUT => Some(Event::PlayAudio(Stage::ALL[(id - ORIGINAL) as usize])),
        _ => None,
    }
}

unsafe fn scroll_wheel(edit: HWND, wp: WPARAM) {
    let key = w!("TrayDictate.WheelRemainder");
    let delta = (wp >> 16) as i16 as isize + GetPropW(edit, key) as isize;
    let notches = delta / WHEEL_DELTA as isize;
    SetPropW(edit, key, (delta % WHEEL_DELTA as isize) as HANDLE);
    if notches != 0 {
        SendMessageW(edit, EM_LINESCROLL, 0, -3 * notches);
    }
}

unsafe extern "system" fn caption_edit(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    if msg == WM_MOUSEWHEEL {
        scroll_wheel(hwnd, wp);
        return 0;
    }
    if msg == WM_NCDESTROY {
        RemovePropW(hwnd, w!("TrayDictate.WheelRemainder"));
        RemoveWindowSubclass(hwnd, Some(caption_edit), id);
    }
    DefSubclassProc(hwnd, msg, wp, lp)
}

unsafe extern "system" fn caption_button(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    match msg {
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            // Handle pointer input without the stock button moving keyboard focus.
            if IsWindowEnabled(hwnd) != 0 {
                if let Some(event) = caption_command(id as i32) {
                    queue(GetParent(hwnd), event);
                }
            }
            return 0;
        }
        WM_LBUTTONUP => return 0,
        WM_NCDESTROY => {
            RemoveWindowSubclass(hwnd, Some(caption_button), id);
        }
        _ => {}
    }
    DefSubclassProc(hwnd, msg, wp, lp)
}

unsafe fn round_caption(hwnd: HWND) {
    let mut rect = RECT::default();
    if GetWindowRect(hwnd, &mut rect) != 0 {
        let radius = ((rect.right - rect.left) / 24).max(8);
        let region = CreateRoundRectRgn(
            0,
            0,
            rect.right - rect.left,
            rect.bottom - rect.top,
            radius,
            radius,
        );
        if !region.is_null() && SetWindowRgn(hwnd, region, 1) == 0 {
            DeleteObject(region);
        }
    }
}

unsafe fn caption_audio_expanded(hwnd: HWND) -> bool {
    GetWindowLongPtrW(GetDlgItem(hwnd, AUDIO_STATUS), GWL_STYLE) & WS_VISIBLE as isize != 0
}

unsafe fn size_caption(hwnd: HWND) {
    if IsIconic(hwnd) != 0 {
        return;
    }
    let mut rect = RECT::default();
    let mut units = RECT {
        bottom: if caption_audio_expanded(hwnd) {
            185
        } else {
            123
        },
        ..Default::default()
    };
    if GetWindowRect(hwnd, &mut rect) != 0
        && MapDialogRect(hwnd, &mut units) != 0
        && rect.bottom - rect.top != units.bottom
    {
        SetWindowPos(
            hwnd,
            null_mut(),
            rect.left,
            rect.bottom - units.bottom,
            rect.right - rect.left,
            units.bottom,
            SWP_NOACTIVATE | SWP_NOZORDER,
        );
    }
}

unsafe fn draw_caption_button(item: &DRAWITEMSTRUCT) {
    let dc = item.hDC;
    let rect = item.rcItem;
    let disabled = item.itemState & ODS_DISABLED != 0;
    let pressed = item.itemState & ODS_SELECTED != 0;
    SetDCBrushColor(dc, COMPOSER_BACKGROUND);
    FillRect(dc, &rect, GetStockObject(DC_BRUSH) as HBRUSH);
    let old_brush = SelectObject(dc, GetStockObject(DC_BRUSH));
    let old_pen = SelectObject(dc, GetStockObject(NULL_PEN));
    let color = if disabled {
        0x003a3838
    } else if pressed {
        0x00646262
    } else if item.CtlID as i32 == COPY {
        0x00f3f2f1
    } else {
        0x00474444
    };
    SetDCBrushColor(dc, color);
    let radius = (rect.bottom - rect.top) / 2;
    RoundRect(
        dc,
        rect.left,
        rect.top,
        rect.right,
        rect.bottom,
        radius,
        radius,
    );
    SelectObject(dc, old_brush);
    SelectObject(dc, old_pen);
    let mut label = [0u16; 32];
    let len = GetWindowTextW(item.hwndItem, label.as_mut_ptr(), label.len() as i32);
    let font = SendMessageW(item.hwndItem, WM_GETFONT, 0, 0) as HFONT;
    let old_font = SelectObject(dc, font);
    SetBkMode(dc, TRANSPARENT as i32);
    SetTextColor(
        dc,
        if disabled {
            0x00949090
        } else if item.CtlID as i32 == COPY {
            0x00232121
        } else {
            0x00f5f4f3
        },
    );
    let mut text_rect = rect;
    DrawTextW(
        dc,
        label.as_ptr(),
        len,
        &mut text_rect,
        DT_SINGLELINE | DT_CENTER | DT_VCENTER | DT_HIDEPREFIX,
    );
    SelectObject(dc, old_font);
    if item.itemState & ODS_FOCUS != 0 {
        InflateRect(&mut text_rect, -4, -4);
        DrawFocusRect(dc, &text_rect);
    }
}

unsafe fn draw_voice_meter(item: &DRAWITEMSTRUCT) {
    let dc = item.hDC;
    let rect = item.rcItem;
    let brush = GetStockObject(DC_BRUSH);
    SetDCBrushColor(dc, COMPOSER_BACKGROUND);
    FillRect(dc, &rect, brush as HBRUSH);
    let old_brush = SelectObject(dc, brush);
    let old_pen = SelectObject(dc, GetStockObject(NULL_PEN));
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    let center = (rect.top + rect.bottom) / 2;
    let waveform =
        GetWindowLongPtrW(item.hwndItem, GWLP_USERDATA) as *const Cell<[f32; WAVEFORM_BARS]>;
    let bars = waveform.as_ref().map_or([0.0; WAVEFORM_BARS], Cell::get);
    let step = width as f32 / WAVEFORM_BARS as f32;
    for (column, level) in bars.into_iter().enumerate() {
        let half = (1.0 + (height / 2 - 1).max(0) as f32 * level).round() as i32;
        let x = rect.left + (column as f32 * step + step * 0.3) as i32;
        SetDCBrushColor(dc, if half > 1 { 0x00d4d0cf } else { 0x005c5757 });
        RoundRect(
            dc,
            x,
            center - half,
            x + (step * 0.42).round() as i32,
            center + half,
            3,
            3,
        );
    }
    SelectObject(dc, old_pen);
    SelectObject(dc, old_brush);
}

unsafe extern "system" fn caption_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> isize {
    if matches!(msg, WM_CTLCOLORDLG | WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT) {
        let dc = wp as HDC;
        let edit = msg != WM_CTLCOLORDLG && GetDlgCtrlID(lp as HWND) == CAPTION_TEXT;
        let background = if edit {
            TEXT_BACKGROUND
        } else {
            COMPOSER_BACKGROUND
        };
        SetBkColor(dc, background);
        SetDCBrushColor(dc, background);
        SetTextColor(dc, 0x00f3f1f1);
        return GetStockObject(DC_BRUSH) as isize;
    }
    match msg {
        WM_INITDIALOG => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, lp);
            1
        }
        WM_DRAWITEM if wp as i32 == INPUT_LEVEL => {
            draw_voice_meter(&*(lp as *const DRAWITEMSTRUCT));
            1
        }
        WM_DRAWITEM if caption_command(wp as i32).is_some() => {
            draw_caption_button(&*(lp as *const DRAWITEMSTRUCT));
            1
        }
        WM_SIZE if wp == SIZE_MINIMIZED as usize => {
            ShowWindow(hwnd, SW_HIDE);
            0
        }
        WM_SIZE => {
            size_caption(hwnd);
            round_caption(hwnd);
            0
        }
        WM_ACTIVATE if wp as u16 != WA_INACTIVE as u16 && IsIconic(hwnd) == 0 => {
            // Once the editor is activated, a change of foreground hides the popup.
            SetPropW(hwnd, w!("TrayDictate.CaptionForeground"), hwnd);
            SetTimer(hwnd, CAPTION_TIMER, 150, None);
            0
        }
        WM_SHOWWINDOW if wp == 0 => {
            KillTimer(hwnd, CAPTION_TIMER);
            RemovePropW(hwnd, w!("TrayDictate.CaptionForeground"));
            0
        }
        WM_TIMER if wp == CAPTION_TIMER => {
            let foreground = GetForegroundWindow();
            if foreground == hwnd {
                SetPropW(hwnd, w!("TrayDictate.CaptionForeground"), hwnd);
            } else if !foreground.is_null()
                && foreground != GetPropW(hwnd, w!("TrayDictate.CaptionForeground"))
            {
                ShowWindow(hwnd, SW_HIDE);
            }
            1
        }
        WM_MOUSEWHEEL => {
            scroll_wheel(GetDlgItem(hwnd, CAPTION_TEXT), wp);
            1
        }
        WM_MOUSEACTIVATE => {
            // Playback and Copy leave the keyboard in the editor. Clicking inside
            // a finished transcript allows text selection and Ctrl+C.
            let pos = GetMessagePos();
            let hit = WindowFromPoint(POINT {
                x: pos as i16 as i32,
                y: (pos >> 16) as i16 as i32,
            });
            let left_down = (lp as u32 >> 16) == WM_LBUTTONDOWN;
            let edit = GetDlgItem(hwnd, CAPTION_TEXT);
            let mut response = MA_NOACTIVATEANDEAT;
            if left_down && IsWindowEnabled(hit) != 0 && GetParent(hit) == hwnd {
                if caption_command(GetDlgCtrlID(hit)).is_some() {
                    response = MA_NOACTIVATE;
                } else if hit == edit
                    && GetWindowLongPtrW(edit, GWL_STYLE) & WS_TABSTOP as isize != 0
                {
                    SetForegroundWindow(hwnd);
                    SetPropW(hwnd, w!("TrayDictate.CaptionForeground"), hwnd);
                    SetFocus(edit);
                    response = MA_ACTIVATE;
                }
            }
            SetWindowLongPtrW(hwnd, DWLP_MSGRESULT as i32, response as isize);
            1
        }
        CLICK_AWAY => {
            ShowWindow(hwnd, SW_HIDE);
            1
        }
        WM_CLOSE => queue(hwnd, Event::CloseCaption),
        WM_COMMAND => caption_command((wp & 0xffff) as i32).map_or(0, |event| queue(hwnd, event)),
        _ => 0,
    }
}

fn set_text(hwnd: HWND, id: i32, text: &str) {
    unsafe {
        SetDlgItemTextW(hwnd, id, wide(text).as_ptr());
    }
}

fn enable(hwnd: HWND, id: i32, on: bool) {
    unsafe {
        EnableWindow(GetDlgItem(hwnd, id), on.into());
    }
}

pub struct Window {
    hwnd: HWND,
    captions: HWND,
    pub(crate) history: HistoryWindow,
    sender: Box<Sender<Event>>,
    model_choices: Vec<PathBuf>,
    heading_font: HFONT,
    mouse_hook: HHOOK,
    keyboard_hook: HHOOK,
    waveform: Box<Cell<[f32; WAVEFORM_BARS]>>,
    meter_seconds: Cell<Option<usize>>,
    history_enabled: Cell<bool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Ready = 1,
    Recording = 2,
    Working = 3,
}

impl Window {
    pub fn new(sender: Sender<Event>) -> Result<Self, String> {
        let sender = Box::new(sender);
        unsafe {
            let controls = INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: ICC_HOTKEY_CLASS | ICC_PROGRESS_CLASS | ICC_UPDOWN_CLASS,
            };
            if InitCommonControlsEx(&controls) == 0 {
                return Err("Cannot initialize the Windows shortcut picker.".into());
            }
            TASKBAR_CREATED.get_or_init(|| RegisterWindowMessageW(w!("TaskbarCreated")));
            let module = GetModuleHandleW(null());
            let param = &*sender as *const _ as isize;
            let create = |id, proc: DLGPROC| -> Result<HWND, String> {
                let hwnd = CreateDialogParamW(module, resource(id), null_mut(), proc, param);
                if hwnd.is_null() {
                    Err(format!(
                        "Cannot create window {id}: {}",
                        io::Error::last_os_error()
                    ))
                } else {
                    Ok(hwnd)
                }
            };
            let mut view = Self {
                hwnd: create(100, Some(dialog_proc))?,
                captions: null_mut(),
                history: HistoryWindow::default(),
                sender,
                model_choices: Vec::new(),
                heading_font: null_mut(),
                mouse_hook: null_mut(),
                keyboard_hook: null_mut(),
                waveform: Box::new(Cell::new([0.0; WAVEFORM_BARS])),
                meter_seconds: Cell::new(None),
                history_enabled: Cell::new(true),
            };
            view.captions = create(300, Some(caption_proc))?;
            view.history.hwnd = create(400, Some(history_window::proc))?;
            SendDlgItemMessageW(
                view.hwnd,
                SILENCE_SPINNER,
                UDM_SETRANGE32,
                0,
                MAX_SILENCE_SECONDS as isize,
            );
            let icon = LoadIconW(module, resource(1));
            SendMessageW(view.captions, WM_SETICON, ICON_BIG as usize, icon as isize);
            SendMessageW(
                view.captions,
                WM_SETICON,
                ICON_SMALL as usize,
                icon as isize,
            );
            SetWindowSubclass(
                GetDlgItem(view.captions, CAPTION_TEXT),
                Some(caption_edit),
                1,
                0,
            );
            let controls_font = SendMessageW(view.hwnd, WM_GETFONT, 0, 0) as HFONT;
            for id in TRANSCRIPT_ACTIONS
                .into_iter()
                .chain([HISTORY, IDCANCEL])
                .chain(ORIGINAL..=STOP_AUDIO)
            {
                let button = GetDlgItem(view.captions, id);
                SetWindowSubclass(button, Some(caption_button), id as usize, 0);
                SendMessageW(button, WM_SETFONT, controls_font as usize, 0);
            }
            SetWindowLongPtrW(
                GetDlgItem(view.captions, INPUT_LEVEL),
                GWLP_USERDATA,
                std::ptr::from_ref(view.waveform.as_ref()) as isize,
            );
            view.reset_audio();
            CAPTION_WINDOW.store(view.captions as usize, Ordering::Relaxed);
            view.mouse_hook = SetWindowsHookExW(WH_MOUSE_LL, Some(caption_mouse_hook), module, 0);
            view.keyboard_hook =
                SetWindowsHookExW(WH_KEYBOARD_LL, Some(caption_keyboard_hook), module, 0);
            SetWindowTextW(view.captions, w!("Tray Dictate transcript"));
            let font = SendMessageW(view.hwnd, WM_GETFONT, 0, 0) as HFONT;
            let mut heading = LOGFONTW::default();
            if GetObjectW(
                font,
                size_of::<LOGFONTW>() as i32,
                std::ptr::from_mut(&mut heading).cast(),
            ) != 0
            {
                heading.lfHeight = heading.lfHeight * 5 / 4;
                heading.lfWeight = FW_SEMIBOLD as i32;
                view.heading_font = CreateFontIndirectW(&heading);
                if !view.heading_font.is_null() {
                    SendDlgItemMessageW(
                        view.hwnd,
                        STATUS,
                        WM_SETFONT,
                        view.heading_font as usize,
                        1,
                    );
                }
            }
            SendMessageW(
                view.hwnd,
                WM_SETICON,
                ICON_SMALL as usize,
                LoadIconW(module, resource(1)) as isize,
            );
            round_caption(view.captions);
            SetLayeredWindowAttributes(view.captions, 0, 232, LWA_ALPHA);
            Ok(view)
        }
    }

    pub fn events(&self) -> Events {
        Events {
            sender: (*self.sender).clone(),
            window: self.hwnd as usize,
        }
    }

    pub fn dispatch(&self) -> Result<bool, String> {
        unsafe {
            let mut msg = MSG::default();
            match GetMessageW(&mut msg, null_mut(), 0, 0) {
                -1 => Err(io::Error::last_os_error().to_string()),
                0 => Ok(false),
                _ => {
                    if msg.message == WM_KEYDOWN
                        && (msg.hwnd == self.captions || IsChild(self.captions, msg.hwnd) != 0)
                    {
                        if msg.wParam == usize::from(VK_ESCAPE) {
                            queue(self.captions, Event::CloseCaption);
                            return Ok(true);
                        }
                        if msg.wParam == usize::from(b'S')
                            && GetKeyState(i32::from(VK_CONTROL)) < 0
                            && self.history_enabled.get()
                            && IsWindowEnabled(GetDlgItem(self.captions, COPY)) != 0
                        {
                            if msg.lParam & (1 << 30) == 0 {
                                queue(self.captions, Event::SaveTranscript);
                            }
                            return Ok(true);
                        }
                    }
                    let handled =
                        [self.hwnd, self.captions, self.history.hwnd]
                            .iter()
                            .any(|&hwnd| {
                                IsWindowVisible(hwnd) != 0
                                    && (msg.hwnd == hwnd || IsChild(hwnd, msg.hwnd) != 0)
                                    && IsDialogMessageW(hwnd, &msg) != 0
                            });
                    if !handled {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    Ok(true)
                }
            }
        }
    }

    fn tray_data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            ..Default::default()
        }
    }

    pub fn icon(&self, icon: Icon, tip: &str, add: bool) -> bool {
        let mut data = self.tray_data();
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
        data.uCallbackMessage = TRAY_MESSAGE;
        fill(&mut data.szTip, tip);
        unsafe {
            data.hIcon = LoadImageW(
                GetModuleHandleW(null()),
                resource(icon as u16),
                IMAGE_ICON,
                GetSystemMetrics(SM_CXSMICON),
                GetSystemMetrics(SM_CYSMICON),
                LR_SHARED,
            ) as HICON;
            let ok = Shell_NotifyIconW(if add { NIM_ADD } else { NIM_MODIFY }, &data) != 0;
            if add && ok {
                data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                Shell_NotifyIconW(NIM_SETVERSION, &data);
            }
            ok
        }
    }

    pub fn notify(&self, text: &str) {
        let mut data = self.tray_data();
        data.uFlags = NIF_INFO;
        data.dwInfoFlags = NIIF_INFO | NIIF_NOSOUND;
        fill(&mut data.szInfoTitle, "Tray Dictate");
        fill(&mut data.szInfo, text);
        unsafe {
            Shell_NotifyIconW(NIM_MODIFY, &data);
        }
    }

    pub fn alert(&self, text: &str) {
        unsafe {
            MessageBoxW(
                if self.settings_visible() {
                    self.hwnd
                } else {
                    null_mut()
                },
                wide(text).as_ptr(),
                w!("Tray Dictate"),
                MB_OK | MB_ICONINFORMATION,
            );
        }
    }

    pub fn menu(
        &self,
        status: &str,
        phase: Icon,
        has_caption: bool,
        has_audio: bool,
    ) -> Option<Event> {
        unsafe {
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return None;
            }
            AppendMenuW(menu, MF_GRAYED, 0, wide(status).as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            AppendMenuW(menu, MF_STRING, 1, w!("Settings..."));
            AppendMenuW(
                menu,
                if phase == Icon::Working {
                    MF_GRAYED
                } else {
                    MF_STRING
                },
                4,
                if phase == Icon::Recording {
                    w!("Finish dictation")
                } else {
                    w!("New dictation")
                },
            );
            AppendMenuW(
                menu,
                if has_caption { MF_STRING } else { MF_GRAYED },
                5,
                w!("Show transcript"),
            );
            if has_audio {
                AppendMenuW(menu, MF_STRING, 6, w!("Debug audio..."));
            }
            AppendMenuW(
                menu,
                if self.history_enabled.get() {
                    MF_STRING
                } else {
                    MF_GRAYED
                },
                7,
                w!("Open history"),
            );
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            AppendMenuW(menu, MF_STRING, 3, w!("Quit"));
            let mut pos = POINT::default();
            GetCursorPos(&mut pos);
            SetForegroundWindow(self.hwnd);
            let selection = TrackPopupMenu(
                menu,
                TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
                pos.x,
                pos.y,
                0,
                self.hwnd,
                null(),
            );
            DestroyMenu(menu);
            PostMessageW(self.hwnd, WM_NULL, 0, 0);
            match selection {
                1 => Some(Event::Settings),
                3 => Some(Event::Quit),
                4 => Some(Event::RecordButton),
                5 => Some(Event::ShowCaption),
                6 => Some(Event::ShowAudio),
                7 => Some(Event::OpenHistory),
                _ => None,
            }
        }
    }

    pub fn reset_audio(&self) {
        self.expand_audio(false);
        for stage in Stage::ALL {
            self.stage_available(stage, false);
        }
        self.playback_available(false);
        self.audio_status("");
    }

    pub fn audio_status(&self, status: &str) {
        set_text(self.captions, AUDIO_STATUS, status);
    }

    pub fn stage_available(&self, stage: Stage, available: bool) {
        let index = Stage::ALL.iter().position(|&entry| entry == stage).unwrap();
        enable(self.captions, ORIGINAL + index as i32, available);
    }

    pub fn playback_available(&self, available: bool) {
        enable(self.captions, STOP_AUDIO, available);
    }

    pub fn expand_audio(&self, expanded: bool) {
        unsafe {
            for id in AUDIO_STATUS..=STOP_AUDIO {
                ShowWindow(
                    GetDlgItem(self.captions, id),
                    if expanded { SW_SHOWNA } else { SW_HIDE },
                );
            }
            size_caption(self.captions);
        }
    }

    pub fn settings(&mut self, settings: &Settings) {
        if self.settings_visible() {
            unsafe {
                SetForegroundWindow(self.hwnd);
            }
            return;
        }
        self.model_choices.clear();
        unsafe {
            SendDlgItemMessageW(self.hwnd, MODEL, CB_RESETCONTENT, 0, 0);
        }
        for model in models::choices(settings) {
            self.add_choice(model);
        }
        self.select_model(&settings.model);
        unsafe {
            for (id, shortcut) in [
                (PICKER, Some(settings.shortcut)),
                (NEW_PICKER, settings.new_shortcut),
            ] {
                let value = shortcut.map_or(0, |key| usize::from(key.0));
                SendDlgItemMessageW(self.hwnd, id, HKM_SETHOTKEY, value, 0);
            }
            SetDlgItemTextW(self.hwnd, LANGUAGE, wide(&settings.language).as_ptr());
            SendDlgItemMessageW(
                self.hwnd,
                SILENCE_SPINNER,
                UDM_SETPOS32,
                0,
                settings.silence_seconds as isize,
            );
            for (id, selected) in [
                (DEEP_FILTER, settings.deep_filter_enabled()),
                (GTCRN, settings.neural_denoiser),
                (POST_FILTER, settings.deep_filter.post_filter),
                (DEBUG_AUDIO, settings.debug_audio),
                (VOICE_ACTIVATION, settings.voice_activation),
                (ENABLE_HISTORY, settings.history_enabled),
            ] {
                SendDlgItemMessageW(self.hwnd, id, BM_SETCHECK, usize::from(selected), 0);
            }
            set_text(
                self.hwnd,
                TRANSLATION_LANGUAGE,
                &settings.translation_language,
            );
            set_text(
                self.hwnd,
                ATTENUATION,
                &settings.deep_filter.attenuation_db.to_string(),
            );
            set_text(
                self.hwnd,
                POST_BETA,
                &settings.deep_filter.post_filter_beta.to_string(),
            );
            self.enhancement_controls();
            for (id, processor) in PROCESSORS {
                SendDlgItemMessageW(
                    self.hwnd,
                    id,
                    BM_SETCHECK,
                    usize::from(processor == settings.processor),
                    0,
                );
            }
            self.processor_info();
            self.model_info();
            self.position_settings();
            ShowWindow(self.hwnd, SW_SHOWNORMAL);
            SetForegroundWindow(self.hwnd);
            SetFocus(GetDlgItem(self.hwnd, MODEL));
        }
    }

    pub fn hide(&self) {
        unsafe {
            ShowWindow(self.hwnd, SW_HIDE);
        }
    }

    pub fn settings_visible(&self) -> bool {
        unsafe { IsWindowVisible(self.hwnd) != 0 }
    }

    fn field(hwnd: HWND, id: i32) -> String {
        unsafe {
            let size = GetWindowTextLengthW(GetDlgItem(hwnd, id)) + 1;
            let mut buffer = vec![0; size as usize];
            let len = GetDlgItemTextW(hwnd, id, buffer.as_mut_ptr(), size);
            String::from_utf16_lossy(&buffer[..len as usize])
        }
    }

    fn add_choice(&mut self, model: PathBuf) {
        if self.model_choices.contains(&model) {
            return;
        }
        let label = match models::preset(&model) {
            Some(p) => format!(
                "{}   ·   {} MiB   ·   {}",
                p.name,
                p.mib(),
                if p.installed() {
                    "Installed"
                } else {
                    "Download"
                }
            ),
            None => format!("{}   ·   Local file", models::name(&model)),
        };
        unsafe {
            SendDlgItemMessageW(
                self.hwnd,
                MODEL,
                CB_ADDSTRING,
                0,
                wide(&label).as_ptr() as isize,
            );
        }
        self.model_choices.push(model);
    }

    fn select_model(&self, model: &std::path::Path) {
        if let Some(i) = self.model_choices.iter().position(|m| m == model) {
            unsafe {
                SendDlgItemMessageW(self.hwnd, MODEL, CB_SETCURSEL, i, 0);
            }
        }
    }

    fn selection(&self) -> Option<&PathBuf> {
        let index = unsafe { SendDlgItemMessageW(self.hwnd, MODEL, CB_GETCURSEL, 0, 0) };
        self.model_choices.get(index as usize)
    }

    pub fn model_info(&self) {
        let Some(model) = self.selection() else {
            return;
        };
        let mut button = "Save changes";
        let info = if let Some(p) = models::preset(model) {
            if p.installed() {
                format!("{} · Available offline.", p.note)
            } else {
                button = "Download && use";
                format!("{} · One-time download: {} MiB.", p.note, p.mib())
            }
        } else {
            model.display().to_string()
        };
        set_text(self.hwnd, MODEL_INFO, &info);
        set_text(self.hwnd, IDOK, button);
        unsafe {
            ShowWindow(GetDlgItem(self.hwnd, PROGRESS), SW_HIDE);
        }
    }

    pub fn download_ui(&self, active: bool) {
        set_text(
            self.hwnd,
            IDCANCEL,
            if active { "Cancel download" } else { "Cancel" },
        );
        unsafe {
            ShowWindow(
                GetDlgItem(self.hwnd, PROGRESS),
                if active { SW_SHOWNA } else { SW_HIDE },
            );
        }
        if !active {
            self.model_info();
        }
    }

    pub fn progress(&self, model: &str, percent: u32) {
        set_text(
            self.hwnd,
            MODEL_INFO,
            &format!("Downloading {model} · {percent}%"),
        );
        unsafe {
            SendDlgItemMessageW(self.hwnd, PROGRESS, PBM_SETPOS, percent as usize, 0);
        }
    }

    pub fn read_settings(&self, original: &Settings) -> Result<Settings, String> {
        let model = self
            .selection()
            .ok_or("Select a transcription model.")?
            .clone();
        let mut custom_models = original.custom_models.clone();
        for entry in [&original.model, &model] {
            if models::preset(entry).is_none() && !custom_models.contains(entry) {
                custom_models.push(entry.clone());
            }
        }
        let deep_filter_enabled = self.checked(DEEP_FILTER);
        let mut deep_filter = DeepFilterSettings {
            enabled: Some(deep_filter_enabled),
            post_filter: self.checked(POST_FILTER),
            ..original.deep_filter
        };
        if deep_filter_enabled {
            deep_filter.attenuation_db = Self::field(self.hwnd, ATTENUATION)
                .trim()
                .parse()
                .map_err(|_| {
                    "DeepFilterNet noise reduction must be a whole number from 0 to 100 dB."
                })?;
            if deep_filter.post_filter {
                deep_filter.post_filter_beta = Self::field(self.hwnd, POST_BETA)
                    .trim()
                    .replace(',', ".")
                    .parse()
                    .map_err(|_| "DeepFilterNet post-filter strength must be between 0 and 1.")?;
            }
        }
        let silence_seconds = Self::field(self.hwnd, SILENCE_SECONDS)
            .trim()
            .parse()
            .map_err(|_| "Enter the silence timeout in whole seconds (0 turns it off).")?;
        Ok(Settings {
            shortcut: self.read_shortcut(PICKER).unwrap_or(Shortcut(0)),
            new_shortcut: self.read_shortcut(NEW_PICKER),
            silence_seconds,
            voice_activation: self.checked(VOICE_ACTIVATION),
            history_enabled: self.checked(ENABLE_HISTORY),
            model,
            custom_models,
            language: Self::field(self.hwnd, LANGUAGE).trim().to_lowercase(),
            processor: self.processor(),
            neural_denoiser: self.checked(GTCRN),
            deep_filter,
            debug_audio: self.checked(DEBUG_AUDIO),
            translation_language: Self::field(self.hwnd, TRANSLATION_LANGUAGE)
                .trim()
                .to_lowercase(),
        })
    }

    fn read_shortcut(&self, control: i32) -> Option<Shortcut> {
        let key = unsafe { SendDlgItemMessageW(self.hwnd, control, HKM_GETHOTKEY, 0, 0) } as u16;
        (key & 0xff != 0).then_some(Shortcut(key))
    }

    fn checked(&self, id: i32) -> bool {
        (unsafe { SendDlgItemMessageW(self.hwnd, id, BM_GETCHECK, 0, 0) }) == BST_CHECKED as isize
    }

    pub fn enhancement_controls(&self) {
        let on = unsafe { IsWindowEnabled(GetDlgItem(self.hwnd, DEEP_FILTER)) != 0 }
            && self.checked(DEEP_FILTER);
        for id in [ATTENUATION, ATTENUATION_LABEL, POST_FILTER] {
            enable(self.hwnd, id, on);
        }
        let strength = on && self.checked(POST_FILTER);
        for id in [POST_BETA, POST_BETA_LABEL] {
            enable(self.hwnd, id, strength);
        }
    }

    fn processor(&self) -> Processor {
        PROCESSORS
            .into_iter()
            .find(|&(id, _)| {
                (unsafe { SendDlgItemMessageW(self.hwnd, id, BM_GETCHECK, 0, 0) })
                    == BST_CHECKED as isize
            })
            .map_or(Processor::Cpu, |(_, processor)| processor)
    }

    pub fn processor_info(&self) {
        let processor = self.processor();
        let info = match gpu::adapter(processor) {
            Ok(None) => "Speech recognition runs on the CPU.".into(),
            Ok(Some(adapter)) => format!("{} adapter: {}", processor.label(), adapter.name),
            Err(_) => format!(
                "{} unavailable. Check the runtime DLLs and driver, or choose another processor.",
                processor.label()
            ),
        };
        set_text(self.hwnd, PROCESSOR_INFO, &info);
    }

    pub fn browse(&mut self) {
        let mut path = vec![0u16; 32768];
        let mut picker = OPENFILENAMEW {
            lStructSize: size_of::<OPENFILENAMEW>() as u32,
            hwndOwner: self.hwnd,
            lpstrFilter: w!("Whisper GGML models (*.bin)\0*.bin\0All files\0*.*\0"),
            lpstrFile: path.as_mut_ptr(),
            nMaxFile: path.len() as u32,
            Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR | OFN_EXPLORER,
            ..Default::default()
        };
        unsafe {
            if GetOpenFileNameW(&mut picker) != 0 {
                use std::os::windows::ffi::OsStringExt;
                let end = path.iter().position(|&u| u == 0).unwrap_or(path.len());
                let model = PathBuf::from(std::ffi::OsString::from_wide(&path[..end]));
                if let Err(e) = models::validate_file(&model) {
                    self.alert(&e);
                    return;
                }
                self.add_choice(model.clone());
                self.select_model(&model);
                self.model_info();
            }
        }
    }

    fn position_settings(&self) {
        unsafe {
            let id = NOTIFYICONIDENTIFIER {
                cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
                hWnd: self.hwnd,
                uID: 1,
                ..Default::default()
            };
            let mut rect = RECT::default();
            let mut anchor = POINT::default();
            if Shell_NotifyIconGetRect(&id, &mut rect) >= 0 {
                anchor.x = (rect.left + rect.right) / 2;
                anchor.y = (rect.top + rect.bottom) / 2;
            } else {
                GetCursorPos(&mut anchor);
            }
            let monitor = MonitorFromPoint(anchor, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(monitor, &mut info) != 0 && GetWindowRect(self.hwnd, &mut rect) != 0
            {
                let work = info.rcWork;
                let width = rect.right - rect.left;
                let height = rect.bottom - rect.top;
                let x = (anchor.x - width / 2).clamp(work.left, work.left.max(work.right - width));
                let y = if anchor.y < (work.top + work.bottom) / 2 {
                    anchor.y + 8
                } else {
                    anchor.y - height - 8
                };
                let y = y.clamp(work.top, work.top.max(work.bottom - height));
                SetWindowPos(
                    self.hwnd,
                    null_mut(),
                    x,
                    y,
                    0,
                    0,
                    SWP_NOZORDER | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
    }

    pub fn external_target(&self, target: usize) -> usize {
        if target == self.captions as usize || target == self.hwnd as usize {
            0
        } else {
            target
        }
    }

    pub fn status(&self, icon: Icon, status: &str, downloading: bool, meter_active: bool) {
        set_text(self.hwnd, STATUS, status);
        let record = match icon {
            Icon::Ready => "New dictation",
            Icon::Recording => "Finish dictation",
            Icon::Working => "Finishing...",
        };
        set_text(self.hwnd, RECORD, record);
        enable(self.hwnd, RECORD, icon != Icon::Working && !downloading);
        for id in [
            PICKER,
            NEW_PICKER,
            SILENCE_SECONDS,
            SILENCE_SPINNER,
            VOICE_ACTIVATION,
            ENABLE_HISTORY,
            MODEL,
            BROWSE,
            LANGUAGE,
            CPU,
            GPU,
            CUDA,
            DEEP_FILTER,
            GTCRN,
            TRANSLATION_LANGUAGE,
            DEBUG_AUDIO,
            IDOK,
        ] {
            enable(self.hwnd, id, icon == Icon::Ready && !downloading);
        }
        self.enhancement_controls();
        unsafe {
            if meter_active {
                SetTimer(self.hwnd, METER_TIMER, 30, None);
            } else {
                KillTimer(self.hwnd, METER_TIMER);
                let meter = GetDlgItem(self.captions, INPUT_LEVEL);
                self.waveform.set([0.0; WAVEFORM_BARS]);
                self.meter_seconds.set(None);
                InvalidateRect(meter, null(), 0);
            }
            let image = LoadIconW(GetModuleHandleW(null()), resource(icon as u16));
            SendDlgItemMessageW(self.hwnd, STATUS_ICON, STM_SETICON, image as usize, 0);
        }
    }

    pub fn meter(&self, seconds: usize, waveform: [f32; WAVEFORM_BARS], title: &str) {
        self.waveform.set(waveform);
        unsafe {
            let meter = GetDlgItem(self.captions, INPUT_LEVEL);
            InvalidateRect(meter, null(), 0);
        }
        if self.meter_seconds.replace(Some(seconds)) != Some(seconds) {
            let time = format!("{}:{:02}", seconds / 60, seconds % 60);
            self.caption_title(&format!("{title}   ·   {time}"));
        }
    }

    pub fn caption_text(&self, text: &str, copyable: bool, finished: bool) {
        set_text(self.captions, CAPTION_TEXT, text);
        self.caption_editable(copyable && finished);
        unsafe {
            let edit = GetDlgItem(self.captions, CAPTION_TEXT);
            let lines = if finished {
                -SendMessageW(edit, EM_GETFIRSTVISIBLELINE, 0, 0)
            } else {
                SendMessageW(edit, EM_GETLINECOUNT, 0, 0)
            };
            SendMessageW(edit, EM_LINESCROLL, 0, lines);
        }
    }

    pub fn caption_editable(&self, editable: bool) {
        for button in TRANSCRIPT_ACTIONS {
            enable(self.captions, button, editable);
        }
        set_text(self.captions, ADD_VOICE, "&Add voice");
        unsafe {
            let edit = GetDlgItem(self.captions, CAPTION_TEXT);
            SendMessageW(edit, EM_SETREADONLY, usize::from(!editable), 0);
            let style = GetWindowLongPtrW(edit, GWL_STYLE);
            let flag = WS_TABSTOP as isize;
            SetWindowLongPtrW(
                edit,
                GWL_STYLE,
                if editable {
                    style | flag
                } else {
                    style & !flag
                },
            );
        }
    }

    pub fn caption_recording(&self) {
        set_text(self.captions, ADD_VOICE, "&Finish");
        enable(self.captions, ADD_VOICE, true);
    }

    pub fn caption_value(&self) -> String {
        Self::field(self.captions, CAPTION_TEXT)
    }

    pub fn replace_caption_value(&self, text: &str) {
        self.caption_editable(true);
        unsafe {
            let edit = GetDlgItem(self.captions, CAPTION_TEXT);
            SendMessageW(edit, EM_SETSEL, 0, -1);
            SendMessageW(edit, EM_REPLACESEL, 1, wide(text).as_ptr() as isize);
            SendMessageW(edit, EM_SETSEL, 0, 0);
            let lines = SendMessageW(edit, EM_GETFIRSTVISIBLELINE, 0, 0);
            SendMessageW(edit, EM_LINESCROLL, 0, -lines);
        }
    }

    pub fn close_caption(&self) {
        unsafe {
            ShowWindow(self.captions, SW_HIDE);
        }
    }

    pub fn set_history_enabled(&self, enabled: bool) {
        if self.history_enabled.replace(enabled) == enabled {
            return;
        }
        enable(self.hwnd, SETTINGS_HISTORY, enabled);
        enable(self.captions, HISTORY, enabled);
        if !enabled {
            self.history.hide();
        }
    }

    pub fn show_history(&mut self) -> Result<(), String> {
        self.history.show()?;
        self.close_caption();
        Ok(())
    }

    pub fn caption_visible(&self) -> bool {
        unsafe { IsWindowVisible(self.captions) != 0 && IsIconic(self.captions) == 0 }
    }

    pub fn caption_exposed(&self) -> bool {
        unsafe {
            let hwnd = self.captions;
            let mut rect = RECT::default();
            if !self.caption_visible() || GetWindowRect(hwnd, &mut rect) == 0 {
                return false;
            }

            // Test the center and four points inside the rounded corners.
            // An overlapping window need not have keyboard focus to cover the popup.
            let width = rect.right - rect.left;
            let height = rect.bottom - rect.top;
            [(2, 2), (1, 1), (3, 1), (1, 3), (3, 3)]
                .into_iter()
                .any(|(x, y)| {
                    let hit = WindowFromPoint(POINT {
                        x: rect.left + width * x / 4,
                        y: rect.top + height * y / 4,
                    });
                    hit == hwnd || IsChild(hwnd, hit) != 0
                })
        }
    }

    pub fn voice_activation_blocked(&self) -> bool {
        self.settings_visible()
            || self.history.visible()
            || unsafe { caption_audio_expanded(self.captions) }
    }

    pub fn show_caption(&self, target: usize) {
        unsafe {
            if IsIconic(self.captions) != 0 {
                ShowWindow(self.captions, SW_SHOWNOACTIVATE);
            }
            SetPropW(
                self.captions,
                w!("TrayDictate.CaptionForeground"),
                GetForegroundWindow(),
            );
            SetTimer(self.captions, CAPTION_TIMER, 150, None);
            let monitor = if target == 0 {
                let mut pos = POINT::default();
                GetCursorPos(&mut pos);
                MonitorFromPoint(pos, MONITOR_DEFAULTTONEAREST)
            } else {
                MonitorFromWindow(target as HWND, MONITOR_DEFAULTTONEAREST)
            };
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            GetMonitorInfoW(monitor, &mut info);
            let mut rect = RECT::default();
            GetWindowRect(self.captions, &mut rect);
            let x = (info.rcWork.left + info.rcWork.right - (rect.right - rect.left)) / 2;
            let y = info.rcWork.bottom - (rect.bottom - rect.top) - 24;
            SetWindowPos(
                self.captions,
                HWND_TOPMOST,
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }

    pub fn caption_title(&self, text: &str) {
        set_text(self.captions, CAPTION_TITLE, text);
    }

    pub fn bind(&self, shortcut: Shortcut, id: i32) -> Result<Binding, String> {
        if unsafe {
            RegisterHotKey(
                self.hwnd,
                id,
                shortcut.modifiers() | MOD_NOREPEAT,
                shortcut.key(),
            )
        } == 0
        {
            return Err(format!(
                "Windows couldn't register {}. It may already be in use. Choose another shortcut.",
                shortcut.label()
            ));
        }
        Ok(Binding {
            hwnd: self.hwnd,
            id,
            shortcut,
        })
    }

    pub fn copy_text(&self, text: &str) -> Result<(), String> {
        let text = wide(text);
        unsafe {
            if !(0..5).any(|attempt| {
                if attempt > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(16));
                }
                OpenClipboard(self.captions) != 0
            }) {
                return Err("The clipboard is busy. Try Copy again.".into());
            }
            let memory = GlobalAlloc(GMEM_MOVEABLE, text.len() * size_of::<u16>());
            let target = if memory.is_null() {
                null_mut()
            } else {
                GlobalLock(memory)
            };
            let mut transferred = false;
            if !target.is_null() {
                std::ptr::copy_nonoverlapping(text.as_ptr(), target.cast(), text.len());
                GlobalUnlock(memory);
                transferred = EmptyClipboard() != 0
                    && !SetClipboardData(CF_UNICODETEXT.into(), memory).is_null();
            }
            if !transferred && !memory.is_null() {
                GlobalFree(memory);
            }
            CloseClipboard();
            if transferred {
                Ok(())
            } else {
                Err("Could not copy the last transcript.".into())
            }
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            CAPTION_WINDOW.store(0, Ordering::Relaxed);
            for hook in [self.mouse_hook, self.keyboard_hook] {
                if !hook.is_null() {
                    UnhookWindowsHookEx(hook);
                }
            }
            Shell_NotifyIconW(NIM_DELETE, &self.tray_data());
            if !self.captions.is_null() {
                DestroyWindow(self.captions);
            }
            DestroyWindow(self.hwnd);
            if !self.heading_font.is_null() {
                DeleteObject(self.heading_font);
            }
        }
    }
}

pub struct Binding {
    hwnd: HWND,
    pub id: i32,
    pub shortcut: Shortcut,
}

impl Drop for Binding {
    fn drop(&mut self) {
        unsafe {
            UnregisterHotKey(self.hwnd, self.id);
        }
    }
}

fn unicode_keystrokes(text: &str) -> Vec<INPUT> {
    let mut input = Vec::with_capacity(text.len() * 2);
    for unit in text.encode_utf16() {
        for flags in [KEYEVENTF_UNICODE, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP] {
            input.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wScan: unit,
                        dwFlags: flags,
                        ..Default::default()
                    },
                },
            });
        }
    }
    input
}

pub fn type_into(target: usize, text: &str) -> bool {
    let input = unicode_keystrokes(text);
    unsafe {
        let modified = [VK_SHIFT, VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN]
            .iter()
            .any(|&key| GetAsyncKeyState(i32::from(key)) < 0);
        if target == 0 || GetForegroundWindow() as usize != target || modified {
            return false;
        }
        SendInput(
            input.len() as u32,
            input.as_ptr(),
            size_of::<INPUT>() as i32,
        ) == input.len() as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_input_preserves_surrogate_pairs_and_releases_each_key() {
        let text = "Café · Привіт · 👋";
        let keys = unicode_keystrokes(text);
        assert_eq!(keys.len(), text.encode_utf16().count() * 2);
        for (unit, pair) in text.encode_utf16().zip(keys.chunks_exact(2)) {
            assert!(pair.iter().all(|event| event.r#type == INPUT_KEYBOARD));
            let (down, up) = unsafe { (pair[0].Anonymous.ki, pair[1].Anonymous.ki) };
            assert_eq!((down.wScan, down.dwFlags), (unit, KEYEVENTF_UNICODE));
            assert_eq!(
                (up.wScan, up.dwFlags),
                (unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP)
            );
        }
    }
}
