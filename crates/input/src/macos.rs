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
