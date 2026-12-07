use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use velodesk_protocol::DirtyRect;
use windows::core::Interface;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIDevice, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};

use crate::{CaptureConfig, CaptureError, CapturedFrame, DisplayInfo, PixelFormat, Result, ScreenCapturer};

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

/// Native Windows DXGI Desktop Duplication capturer with true DirtyRect detection.
/// Works on both normal user desktops and Winlogon lock-screen desktops under SYSTEM service!
pub struct WindowsDxgiCapturer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    staging: Option<ID3D11Texture2D>,
    width: u16,
    height: u16,
}

unsafe impl Send for WindowsDxgiCapturer {}

impl WindowsDxgiCapturer {
    pub fn start(cfg: CaptureConfig) -> Result<Self> {
        unsafe {
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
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

            let dxgi_device: IDXGIDevice = device
                .cast()
                .map_err(|e| CaptureError::Backend(format!("DXGI cast failed: {e}")))?;
            let adapter = dxgi_device
                .GetAdapter()
                .map_err(|e| CaptureError::Backend(format!("GetAdapter failed: {e}")))?;
            let output = adapter
                .EnumOutputs(cfg.display_id)
                .map_err(|e| CaptureError::Backend(format!("EnumOutputs failed: {e}")))?;
            let desc = output
                .GetDesc()
                .map_err(|e| CaptureError::Backend(format!("GetDesc failed: {e}")))?;
            let output1: IDXGIOutput1 = output
                .cast()
                .map_err(|e| CaptureError::Backend(format!("IDXGIOutput1 cast failed: {e}")))?;
            let duplication = output1
                .DuplicateOutput(&device)
                .map_err(|e| CaptureError::Backend(format!("DuplicateOutput failed: {e}")))?;

            let r = desc.DesktopCoordinates;
            Ok(Self {
                device,
                context,
                duplication,
                staging: None,
                width: (r.right - r.left).max(0) as u16,
                height: (r.bottom - r.top).max(0) as u16,
            })
        }
    }

    fn ensure_staging(&mut self, src_desc: &D3D11_TEXTURE2D_DESC) -> Result<ID3D11Texture2D> {
        if let Some(s) = &self.staging {
            return Ok(s.clone());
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
                .map_err(|e| CaptureError::Backend(format!("CreateTexture2D staging failed: {e}")))?;
        }
        let tex = tex.ok_or_else(|| CaptureError::Backend("null staging texture".into()))?;
        self.staging = Some(tex.clone());
        Ok(tex)
    }
}

impl ScreenCapturer for WindowsDxgiCapturer {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            let timeout_ms = timeout.as_millis().min(u32::MAX as u128) as u32;

            match self.duplication.AcquireNextFrame(timeout_ms, &mut info, &mut resource) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                    return Err(CaptureError::DesktopSwitched);
                }
                Err(e) => {
                    return Err(CaptureError::Backend(format!("AcquireNextFrame failed: {e}")));
                }
            }

            // Extract true hardware DirtyRects from DXGI before releasing frame.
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
                .map_err(|e| CaptureError::Backend(format!("texture cast failed: {e}")))?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            let staging = self.ensure_staging(&desc)?;

            self.context.CopyResource(&staging, &tex);

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| CaptureError::Backend(format!("staging Map failed: {e}")))?;

            let row_bytes = (self.width as usize) * 4;
            let stride = mapped.RowPitch as usize;
            let mut packed = Vec::with_capacity(row_bytes * (self.height as usize));
            let base = mapped.pData as *const u8;
            for y in 0..(self.height as usize) {
                let slice = std::slice::from_raw_parts(base.add(y * stride), row_bytes);
                packed.extend_from_slice(slice);
            }

            self.context.Unmap(&staging, 0);
            let _ = self.duplication.ReleaseFrame();

            if dirty_rects.is_empty() {
                dirty_rects.push(DirtyRect {
                    x: 0,
                    y: 0,
                    width: self.width,
                    height: self.height,
                });
            }

            let ts_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;

            Ok(Some(CapturedFrame {
                width: self.width,
                height: self.height,
                stride: row_bytes as u32,
                format: PixelFormat::Bgra8,
                timestamp_ms: ts_ms,
                dirty_rects,
                data: Bytes::from(packed),
            }))
        }
    }
}
