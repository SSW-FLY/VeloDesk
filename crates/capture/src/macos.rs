use std::ffi::c_void;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::Duration;

use bytes::Bytes;
use velodesk_protocol::DirtyRect;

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

extern "C" {
    fn vd_mac_pixelbuffer_retain(pb: *mut c_void);
    fn vd_mac_pixelbuffer_release(pb: *mut c_void);
    fn vd_mac_has_screen_permission() -> bool;
    fn vd_mac_request_screen_permission() -> bool;
    fn vd_mac_enumerate_displays(out_list: *mut VdDisplayInfo, max_count: u32) -> u32;
    fn vd_mac_capture_start(
        display_id: u32,
        target_fps: u8,
        show_cursor: bool,
        pixel_format_mode: u8,
        max_width: u16,
        max_height: u16,
        callback: VdPixelBufferCallback,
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

struct CallbackState {
    tx: SyncSender<CapturedFrame>,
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
    // Always wrap immediately in RAII so even early returns or channel full drops release cleanly!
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
    let _ = state.tx.try_send(frame);
}

/// Native Apple Silicon ScreenCaptureKit zero-copy IOSurface NV12/BGRA capturer (up to 120fps).
pub struct MacScreenCapturer {
    handle: *mut c_void,
    rx: Receiver<CapturedFrame>,
    _cb_state: Box<CallbackState>,
}

unsafe impl Send for MacScreenCapturer {}

impl MacScreenCapturer {
    pub fn start(cfg: CaptureConfig) -> Result<Self> {
        if !has_screen_permission() {
            return Err(CaptureError::PermissionDenied(
                "macOS Screen Recording permission not granted; enable VeloDesk in System Settings -> Privacy & Security -> Screen Recording",
            ));
        }
        // Capacity 2 guarantees zero frame queue bloat while keeping latest IOSurface live.
        let (tx, rx) = mpsc::sync_channel(2);
        let mut cb_state = Box::new(CallbackState { tx });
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
                cfg.max_width,
                cfg.max_height,
                on_mac_pixelbuffer,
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
            rx,
            _cb_state: cb_state,
        })
    }
}

impl ScreenCapturer for MacScreenCapturer {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>> {
        match self.rx.recv_timeout(timeout) {
            Ok(mut frame) => {
                while let Ok(newer) = self.rx.try_recv() {
                    frame = newer;
                }
                Ok(Some(frame))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(CaptureError::Backend("ScreenCaptureKit stream closed".into()))
            }
        }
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
