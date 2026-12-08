use std::collections::HashSet;
use std::time::Duration;

use velodesk_protocol::{InputEvent, SpecialAction};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEINPUT,
};

use crate::clipboard::to_windows_crlf;
use crate::keymap::{hid_to_windows_scancode, mods};
use crate::{InputInjector, Result};

const CF_UNICODETEXT: u32 = 13;

struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

fn open_clipboard_with_retry() -> Option<ClipboardGuard> {
    for attempt in 0..6 {
        if unsafe { OpenClipboard(HWND(std::ptr::null_mut())) }.is_ok() {
            return Some(ClipboardGuard);
        }
        if attempt < 5 {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    None
}

pub fn clipboard_sequence_number() -> u64 {
    unsafe { GetClipboardSequenceNumber() as u64 }
}

pub fn clipboard_get_text() -> Option<String> {
    if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) }.is_err() {
        return None;
    }
    let _guard = open_clipboard_with_retry()?;
    let handle = unsafe { GetClipboardData(CF_UNICODETEXT) }.ok()?;
    if handle.0.is_null() {
        return None;
    }
    let hglobal = HGLOBAL(handle.0);
    let byte_size = unsafe { GlobalSize(hglobal) };
    if byte_size < 2 {
        return None;
    }
    let ptr = unsafe { GlobalLock(hglobal) } as *const u16;
    if ptr.is_null() {
        return None;
    }
    let max_units = byte_size / 2;
    let slice = unsafe { std::slice::from_raw_parts(ptr, max_units) };
    let len = slice.iter().position(|&c| c == 0).unwrap_or(max_units);
    let text = String::from_utf16_lossy(&slice[..len]);
    unsafe {
        let _ = GlobalUnlock(hglobal);
    }
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

pub fn clipboard_set_text(text: &str) -> bool {
    let crlf = to_windows_crlf(text);
    let mut wide: Vec<u16> = crlf.encode_utf16().collect();
    wide.push(0);
    let bytes = wide.len() * std::mem::size_of::<u16>();

    let Some(_guard) = open_clipboard_with_retry() else {
        return false;
    };
    if unsafe { EmptyClipboard() }.is_err() {
        return false;
    }
    let Ok(hmem) = (unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) }) else {
        return false;
    };
    let ptr = unsafe { GlobalLock(hmem) } as *mut u16;
    if ptr.is_null() {
        unsafe {
            let _ = GlobalFree(hmem);
        }
        return false;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
        let _ = GlobalUnlock(hmem);
    }
    match unsafe { SetClipboardData(CF_UNICODETEXT, HANDLE(hmem.0)) } {
        Ok(_) => true, // OS owns hmem on success
        Err(_) => {
            unsafe {
                let _ = GlobalFree(hmem);
            }
            false
        }
    }
}

pub fn has_accessibility_permission() -> bool {
    true
}

pub fn request_accessibility_permission() -> bool {
    true
}

pub struct WindowsInputInjector {
    /// Tracks modifier keys currently held (`0xE0..=0xE7` -> index `0..8`).
    pressed_mods: [bool; 8],
    /// Tracks non-modifier HID keys currently held so `Drop` leaves zero stuck keys.
    pressed_keys: HashSet<u32>,
}

impl WindowsInputInjector {
    pub fn new() -> Result<Self> {
        Ok(Self {
            pressed_mods: [false; 8],
            pressed_keys: HashSet::new(),
        })
    }

    fn send_mouse(mi: MOUSEINPUT) {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 { mi },
        };
        unsafe {
            SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        }
    }

    fn send_key(ki: KEYBDINPUT) {
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 { ki },
        };
        unsafe {
            SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        }
    }

    fn send_hid_raw(hid: u32, pressed: bool) {
        if let Some((scan, extended)) = hid_to_windows_scancode(hid) {
            let mut flags = KEYEVENTF_SCANCODE;
            if extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if !pressed {
                flags |= KEYEVENTF_KEYUP;
            }
            Self::send_key(KEYBDINPUT {
                wVk: Default::default(),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            });
        }
    }

    fn mod_index(hid: u32) -> Option<usize> {
        if (0xE0..=0xE7).contains(&hid) {
            Some((hid - 0xE0) as usize)
        } else {
            None
        }
    }

    /// Reconciles Windows physical modifier state with the incoming `modifiers` bitmask so
    /// shortcuts like Ctrl+C / Ctrl+V still succeed even if a prior modifier UDP packet was dropped.
    fn sync_modifiers(&mut self, modifiers: u8) {
        const PAIRS: [(u8, usize, usize, u32, u32); 4] = [
            (mods::CTRL, 0, 4, 0xE0, 0xE4),
            (mods::SHIFT, 1, 5, 0xE1, 0xE5),
            (mods::ALT, 2, 6, 0xE2, 0xE6),
            (mods::META, 3, 7, 0xE3, 0xE7),
        ];
        for (bit, l_idx, r_idx, l_hid, r_hid) in PAIRS {
            let want = (modifiers & bit) != 0;
            let have = self.pressed_mods[l_idx] || self.pressed_mods[r_idx];
            if want && !have {
                Self::send_hid_raw(l_hid, true);
                self.pressed_mods[l_idx] = true;
            } else if !want && have {
                if self.pressed_mods[l_idx] {
                    Self::send_hid_raw(l_hid, false);
                    self.pressed_mods[l_idx] = false;
                }
                if self.pressed_mods[r_idx] {
                    Self::send_hid_raw(r_hid, false);
                    self.pressed_mods[r_idx] = false;
                }
            }
        }
    }
}

impl Drop for WindowsInputInjector {
    fn drop(&mut self) {
        for hid in self.pressed_keys.drain() {
            Self::send_hid_raw(hid, false);
        }
        for (i, held) in self.pressed_mods.iter_mut().enumerate() {
            if *held {
                Self::send_hid_raw(0xE0 + i as u32, false);
                *held = false;
            }
        }
    }
}

impl InputInjector for WindowsInputInjector {
    fn inject(&mut self, event: InputEvent) -> Result<()> {
        match event {
            InputEvent::MouseMoveAbs { x_norm, y_norm, .. } => {
                Self::send_mouse(MOUSEINPUT {
                    dx: x_norm as i32,
                    dy: y_norm as i32,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    time: 0,
                    dwExtraInfo: 0,
                });
            }
            InputEvent::MouseMoveRel { dx, dy } => {
                Self::send_mouse(MOUSEINPUT {
                    dx: dx as i32,
                    dy: dy as i32,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE,
                    time: 0,
                    dwExtraInfo: 0,
                });
            }
            InputEvent::MouseButton { button, pressed } => {
                let flags = match (button, pressed) {
                    (1, true) => MOUSEEVENTF_LEFTDOWN,
                    (1, false) => MOUSEEVENTF_LEFTUP,
                    (2, true) => MOUSEEVENTF_RIGHTDOWN,
                    (2, false) => MOUSEEVENTF_RIGHTUP,
                    (_, true) => MOUSEEVENTF_MIDDLEDOWN,
                    (_, false) => MOUSEEVENTF_MIDDLEUP,
                };
                Self::send_mouse(MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                });
            }
            InputEvent::MouseWheel { dx, dy, smooth } => {
                // Convert Mac pixel smooth deltas into Windows WHEEL_DELTA (120 units/notch).
                let scale = if smooth { 4 } else { 120 };
                if dy != 0 {
                    Self::send_mouse(MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: (dy as i32 * scale) as u32,
                        dwFlags: MOUSEEVENTF_WHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    });
                }
                if dx != 0 {
                    Self::send_mouse(MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: (dx as i32 * scale) as u32,
                        dwFlags: MOUSEEVENTF_HWHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    });
                }
            }
            InputEvent::Key {
                scancode,
                pressed,
                modifiers,
            } => {
                if let Some(idx) = Self::mod_index(scancode) {
                    if self.pressed_mods[idx] != pressed {
                        self.pressed_mods[idx] = pressed;
                        Self::send_hid_raw(scancode, pressed);
                    }
                } else {
                    if pressed {
                        self.sync_modifiers(modifiers);
                        self.pressed_keys.insert(scancode);
                    } else {
                        self.pressed_keys.remove(&scancode);
                    }
                    Self::send_hid_raw(scancode, pressed);
                }
            }
            InputEvent::Special { action, .. } => {
                if action == SpecialAction::CtrlAltDel {
                    // Under Windows SYSTEM Service, trigger Secure Attention Sequence via sas.dll.
                    tracing::info!("Ctrl+Alt+Del SAS requested on Windows host");
                }
            }
        }
        Ok(())
    }
}
