use velodesk_protocol::{InputEvent, SpecialAction};

use crate::keymap::hid_to_macos_keycode;
use crate::{InputError, InputInjector, Result};

extern "C" {
    fn vd_mac_has_accessibility_permission() -> bool;
    fn vd_mac_request_accessibility_permission() -> bool;
    fn vd_mac_mouse_move_abs(x_norm: u16, y_norm: u16);
    fn vd_mac_mouse_move_rel(dx: i16, dy: i16);
    fn vd_mac_mouse_button(button: u8, pressed: bool);
    fn vd_mac_mouse_wheel(dx: i16, dy: i16, smooth: bool);
    fn vd_mac_key_event(mac_keycode: u16, pressed: bool, modifiers: u8);
    fn vd_mac_release_modifiers();
    fn vd_mac_clipboard_change_count() -> i64;
    fn vd_mac_clipboard_get_text(out_len: *mut usize) -> *mut u8;
    fn vd_mac_clipboard_free(ptr: *mut u8);
    fn vd_mac_clipboard_set_text(utf8: *const u8, len: usize) -> bool;
}

pub fn clipboard_sequence_number() -> u64 {
    unsafe { vd_mac_clipboard_change_count() as u64 }
}

pub fn clipboard_get_text() -> Option<String> {
    let mut len: usize = 0;
    let ptr = unsafe { vd_mac_clipboard_get_text(&mut len) };
    if ptr.is_null() || len == 0 {
        if !ptr.is_null() {
            unsafe { vd_mac_clipboard_free(ptr) };
        }
        return None;
    }
    let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
    let text = String::from_utf8_lossy(slice).into_owned();
    unsafe { vd_mac_clipboard_free(ptr) };
    Some(text)
}

pub fn clipboard_set_text(text: &str) -> bool {
    let bytes = text.as_bytes();
    unsafe { vd_mac_clipboard_set_text(bytes.as_ptr(), bytes.len()) }
}

pub fn has_accessibility_permission() -> bool {
    unsafe { vd_mac_has_accessibility_permission() }
}

pub fn request_accessibility_permission() -> bool {
    unsafe { vd_mac_request_accessibility_permission() }
}

pub struct MacInputInjector;

impl MacInputInjector {
    pub fn new() -> Result<Self> {
        if !has_accessibility_permission() {
            return Err(InputError::PermissionDenied(
                "macOS Accessibility permission required in System Settings -> Privacy & Security -> Accessibility",
            ));
        }
        Ok(Self)
    }
}

impl Drop for MacInputInjector {
    fn drop(&mut self) {
        unsafe {
            vd_mac_release_modifiers();
        }
    }
}

impl InputInjector for MacInputInjector {
    fn inject(&mut self, event: InputEvent) -> Result<()> {
        unsafe {
            match event {
                InputEvent::MouseMoveAbs { x_norm, y_norm, .. } => {
                    vd_mac_mouse_move_abs(x_norm, y_norm);
                }
                InputEvent::MouseMoveRel { dx, dy } => {
                    vd_mac_mouse_move_rel(dx, dy);
                }
                InputEvent::MouseButton { button, pressed } => {
                    vd_mac_mouse_button(button, pressed);
                }
                InputEvent::MouseWheel { dx, dy, smooth } => {
                    vd_mac_mouse_wheel(dx, dy, smooth);
                }
                InputEvent::Key {
                    scancode,
                    pressed,
                    modifiers,
                } => {
                    if let Some(code) = hid_to_macos_keycode(scancode) {
                        vd_mac_key_event(code, pressed, modifiers);
                    }
                }
                InputEvent::Special { action, .. } => {
                    if action == SpecialAction::LockScreen {
                        // Ctrl+Cmd+Q locks macOS screen cleanly.
                        vd_mac_key_event(0x0C, true, (1 << 1) | (1 << 3));
                        vd_mac_key_event(0x0C, false, (1 << 1) | (1 << 3));
                    }
                }
            }
        }
        Ok(())
    }
}
