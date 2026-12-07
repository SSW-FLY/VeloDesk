use velodesk_protocol::{InputEvent, SpecialAction};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEINPUT,
};

use crate::keymap::hid_to_windows_scancode;
use crate::{InputInjector, Result};

pub fn has_accessibility_permission() -> bool {
    true
}

pub fn request_accessibility_permission() -> bool {
    true
}

pub struct WindowsInputInjector;

impl WindowsInputInjector {
    pub fn new() -> Result<Self> {
        Ok(Self)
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
                scancode, pressed, ..
            } => {
                if let Some((scan, extended)) = hid_to_windows_scancode(scancode) {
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
