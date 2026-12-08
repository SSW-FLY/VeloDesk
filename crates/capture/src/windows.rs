use std::ffi::c_void;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use velodesk_protocol::{CursorUpdate, DirtyRect};
use windows::core::Interface;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D10::ID3D10Multithread;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_INFO, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
    SRCCOPY,
};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

use crate::{
    CaptureConfig, CaptureError, CapturedFrame, DisplayInfo, FrameSurface, PixelFormat, Result,
    ScreenCapturer,
};

pub const VENDOR_ID_NVIDIA: u32 = 0x10DE;
pub const VENDOR_ID_AMD: u32 = 0x1002;
pub const VENDOR_ID_INTEL: u32 = 0x8086;

/// Zero-copy GPU-resident Windows D3D11 desktop surface shared with hardware encoders
/// (NVENC / AMD AMF / D3D11-MF) on the same multithreaded `ID3D11Device`.
#[derive(Debug, Clone)]
pub struct WinD3d11Surface {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub texture: ID3D11Texture2D,
    pub vendor_id: u32,
    pub width: u16,
    pub height: u16,
}

unsafe impl Send for WinD3d11Surface {}
unsafe impl Sync for WinD3d11Surface {}

impl WinD3d11Surface {
    /// Lazy CPU readback fallback (ONLY invoked if all GPU encoders fail and CPU fallback runs).
    pub fn readback_to_bgra(&self) -> Result<Bytes> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            self.texture.GetDesc(&mut desc);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            desc.MiscFlags = 0;

            let mut staging = None;
            self.device
                .CreateTexture2D(&desc, None, Some(&mut staging))
                .map_err(|e| CaptureError::Backend(format!("fallback staging CreateTexture2D: {e}")))?;
            let staging =
                staging.ok_or_else(|| CaptureError::Backend("null fallback staging texture".into()))?;

            self.context.CopyResource(&staging, &self.texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| CaptureError::Backend(format!("fallback staging Map: {e}")))?;

            let w = desc.Width as usize;
            let h = desc.Height as usize;
            let row_bytes = w * 4;
            let stride = mapped.RowPitch as usize;
            let copy_len = row_bytes.min(stride);
            let mut packed = vec![0u8; row_bytes * h];
            let base = mapped.pData as *const u8;
            for y in 0..h {
                let src = std::slice::from_raw_parts(base.add(y * stride), copy_len);
                packed[y * row_bytes..y * row_bytes + copy_len].copy_from_slice(src);
            }
            self.context.Unmap(&staging, 0);
            Ok(Bytes::from(packed))
        }
    }
}

pub fn has_screen_permission() -> bool {
    true
}

pub fn request_screen_permission() -> bool {
    true
}

pub fn enumerate_displays() -> Vec<DisplayInfo> {
    let mut out = Vec::new();
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return out;
    };
    let mut adapter_idx = 0u32;
    let mut display_counter = 0u32;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(adapter_idx) } {
        let mut output_idx = 0u32;
        while let Ok(output) = unsafe { adapter.EnumOutputs(output_idx) } {
            if let Ok(desc) = unsafe { output.GetDesc() } {
                let r = desc.DesktopCoordinates;
                let w = (r.right - r.left).max(0) as u16;
                let h = (r.bottom - r.top).max(0) as u16;
                out.push(DisplayInfo {
                    id: display_counter,
                    width: w,
                    height: h,
                    scale_factor: 1.0,
                    is_primary: display_counter == 0,
                });
                display_counter += 1;
            }
            output_idx += 1;
        }
        adapter_idx += 1;
    }
    out
}

/// Native Windows DXGI Desktop Duplication zero-copy GPU capturer (dual-GPU & NVIDIA/AMD/Intel safe).
/// Keeps every captured frame in VRAM inside a 3-slot D3D11 texture ring with 0 Staging readback!
pub struct WindowsDxgiCapturer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    vendor_id: u32,
    /// 3-slot GPU texture ring (GPU-to-GPU CopyResource <0.1ms; never stalls DXGI ReleaseFrame).
    gpu_ring: Option<(u32, u32, Vec<ID3D11Texture2D>)>,
    ring_cursor: usize,
    dirty_buf: Vec<RECT>,
    pointer_buf: Vec<u8>,
    last_cursor_hash: Option<u64>,
    captured_any: bool,
    idle_polls: u32,
}

unsafe impl Send for WindowsDxgiCapturer {}

impl WindowsDxgiCapturer {
    pub fn start(cfg: CaptureConfig) -> Result<Self> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()
                .map_err(|e| CaptureError::Backend(format!("CreateDXGIFactory1: {e}")))?;

            let mut found: Option<(IDXGIAdapter1, IDXGIOutput1)> = None;
            let mut adapter_idx = 0u32;
            let mut global_display = 0u32;
            'outer: while let Ok(adapter) = factory.EnumAdapters1(adapter_idx) {
                let mut out_idx = 0u32;
                while let Ok(output) = adapter.EnumOutputs(out_idx) {
                    if global_display == cfg.display_id {
                        if let Ok(out1) = output.cast::<IDXGIOutput1>() {
                            found = Some((adapter, out1));
                            break 'outer;
                        }
                    }
                    global_display += 1;
                    out_idx += 1;
                }
                adapter_idx += 1;
            }

            let (adapter, output1) = found
                .ok_or_else(|| CaptureError::Backend("no active DXGI display output found".into()))?;
            let vendor_id = adapter.GetDesc1().map(|d| d.VendorId).unwrap_or(0);

            // Request BGRA + VIDEO_SUPPORT so ID3D11VideoProcessor, NVENC, AMF, and D3D11-MF can share
            // this exact D3D11Device with zero cross-device copies!
            let mut device = None;
            let mut context = None;
            let create_res = D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .or_else(|_| {
                device = None;
                context = None;
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    None,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
            });
            create_res
                .map_err(|e| CaptureError::Backend(format!("D3D11CreateDevice failed: {e}")))?;

            let device = device.ok_or_else(|| CaptureError::Backend("null D3D11 device".into()))?;
            let context =
                context.ok_or_else(|| CaptureError::Backend("null D3D11 context".into()))?;

            // Enable D3D11 multithread safety so GPU encoders can safely share this device.
            if let Ok(mt) = device.cast::<ID3D10Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }

            let duplication = output1
                .DuplicateOutput(&device)
                .map_err(|e| CaptureError::Backend(format!("DuplicateOutput failed: {e}")))?;

            tracing::info!(
                vendor_id = format_args!("0x{vendor_id:04X}"),
                display_id = cfg.display_id,
                "Windows DXGI zero-copy GPU capturer initialized"
            );

            Ok(Self {
                device,
                context,
                duplication,
                vendor_id,
                gpu_ring: None,
                ring_cursor: 0,
                dirty_buf: vec![RECT::default(); 128],
                pointer_buf: Vec::new(),
                last_cursor_hash: None,
                captured_any: false,
                idle_polls: 0,
            })
        }
    }

    fn acquire_ring_texture(&mut self, src_desc: &D3D11_TEXTURE2D_DESC) -> Result<ID3D11Texture2D> {
        let need_alloc = self
            .gpu_ring
            .as_ref()
            .is_none_or(|(w, h, _)| *w != src_desc.Width || *h != src_desc.Height);
        if need_alloc {
            let mut desc = *src_desc;
            desc.Usage = D3D11_USAGE_DEFAULT;
            desc.BindFlags = (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32;
            desc.CPUAccessFlags = 0;
            desc.MiscFlags = 0;

            let mut ring = Vec::with_capacity(3);
            for _ in 0..3 {
                let mut tex = None;
                unsafe {
                    self.device
                        .CreateTexture2D(&desc, None, Some(&mut tex))
                        .map_err(|e| CaptureError::Backend(format!("CreateTexture2D ring: {e}")))?;
                }
                let tex =
                    tex.ok_or_else(|| CaptureError::Backend("null ring GPU texture".into()))?;
                ring.push(tex);
            }
            self.gpu_ring = Some((src_desc.Width, src_desc.Height, ring));
            self.ring_cursor = 0;
        }
        let (_, _, ring) = self.gpu_ring.as_ref().unwrap();
        let tex = ring[self.ring_cursor % ring.len()].clone();
        self.ring_cursor = (self.ring_cursor + 1) % ring.len();
        Ok(tex)
    }

    /// Extracts hardware cursor shape change from DXGI (when PointerShapeBufferSize > 0).
    unsafe fn extract_cursor(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO) -> Option<CursorUpdate> {
        if info.PointerShapeBufferSize == 0 {
            return None;
        }
        let need = info.PointerShapeBufferSize as usize;
        if self.pointer_buf.len() < need {
            self.pointer_buf.resize(need, 0);
        }
        let mut req_size = 0u32;
        let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        if self
            .duplication
            .GetFramePointerShape(
                need as u32,
                self.pointer_buf.as_mut_ptr() as *mut c_void,
                &mut req_size,
                &mut shape_info,
            )
            .is_err()
        {
            return None;
        }

        let raw = &self.pointer_buf[..(req_size as usize).min(self.pointer_buf.len())];
        let w = shape_info.Width as usize;
        let pitch = shape_info.Pitch as usize;
        let (h, rgba) = if shape_info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32
            || shape_info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32
        {
            let h = shape_info.Height as usize;
            let mut out = vec![0u8; w * h * 4];
            for y in 0..h {
                for x in 0..w {
                    let s = y * pitch + x * 4;
                    if s + 3 < raw.len() {
                        let d = (y * w + x) * 4;
                        out[d] = raw[s + 2]; // R
                        out[d + 1] = raw[s + 1]; // G
                        out[d + 2] = raw[s]; // B
                        out[d + 3] = if shape_info.Type
                            == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32
                        {
                            if raw[s + 3] != 0 { 0 } else { 255 }
                        } else {
                            raw[s + 3]
                        };
                    }
                }
            }
            (h, out)
        } else if shape_info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 {
            let h = (shape_info.Height / 2) as usize;
            let mut out = vec![0u8; w * h * 4];
            for y in 0..h {
                for x in 0..w {
                    let byte_idx = x / 8;
                    let bit = 7 - (x % 8);
                    let and_off = y * pitch + byte_idx;
                    let xor_off = (y + h) * pitch + byte_idx;
                    if xor_off < raw.len() {
                        let and_bit = (raw[and_off] >> bit) & 1;
                        let xor_bit = (raw[xor_off] >> bit) & 1;
                        let d = (y * w + x) * 4;
                        match (and_bit, xor_bit) {
                            (0, 0) => {
                                out[d + 3] = 255; // Opaque black
                            }
                            (0, 1) => {
                                out[d] = 255;
                                out[d + 1] = 255;
                                out[d + 2] = 255;
                                out[d + 3] = 255; // Opaque white
                            }
                            (1, 0) => {
                                out[d + 3] = 0; // Transparent
                            }
                            _ => {
                                // Inverted cursor -> render high-contrast black outline
                                out[d] = 20;
                                out[d + 1] = 20;
                                out[d + 2] = 20;
                                out[d + 3] = 255;
                            }
                        }
                    }
                }
            }
            (h, out)
        } else {
            return None;
        };

        if w == 0 || h == 0 || w > 256 || h > 256 {
            return None;
        }
        let upd = CursorUpdate::from_rgba(
            w as u16,
            h as u16,
            shape_info.HotSpot.x.max(0) as u16,
            shape_info.HotSpot.y.max(0) as u16,
            &rgba,
        )
        .ok()?;
        if self.last_cursor_hash == Some(upd.hash) {
            return None;
        }
        self.last_cursor_hash = Some(upd.hash);
        Some(upd)
    }
}

impl ScreenCapturer for WindowsDxgiCapturer {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            // `AcquireNextFrame` takes integer milliseconds; avoid truncating sub-ms waits to 0
            // (which would busy-spin during the last millisecond of every frame interval).
            let timeout_ms = if timeout.is_zero() {
                0
            } else {
                timeout.as_millis().clamp(1, u32::MAX as u128) as u32
            };

            match self
                .duplication
                .AcquireNextFrame(timeout_ms, &mut info, &mut resource)
            {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    if !self.captured_any {
                        self.idle_polls = self.idle_polls.saturating_add(1);
                        if self.idle_polls >= 6 {
                            if let Ok(frame) = WindowsGdiCapturer::capture_once() {
                                self.captured_any = true;
                                return Ok(Some(frame));
                            }
                        }
                    }
                    return Ok(None);
                }
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                    return Err(CaptureError::DesktopSwitched);
                }
                Err(e) => {
                    return Err(CaptureError::Backend(format!("AcquireNextFrame: {e}")));
                }
            }

            let cursor = self.extract_cursor(&info);

            // Skip pointer-only updates when hardware cursor separation is active.
            if info.LastPresentTime == 0 && info.AccumulatedFrames == 0 {
                let _ = self.duplication.ReleaseFrame();
                if !self.captured_any {
                    self.idle_polls = self.idle_polls.saturating_add(1);
                    if self.idle_polls >= 6 {
                        if let Ok(frame) = WindowsGdiCapturer::capture_once() {
                            self.captured_any = true;
                            return Ok(Some(frame));
                        }
                    }
                }
                return Ok(None);
            }

            // Dynamically grow dirty rect metadata buffer so 4K multi-window frames never truncate!
            let mut dirty_rects = Vec::new();
            if info.TotalMetadataBufferSize > 0 {
                let need_slots = (info.TotalMetadataBufferSize as usize)
                    .div_ceil(std::mem::size_of::<RECT>())
                    .max(64);
                if self.dirty_buf.len() < need_slots {
                    self.dirty_buf.resize(need_slots, RECT::default());
                }
                let mut req_bytes = 0u32;
                let buf_bytes = (self.dirty_buf.len() * std::mem::size_of::<RECT>()) as u32;
                if self
                    .duplication
                    .GetFrameDirtyRects(buf_bytes, self.dirty_buf.as_mut_ptr(), &mut req_bytes)
                    .is_ok()
                {
                    let count = (req_bytes as usize) / std::mem::size_of::<RECT>();
                    // Cap serialized list at 64 rects to keep VideoFramePayload wire header tiny.
                    if count <= 64 {
                        for r in &self.dirty_buf[..count] {
                            dirty_rects.push(DirtyRect {
                                x: r.left.max(0) as u16,
                                y: r.top.max(0) as u16,
                                width: (r.right - r.left).max(0) as u16,
                                height: (r.bottom - r.top).max(0) as u16,
                            });
                        }
                    }
                }
            }

            let Some(res) = resource else {
                let _ = self.duplication.ReleaseFrame();
                return Ok(None);
            };
            let tex: ID3D11Texture2D = res
                .cast()
                .map_err(|e| CaptureError::Backend(format!("texture cast: {e}")))?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            let width = desc.Width as u16;
            let height = desc.Height as u16;

            // GPU-to-GPU VRAM copy into 3-slot ring (<0.1ms; 0 bytes cross PCIe to CPU!).
            let gpu_slot = self.acquire_ring_texture(&desc)?;
            self.context.CopyResource(&gpu_slot, &tex);
            let _ = self.duplication.ReleaseFrame();

            if dirty_rects.is_empty() {
                dirty_rects.push(DirtyRect {
                    x: 0,
                    y: 0,
                    width,
                    height,
                });
            }

            let ts_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            self.captured_any = true;

            Ok(Some(CapturedFrame {
                width,
                height,
                stride: (width as u32) * 4,
                format: PixelFormat::Bgra8,
                timestamp_ms: ts_ms,
                dirty_rects,
                cursor,
                surface: FrameSurface::WinD3d11(WinD3d11Surface {
                    device: self.device.clone(),
                    context: self.context.clone(),
                    texture: gpu_slot,
                    vendor_id: self.vendor_id,
                    width,
                    height,
                }),
                data: Bytes::new(), // Zero CPU bytes copied!
            }))
        }
    }
}

/// Universal Win32 GDI BitBlt fallback capturer (works on 100% of Windows PCs, VMs, and RDP).
pub struct WindowsGdiCapturer {
    width: u16,
    height: u16,
    mem_dc: HDC,
    bitmap: HBITMAP,
    old_obj: HGDIOBJ,
    bits_ptr: *const u8,
    last_hash: Option<u64>,
}

unsafe impl Send for WindowsGdiCapturer {}

impl WindowsGdiCapturer {
    pub fn start() -> Result<Self> {
        unsafe {
            let w = GetSystemMetrics(SM_CXSCREEN).max(16) as u16;
            let h = GetSystemMetrics(SM_CYSCREEN).max(16) as u16;
            let screen_dc = GetDC(None);
            let mem_dc = CreateCompatibleDC(screen_dc);

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };

            let mut bits: *mut c_void = std::ptr::null_mut();
            let bitmap = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
                .map_err(|e| CaptureError::Backend(format!("CreateDIBSection: {e}")))?;
            let _ = ReleaseDC(None, screen_dc);

            if bits.is_null() {
                let _ = DeleteObject(bitmap);
                let _ = DeleteDC(mem_dc);
                return Err(CaptureError::Backend("null DIB section pointer".into()));
            }
            let old_obj = SelectObject(mem_dc, bitmap);

            Ok(Self {
                width: w,
                height: h,
                mem_dc,
                bitmap,
                old_obj,
                bits_ptr: bits as *const u8,
                last_hash: None,
            })
        }
    }

    /// Captures a single desktop snapshot (used to bootstrap DXGI on a 100% static idle desktop).
    pub fn capture_once() -> Result<CapturedFrame> {
        let mut gdi = Self::start()?;
        gdi.next_frame(Duration::from_millis(16))?
            .ok_or_else(|| CaptureError::Backend("GDI one-shot capture returned empty".into()))
    }
}

fn fast_frame_hash(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    let mut i = 0usize;
    while i < data.len() {
        h ^= data[i] as u64;
        h = h.wrapping_mul(0x100000001b3);
        i += 257;
    }
    h
}

impl ScreenCapturer for WindowsGdiCapturer {
    fn next_frame(&mut self, _timeout: Duration) -> Result<Option<CapturedFrame>> {
        unsafe {
            let screen_dc = GetDC(None);
            let res = BitBlt(
                self.mem_dc,
                0,
                0,
                self.width as i32,
                self.height as i32,
                screen_dc,
                0,
                0,
                SRCCOPY,
            );
            let _ = ReleaseDC(None, screen_dc);
            if res.is_err() {
                return Ok(None);
            }

            let len = (self.width as usize) * (self.height as usize) * 4;
            let slice = std::slice::from_raw_parts(self.bits_ptr, len);
            let hash = fast_frame_hash(slice);
            if self.last_hash == Some(hash) {
                return Ok(None);
            }
            self.last_hash = Some(hash);

            let ts_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            let data = Bytes::copy_from_slice(slice);

            Ok(Some(CapturedFrame {
                width: self.width,
                height: self.height,
                stride: (self.width as u32) * 4,
                format: PixelFormat::Bgra8,
                timestamp_ms: ts_ms,
                dirty_rects: vec![DirtyRect {
                    x: 0,
                    y: 0,
                    width: self.width,
                    height: self.height,
                }],
                cursor: None,
                surface: FrameSurface::CpuBgra(data.clone()),
                data,
            }))
        }
    }
}

impl Drop for WindowsGdiCapturer {
    fn drop(&mut self) {
        unsafe {
            if !self.old_obj.is_invalid() {
                SelectObject(self.mem_dc, self.old_obj);
            }
            let _ = DeleteObject(self.bitmap);
            let _ = DeleteDC(self.mem_dc);
        }
    }
}
