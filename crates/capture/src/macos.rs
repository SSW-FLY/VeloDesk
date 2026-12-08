use std::ffi::c_void;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use velodesk_protocol::{CursorUpdate, DirtyRect};

use crate::{
    CaptureConfig, CaptureError, CapturedFrame, DisplayInfo, FrameSurface, PixelFormat, Result,
    ScreenCapturer,
};

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct VdDisplayInfo {
    display_id: u32,
    width: u16,
    height: u16,
    scale_factor: f32,
    is_primary: bool,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct VdDirtyRect {
    x: u16,
    y: u16,
    width: u16,
    height: u16,
}

type VdPixelBufferCallback = extern "C" fn(
    retained_pixel_buffer: *mut c_void,
    fmt_code: u8,
    stride: u32,
    width: u16,
    height: u16,
    timestamp_ms: u64,
    dirty_rects: *const VdDirtyRect,
    dirty_count: u32,
    user_ctx: *mut c_void,
);

type VdCaptureStopCallback = extern "C" fn(user_ctx: *mut c_void);

extern "C" {
    fn vd_mac_pixelbuffer_retain(pb: *mut c_void);
    fn vd_mac_pixelbuffer_release(pb: *mut c_void);
    fn vd_mac_has_screen_permission() -> bool;
    fn vd_mac_request_screen_permission() -> bool;
    fn vd_mac_enumerate_displays(out_list: *mut VdDisplayInfo, max_count: u32) -> u32;
    fn vd_mac_cursor_capture_available() -> bool;
    fn vd_mac_capture_cursor(
        out_rgba: *mut u8,
        rgba_cap: usize,
        out_w: *mut u16,
        out_h: *mut u16,
        out_hx: *mut u16,
        out_hy: *mut u16,
        out_visible: *mut bool,
    ) -> bool;
    fn vd_mac_capture_start(
        display_id: u32,
        target_fps: u8,
        show_cursor: bool,
        pixel_format_mode: u8,
        full_range: bool,
        max_width: u16,
        max_height: u16,
        callback: VdPixelBufferCallback,
        on_stop: VdCaptureStopCallback,
        user_ctx: *mut c_void,
    ) -> *mut c_void;
    fn vd_mac_capture_update_config(
        handle: *mut c_void,
        width: u16,
        height: u16,
        target_fps: u8,
    ) -> bool;
    fn vd_mac_capture_stop(handle: *mut c_void);
}

/// Safe RAII wrapper around a `CFRetain`ed Apple Silicon IOSurface-backed `CVPixelBufferRef`.
/// Enables true 0-copy GPU handoff directly from ScreenCaptureKit into VideoToolbox!
#[derive(Debug)]
pub struct MacPixelBuffer {
    ptr: *mut c_void,
}

unsafe impl Send for MacPixelBuffer {}
unsafe impl Sync for MacPixelBuffer {}

impl MacPixelBuffer {
    /// Takes ownership of an already-`CFRetain`ed `CVPixelBufferRef`.
    ///
    /// # Safety
    /// `ptr` must be a valid retained `CVPixelBufferRef`.
    pub unsafe fn from_retained(ptr: *mut c_void) -> Self {
        Self { ptr }
    }

    /// Returns the raw `CVPixelBufferRef` pointer for FFI handoff (borrowed; lifetime tied to `&self`).
    pub fn as_ptr(&self) -> *mut c_void {
        self.ptr
    }
}

impl Clone for MacPixelBuffer {
    fn clone(&self) -> Self {
        unsafe { vd_mac_pixelbuffer_retain(self.ptr) };
        Self { ptr: self.ptr }
    }
}

impl Drop for MacPixelBuffer {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { vd_mac_pixelbuffer_release(self.ptr) };
            self.ptr = std::ptr::null_mut();
        }
    }
}

pub fn has_screen_permission() -> bool {
    unsafe { vd_mac_has_screen_permission() }
}

pub fn request_screen_permission() -> bool {
    unsafe { vd_mac_request_screen_permission() }
}

pub fn enumerate_displays() -> Vec<DisplayInfo> {
    let mut raw = [VdDisplayInfo::default(); 16];
    let n = unsafe { vd_mac_enumerate_displays(raw.as_mut_ptr(), raw.len() as u32) } as usize;
    raw[..n]
        .iter()
        .map(|d| DisplayInfo {
            id: d.display_id,
            width: d.width,
            height: d.height,
            scale_factor: d.scale_factor,
            is_primary: d.is_primary,
        })
        .collect()
}

pub fn cursor_capture_available() -> bool {
    unsafe { vd_mac_cursor_capture_available() }
}

/// 1-slot latest-frame mailbox: a slow encode drops the *stale* IOSurface outside the mutex and
/// keeps the newest captured frame, eliminating capture-side queueing latency.
struct CaptureMailboxInner {
    latest: Option<CapturedFrame>,
    stopped: bool,
}

struct CaptureMailbox {
    inner: Mutex<CaptureMailboxInner>,
    cv: Condvar,
}

impl CaptureMailbox {
    fn new() -> Self {
        Self {
            inner: Mutex::new(CaptureMailboxInner {
                latest: None,
                stopped: false,
            }),
            cv: Condvar::new(),
        }
    }

    fn publish(&self, frame: CapturedFrame) {
        let displaced = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.latest.replace(frame)
        };
        // Release any overwritten CVPixelBufferRef outside the mutex so SCK callback never blocks.
        drop(displaced);
        self.cv.notify_one();
    }

    fn mark_stopped(&self) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.stopped = true;
        }
        self.cv.notify_all();
    }

    fn recv_timeout(&self, timeout: Duration) -> Result<Option<CapturedFrame>> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(frame) = guard.latest.take() {
            return Ok(Some(frame));
        }
        if guard.stopped {
            return Err(CaptureError::DesktopSwitched);
        }
        if timeout.is_zero() {
            return Ok(None);
        }
        let deadline = Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Ok(None);
            }
            let (next_guard, wait_res) = self
                .cv
                .wait_timeout(guard, rem)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
            if let Some(frame) = guard.latest.take() {
                return Ok(Some(frame));
            }
            if guard.stopped {
                return Err(CaptureError::DesktopSwitched);
            }
            if wait_res.timed_out() {
                return Ok(None);
            }
        }
    }
}

struct CallbackState {
    mailbox: Arc<CaptureMailbox>,
}

extern "C" fn on_mac_stream_stopped(user_ctx: *mut c_void) {
    if user_ctx.is_null() {
        return;
    }
    let state = unsafe { &*(user_ctx as *const CallbackState) };
    state.mailbox.mark_stopped();
}

extern "C" fn on_mac_pixelbuffer(
    retained_pixel_buffer: *mut c_void,
    fmt_code: u8,
    stride: u32,
    width: u16,
    height: u16,
    timestamp_ms: u64,
    dirty_rects: *const VdDirtyRect,
    dirty_count: u32,
    user_ctx: *mut c_void,
) {
    if retained_pixel_buffer.is_null() {
        return;
    }
    // Always wrap immediately in RAII so even early returns release cleanly!
    let pb = unsafe { MacPixelBuffer::from_retained(retained_pixel_buffer) };
    if user_ctx.is_null() {
        return;
    }
    let state = unsafe { &*(user_ctx as *const CallbackState) };

    let mut rects = Vec::with_capacity(dirty_count as usize);
    if !dirty_rects.is_null() && dirty_count > 0 {
        let slice = unsafe { std::slice::from_raw_parts(dirty_rects, dirty_count as usize) };
        for r in slice {
            rects.push(DirtyRect {
                x: r.x,
                y: r.y,
                width: r.width,
                height: r.height,
            });
        }
    }

    let frame = CapturedFrame {
        width,
        height,
        stride,
        format: match fmt_code {
            2 => PixelFormat::P010,
            1 => PixelFormat::Nv12,
            _ => PixelFormat::Bgra8,
        },
        timestamp_ms,
        dirty_rects: rects,
        cursor: None,
        surface: FrameSurface::MacPixelBuffer(pb),
        data: Bytes::new(), // Zero CPU bytes copied!
    };
    state.mailbox.publish(frame);
}

/// Native Apple Silicon ScreenCaptureKit zero-copy IOSurface NV12/P010/BGRA capturer (up to 120fps).
pub struct MacScreenCapturer {
    handle: *mut c_void,
    mailbox: Arc<CaptureMailbox>,
    _cb_state: Box<CallbackState>,
    extract_cursor: bool,
    cursor_rgba_buf: Vec<u8>,
    last_cursor_hash: Option<u64>,
    last_cursor_visible: Option<bool>,
    last_cursor_poll: Instant,
}

unsafe impl Send for MacScreenCapturer {}

impl MacScreenCapturer {
    pub fn start(cfg: CaptureConfig) -> Result<Self> {
        if !has_screen_permission() {
            return Err(CaptureError::PermissionDenied(
                "macOS Screen Recording permission not granted; enable VeloDesk in System Settings -> Privacy & Security -> Screen Recording",
            ));
        }
        let mailbox = Arc::new(CaptureMailbox::new());
        let mut cb_state = Box::new(CallbackState {
            mailbox: mailbox.clone(),
        });
        let ctx_ptr = (&mut *cb_state as *mut CallbackState) as *mut c_void;

        let pixel_format_mode: u8 = match cfg.preferred_format {
            PixelFormat::Bgra8 => 0,
            PixelFormat::Nv12 => 1,
            PixelFormat::P010 => 2,
        };
        let handle = unsafe {
            vd_mac_capture_start(
                cfg.display_id,
                cfg.target_fps,
                cfg.include_cursor,
                pixel_format_mode,
                cfg.full_range,
                cfg.max_width,
                cfg.max_height,
                on_mac_pixelbuffer,
                on_mac_stream_stopped,
                ctx_ptr,
            )
        };
        if handle.is_null() {
            return Err(CaptureError::Backend(
                "ScreenCaptureKit failed to start SCStream".into(),
            ));
        }
        Ok(Self {
            handle,
            mailbox,
            _cb_state: cb_state,
            extract_cursor: !cfg.include_cursor && cursor_capture_available(),
            cursor_rgba_buf: vec![0u8; 128 * 128 * 4],
            last_cursor_hash: None,
            last_cursor_visible: None,
            last_cursor_poll: Instant::now() - Duration::from_secs(1),
        })
    }

    fn poll_cursor_update(&mut self) -> Option<CursorUpdate> {
        if !self.extract_cursor || self.last_cursor_poll.elapsed() < Duration::from_millis(33) {
            return None;
        }
        self.last_cursor_poll = Instant::now();
        let mut w = 0u16;
        let mut h = 0u16;
        let mut hx = 0u16;
        let mut hy = 0u16;
        let mut visible = true;
        let ok = unsafe {
            vd_mac_capture_cursor(
                self.cursor_rgba_buf.as_mut_ptr(),
                self.cursor_rgba_buf.len(),
                &mut w,
                &mut h,
                &mut hx,
                &mut hy,
                &mut visible,
            )
        };
        if !ok {
            return None;
        }
        if !visible {
            if self.last_cursor_visible == Some(false) {
                return None;
            }
            self.last_cursor_visible = Some(false);
            return Some(CursorUpdate {
                hash: self.last_cursor_hash.unwrap_or(0),
                visible: false,
                image: None,
            });
        }
        let len = (w as usize) * (h as usize) * 4;
        if len == 0 || len > self.cursor_rgba_buf.len() {
            return None;
        }
        let rgba = &self.cursor_rgba_buf[..len];
        let mut h64 = 0xcbf2_9ce4_8422_2325u64;
        for b in [
            (w >> 8) as u8,
            w as u8,
            (h >> 8) as u8,
            h as u8,
            (hx >> 8) as u8,
            hx as u8,
            (hy >> 8) as u8,
            hy as u8,
        ]
        .into_iter()
        .chain(rgba.iter().copied())
        {
            h64 ^= b as u64;
            h64 = h64.wrapping_mul(0x0000_0100_0000_01b3);
        }
        if self.last_cursor_visible == Some(true) && self.last_cursor_hash == Some(h64) {
            return None;
        }
        let update = CursorUpdate::from_rgba(w, h, hx, hy, rgba).ok()?;
        self.last_cursor_visible = Some(true);
        self.last_cursor_hash = Some(h64);
        Some(update)
    }
}

impl ScreenCapturer for MacScreenCapturer {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>> {
        let mut frame_opt = self.mailbox.recv_timeout(timeout)?;
        if let Some(frame) = frame_opt.as_mut() {
            if frame.cursor.is_none() {
                frame.cursor = self.poll_cursor_update();
            }
        }
        Ok(frame_opt)
    }

    fn update_output(&mut self, width: u16, height: u16, target_fps: u8) -> Result<()> {
        if self.handle.is_null() {
            return Ok(());
        }
        let ok = unsafe { vd_mac_capture_update_config(self.handle, width, height, target_fps) };
        if !ok {
            return Err(CaptureError::Backend(
                "SCStream updateConfiguration failed".into(),
            ));
        }
        Ok(())
    }
}

impl Drop for MacScreenCapturer {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { vd_mac_capture_stop(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_frame(ts: u64) -> CapturedFrame {
        CapturedFrame {
            width: 64,
            height: 64,
            stride: 256,
            format: PixelFormat::Bgra8,
            timestamp_ms: ts,
            dirty_rects: vec![],
            cursor: None,
            surface: FrameSurface::CpuBgra(Bytes::new()),
            data: Bytes::new(),
        }
    }

    #[test]
    fn capture_mailbox_overwrites_stale_frame_and_reports_stream_stop() {
        let mb = CaptureMailbox::new();
        mb.publish(dummy_frame(1));
        mb.publish(dummy_frame(2));
        mb.publish(dummy_frame(3));

        // Latest frame always wins; frames 1 and 2 were discarded without blocking.
        let f = mb.recv_timeout(Duration::from_millis(5)).unwrap().unwrap();
        assert_eq!(f.timestamp_ms, 3);
        assert!(mb.recv_timeout(Duration::ZERO).unwrap().is_none());

        // Stream stop callback wakes consumer with DesktopSwitched for automatic recovery.
        mb.mark_stopped();
        assert!(matches!(
            mb.recv_timeout(Duration::from_millis(5)),
            Err(CaptureError::DesktopSwitched)
        ));
    }

    #[test]
    fn mac_cursor_capture_is_safe_when_headless() {
        let mut buf = vec![0u8; 128 * 128 * 4];
        let (mut w, mut h, mut hx, mut hy, mut vis) = (0u16, 0u16, 0u16, 0u16, true);
        // Must never crash when called outside an NSApplication runloop.
        let _ = unsafe {
            vd_mac_capture_cursor(
                buf.as_mut_ptr(),
                buf.len(),
                &mut w,
                &mut h,
                &mut hx,
                &mut hy,
                &mut vis,
            )
        };
    }
}
