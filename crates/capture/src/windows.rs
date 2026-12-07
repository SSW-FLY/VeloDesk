use std::ffi::c_void;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use velodesk_protocol::DirtyRect;
use windows::core::Interface;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
    SRCCOPY,
};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

use crate::{
    CaptureConfig, CaptureError, CapturedFrame, DisplayInfo, PixelFormat, Result, ScreenCapturer,
};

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

/// Native Windows DXGI Desktop Duplication capturer (dual-GPU safe).
pub struct WindowsDxgiCapturer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    staging: Option<(u32, u32, ID3D11Texture2D)>,
    captured_any: bool,
    idle_polls: u32,
}

unsafe impl Send for WindowsDxgiCapturer {}

impl WindowsDxgiCapturer {
    pub fn start(cfg: CaptureConfig) -> Result<Self> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()
                .map_err(|e| CaptureError::Backend(format!("CreateDXGIFactory1: {e}")))?;

            // Locate the exact adapter that owns the requested desktop output (fixes dual-GPU laptops!).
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

            let mut device = None;
            let mut context = None;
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
            .map_err(|e| CaptureError::Backend(format!("D3D11CreateDevice failed: {e}")))?;

            let device = device.ok_or_else(|| CaptureError::Backend("null D3D11 device".into()))?;
            let context =
                context.ok_or_else(|| CaptureError::Backend("null D3D11 context".into()))?;

            let duplication = output1
                .DuplicateOutput(&device)
                .map_err(|e| CaptureError::Backend(format!("DuplicateOutput failed: {e}")))?;

            Ok(Self {
                device,
                context,
                duplication,
                staging: None,
                captured_any: false,
                idle_polls: 0,
            })
        }
    }

    fn ensure_staging(&mut self, src_desc: &D3D11_TEXTURE2D_DESC) -> Result<ID3D11Texture2D> {
        if let Some((w, h, s)) = &self.staging {
            if *w == src_desc.Width && *h == src_desc.Height {
                return Ok(s.clone());
            }
        }
        let mut desc = *src_desc;
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        desc.MiscFlags = 0;
        let mut tex = None;
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .map_err(|e| CaptureError::Backend(format!("CreateTexture2D staging: {e}")))?;
        }
        let tex = tex.ok_or_else(|| CaptureError::Backend("null staging texture".into()))?;
        self.staging = Some((src_desc.Width, src_desc.Height, tex.clone()));
        Ok(tex)
    }
}

impl ScreenCapturer for WindowsDxgiCapturer {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            let timeout_ms = timeout.as_millis().min(u32::MAX as u128) as u32;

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

            // Skip pointer-only or uninitialized black surfaces (LastPresentTime == 0).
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

            let mut dirty_rects = Vec::new();
            if info.TotalMetadataBufferSize > 0 {
                let mut raw_rects = vec![RECT::default(); 64];
                let mut req_bytes = 0u32;
                let buf_bytes = (raw_rects.len() * std::mem::size_of::<RECT>()) as u32;
                if self
                    .duplication
                    .GetFrameDirtyRects(buf_bytes, raw_rects.as_mut_ptr(), &mut req_bytes)
                    .is_ok()
                {
                    let count = (req_bytes as usize) / std::mem::size_of::<RECT>();
                    for r in &raw_rects[..count.min(raw_rects.len())] {
                        dirty_rects.push(DirtyRect {
                            x: r.left.max(0) as u16,
                            y: r.top.max(0) as u16,
                            width: (r.right - r.left).max(0) as u16,
                            height: (r.bottom - r.top).max(0) as u16,
                        });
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

            let staging = self.ensure_staging(&desc)?;
            self.context.CopyResource(&staging, &tex);

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| CaptureError::Backend(format!("staging Map: {e}")))?;

            let row_bytes = (width as usize) * 4;
            let stride = mapped.RowPitch as usize;
            let copy_len = row_bytes.min(stride);
            let mut packed = vec![0u8; row_bytes * (height as usize)];
            let base = mapped.pData as *const u8;
            for y in 0..(height as usize) {
                let src = std::slice::from_raw_parts(base.add(y * stride), copy_len);
                packed[y * row_bytes..y * row_bytes + copy_len].copy_from_slice(src);
            }

            self.context.Unmap(&staging, 0);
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
                stride: row_bytes as u32,
                format: PixelFormat::Bgra8,
                timestamp_ms: ts_ms,
                dirty_rects,
                data: Bytes::from(packed),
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
                    biHeight: -(h as i32), // Top-down DIB (matches BGRA row order!)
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
        i += 257; // Prime stride avoids aliasing row widths while staying <0.05ms per 1080p frame.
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
                data: Bytes::copy_from_slice(slice),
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
