use std::ffi::c_void;
use std::sync::Mutex;

use velodesk_codec::{DecodedFrame, DecodedPixelFormat, DecodedSurface};
use velodesk_protocol::{CursorUpdate, InputEvent};

use crate::{HudHitRect, InputCallback, RendererError, Result};

type VdMacInputCallback = extern "C" fn(
    kind: u32,
    a: u32,
    b: u32,
    c: i32,
    flags: u8,
    ctx: *mut c_void,
);

extern "C" {
    fn vd_metal_renderer_create(ns_view: *mut c_void) -> *mut c_void;
    fn vd_metal_renderer_set_active(raw: *mut c_void, active: bool);
    fn vd_metal_renderer_set_cas(raw: *mut c_void, sharpness: f32);
    fn vd_metal_renderer_set_vsync(raw: *mut c_void, smooth: bool);
    fn vd_metal_renderer_set_hud_rect(
        raw: *mut c_void,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        visible: bool,
    );
    fn vd_metal_renderer_set_input_cb(
        raw: *mut c_void,
        cb: Option<VdMacInputCallback>,
        ctx: *mut c_void,
    );
    fn vd_metal_renderer_present_pixelbuffer(
        raw: *mut c_void,
        raw_pb: *mut c_void,
        w: u16,
        h: u16,
        full_range: bool,
    ) -> bool;
    fn vd_metal_renderer_present_cpu(
        raw: *mut c_void,
        pixels: *const u8,
        len: usize,
        w: u16,
        h: u16,
        is_nv12: bool,
        full_range: bool,
    ) -> bool;
    fn vd_metal_renderer_apply_cursor(
        raw: *mut c_void,
        shape_id: u64,
        visible: bool,
        w: u16,
        h: u16,
        hx: u16,
        hy: u16,
        rgba: *const u8,
        rgba_len: usize,
    );
    fn vd_metal_renderer_reset_cursor(raw: *mut c_void);
    fn vd_metal_renderer_destroy(raw: *mut c_void);
    pub fn vd_metal_benchmark_offscreen_4k(
        raw_pb: *mut c_void,
        iterations: u32,
        out_avg_ms: *mut f64,
    ) -> bool;
    pub fn vd_metal_benchmark_offscreen_scaled(
        raw_pb: *mut c_void,
        dst_w: u16,
        dst_h: u16,
        iterations: u32,
        out_avg_ms: *mut f64,
    ) -> bool;
    pub fn vd_metal_test_render_sample_rgba(
        raw_pb: *mut c_void,
        full_range: bool,
        out_rgba: *mut u8,
    ) -> bool;
}

struct InputBridge {
    cb: Mutex<Option<InputCallback>>,
}

extern "C" fn mac_input_trampoline(
    kind: u32,
    a: u32,
    b: u32,
    c: i32,
    flags: u8,
    ctx: *mut c_void,
) {
    if ctx.is_null() {
        return;
    }
    let bridge = unsafe { &*(ctx as *const InputBridge) };
    let cb_opt = bridge.cb.lock().ok().and_then(|g| g.clone());
    let Some(cb) = cb_opt else {
        return;
    };

    let ev = match kind {
        1 => InputEvent::MouseMoveAbs {
            display_id: 0,
            x_norm: a.min(65535) as u16,
            y_norm: b.min(65535) as u16,
        },
        2 => InputEvent::MouseButton {
            button: a as u8,
            pressed: b != 0,
        },
        3 => InputEvent::MouseWheel {
            dx: (a as i32).clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            dy: (b as i32).clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            smooth: c != 0,
        },
        4 => InputEvent::Key {
            scancode: a,
            pressed: b != 0,
            modifiers: flags,
        },
        _ => return,
    };
    cb(ev);
}

pub struct MacMetalRenderer {
    handle: *mut c_void,
    input_bridge: *mut InputBridge,
}

unsafe impl Send for MacMetalRenderer {}
unsafe impl Sync for MacMetalRenderer {}

impl MacMetalRenderer {
    /// # Safety
    /// `ns_view` must be a valid `NSView*` that outlives the renderer.
    pub unsafe fn attach(ns_view: *mut c_void) -> Result<Self> {
        let handle = unsafe { vd_metal_renderer_create(ns_view) };
        if handle.is_null() {
            return Err(RendererError::Init(
                "failed to initialize macOS CAMetalLayer zero-copy renderer".into(),
            ));
        }
        let bridge = Box::into_raw(Box::new(InputBridge {
            cb: Mutex::new(None),
        }));
        unsafe {
            vd_metal_renderer_set_input_cb(
                handle,
                Some(mac_input_trampoline),
                bridge as *mut c_void,
            );
        }
        tracing::info!("macOS Metal CAMetalLayer + CVMetalTextureCache + CAS zero-copy renderer ready");
        Ok(Self {
            handle,
            input_bridge: bridge,
        })
    }

    pub fn renderer_name(&self) -> &'static str {
        "Metal 0-Copy + CAS"
    }

    pub fn set_active(&self, active: bool) {
        unsafe { vd_metal_renderer_set_active(self.handle, active) };
    }

    pub fn set_cas_sharpness(&self, sharpness: f32) {
        unsafe { vd_metal_renderer_set_cas(self.handle, sharpness.clamp(0.0, 1.0)) };
    }

    pub fn set_vsync_smooth(&self, smooth: bool) {
        unsafe { vd_metal_renderer_set_vsync(self.handle, smooth) };
    }

    pub fn set_hud_rect(&self, rect: HudHitRect) {
        unsafe {
            vd_metal_renderer_set_hud_rect(
                self.handle,
                rect.x,
                rect.y,
                rect.width,
                rect.height,
                rect.visible,
            );
        }
    }

    pub fn set_input_callback(&self, cb: Option<InputCallback>) {
        if !self.input_bridge.is_null() {
            let bridge = unsafe { &*self.input_bridge };
            if let Ok(mut guard) = bridge.cb.lock() {
                *guard = cb;
            }
        }
    }

    pub fn present(&mut self, frame: &DecodedFrame) -> Result<()> {
        let ok = match &frame.surface {
            DecodedSurface::MacPixelBuffer(pb) => unsafe {
                vd_metal_renderer_present_pixelbuffer(
                    self.handle,
                    pb.as_ptr(),
                    frame.width,
                    frame.height,
                    frame.full_range,
                )
            },
            DecodedSurface::Cpu(bytes) => unsafe {
                vd_metal_renderer_present_cpu(
                    self.handle,
                    bytes.as_ptr(),
                    bytes.len(),
                    frame.width,
                    frame.height,
                    frame.format == DecodedPixelFormat::Nv12,
                    frame.full_range,
                )
            },
        };
        if ok {
            Ok(())
        } else {
            Err(RendererError::Render("Metal present skipped/failed".into()))
        }
    }

    pub fn apply_cursor(&self, cursor: &CursorUpdate) {
        let decompressed = cursor.decompress_rgba().ok().flatten();
        let (w, h, hx, hy) = cursor
            .image
            .as_ref()
            .map(|i| (i.width, i.height, i.hotspot_x, i.hotspot_y))
            .unwrap_or((0, 0, 0, 0));
        let (ptr, len) = if let Some(rgba) = &decompressed {
            (rgba.as_ptr(), rgba.len())
        } else {
            (std::ptr::null(), 0)
        };
        unsafe {
            vd_metal_renderer_apply_cursor(
                self.handle,
                cursor.hash,
                cursor.visible,
                w,
                h,
                hx,
                hy,
                ptr,
                len,
            );
        }
    }

    pub fn reset_cursor(&self) {
        unsafe { vd_metal_renderer_reset_cursor(self.handle) };
    }
}

impl Drop for MacMetalRenderer {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                vd_metal_renderer_set_input_cb(self.handle, None, std::ptr::null_mut());
                vd_metal_renderer_destroy(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
        if !self.input_bridge.is_null() {
            unsafe {
                drop(Box::from_raw(self.input_bridge));
            }
            self.input_bridge = std::ptr::null_mut();
        }
    }
}
