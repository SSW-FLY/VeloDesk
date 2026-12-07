use std::ffi::c_void;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::Duration;

use bytes::Bytes;
use velodesk_protocol::DirtyRect;

use crate::{CaptureConfig, CaptureError, CapturedFrame, DisplayInfo, PixelFormat, Result, ScreenCapturer};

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

type VdFrameCallback = extern "C" fn(
    bgra_data: *const u8,
    stride: u32,
    width: u16,
    height: u16,
    timestamp_ms: u64,
    dirty_rects: *const VdDirtyRect,
    dirty_count: u32,
    user_ctx: *mut c_void,
);

extern "C" {
    fn vd_mac_has_screen_permission() -> bool;
    fn vd_mac_request_screen_permission() -> bool;
    fn vd_mac_enumerate_displays(out_list: *mut VdDisplayInfo, max_count: u32) -> u32;
    fn vd_mac_capture_start(
        display_id: u32,
        target_fps: u8,
        show_cursor: bool,
        callback: VdFrameCallback,
        user_ctx: *mut c_void,
    ) -> *mut c_void;
    fn vd_mac_capture_stop(handle: *mut c_void);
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

extern "C" fn on_mac_frame(
    bgra_data: *const u8,
    stride: u32,
    width: u16,
    height: u16,
    timestamp_ms: u64,
    dirty_rects: *const VdDirtyRect,
    dirty_count: u32,
    user_ctx: *mut c_void,
) {
    if bgra_data.is_null() || user_ctx.is_null() {
        return;
    }
    let state = unsafe { &*(user_ctx as *const CallbackState) };
    let row_bytes = (width as usize) * 4;
    let stride_usize = stride as usize;
    let mut packed = Vec::with_capacity(row_bytes * (height as usize));

    unsafe {
        if stride_usize == row_bytes {
            let slice = std::slice::from_raw_parts(bgra_data, row_bytes * (height as usize));
            packed.extend_from_slice(slice);
        } else {
            for y in 0..(height as usize) {
                let row = std::slice::from_raw_parts(bgra_data.add(y * stride_usize), row_bytes);
                packed.extend_from_slice(row);
            }
        }
    }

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
        stride: row_bytes as u32,
        format: PixelFormat::Bgra8,
        timestamp_ms,
        dirty_rects: rects,
        data: Bytes::from(packed),
    };
    // Drop oldest if encoder is busy (never queue-bloat latency).
    let _ = state.tx.try_send(frame);
}

/// Native macOS ScreenCaptureKit high-FPS physical-pixel capturer.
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
        // Capacity 2 guarantees zero frame queue bloat.
        let (tx, rx) = mpsc::sync_channel(2);
        let mut cb_state = Box::new(CallbackState { tx });
        let ctx_ptr = (&mut *cb_state as *mut CallbackState) as *mut c_void;

        let handle = unsafe {
            vd_mac_capture_start(
                cfg.display_id,
                cfg.target_fps,
                cfg.include_cursor,
                on_mac_frame,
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
                // Drain to the freshest frame if another already arrived.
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
}

impl Drop for MacScreenCapturer {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { vd_mac_capture_stop(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}
