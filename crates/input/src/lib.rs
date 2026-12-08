use thiserror::Error;
use velodesk_protocol::InputEvent;

pub mod clipboard;
pub mod keymap;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "windows")]
pub mod windows;

pub use clipboard::{
    hash_clipboard_text, normalize_line_endings, to_windows_crlf, ClipboardBackend, ClipboardSync,
    NativeClipboard, MAX_SYNC_TEXT_BYTES,
};
pub use keymap::{CrossOsMapper, KeymapMode, PlatformOs};

#[derive(Debug, Error)]
pub enum InputError {
    #[error("input injection permission denied: {0}")]
    PermissionDenied(&'static str),

    #[error("input backend error: {0}")]
    Backend(String),
}

pub type Result<T> = std::result::Result<T, InputError>;

pub trait InputInjector: Send {
    fn inject(&mut self, event: InputEvent) -> Result<()>;
}

pub fn has_accessibility_permission() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::has_accessibility_permission()
    }
    #[cfg(target_os = "windows")]
    {
        windows::has_accessibility_permission()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        true
    }
}

pub fn request_accessibility_permission() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::request_accessibility_permission()
    }
    #[cfg(target_os = "windows")]
    {
        windows::request_accessibility_permission()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        true
    }
}

pub fn create_native_injector() -> Result<Box<dyn InputInjector>> {
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(macos::MacInputInjector::new()?))
    }
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(windows::WindowsInputInjector::new()?))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Ok(Box::new(NoopInjector))
    }
}

/// No-op injector for headless benchmarks & unit tests.
pub struct NoopInjector;

impl InputInjector for NoopInjector {
    fn inject(&mut self, _event: InputEvent) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::mods;

    #[test]
    fn mac_to_windows_smart_copy_shortcut_and_scroll_inversion() {
        let mapper = CrossOsMapper::new(PlatformOs::MacOs, PlatformOs::Windows);
        // Cmd+C on macOS -> Ctrl+C on Windows
        let cmd_c = InputEvent::Key {
            scancode: 0x06, // HID 'C'
            pressed: true,
            modifiers: mods::META,
        };
        assert_eq!(
            mapper.translate(cmd_c),
            InputEvent::Key {
                scancode: 0x06,
                pressed: true,
                modifiers: mods::CTRL,
            }
        );

        let wheel = InputEvent::MouseWheel {
            dx: 0,
            dy: 12,
            smooth: true,
        };
        assert_eq!(
            mapper.translate(wheel),
            InputEvent::MouseWheel {
                dx: 0,
                dy: -12,
                smooth: true,
            }
        );
    }
}
