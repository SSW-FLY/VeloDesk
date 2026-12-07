use velodesk_protocol::InputEvent;

/// Modifier bitmask shared across VeloDesk protocol `InputEvent::Key`.
pub mod mods {
    pub const SHIFT: u8 = 1 << 0;
    pub const CTRL: u8 = 1 << 1;
    pub const ALT: u8 = 1 << 2;
    pub const META: u8 = 1 << 3; // Command on macOS, Win on Windows
}

/// Platform identifier used for intelligent Mac <-> Windows shortcut translation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformOs {
    MacOs,
    Windows,
}

impl PlatformOs {
    pub fn current() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(not(target_os = "macos"))]
        {
            Self::Windows
        }
    }
}

/// User-selectable shortcut mapping policy when controlling across macOS <-> Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeymapMode {
    /// Smart office mode: maps Cmd+C/V/A/Z/X/S/F/W/T on Mac <-> Ctrl+... on Windows automatically.
    SmartCrossOs,
    /// Sends physical scancodes and modifiers untouched.
    RawPassthrough,
}

/// Translates input events from Viewer OS semantics into Host OS semantics.
pub struct CrossOsMapper {
    pub viewer_os: PlatformOs,
    pub host_os: PlatformOs,
    pub keymap_mode: KeymapMode,
    /// Reverses vertical scroll direction when crossing between macOS Natural Scroll and Windows.
    pub invert_scroll_cross_os: bool,
}

impl CrossOsMapper {
    pub fn new(viewer_os: PlatformOs, host_os: PlatformOs) -> Self {
        Self {
            viewer_os,
            host_os,
            keymap_mode: KeymapMode::SmartCrossOs,
            invert_scroll_cross_os: viewer_os != host_os,
        }
    }

    pub fn translate(&self, event: InputEvent) -> InputEvent {
        if self.viewer_os == self.host_os {
            return event;
        }
        match event {
            InputEvent::MouseWheel { dx, dy, smooth } => {
                let adj_dy = if self.invert_scroll_cross_os {
                    dy.saturating_neg()
                } else {
                    dy
                };
                InputEvent::MouseWheel {
                    dx,
                    dy: adj_dy,
                    smooth,
                }
            }
            InputEvent::Key {
                scancode,
                pressed,
                modifiers,
            } if self.keymap_mode == KeymapMode::SmartCrossOs => {
                // Swap CTRL <-> META (Cmd) for seamless copy/paste/undo/save muscle memory!
                let mut mapped_mods = modifiers & !(mods::CTRL | mods::META);
                if (modifiers & mods::META) != 0 {
                    mapped_mods |= mods::CTRL;
                }
                if (modifiers & mods::CTRL) != 0 {
                    mapped_mods |= mods::META;
                }
                // Also swap standalone Left/Right Control (0xE0/0xE4) <-> Left/Right GUI (0xE3/0xE7) USB HID codes.
                let mapped_code = match scancode {
                    0xE3 => 0xE0, // Left Cmd <-> Left Ctrl
                    0xE7 => 0xE4, // Right Cmd <-> Right Ctrl
                    0xE0 => 0xE3,
                    0xE4 => 0xE7,
                    other => other,
                };
                InputEvent::Key {
                    scancode: mapped_code,
                    pressed,
                    modifiers: mapped_mods,
                }
            }
            other => other,
        }
    }
}

/// Converts USB HID usage ID (0x04..0xE7) to macOS Carbon/CGKeyCode.
pub fn hid_to_macos_keycode(hid: u32) -> Option<u16> {
    let code = match hid {
        0x04 => 0x00, // A
        0x05 => 0x0B, // B
        0x06 => 0x08, // C
        0x07 => 0x02, // D
        0x08 => 0x0E, // E
        0x09 => 0x03, // F
        0x0A => 0x05, // G
        0x0B => 0x04, // H
        0x0C => 0x22, // I
        0x0D => 0x26, // J
        0x0E => 0x28, // K
        0x0F => 0x25, // L
        0x10 => 0x2E, // M
        0x11 => 0x2D, // N
        0x12 => 0x1F, // O
        0x13 => 0x23, // P
        0x14 => 0x0C, // Q
        0x15 => 0x0F, // R
        0x16 => 0x01, // S
        0x17 => 0x11, // T
        0x18 => 0x20, // U
        0x19 => 0x09, // V
        0x1A => 0x0D, // W
        0x1B => 0x07, // X
        0x1C => 0x10, // Y
        0x1D => 0x06, // Z
        0x1E => 0x12, // 1
        0x1F => 0x13, // 2
        0x20 => 0x14, // 3
        0x21 => 0x15, // 4
        0x22 => 0x17, // 5
        0x23 => 0x16, // 6
        0x24 => 0x1A, // 7
        0x25 => 0x1C, // 8
        0x26 => 0x19, // 9
        0x27 => 0x1D, // 0
        0x28 => 0x24, // Return
        0x29 => 0x35, // Escape
        0x2A => 0x33, // Backspace
        0x2B => 0x30, // Tab
        0x2C => 0x31, // Space
        0x4F => 0x7C, // Right Arrow
        0x50 => 0x7B, // Left Arrow
        0x51 => 0x7D, // Down Arrow
        0x52 => 0x7E, // Up Arrow
        0xE0 => 0x3B, // Left Control
        0xE1 => 0x38, // Left Shift
        0xE2 => 0x3A, // Left Alt/Option
        0xE3 => 0x37, // Left Command
        0xE4 => 0x3E, // Right Control
        0xE5 => 0x3C, // Right Shift
        0xE6 => 0x3D, // Right Option
        0xE7 => 0x36, // Right Command
        _ => return None,
    };
    Some(code)
}

/// Converts USB HID usage ID to Windows Set-1 hardware scancode.
pub fn hid_to_windows_scancode(hid: u32) -> Option<(u16, bool)> {
    // Returns (scancode, is_extended)
    let res = match hid {
        0x04 => (0x1E, false), // A
        0x05 => (0x30, false), // B
        0x06 => (0x2E, false), // C
        0x07 => (0x20, false), // D
        0x08 => (0x12, false), // E
        0x09 => (0x21, false), // F
        0x0A => (0x22, false), // G
        0x0B => (0x23, false), // H
        0x0C => (0x17, false), // I
        0x0D => (0x24, false), // J
        0x0E => (0x25, false), // K
        0x0F => (0x26, false), // L
        0x10 => (0x32, false), // M
        0x11 => (0x31, false), // N
        0x12 => (0x18, false), // O
        0x13 => (0x19, false), // P
        0x14 => (0x10, false), // Q
        0x15 => (0x13, false), // R
        0x16 => (0x1F, false), // S
        0x17 => (0x14, false), // T
        0x18 => (0x16, false), // U
        0x19 => (0x2F, false), // V
        0x1A => (0x11, false), // W
        0x1B => (0x2D, false), // X
        0x1C => (0x15, false), // Y
        0x1D => (0x2C, false), // Z
        0x1E => (0x02, false), // 1
        0x1F => (0x03, false), // 2
        0x20 => (0x04, false), // 3
        0x21 => (0x05, false), // 4
        0x22 => (0x06, false), // 5
        0x23 => (0x07, false), // 6
        0x24 => (0x08, false), // 7
        0x25 => (0x09, false), // 8
        0x26 => (0x0A, false), // 9
        0x27 => (0x0B, false), // 0
        0x28 => (0x1C, false), // Enter
        0x29 => (0x01, false), // Esc
        0x2A => (0x0E, false), // Backspace
        0x2B => (0x0F, false), // Tab
        0x2C => (0x39, false), // Space
        0x4F => (0x4D, true),  // Right
        0x50 => (0x4B, true),  // Left
        0x51 => (0x50, true),  // Down
        0x52 => (0x48, true),  // Up
        0xE0 => (0x1D, false), // LCtrl
        0xE1 => (0x2A, false), // LShift
        0xE2 => (0x38, false), // LAlt
        0xE3 => (0x5B, true),  // LWin
        0xE4 => (0x1D, true),  // RCtrl
        0xE5 => (0x36, false), // RShift
        0xE6 => (0x38, true),  // RAlt
        0xE7 => (0x5C, true),  // RWin
        _ => return None,
    };
    Some(res)
}
