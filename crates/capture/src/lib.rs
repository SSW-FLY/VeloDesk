use std::time::Duration;

use bytes::Bytes;
use thiserror::Error;
use velodesk_protocol::DirtyRect;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "windows")]
pub mod windows;

#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("screen capture permission denied: {0}")]
    PermissionDenied(&'static str),

    #[error("active desktop switched (e.g. Winlogon lock screen <-> user desktop); reinitialize capturer")]
    DesktopSwitched,

    #[error("capture backend error: {0}")]
    Backend(String),
}

pub type Result<T> = std::result::Result<T, CaptureError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Bgra8,
    Nv12,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayInfo {
    pub id: u32,
    pub width: u16,
    pub height: u16,
    pub scale_factor: f32,
    pub is_primary: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct CaptureConfig {
    pub display_id: u32,
    pub target_fps: u8,
    /// Set `false` to hide OS cursor from captured pixels when hardware cursor separation is active.
    pub include_cursor: bool,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            display_id: 0,
            target_fps: 60,
            include_cursor: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub width: u16,
    pub height: u16,
    pub stride: u32,
    pub format: PixelFormat,
    pub timestamp_ms: u64,
    pub dirty_rects: Vec<DirtyRect>,
    pub data: Bytes,
}

impl CapturedFrame {
    /// Computes the fraction of screen pixels covered by dirty rects (drives VFR 30fps vs 60fps).
    pub fn dirty_area_ratio(&self) -> f32 {
        let total = (self.width as f32) * (self.height as f32);
        if total <= 0.0 {
            return 0.0;
        }
        let dirty: f32 = self
            .dirty_rects
            .iter()
            .map(|r| (r.width as f32) * (r.height as f32))
            .sum();
        (dirty / total).clamp(0.0, 1.0)
    }
}

pub trait ScreenCapturer: Send {
    /// Waits up to `timeout` for the next changed desktop frame.
    /// Returns `Ok(None)` when the screen is completely static (zero-idle!).
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>>;
}

pub fn has_screen_permission() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::has_screen_permission()
    }
    #[cfg(target_os = "windows")]
    {
        windows::has_screen_permission()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        true
    }
}

pub fn request_screen_permission() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::request_screen_permission()
    }
    #[cfg(target_os = "windows")]
    {
        windows::request_screen_permission()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        true
    }
}

pub fn enumerate_displays() -> Vec<DisplayInfo> {
    #[cfg(target_os = "macos")]
    {
        macos::enumerate_displays()
    }
    #[cfg(target_os = "windows")]
    {
        windows::enumerate_displays()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        vec![DisplayInfo {
            id: 0,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
            is_primary: true,
        }]
    }
}

/// Starts the platform-native zero-copy hardware screen capturer.
pub fn start_native_capturer(cfg: CaptureConfig) -> Result<Box<dyn ScreenCapturer>> {
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(macos::MacScreenCapturer::start(cfg)?))
    }
    #[cfg(target_os = "windows")]
    {
        match windows::WindowsDxgiCapturer::start(cfg) {
            Ok(dxgi) => Ok(Box::new(dxgi)),
            Err(e) => {
                tracing::warn!(error = %e, "DXGI Desktop Duplication unavailable; falling back to Win32 GDI BitBlt");
                Ok(Box::new(windows::WindowsGdiCapturer::start()?))
            }
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = cfg;
        Ok(Box::new(SyntheticCapturer::new(1920, 1080)))
    }
}

/// Deterministic animated BGRA test-pattern capturer for headless benchmarks & CI tests.
pub struct SyntheticCapturer {
    width: u16,
    height: u16,
    frame_no: u64,
}

impl SyntheticCapturer {
    pub fn new(width: u16, height: u16) -> Self {
        Self {
            width,
            height,
            frame_no: 0,
        }
    }
}

impl ScreenCapturer for SyntheticCapturer {
    fn next_frame(&mut self, _timeout: Duration) -> Result<Option<CapturedFrame>> {
        let w = self.width as usize;
        let h = self.height as usize;
        let mut buf = vec![0u8; w * h * 4];
        let shift = (self.frame_no * 7) as usize;
        for y in 0..h {
            for x in 0..w {
                let off = (y * w + x) * 4;
                buf[off] = ((x + shift) & 0xFF) as u8; // B
                buf[off + 1] = ((y + shift / 2) & 0xFF) as u8; // G
                buf[off + 2] = (((x ^ y) + shift) & 0xFF) as u8; // R
                buf[off + 3] = 255; // A
            }
        }
        self.frame_no += 1;
        Ok(Some(CapturedFrame {
            width: self.width,
            height: self.height,
            stride: (w * 4) as u32,
            format: PixelFormat::Bgra8,
            timestamp_ms: self.frame_no * 16,
            dirty_rects: vec![DirtyRect {
                x: 0,
                y: 0,
                width: self.width,
                height: self.height,
            }],
            data: Bytes::from(buf),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumerate_displays_returns_valid_geometry() {
        let displays = enumerate_displays();
        // On real macOS desktops at least 1 display exists (in headless CI it may be 0).
        for d in &displays {
            assert!(d.width > 0 && d.height > 0);
            assert!(d.scale_factor >= 1.0);
        }
    }

    #[test]
    fn synthetic_capturer_produces_full_bgra_frame() {
        let mut cap = SyntheticCapturer::new(1280, 720);
        let frame = cap.next_frame(Duration::from_millis(50)).unwrap().unwrap();
        assert_eq!(frame.data.len(), 1280 * 720 * 4);
        assert!((frame.dirty_area_ratio() - 1.0).abs() < 0.001);
    }
}
