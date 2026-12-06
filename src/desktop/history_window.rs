use super::{enable, queue, set_text, wide, Event, Window};
use crate::history::{self, Entry};
use std::{io, ptr::null};
use windows_sys::Win32::{
    Foundation::{FILETIME, HWND, LPARAM, SYSTEMTIME, WPARAM},
    System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTimeEx},
    UI::{Input::KeyboardAndMouse::SetFocus, WindowsAndMessaging::*},
};

const SEARCH: i32 = 401;
const ENTRIES: i32 = 402;
const STATUS: i32 = 403;
const PREVIEW: i32 = 404;
const COPY: i32 = 405;

#[derive(Default)]
pub(crate) struct HistoryWindow {
    pub hwnd: HWND,
    entries: Vec<Entry>,
    matches: Vec<usize>,
    skipped: usize,
}

impl HistoryWindow {
    pub fn show(&mut self) -> Result<(), String> {
        self.reload()?;
        unsafe {
            ShowWindow(self.hwnd, SW_SHOWNORMAL);
            SetForegroundWindow(self.hwnd);
            SetFocus(GetDlgItem(self.hwnd, SEARCH));
        }
        Ok(())
    }

    pub fn visible(&self) -> bool {
        unsafe { IsWindowVisible(self.hwnd) != 0 }
    }

    pub fn hide(&self) {
        unsafe { ShowWindow(self.hwnd, SW_HIDE) };
    }

    pub fn reload(&mut self) -> Result<(), String> {
        let selected = self.selected_index();
        (self.entries, self.skipped) = history::read()?;
        self.filter(selected);
        Ok(())
    }

    pub fn search(&mut self) {
        self.filter(self.selected_index());
    }

    fn filter(&mut self, selected: Option<usize>) {
        let query = Window::field(self.hwnd, SEARCH).trim().to_lowercase();
        self.matches.clear();
        unsafe {
            SendDlgItemMessageW(self.hwnd, ENTRIES, WM_SETREDRAW, 0, 0);
            SendDlgItemMessageW(self.hwnd, ENTRIES, LB_RESETCONTENT, 0, 0);
            for (index, entry) in self.entries.iter().enumerate().rev() {
                if entry.matches(&query) {
                    let label = wide(&row_label(entry));
                    if SendDlgItemMessageW(
                        self.hwnd,
                        ENTRIES,
                        LB_ADDSTRING,
                        0,
                        label.as_ptr() as isize,
                    ) < 0
                    {
                        break;
                    }
                    self.matches.push(index);
                }
            }
            let row = self
                .matches
                .iter()
                .position(|&index| Some(index) == selected);
            if !self.matches.is_empty() {
                SendDlgItemMessageW(self.hwnd, ENTRIES, LB_SETCURSEL, row.unwrap_or(0), 0);
            }
            let list = GetDlgItem(self.hwnd, ENTRIES);
            SendMessageW(list, WM_SETREDRAW, 1, 0);
            super::InvalidateRect(list, null(), 1);
        }
        self.update_preview();
    }

    fn selected_index(&self) -> Option<usize> {
        let row = unsafe { SendDlgItemMessageW(self.hwnd, ENTRIES, LB_GETCURSEL, 0, 0) };
        self.matches.get(row as usize).copied()
    }

    pub fn selected_text(&self) -> Option<&str> {
        Some(&self.entries.get(self.selected_index()?)?.text)
    }

    pub fn update_preview(&self) {
        let text = self.selected_text();
        let preview = text
            .unwrap_or("")
            .replace("\r\n", "\n")
            .replace('\n', "\r\n");
        set_text(self.hwnd, PREVIEW, &preview);
        enable(self.hwnd, COPY, text.is_some());
        let status = match (self.entries.is_empty(), self.matches.len(), self.skipped) {
            (true, _, 0) => "No transcripts saved yet.".to_owned(),
            (false, 0, 0) => "No matching transcripts.".to_owned(),
            (_, count, 0) => format!("{count} of {} entries", self.entries.len()),
            (_, count, skipped) => format!(
                "{count} of {} entries · {skipped} unreadable",
                self.entries.len()
            ),
        };
        self.status(&status);
    }

    pub fn status(&self, status: &str) {
        set_text(self.hwnd, STATUS, status);
    }
}

impl Drop for HistoryWindow {
    fn drop(&mut self) {
        if !self.hwnd.is_null() {
            unsafe { DestroyWindow(self.hwnd) };
        }
    }
}

fn row_label(entry: &Entry) -> String {
    let excerpt: String = entry
        .text
        .trim_start()
        .chars()
        .take(80)
        .map(|ch| if ch.is_whitespace() { ' ' } else { ch })
        .collect();
    let time = local_datetime(entry.time).unwrap_or_else(|_| "Unknown date".into());
    let action = match entry.action.as_str() {
        "dictation" => "Dictation",
        "saved" => "Saved",
        "regenerated" => "Regenerated",
        "translated" => "Translated",
        other => other,
    };
    format!("{time} · {action} · {excerpt}")
}

fn local_datetime(unix_seconds: u64) -> Result<String, io::Error> {
    const UNIX_EPOCH_OFFSET: u64 = 11_644_473_600;
    let Some(ticks) = unix_seconds
        .checked_add(UNIX_EPOCH_OFFSET)
        .and_then(|value| value.checked_mul(10_000_000))
    else {
        return Err(io::ErrorKind::InvalidData.into());
    };
    let time = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    unsafe {
        if FileTimeToSystemTime(&time, &mut utc) == 0
            || SystemTimeToTzSpecificLocalTimeEx(null(), &utc, &mut local) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute
    ))
}

pub(super) unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> isize {
    let event = match msg {
        WM_INITDIALOG => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, lp);
            return 1;
        }
        WM_CLOSE => {
            ShowWindow(hwnd, SW_HIDE);
            return 1;
        }
        WM_COMMAND => match ((wp & 0xffff) as i32, (wp >> 16) as u32) {
            (IDCANCEL, _) => {
                ShowWindow(hwnd, SW_HIDE);
                return 1;
            }
            (SEARCH, EN_CHANGE) => Event::SearchHistory,
            (ENTRIES, LBN_SELCHANGE) => Event::SelectHistory,
            (COPY, BN_CLICKED) => Event::CopyHistory,
            _ => return 0,
        },
        _ => return 0,
    };
    queue(hwnd, event)
}
