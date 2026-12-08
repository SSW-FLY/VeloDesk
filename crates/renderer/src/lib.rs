//! VeloDesk native zero-copy GPU rendering, 0ms hardware cursor, and native low-latency input.
//!
//! - **macOS Apple Silicon**: `CAMetalLayer` + `CVMetalTextureCache` (0-copy IOSurface NV12) +
//!   BT.709 + AMD FidelityFX CAS Metal shader + `NSCursor` + `NSEvent` local monitor.
//! - **Windows (NVIDIA / AMD / Intel)**: D3D11 + DirectComposition Flip-Discard MPO SwapChain +
//!   0-copy D3D11VA NV12 SRV + HLSL BT.709 + AMD FidelityFX CAS + `CreateIconIndirect` + `WM_INPUT`.

use std::sync::Arc;

use thiserror::Error;
use velodesk_codec::{DecodedFrame, DecoderDeviceTarget};
use velodesk_protocol::{CursorUpdate, InputEvent};

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "windows")]
pub mod windows;

#[derive(Debug, Error)]
pub enum RendererError {
    #[error("native GPU renderer initialization failed: {0}")]
    Init(String),

    #[error("native GPU frame present failed: {0}")]
    Render(String),

    #[error("native GPU renderer not supported on this platform")]
    UnsupportedPlatform,
}

pub type Result<T> = std::result::Result<T, RendererError>;

/// Logical top-left bounding rectangle of the floating HTML HUD overlay so native OS input
/// monitors let pointer events inside the HUD pass cleanly through to the transparent WebView.
#[derive(Debug, Clone, Copy, Default)]
pub struct HudHitRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub visible: bool,
}

/// Platform-native window surface handle obtained from Tauri's `WebviewWindow`.
#[derive(Debug, Clone, Copy)]
pub enum RenderSurfaceHandle {
    #[cfg(target_os = "macos")]
    MacNsView(*mut std::ffi::c_void),
    #[cfg(target_os = "windows")]
    WinHwnd(isize),
}

unsafe impl Send for RenderSurfaceHandle {}
unsafe impl Sync for RenderSurfaceHandle {}

pub type InputCallback = Arc<dyn Fn(InputEvent) + Send + Sync>;

/// Cross-platform zero-copy native GPU renderer attached underneath the transparent Tauri WebView.
pub struct NativeRenderer {
    #[cfg(target_os = "macos")]
    inner: macos::MacMetalRenderer,
    #[cfg(target_os = "windows")]
    inner: windows::WindowsDCompRenderer,
}

impl NativeRenderer {
    /// # Safety
    /// Any raw window/view handle inside `handle` (e.g. `NSView*` / `HWND`) must be valid and
    /// outlive the returned renderer.
    pub unsafe fn attach(handle: RenderSurfaceHandle) -> Result<Self> {
        #[cfg(target_os = "macos")]
        {
            let RenderSurfaceHandle::MacNsView(ns_view) = handle;
            Ok(Self {
                // SAFETY: `RenderSurfaceHandle::MacNsView` carries the live NSView of the window
                // the renderer is attached to.
                inner: unsafe { macos::MacMetalRenderer::attach(ns_view)? },
            })
        }
        #[cfg(target_os = "windows")]
        {
            let RenderSurfaceHandle::WinHwnd(hwnd) = handle;
            Ok(Self {
                inner: windows::WindowsDCompRenderer::attach(hwnd)?,
            })
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = handle;
            Err(RendererError::UnsupportedPlatform)
        }
    }

    pub fn renderer_name(&self) -> &'static str {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            self.inner.renderer_name()
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            "Unsupported"
        }
    }

    pub fn decoder_device_target(&self) -> DecoderDeviceTarget {
        #[cfg(target_os = "windows")]
        {
            self.inner.decoder_device_target()
        }
        #[cfg(not(target_os = "windows"))]
        {
            DecoderDeviceTarget::default()
        }
    }

    pub fn set_active(&self, active: bool) {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        self.inner.set_active(active);
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let _ = active;
    }

    pub fn set_cas_sharpness(&self, sharpness: f32) {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        self.inner.set_cas_sharpness(sharpness);
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let _ = sharpness;
    }

    pub fn set_vsync_smooth(&self, smooth: bool) {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        self.inner.set_vsync_smooth(smooth);
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let _ = smooth;
    }

    pub fn set_hud_rect(&self, rect: HudHitRect) {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        self.inner.set_hud_rect(rect);
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let _ = rect;
    }

    pub fn set_input_callback(&self, cb: Option<InputCallback>) {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        self.inner.set_input_callback(cb);
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let _ = cb;
    }

    pub fn present(&mut self, frame: &DecodedFrame) -> Result<()> {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            self.inner.present(frame)
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = frame;
            Err(RendererError::UnsupportedPlatform)
        }
    }

    pub fn apply_cursor(&self, cursor: &CursorUpdate) {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        self.inner.apply_cursor(cursor);
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let _ = cursor;
    }

    pub fn reset_cursor(&self) {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        self.inner.reset_cursor();
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    #[test]
    fn apple_silicon_metal_zero_copy_4k_nv12_cas_shader_benchmark() {
        use velodesk_capture::macos::MacPixelBuffer;
        use velodesk_capture::FrameSurface;
        use velodesk_codec::{
            create_hardware_decoder, create_hardware_encoder_for_surface, DecodedSurface,
            EncoderConfig,
        };
        use velodesk_protocol::{ChromaFormat, VideoCodec};

        let w: u16 = 3840;
        let h: u16 = 2160;
        let raw_pb = unsafe { velodesk_codec::macos::vd_vt_create_test_nv12_iosurface(w, h) };
        assert!(!raw_pb.is_null(), "4K NV12 IOSurface allocation must succeed");
        let src_pb = unsafe { MacPixelBuffer::from_retained(raw_pb) };
        let surface = FrameSurface::MacPixelBuffer(src_pb);

        // Full real Apple Silicon 0-copy chain:
        // IOSurface NV12 -> VideoToolbox HEVC HW Encode -> VideoToolbox HW 0-copy Decode -> CVMetalTextureCache + BT.709 + CAS GPU Render!
        let mut enc = create_hardware_encoder_for_surface(
            EncoderConfig {
                width: w,
                height: h,
                bitrate_bps: 80_000_000,
                fps: 120,
                codec: VideoCodec::H265,
                chroma: ChromaFormat::Yuv420,
                slices_per_frame: 1,
                loss_resilient: false,
                full_range: false,
            },
            Some(&surface),
        )
        .expect("4K HEVC encoder");
        let mut dec = create_hardware_decoder(enc.codec(), w, h).expect("4K HEVC decoder");

        let idr = enc.encode_surface(&surface, w as u32, true).expect("4K IDR");
        let decoded = dec
            .decode_zero_copy(&idr.bitstream)
            .expect("4K zero-copy decode");
        assert_eq!((decoded.width, decoded.height), (w, h));
        let DecodedSurface::MacPixelBuffer(decoded_pb) = &decoded.surface else {
            panic!("expected zero-copy MacPixelBuffer from VideoToolbox decoder");
        };

        let mut avg_gpu_ms = 0.0f64;
        let ok = unsafe {
            crate::macos::vd_metal_benchmark_offscreen_4k(decoded_pb.as_ptr(), 30, &mut avg_gpu_ms)
        };
        assert!(ok, "Metal 4K CVMetalTextureCache + BT.709 + CAS GPU pass must succeed");
        println!(
            "Apple Silicon ZERO-COPY 4K (3840x2160) Metal CVMetalTextureCache + BT.709 + AMD CAS GPU render: avg={:.2}ms (30 frames, 0 CPU bytes copied!)",
            avg_gpu_ms
        );
        assert!(
            avg_gpu_ms < 5.0,
            "4K Metal zero-copy CAS pass should be sub-5ms on Apple Silicon (got {avg_gpu_ms:.2}ms)"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn apple_silicon_metal_zero_copy_4k_p010_10bit_cas_benchmark() {
        use velodesk_capture::macos::MacPixelBuffer;
        use velodesk_capture::FrameSurface;
        use velodesk_codec::{
            create_hardware_decoder, create_hardware_encoder_for_surface, DecodedPixelFormat,
            DecodedSurface, EncoderConfig,
        };
        use velodesk_protocol::{ChromaFormat, VideoCodec};

        let w: u16 = 3840;
        let h: u16 = 2160;
        let raw_pb = unsafe { velodesk_codec::macos::vd_vt_create_test_p010_iosurface(w, h) };
        assert!(!raw_pb.is_null(), "4K 10-bit P010 IOSurface allocation must succeed");
        let src_pb = unsafe { MacPixelBuffer::from_retained(raw_pb) };
        let surface = FrameSurface::MacPixelBuffer(src_pb);

        // Full real Apple Silicon 10-bit 0-copy chain:
        // 4K P010 IOSurface -> VideoToolbox HEVC Main10 HW Encode -> VideoToolbox P010 0-copy Decode -> Metal R16/RG16 + CAS GPU Render!
        let mut enc = create_hardware_encoder_for_surface(
            EncoderConfig {
                width: w,
                height: h,
                bitrate_bps: 100_000_000,
                fps: 120,
                codec: VideoCodec::H265,
                chroma: ChromaFormat::Yuv420P10,
                slices_per_frame: 1,
                loss_resilient: false,
                full_range: false,
            },
            Some(&surface),
        )
        .expect("4K HEVC Main10 encoder");
        assert_eq!(enc.chroma(), ChromaFormat::Yuv420P10);
        let mut dec = create_hardware_decoder(enc.codec(), w, h).expect("4K HEVC Main10 decoder");

        let idr = enc.encode_surface(&surface, w as u32, true).expect("4K Main10 IDR");
        let decoded = dec
            .decode_zero_copy(&idr.bitstream)
            .expect("4K Main10 zero-copy decode");
        assert_eq!((decoded.width, decoded.height), (w, h));
        assert_eq!(
            decoded.format,
            DecodedPixelFormat::P010,
            "VideoToolbox must preserve native 10-bit P010 IOSurface in zero-copy mode"
        );
        let DecodedSurface::MacPixelBuffer(decoded_pb) = &decoded.surface else {
            panic!("expected zero-copy 10-bit MacPixelBuffer");
        };

        let mut avg_gpu_ms = 0.0f64;
        let ok = unsafe {
            crate::macos::vd_metal_benchmark_offscreen_4k(decoded_pb.as_ptr(), 30, &mut avg_gpu_ms)
        };
        assert!(ok, "Metal 4K 10-bit P010 R16/RG16 + CAS GPU pass must succeed");
        println!(
            "Apple Silicon ZERO-COPY 4K 10-bit P010 (HEVC Main10 -> R16/RG16 Metal + AMD CAS): avg={:.2}ms (30 frames, 0 CPU bytes copied!)",
            avg_gpu_ms
        );
        assert!(
            avg_gpu_ms < 6.0,
            "4K 10-bit P010 Metal zero-copy CAS pass should be sub-6ms on Apple Silicon (got {avg_gpu_ms:.2}ms)"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn apple_silicon_metal_p010_and_full_range_color_accuracy_and_catmull_rom_scale_benchmark() {
        use velodesk_capture::macos::MacPixelBuffer;

        // 1. P010 Studio neutral gray (Y=512, U=512, V=512): exact 10-bit formula must have R==G==B
        //    with zero green shift (expected ~130/255).
        let gray_raw = unsafe {
            velodesk_codec::macos::vd_vt_create_test_p010_solid_iosurface(64, 64, 512, 512, 512, false)
        };
        assert!(!gray_raw.is_null());
        let gray_pb = unsafe { MacPixelBuffer::from_retained(gray_raw) };
        let mut rgba = [0u8; 4];
        let ok = unsafe {
            crate::macos::vd_metal_test_render_sample_rgba(
                gray_pb.as_ptr(),
                false,
                rgba.as_mut_ptr(),
            )
        };
        assert!(ok, "Metal P010 Studio gray render must succeed");
        let max_ch = rgba[0].max(rgba[1]).max(rgba[2]);
        let min_ch = rgba[0].min(rgba[1]).min(rgba[2]);
        assert!(
            max_ch - min_ch <= 1,
            "P010 neutral gray must have zero tint (got RGB={:?})",
            &rgba[..3]
        );
        assert!(
            (129..=132).contains(&rgba[0]),
            "P010 Studio Y=512 expected ~130, got RGB={:?}",
            &rgba[..3]
        );

        // 2. P010 Studio pure white (Y=940, U=512, V=512) must hit 255 without dim clipping!
        let white_raw = unsafe {
            velodesk_codec::macos::vd_vt_create_test_p010_solid_iosurface(64, 64, 940, 512, 512, false)
        };
        assert!(!white_raw.is_null());
        let white_pb = unsafe { MacPixelBuffer::from_retained(white_raw) };
        let ok = unsafe {
            crate::macos::vd_metal_test_render_sample_rgba(
                white_pb.as_ptr(),
                false,
                rgba.as_mut_ptr(),
            )
        };
        assert!(ok);
        assert!(
            rgba[0] >= 254 && rgba[1] >= 254 && rgba[2] >= 254,
            "P010 Studio pure white must hit 255 (got RGB={:?})",
            &rgba[..3]
        );

        // 3. P010 Full Range white (Y=1023, U=512, V=512) and black (Y=0, U=512, V=512).
        let fr_white_raw = unsafe {
            velodesk_codec::macos::vd_vt_create_test_p010_solid_iosurface(64, 64, 1023, 512, 512, true)
        };
        let fr_white_pb = unsafe { MacPixelBuffer::from_retained(fr_white_raw) };
        assert!(unsafe {
            crate::macos::vd_metal_test_render_sample_rgba(
                fr_white_pb.as_ptr(),
                true,
                rgba.as_mut_ptr(),
            )
        });
        assert!(
            rgba[0] >= 254 && rgba[1] >= 254 && rgba[2] >= 254,
            "P010 Full-Range white must hit 255 (got RGB={:?})",
            &rgba[..3]
        );

        let fr_black_raw = unsafe {
            velodesk_codec::macos::vd_vt_create_test_p010_solid_iosurface(64, 64, 0, 512, 512, true)
        };
        let fr_black_pb = unsafe { MacPixelBuffer::from_retained(fr_black_raw) };
        assert!(unsafe {
            crate::macos::vd_metal_test_render_sample_rgba(
                fr_black_pb.as_ptr(),
                true,
                rgba.as_mut_ptr(),
            )
        });
        assert!(
            rgba[0] <= 1 && rgba[1] <= 1 && rgba[2] <= 1,
            "P010 Full-Range black must hit 0 (got RGB={:?})",
            &rgba[..3]
        );

        // 4. 4K (3840x2160) -> 1080p (1920x1080) adaptive 5-tap Catmull-Rom + CAS + IGN dithering benchmark.
        let pb_4k_raw = unsafe { velodesk_codec::macos::vd_vt_create_test_p010_iosurface(3840, 2160) };
        assert!(!pb_4k_raw.is_null());
        let pb_4k = unsafe { MacPixelBuffer::from_retained(pb_4k_raw) };
        let mut avg_scale_ms = 0.0f64;
        let ok = unsafe {
            crate::macos::vd_metal_benchmark_offscreen_scaled(
                pb_4k.as_ptr(),
                1920,
                1080,
                30,
                &mut avg_scale_ms,
            )
        };
        assert!(ok, "Metal 4K->1080p Catmull-Rom benchmark must succeed");
        println!(
            "Apple Silicon Metal 4K P010 -> 1080p Catmull-Rom + CAS + IGN Dithering: avg={:.2}ms",
            avg_scale_ms
        );
        assert!(
            avg_scale_ms < 2.5,
            "4K->1080p Catmull-Rom render should be fast (got {avg_scale_ms:.2}ms)"
        );
    }
}
