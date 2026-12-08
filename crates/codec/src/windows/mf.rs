use std::time::{Duration, Instant};

use bytes::Bytes;
use velodesk_protocol::VideoCodec;
use windows::core::{Interface, VARIANT};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_SAMPLE_DESC,
};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncH264CABACEnable, CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame,
    CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate, IMFDXGIBuffer, IMFDXGIDeviceManager,
    IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform, METransformHaveOutput,
    METransformNeedInput, MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFStartup, MFTEnumEx, MFT_CATEGORY_VIDEO_DECODER,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFMediaType_Video, MFSTARTUP_NOSOCKET, MFVideoFormat_AV1,
    MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoFormat_P010,
    MF_EVENT_FLAG_NO_WAIT,
    MF_E_NO_EVENTS_AVAILABLE, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_LOW_LATENCY, MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_SUBTYPE,
    MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX, MF_SA_D3D11_AWARE,
    MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION,
};
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};

use crate::{
    CodecError, DecodedFrame, DecodedPixelFormat, DecodedSurface, EncodedPacket, EncoderConfig,
    Result, VideoDecoder, VideoEncoder,
};

/// Zero-copy GPU-resident Windows D3D11VA decoded NV12 texture (`DXGI_FORMAT_NV12`,
/// `D3D11_BIND_SHADER_RESOURCE`) ready for direct HLSL ShaderResourceView sampling on the shared
/// DirectComposition `ID3D11Device`.
#[derive(Debug, Clone)]
pub struct WinDecodedD3d11Texture {
    pub device: ID3D11Device,
    pub texture: ID3D11Texture2D,
    pub width: u16,
    pub height: u16,
}

unsafe impl Send for WinDecodedD3d11Texture {}
unsafe impl Sync for WinDecodedD3d11Texture {}

fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

fn codec_to_mf_subtype(codec: VideoCodec) -> windows::core::GUID {
    match codec {
        VideoCodec::Av1 => MFVideoFormat_AV1,
        VideoCodec::H265 => MFVideoFormat_HEVC,
        VideoCodec::H264 => MFVideoFormat_H264,
    }
}

fn ensure_mf_init() -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)
            .map_err(|e| CodecError::Init(format!("MFStartup failed: {e}")))?;
    }
    Ok(())
}

/// Scans Annex-B NALUs (`00 00 01` or `00 00 00 01`) to detect true H.264/HEVC IDR keyframes.
pub(crate) fn is_annexb_keyframe(data: &[u8], codec: VideoCodec) -> bool {
    let mut i = 0usize;
    while i + 3 < data.len() {
        let sc = if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            3
        } else if i + 4 < data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            4
        } else {
            i += 1;
            continue;
        };
        let nalu_byte = data[i + sc];
        match codec {
            VideoCodec::H264 => {
                if (nalu_byte & 0x1F) == 5 {
                    return true;
                }
            }
            VideoCodec::H265 => {
                let nalu_type = (nalu_byte >> 1) & 0x3F;
                if matches!(nalu_type, 19..=21) {
                    return true;
                }
            }
            VideoCodec::Av1 => return true,
        }
        i += sc + 1;
    }
    false
}

#[inline]
fn rgb_to_y709(r: i32, g: i32, b: i32) -> u8 {
    (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16).clamp(16, 235) as u8
}

#[inline]
fn rgb_to_uv709(r: i32, g: i32, b: i32) -> (u8, u8) {
    let u = (((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128).clamp(16, 240) as u8;
    let v = (((112 * r - 102 * g - 10 * b + 128) >> 8) + 128).clamp(16, 240) as u8;
    (u, v)
}

#[inline]
fn sample_bilinear_rgb(
    bgra: &[u8],
    src_w: usize,
    src_h: usize,
    stride: usize,
    fx: usize,
    fy: usize,
) -> (i32, i32, i32) {
    let x0 = (fx >> 8).min(src_w - 1);
    let y0 = (fy >> 8).min(src_h - 1);
    let x1 = (x0 + 1).min(src_w - 1);
    let y1 = (y0 + 1).min(src_h - 1);
    let wx = (fx & 0xFF) as i32;
    let wy = (fy & 0xFF) as i32;
    let inv_x = 256 - wx;
    let inv_y = 256 - wy;

    let r0 = &bgra[y0 * stride..y0 * stride + src_w * 4];
    let r1 = &bgra[y1 * stride..y1 * stride + src_w * 4];
    let p00 = x0 * 4;
    let p01 = x1 * 4;

    let w00 = inv_x * inv_y;
    let w01 = wx * inv_y;
    let w10 = inv_x * wy;
    let w11 = wx * wy;

    let b = (r0[p00] as i32 * w00
        + r0[p01] as i32 * w01
        + r1[p00] as i32 * w10
        + r1[p01] as i32 * w11
        + 32768)
        >> 16;
    let g = (r0[p00 + 1] as i32 * w00
        + r0[p01 + 1] as i32 * w01
        + r1[p00 + 1] as i32 * w10
        + r1[p01 + 1] as i32 * w11
        + 32768)
        >> 16;
    let r = (r0[p00 + 2] as i32 * w00
        + r0[p01 + 2] as i32 * w01
        + r1[p00 + 2] as i32 * w10
        + r1[p01 + 2] as i32 * w11
        + 32768)
        >> 16;
    (r, g, b)
}

/// Multi-threaded high-clarity BT.709 BGRA8 -> NV12 converter with 2x2 box-averaged chroma
/// (eliminates ClearType text shimmering) and bilinear scaling when source != encoder dimensions.
/// Used ONLY on the CPU fallback path when GPU D3D11 zero-copy is unavailable.
pub fn bgra_to_nv12_scaled(
    bgra: &[u8],
    src_w: usize,
    src_h: usize,
    stride: usize,
    dst_w: usize,
    dst_h: usize,
) -> Vec<u8> {
    let y_size = dst_w * dst_h;
    let mut nv12 = vec![0u8; y_size + y_size / 2];
    let (y_plane, uv_plane) = nv12.split_at_mut(y_size);

    let threads = if dst_h >= 720 {
        std::thread::available_parallelism()
            .map(|n| n.get().min(4))
            .unwrap_or(2)
    } else {
        1
    };
    let even_h = dst_h & !1;
    let band_rows = ((even_h / 2).div_ceil(threads) * 2).max(2);

    std::thread::scope(|scope| {
        let mut y_rem = y_plane;
        let mut uv_rem = uv_plane;
        let mut row_start = 0usize;

        while row_start < dst_h {
            let row_end = (row_start + band_rows).min(dst_h);
            let rows_here = row_end - row_start;
            let uv_rows_here = rows_here / 2;

            let (y_chunk, y_next) = y_rem.split_at_mut(rows_here * dst_w);
            let (uv_chunk, uv_next) = uv_rem.split_at_mut(uv_rows_here * dst_w);
            y_rem = y_next;
            uv_rem = uv_next;

            scope.spawn(move || {
                convert_nv12_band(
                    bgra,
                    src_w,
                    src_h,
                    stride,
                    dst_w,
                    dst_h,
                    row_start,
                    row_end,
                    y_chunk,
                    uv_chunk,
                );
            });
            row_start = row_end;
        }
    });
    nv12
}

#[allow(clippy::too_many_arguments)]
fn convert_nv12_band(
    bgra: &[u8],
    src_w: usize,
    src_h: usize,
    stride: usize,
    dst_w: usize,
    dst_h: usize,
    row_start: usize,
    row_end: usize,
    y_chunk: &mut [u8],
    uv_chunk: &mut [u8],
) {
    if src_w == dst_w && src_h == dst_h {
        for row in (row_start..row_end).step_by(2) {
            let local_r = row - row_start;
            let row1 = (row + 1).min(dst_h - 1);
            let local_r1 = (local_r + 1).min(row_end - row_start - 1);
            let s0 = &bgra[row * stride..row * stride + src_w * 4];
            let s1 = &bgra[row1 * stride..row1 * stride + src_w * 4];
            let y0_off = local_r * dst_w;
            let y1_off = local_r1 * dst_w;
            let uv_row_off = (local_r / 2) * dst_w;

            for col in (0..dst_w).step_by(2) {
                let col1 = (col + 1).min(dst_w - 1);
                let i0 = col * 4;
                let i1 = col1 * 4;

                let (b00, g00, r00) = (s0[i0] as i32, s0[i0 + 1] as i32, s0[i0 + 2] as i32);
                let (b01, g01, r01) = (s0[i1] as i32, s0[i1 + 1] as i32, s0[i1 + 2] as i32);
                let (b10, g10, r10) = (s1[i0] as i32, s1[i0 + 1] as i32, s1[i0 + 2] as i32);
                let (b11, g11, r11) = (s1[i1] as i32, s1[i1 + 1] as i32, s1[i1 + 2] as i32);

                y_chunk[y0_off + col] = rgb_to_y709(r00, g00, b00);
                y_chunk[y0_off + col1] = rgb_to_y709(r01, g01, b01);
                y_chunk[y1_off + col] = rgb_to_y709(r10, g10, b10);
                y_chunk[y1_off + col1] = rgb_to_y709(r11, g11, b11);

                let r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
                let g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
                let b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;
                let (u, v) = rgb_to_uv709(r_avg, g_avg, b_avg);
                uv_chunk[uv_row_off + col] = u;
                uv_chunk[uv_row_off + col + 1] = v;
            }
        }
        return;
    }

    let step_x = ((src_w.saturating_sub(1)) << 8) / dst_w.saturating_sub(1).max(1);
    let step_y = ((src_h.saturating_sub(1)) << 8) / dst_h.saturating_sub(1).max(1);

    for row in (row_start..row_end).step_by(2) {
        let local_r = row - row_start;
        let row1 = (row + 1).min(dst_h - 1);
        let local_r1 = (local_r + 1).min(row_end - row_start - 1);
        let fy0 = row * step_y;
        let fy1 = row1 * step_y;
        let y0_off = local_r * dst_w;
        let y1_off = local_r1 * dst_w;
        let uv_row_off = (local_r / 2) * dst_w;

        for col in (0..dst_w).step_by(2) {
            let col1 = (col + 1).min(dst_w - 1);
            let fx0 = col * step_x;
            let fx1 = col1 * step_x;

            let (r00, g00, b00) = sample_bilinear_rgb(bgra, src_w, src_h, stride, fx0, fy0);
            let (r01, g01, b01) = sample_bilinear_rgb(bgra, src_w, src_h, stride, fx1, fy0);
            let (r10, g10, b10) = sample_bilinear_rgb(bgra, src_w, src_h, stride, fx0, fy1);
            let (r11, g11, b11) = sample_bilinear_rgb(bgra, src_w, src_h, stride, fx1, fy1);

            y_chunk[y0_off + col] = rgb_to_y709(r00, g00, b00);
            y_chunk[y0_off + col1] = rgb_to_y709(r01, g01, b01);
            y_chunk[y1_off + col] = rgb_to_y709(r10, g10, b10);
            y_chunk[y1_off + col1] = rgb_to_y709(r11, g11, b11);

            let r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
            let g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
            let b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;
            let (u, v) = rgb_to_uv709(r_avg, g_avg, b_avg);
            uv_chunk[uv_row_off + col] = u;
            uv_chunk[uv_row_off + col + 1] = v;
        }
    }
}

/// Fast BT.709 NV12 -> BGRA8 converter for Windows Media Foundation decoder output.
pub fn nv12_to_bgra(nv12: &[u8], width: usize, height: usize) -> Vec<u8> {
    let y_size = width * height;
    let mut bgra = vec![255u8; y_size * 4];
    if nv12.len() < y_size + y_size / 2 {
        return bgra;
    }
    let y_plane = &nv12[..y_size];
    let uv_plane = &nv12[y_size..];
    for row in 0..height {
        for col in 0..width {
            let y = (y_plane[row * width + col] as i32 - 16).max(0);
            let uv_off = (row / 2) * width + (col & !1);
            let u = uv_plane[uv_off] as i32 - 128;
            let v = uv_plane[uv_off + 1] as i32 - 128;
            let r = (298 * y + 459 * v + 128) >> 8;
            let g = (298 * y - 55 * u - 136 * v + 128) >> 8;
            let b = (298 * y + 541 * u + 128) >> 8;
            let dst = (row * width + col) * 4;
            bgra[dst] = b.clamp(0, 255) as u8;
            bgra[dst + 1] = g.clamp(0, 255) as u8;
            bgra[dst + 2] = r.clamp(0, 255) as u8;
            bgra[dst + 3] = 255;
        }
    }
    bgra
}

/// Native Windows Media Foundation low-latency video encoder.
///
/// Supports TWO paths:
/// 1. **Zero-copy D3D11-aware Hardware Async MFT** (`new_d3d11_hw` + `encode_nv12_texture`):
///    Attaches an `IMFDXGIDeviceManager` bound to the capturer's `ID3D11Device` and feeds VRAM
///    NV12 textures directly via `MFCreateDXGISurfaceBuffer` (ideal for Intel QSV & universal GPU fallback).
/// 2. **Universal CPU / System-Memory MFT** (`new` + `encode_bgra`):
///    Tries hardware async MFTs then built-in Windows synchronous H.264 MFT so black screens never occur.
pub struct WindowsMfEncoder {
    mft: IMFTransform,
    codec_api: Option<ICodecAPI>,
    event_gen: Option<IMFMediaEventGenerator>,
    _dxgi_mgr: Option<IMFDXGIDeviceManager>,
    is_async_hw: bool,
    is_d3d11_bound: bool,
    pending_input_requests: u32,
    consecutive_async_errors: u32,
    codec: VideoCodec,
    src_width: u16,
    src_height: u16,
    enc_width: u16,
    enc_height: u16,
    bitrate_bps: u32,
    start_time: Instant,
    last_pts_hns: Option<i64>,
    fps: u8,
    mft_provides_samples: bool,
    min_out_buf_size: u32,
}

unsafe impl Send for WindowsMfEncoder {}

impl WindowsMfEncoder {
    /// Creates a D3D11-bound zero-copy hardware async Media Foundation encoder (Intel QSV / GPU MFT).
    pub fn new_d3d11_hw(cfg: EncoderConfig, device: &ID3D11Device) -> Result<Self> {
        ensure_mf_init()?;
        let even_w = (cfg.width & !1).max(16);
        let even_h = (cfg.height & !1).max(16);

        let mut codec_order = Vec::with_capacity(3);
        codec_order.push(cfg.codec);
        if cfg.codec != VideoCodec::H265 {
            codec_order.push(VideoCodec::H265);
        }
        if cfg.codec != VideoCodec::H264 {
            codec_order.push(VideoCodec::H264);
        }

        let mut last_err = CodecError::Init("no D3D11-aware hardware MFT candidate tried".into());
        for codec in codec_order {
            match Self::try_init_async_hw(
                codec,
                cfg.width,
                cfg.height,
                even_w,
                even_h,
                cfg.bitrate_bps,
                cfg.fps,
                Some(device),
            ) {
                Ok(enc) => {
                    tracing::info!(
                        ?codec,
                        d3d11_zero_copy = enc.is_d3d11_bound,
                        enc_w = even_w,
                        enc_h = even_h,
                        bitrate_bps = cfg.bitrate_bps,
                        "Windows Media Foundation D3D11 hardware encoder initialized"
                    );
                    return Ok(enc);
                }
                Err(e) => {
                    tracing::warn!(
                        ?codec,
                        enc_w = even_w,
                        enc_h = even_h,
                        error = %e,
                        "D3D11 hardware MFT candidate failed; trying next"
                    );
                    last_err = e;
                }
            }
        }
        Err(last_err)
    }

    pub fn new(cfg: EncoderConfig) -> Result<Self> {
        ensure_mf_init()?;
        let even_w = (cfg.width & !1).max(16);
        let even_h = (cfg.height & !1).max(16);

        let mut candidates: Vec<(bool, VideoCodec, u16, u16)> = Vec::new();
        if cfg.codec == VideoCodec::Av1 {
            candidates.push((true, VideoCodec::Av1, even_w, even_h));
        }
        if cfg.codec == VideoCodec::H265 || cfg.codec == VideoCodec::Av1 {
            candidates.push((true, VideoCodec::H265, even_w, even_h));
        }
        candidates.push((true, VideoCodec::H264, even_w, even_h));
        candidates.push((false, VideoCodec::H264, even_w, even_h));
        if even_w > 1920 || even_h > 1080 {
            let scaled_h = (((even_h as u32) * 1920 / (even_w as u32)) as u16 & !1).max(16);
            candidates.push((false, VideoCodec::H264, 1920, scaled_h.min(1080)));
        }

        let mut last_err = CodecError::Init("no encoder candidate tried".into());
        for (want_async_hw, codec, enc_w, enc_h) in candidates {
            let res = if want_async_hw {
                Self::try_init_async_hw(
                    codec,
                    cfg.width,
                    cfg.height,
                    enc_w,
                    enc_h,
                    cfg.bitrate_bps,
                    cfg.fps,
                    None,
                )
            } else {
                Self::try_init_sync(
                    codec,
                    cfg.width,
                    cfg.height,
                    enc_w,
                    enc_h,
                    cfg.bitrate_bps,
                    cfg.fps,
                )
            };
            match res {
                Ok(enc) => {
                    tracing::info!(
                        ?codec,
                        hardware_async = enc.is_async_hw,
                        src_w = cfg.width,
                        src_h = cfg.height,
                        enc_w,
                        enc_h,
                        bitrate_bps = cfg.bitrate_bps,
                        "Windows Media Foundation encoder initialized"
                    );
                    return Ok(enc);
                }
                Err(e) => {
                    tracing::warn!(
                        ?codec,
                        want_async_hw,
                        enc_w,
                        enc_h,
                        error = %e,
                        "MF encoder candidate failed; trying next"
                    );
                    last_err = e;
                }
            }
        }
        Err(last_err)
    }

    pub fn is_d3d11_bound(&self) -> bool {
        self.is_d3d11_bound
    }

    #[allow(clippy::too_many_arguments)]
    fn try_init_async_hw(
        codec: VideoCodec,
        src_width: u16,
        src_height: u16,
        enc_width: u16,
        enc_height: u16,
        bitrate_bps: u32,
        fps: u8,
        d3d_device: Option<&ID3D11Device>,
    ) -> Result<Self> {
        let mfts = Self::enumerate_mfts(
            codec,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
        )?;
        let fps = fps.clamp(15, 120);
        let mut last_err = CodecError::Init(format!(
            "no hardware async MFT accepted {codec:?} {enc_width}x{enc_height}"
        ));

        for mft in mfts {
            match Self::configure_mft(
                mft,
                true,
                codec,
                src_width,
                src_height,
                enc_width,
                enc_height,
                bitrate_bps,
                fps,
                d3d_device,
            ) {
                Ok(mut enc) => {
                    // When D3D11-bound, require the MFT to have accepted IMFDXGIDeviceManager;
                    // CPU-memory async MFTs run the live self-test to catch buggy drivers immediately.
                    if d3d_device.is_some() {
                        if enc.is_d3d11_bound {
                            return Ok(enc);
                        }
                        last_err = CodecError::Init(
                            "hardware async MFT did not accept D3D11 device manager".into(),
                        );
                    } else {
                        match enc.probe_async_self_test() {
                            Ok(()) => return Ok(enc),
                            Err(e) => {
                                tracing::warn!(
                                    ?codec,
                                    enc_w = enc_width,
                                    enc_h = enc_height,
                                    error = %e,
                                    "hardware async MFT failed live self-test; skipping"
                                );
                                last_err = e;
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        ?codec,
                        enc_w = enc_width,
                        enc_h = enc_height,
                        error = %e,
                        "hardware async MFT configure attempt failed"
                    );
                    last_err = e;
                }
            }
        }
        Err(last_err)
    }

    fn try_init_sync(
        codec: VideoCodec,
        src_width: u16,
        src_height: u16,
        enc_width: u16,
        enc_height: u16,
        bitrate_bps: u32,
        fps: u8,
    ) -> Result<Self> {
        let mfts = Self::enumerate_mfts(
            codec,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
        )?;
        let fps = fps.clamp(15, 120);
        let mut last_err = CodecError::Init(format!(
            "no sync MFT accepted {codec:?} {enc_width}x{enc_height}"
        ));

        for mft in mfts {
            match Self::configure_mft(
                mft,
                false,
                codec,
                src_width,
                src_height,
                enc_width,
                enc_height,
                bitrate_bps,
                fps,
                None,
            ) {
                Ok(enc) => return Ok(enc),
                Err(e) => {
                    tracing::warn!(
                        ?codec,
                        enc_w = enc_width,
                        enc_h = enc_height,
                        error = %e,
                        "sync MFT configure attempt failed"
                    );
                    last_err = e;
                }
            }
        }
        Err(last_err)
    }

    #[allow(clippy::too_many_arguments)]
    fn configure_mft(
        mft: IMFTransform,
        is_async_hw: bool,
        codec: VideoCodec,
        src_width: u16,
        src_height: u16,
        enc_width: u16,
        enc_height: u16,
        bitrate_bps: u32,
        fps: u8,
        d3d_device: Option<&ID3D11Device>,
    ) -> Result<Self> {
        unsafe {
            let mut dxgi_mgr: Option<IMFDXGIDeviceManager> = None;
            let mut is_d3d11_bound = false;

            let event_gen = if is_async_hw {
                let attrs = mft
                    .GetAttributes()
                    .map_err(|e| CodecError::Init(format!("GetAttributes: {e}")))?;
                attrs
                    .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                    .map_err(|e| CodecError::Init(format!("MF_TRANSFORM_ASYNC_UNLOCK: {e}")))?;

                if let Some(dev) = d3d_device {
                    let d3d_aware = attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0;
                    if d3d_aware {
                        let mut reset_token = 0u32;
                        let mut mgr_opt = None;
                        if MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr_opt).is_ok() {
                            if let Some(mgr) = mgr_opt {
                                if mgr.ResetDevice(dev, reset_token).is_ok()
                                    && mft
                                        .ProcessMessage(
                                            MFT_MESSAGE_SET_D3D_MANAGER,
                                            mgr.as_raw() as usize,
                                        )
                                        .is_ok()
                                {
                                    dxgi_mgr = Some(mgr);
                                    is_d3d11_bound = true;
                                }
                            }
                        }
                    }
                }

                let eg = mft
                    .cast::<IMFMediaEventGenerator>()
                    .map_err(|e| CodecError::Init(format!("cast IMFMediaEventGenerator: {e}")))?;
                Some(eg)
            } else {
                None
            };

            let quality_vs_speed: u32 = if !is_async_hw && (enc_width > 1920 || enc_height > 1080) {
                45
            } else {
                70
            };

            let apply_codec_tuning = |api: &ICodecAPI, bps: u32| {
                let low_lat = VARIANT::from(true);
                let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &low_lat);
                let rc_mode = VARIANT::from(1u32); // PeakConstrainedVBR
                let _ = api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &rc_mode);
                let mean_br = VARIANT::from(bps);
                let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &mean_br);
                let max_br = VARIANT::from(((bps as f64) * 1.35) as u32);
                let _ = api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &max_br);
                let qvs = VARIANT::from(quality_vs_speed);
                let _ = api.SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &qvs);
                let gop = VARIANT::from(600u32);
                let _ = api.SetValue(&CODECAPI_AVEncMPVGOPSize, &gop);
                if codec == VideoCodec::H264 {
                    let cabac = VARIANT::from(true);
                    let _ = api.SetValue(&CODECAPI_AVEncH264CABACEnable, &cabac);
                }
            };

            let codec_api = mft.cast::<ICodecAPI>().ok();
            if let Some(api) = &codec_api {
                apply_codec_tuning(api, bitrate_bps);
            }

            let subtype = codec_to_mf_subtype(codec);
            let build_out_type = |with_profile: Option<u32>| -> Result<IMFMediaType> {
                let out_type: IMFMediaType = MFCreateMediaType()
                    .map_err(|e| CodecError::Init(format!("MFCreateMediaType out: {e}")))?;
                out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok();
                out_type.SetGUID(&MF_MT_SUBTYPE, &subtype).ok();
                out_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps).ok();
                out_type
                    .SetUINT64(
                        &MF_MT_FRAME_SIZE,
                        pack_u64(enc_width as u32, enc_height as u32),
                    )
                    .ok();
                out_type
                    .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps as u32, 1))
                    .ok();
                out_type.SetUINT32(&MF_MT_INTERLACE_MODE, 2).ok(); // Progressive
                out_type.SetUINT32(&MF_MT_YUV_MATRIX, 2).ok(); // BT.709
                out_type.SetUINT32(&MF_MT_VIDEO_PRIMARIES, 2).ok(); // BT.709
                out_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, 2).ok(); // 16-235
                if let Some(prof) = with_profile {
                    out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, prof).ok();
                }
                Ok(out_type)
            };

            let out_ok = if codec == VideoCodec::H264 {
                let t100 = build_out_type(Some(100))?;
                mft.SetOutputType(0, &t100, 0)
                    .or_else(|_| {
                        let t77 = build_out_type(Some(77))
                            .map_err(|_| windows::core::Error::from_win32())?;
                        mft.SetOutputType(0, &t77, 0)
                    })
                    .or_else(|_| {
                        let t66 = build_out_type(Some(66))
                            .map_err(|_| windows::core::Error::from_win32())?;
                        mft.SetOutputType(0, &t66, 0)
                    })
                    .or_else(|_| {
                        let t_none = build_out_type(None)
                            .map_err(|_| windows::core::Error::from_win32())?;
                        mft.SetOutputType(0, &t_none, 0)
                    })
            } else {
                let t = build_out_type(None)?;
                mft.SetOutputType(0, &t, 0)
            };
            out_ok.map_err(|e| {
                CodecError::Init(format!("SetOutputType({enc_width}x{enc_height}): {e}"))
            })?;

            let in_type: IMFMediaType = MFCreateMediaType()
                .map_err(|e| CodecError::Init(format!("MFCreateMediaType in: {e}")))?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok();
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).ok();
            in_type
                .SetUINT64(
                    &MF_MT_FRAME_SIZE,
                    pack_u64(enc_width as u32, enc_height as u32),
                )
                .ok();
            in_type
                .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps as u32, 1))
                .ok();
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, 2).ok();
            in_type.SetUINT32(&MF_MT_YUV_MATRIX, 2).ok(); // BT.709
            in_type.SetUINT32(&MF_MT_VIDEO_PRIMARIES, 2).ok(); // BT.709
            in_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, 2).ok(); // 16-235
            mft.SetInputType(0, &in_type, 0).map_err(|e| {
                CodecError::Init(format!("SetInputType({enc_width}x{enc_height}): {e}"))
            })?;

            if let Some(api) = &codec_api {
                apply_codec_tuning(api, bitrate_bps);
            }

            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .ok();
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .ok();

            let stream_info = mft.GetOutputStreamInfo(0).unwrap_or_default();
            let provide_mask = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            let mft_provides_samples = (stream_info.dwFlags & provide_mask) != 0;
            let min_out_buf_size = stream_info.cbSize.max(4 * 1024 * 1024);

            Ok(Self {
                mft,
                codec_api,
                event_gen,
                _dxgi_mgr: dxgi_mgr,
                is_async_hw,
                is_d3d11_bound,
                pending_input_requests: 0,
                consecutive_async_errors: 0,
                codec,
                src_width,
                src_height,
                enc_width,
                enc_height,
                bitrate_bps,
                start_time: Instant::now(),
                last_pts_hns: None,
                fps,
                mft_provides_samples,
                min_out_buf_size,
            })
        }
    }

    fn enumerate_mfts(
        codec: VideoCodec,
        flags: windows::Win32::Media::MediaFoundation::MFT_ENUM_FLAG,
    ) -> Result<Vec<IMFTransform>> {
        unsafe {
            let subtype = codec_to_mf_subtype(codec);
            let out_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: subtype,
            };
            let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                flags,
                None,
                Some(&out_info),
                &mut activates,
                &mut count,
            )
            .map_err(|e| CodecError::Init(format!("MFTEnumEx encoder failed: {e}")))?;

            if count == 0 || activates.is_null() {
                return Err(CodecError::Init(format!(
                    "no Media Foundation encoder found for {codec:?}"
                )));
            }
            let slice = std::slice::from_raw_parts(activates, count as usize);
            let mut out = Vec::new();
            for act in slice.iter().flatten() {
                if let Ok(mft) = act.ActivateObject::<IMFTransform>() {
                    out.push(mft);
                }
            }
            CoTaskMemFree(Some(activates as *const _));
            if out.is_empty() {
                return Err(CodecError::Init(
                    "failed to activate any MFT encoder".into(),
                ));
            }
            Ok(out)
        }
    }

    fn probe_async_self_test(&mut self) -> Result<()> {
        let nv12_len = (self.enc_width as usize) * (self.enc_height as usize) * 3 / 2;
        let test_nv12 = vec![128u8; nv12_len];
        let overall_deadline = Instant::now() + Duration::from_millis(450);
        for _ in 0..4 {
            let rem = overall_deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let sample = self.build_cpu_input_sample(&test_nv12)?;
            match self.encode_sample_async(&sample, true, rem.min(Duration::from_millis(200))) {
                Ok(pkt) if !pkt.bitstream.is_empty() => {
                    self.start_time = Instant::now();
                    self.last_pts_hns = None;
                    return Ok(());
                }
                Ok(_) => {}
                Err(CodecError::Encode(ref msg)) if msg.contains("priming") => continue,
                Err(e) => return Err(CodecError::Init(format!("async self-test failed: {e}"))),
            }
        }
        Err(CodecError::Init(
            "async GPU MFT timed out during startup self-test".into(),
        ))
    }

    fn pull_output_sample(&self) -> Result<EncodedPacket> {
        unsafe {
            let provided = if self.mft_provides_samples {
                None
            } else {
                let out_sample = MFCreateSample()
                    .map_err(|e| CodecError::Encode(format!("out MFCreateSample: {e}")))?;
                let out_buf = MFCreateMemoryBuffer(self.min_out_buf_size)
                    .map_err(|e| CodecError::Encode(format!("out MFCreateMemoryBuffer: {e}")))?;
                out_sample.AddBuffer(&out_buf).ok();
                Some(out_sample)
            };

            let mut out_data = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(provided),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            match self.mft.ProcessOutput(0, &mut out_data, &mut status) {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    let _ = std::mem::ManuallyDrop::take(&mut out_data[0].pSample);
                    return Err(CodecError::Encode("MFT priming (need more input)".into()));
                }
                Err(e) => {
                    let _ = std::mem::ManuallyDrop::take(&mut out_data[0].pSample);
                    return Err(CodecError::Encode(format!("ProcessOutput: {e}")));
                }
            }

            let produced = std::mem::ManuallyDrop::take(&mut out_data[0].pSample)
                .ok_or_else(|| CodecError::Encode("null output sample".into()))?;
            let media_buf = produced
                .ConvertToContiguousBuffer()
                .map_err(|e| CodecError::Encode(format!("ConvertToContiguousBuffer: {e}")))?;

            let mut ptr = std::ptr::null_mut();
            let mut cur_len = 0u32;
            media_buf
                .Lock(&mut ptr, None, Some(&mut cur_len))
                .map_err(|e| CodecError::Encode(format!("out Lock: {e}")))?;
            if cur_len == 0 {
                media_buf.Unlock().ok();
                return Err(CodecError::Encode("MFT returned 0-byte sample".into()));
            }
            let bytes = Bytes::copy_from_slice(std::slice::from_raw_parts(ptr, cur_len as usize));
            media_buf.Unlock().ok();

            let is_kf = is_annexb_keyframe(&bytes, self.codec);
            Ok(EncodedPacket {
                codec: self.codec,
                is_keyframe: is_kf,
                bitstream: bytes,
            })
        }
    }

    fn next_pts_and_dur(&mut self) -> (i64, i64) {
        let nominal_dur = 10_000_000i64 / (self.fps as i64).max(15);
        let raw_pts = (self.start_time.elapsed().as_nanos() / 100) as i64;
        let (pts, dur) = match self.last_pts_hns {
            None => (0i64, nominal_dur),
            Some(prev) => {
                let delta = (raw_pts - prev).clamp(nominal_dur / 2, 5_000_000);
                (prev + delta, delta)
            }
        };
        self.last_pts_hns = Some(pts);
        (pts, dur)
    }

    fn build_cpu_input_sample(&mut self, nv12: &[u8]) -> Result<IMFSample> {
        unsafe {
            let sample = MFCreateSample()
                .map_err(|e| CodecError::Encode(format!("MFCreateSample: {e}")))?;
            let buffer = MFCreateMemoryBuffer(nv12.len() as u32)
                .map_err(|e| CodecError::Encode(format!("MFCreateMemoryBuffer: {e}")))?;
            let mut dst_ptr = std::ptr::null_mut();
            buffer
                .Lock(&mut dst_ptr, None, None)
                .map_err(|e| CodecError::Encode(format!("buffer Lock: {e}")))?;
            std::ptr::copy_nonoverlapping(nv12.as_ptr(), dst_ptr, nv12.len());
            buffer.Unlock().ok();
            buffer.SetCurrentLength(nv12.len() as u32).ok();
            sample.AddBuffer(&buffer).ok();

            let (pts, dur) = self.next_pts_and_dur();
            sample.SetSampleTime(pts).ok();
            sample.SetSampleDuration(dur).ok();
            Ok(sample)
        }
    }

    fn build_d3d11_input_sample(&mut self, nv12_tex: &ID3D11Texture2D) -> Result<IMFSample> {
        unsafe {
            let sample = MFCreateSample()
                .map_err(|e| CodecError::Encode(format!("MFCreateSample(D3D11): {e}")))?;
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, nv12_tex, 0, false)
                .map_err(|e| CodecError::Encode(format!("MFCreateDXGISurfaceBuffer: {e}")))?;
            sample
                .AddBuffer(&buffer)
                .map_err(|e| CodecError::Encode(format!("AddBuffer(DXGI): {e}")))?;

            let (pts, dur) = self.next_pts_and_dur();
            sample.SetSampleTime(pts).ok();
            sample.SetSampleDuration(dur).ok();
            Ok(sample)
        }
    }

    /// Zero-copy VRAM NV12 texture encode through a D3D11-bound async hardware MFT.
    pub fn encode_nv12_texture(
        &mut self,
        nv12_tex: &ID3D11Texture2D,
        force_keyframe: bool,
    ) -> Result<EncodedPacket> {
        if !self.is_d3d11_bound {
            return Err(CodecError::Encode(
                "WindowsMfEncoder is not D3D11-bound".into(),
            ));
        }
        let sample = self.build_d3d11_input_sample(nv12_tex)?;
        self.encode_sample_async(&sample, force_keyframe, Duration::from_millis(90))
    }

    fn encode_sample_async(
        &mut self,
        sample: &IMFSample,
        force_keyframe: bool,
        timeout: Duration,
    ) -> Result<EncodedPacket> {
        let eg = self
            .event_gen
            .as_ref()
            .ok_or_else(|| CodecError::Encode("missing async IMFMediaEventGenerator".into()))?
            .clone();
        let deadline = Instant::now() + timeout;

        while self.pending_input_requests == 0 {
            if Instant::now() >= deadline {
                return Err(CodecError::Encode(
                    "async MFT timed out waiting for NeedInput".into(),
                ));
            }
            match unsafe { eg.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(ev) => {
                    let ev_type = unsafe { ev.GetType().unwrap_or(0) };
                    if ev_type == METransformNeedInput.0 as u32 {
                        self.pending_input_requests += 1;
                    } else if ev_type == METransformHaveOutput.0 as u32 {
                        let _ = self.pull_output_sample();
                    }
                }
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    std::thread::yield_now();
                }
                Err(e) => {
                    return Err(CodecError::Encode(format!("async GetEvent(in): {e}")));
                }
            }
        }

        unsafe {
            if force_keyframe {
                if let Some(api) = &self.codec_api {
                    let kf = VARIANT::from(1u32);
                    let _ = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &kf);
                }
            }
            self.pending_input_requests = self.pending_input_requests.saturating_sub(1);
            self.mft
                .ProcessInput(0, sample, 0)
                .map_err(|e| CodecError::Encode(format!("async ProcessInput: {e}")))?;
        }

        let mut saw_extra_need_input_at: Option<Instant> = None;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(CodecError::Encode(
                    "async MFT timed out waiting for HaveOutput".into(),
                ));
            }
            if let Some(t_need) = saw_extra_need_input_at {
                if now.duration_since(t_need) >= Duration::from_millis(25) {
                    return Err(CodecError::Encode(
                        "async MFT priming (need more input)".into(),
                    ));
                }
            }
            match unsafe { eg.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(ev) => {
                    let ev_type = unsafe { ev.GetType().unwrap_or(0) };
                    if ev_type == METransformHaveOutput.0 as u32 {
                        return self.pull_output_sample();
                    } else if ev_type == METransformNeedInput.0 as u32 {
                        self.pending_input_requests += 1;
                        if saw_extra_need_input_at.is_none() {
                            saw_extra_need_input_at = Some(now);
                        }
                    }
                }
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    std::thread::yield_now();
                }
                Err(e) => {
                    return Err(CodecError::Encode(format!("async GetEvent(out): {e}")));
                }
            }
        }
    }

    fn encode_nv12_sync(&mut self, nv12: &[u8], force_keyframe: bool) -> Result<EncodedPacket> {
        unsafe {
            if force_keyframe {
                if let Some(api) = &self.codec_api {
                    let kf = VARIANT::from(1u32);
                    let _ = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &kf);
                }
            }
            let sample = self.build_cpu_input_sample(nv12)?;
            self.mft
                .ProcessInput(0, &sample, 0)
                .map_err(|e| CodecError::Encode(format!("ProcessInput: {e}")))?;
        }
        self.pull_output_sample()
    }

    fn fallback_to_sync_h264(&mut self) -> Result<()> {
        tracing::warn!(
            codec = ?self.codec,
            enc_w = self.enc_width,
            enc_h = self.enc_height,
            "hardware async MFT errored mid-stream; switching seamlessly to sync H.264"
        );
        let fallback = Self::try_init_sync(
            VideoCodec::H264,
            self.src_width,
            self.src_height,
            self.enc_width,
            self.enc_height,
            self.bitrate_bps,
            self.fps,
        )?;
        *self = fallback;
        Ok(())
    }
}

impl VideoEncoder for WindowsMfEncoder {
    fn codec(&self) -> VideoCodec {
        self.codec
    }

    fn output_size(&self) -> (u16, u16) {
        (self.enc_width, self.enc_height)
    }

    fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<()> {
        self.bitrate_bps = bitrate_bps;
        if let Some(api) = &self.codec_api {
            unsafe {
                let br = VARIANT::from(bitrate_bps);
                let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &br);
                let max_br = VARIANT::from(((bitrate_bps as f64) * 1.35) as u32);
                let _ = api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &max_br);
            }
        }
        Ok(())
    }

    fn encode_bgra(
        &mut self,
        bgra: &[u8],
        stride: u32,
        force_keyframe: bool,
    ) -> Result<EncodedPacket> {
        let nv12 = bgra_to_nv12_scaled(
            bgra,
            self.src_width as usize,
            self.src_height as usize,
            stride as usize,
            self.enc_width as usize,
            self.enc_height as usize,
        );
        if self.is_async_hw {
            let sample = self.build_cpu_input_sample(&nv12)?;
            match self.encode_sample_async(&sample, force_keyframe, Duration::from_millis(90)) {
                Ok(pkt) => {
                    self.consecutive_async_errors = 0;
                    Ok(pkt)
                }
                Err(e) => {
                    self.consecutive_async_errors += 1;
                    if self.consecutive_async_errors >= 4 && self.fallback_to_sync_h264().is_ok() {
                        return self.encode_nv12_sync(&nv12, true);
                    }
                    Err(e)
                }
            }
        } else {
            self.encode_nv12_sync(&nv12, force_keyframe)
        }
    }
}

/// Native Windows Media Foundation H.265/H.264/AV1 decoder with optional D3D11VA zero-copy VRAM
/// output (`IMFDXGIDeviceManager` + GPU-to-GPU 3-slot SRV texture ring so D3D11VA DPB never stalls).
pub struct WindowsMfDecoder {
    mft: IMFTransform,
    codec: VideoCodec,
    width: u16,
    height: u16,
    mft_provides_samples: bool,
    _dxgi_mgr: Option<IMFDXGIDeviceManager>,
    d3d_device: Option<ID3D11Device>,
    d3d_context: Option<ID3D11DeviceContext>,
    /// 3-slot GPU NV12 texture ring (`D3D11_BIND_SHADER_RESOURCE`) decoupled from D3D11VA DPB.
    gpu_out_ring: Vec<ID3D11Texture2D>,
    ring_idx: usize,
}

unsafe impl Send for WindowsMfDecoder {}

impl WindowsMfDecoder {
    pub fn new(codec: VideoCodec, width: u16, height: u16) -> Result<Self> {
        Self::new_with_d3d11(codec, width, height, None)
    }

    pub fn new_with_d3d11(
        codec: VideoCodec,
        width: u16,
        height: u16,
        d3d_device: Option<ID3D11Device>,
    ) -> Result<Self> {
        ensure_mf_init()?;
        unsafe {
            let subtype = codec_to_mf_subtype(codec);
            let in_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: subtype,
            };
            let flags = if d3d_device.is_some() {
                MFT_ENUM_FLAG_HARDWARE
                    | MFT_ENUM_FLAG_SYNCMFT
                    | MFT_ENUM_FLAG_LOCALMFT
                    | MFT_ENUM_FLAG_SORTANDFILTER
            } else {
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER
            };
            let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_DECODER,
                flags,
                Some(&in_info),
                None,
                &mut activates,
                &mut count,
            )
            .map_err(|e| CodecError::Init(format!("MFTEnumEx decoder failed: {e}")))?;
            if count == 0 || activates.is_null() {
                return Err(CodecError::Init(format!(
                    "no Media Foundation video decoder found for {codec:?}"
                )));
            }
            let slice = std::slice::from_raw_parts(activates, count as usize);
            let mut found = None;
            for act in slice.iter().flatten() {
                if let Ok(mft) = act.ActivateObject::<IMFTransform>() {
                    found = Some(mft);
                    break;
                }
            }
            CoTaskMemFree(Some(activates as *const _));
            let mft = found
                .ok_or_else(|| CodecError::Init("failed to activate MFT decoder".into()))?;

            // Enable 0-frame low-latency decode before setting media types.
            if let Ok(attrs) = mft.GetAttributes() {
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            if let Ok(api) = mft.cast::<ICodecAPI>() {
                let low_lat = VARIANT::from(true);
                let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &low_lat);
            }

            // Bind shared D3D11Device for zero-copy D3D11VA hardware decoding when available.
            let mut dxgi_mgr: Option<IMFDXGIDeviceManager> = None;
            let mut bound_dev: Option<ID3D11Device> = None;
            let mut bound_ctx: Option<ID3D11DeviceContext> = None;
            if let Some(dev) = d3d_device {
                let d3d_aware = mft
                    .GetAttributes()
                    .ok()
                    .and_then(|a| a.GetUINT32(&MF_SA_D3D11_AWARE).ok())
                    .unwrap_or(0)
                    != 0;
                if d3d_aware {
                    let mut reset_token = 0u32;
                    let mut mgr_opt = None;
                    if MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr_opt).is_ok() {
                        if let Some(mgr) = mgr_opt {
                            if mgr.ResetDevice(&dev, reset_token).is_ok()
                                && mft
                                    .ProcessMessage(
                                        MFT_MESSAGE_SET_D3D_MANAGER,
                                        mgr.as_raw() as usize,
                                    )
                                    .is_ok()
                            {
                                if let Ok(ctx) = dev.GetImmediateContext() {
                                    tracing::info!(
                                        ?codec,
                                        width,
                                        height,
                                        "Windows D3D11VA zero-copy hardware video decoder enabled"
                                    );
                                    dxgi_mgr = Some(mgr);
                                    bound_dev = Some(dev);
                                    bound_ctx = Some(ctx);
                                }
                            }
                        }
                    }
                }
            }

            let in_type = MFCreateMediaType()
                .map_err(|e| CodecError::Init(format!("MFCreateMediaType dec in: {e}")))?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok();
            in_type.SetGUID(&MF_MT_SUBTYPE, &subtype).ok();
            in_type
                .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width as u32, height as u32))
                .ok();
            mft.SetInputType(0, &in_type, 0)
                .map_err(|e| CodecError::Init(format!("dec SetInputType: {e}")))?;

            Self::configure_output_format(&mft, width, height, bound_dev.is_some());
            mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0).ok();
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .ok();
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .ok();

            let stream_info = mft.GetOutputStreamInfo(0).unwrap_or_default();
            let provide_mask = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            let mft_provides_samples = (stream_info.dwFlags & provide_mask) != 0;

            Ok(Self {
                mft,
                codec,
                width,
                height,
                mft_provides_samples,
                _dxgi_mgr: dxgi_mgr,
                d3d_device: bound_dev,
                d3d_context: bound_ctx,
                gpu_out_ring: Vec::new(),
                ring_idx: 0,
            })
        }
    }

    unsafe fn ensure_gpu_out_ring(
        &mut self,
        w: u32,
        h: u32,
        dxgi_fmt: DXGI_FORMAT,
    ) -> Option<ID3D11Texture2D> {
        let dev = self.d3d_device.as_ref()?;
        let need_alloc = self.gpu_out_ring.is_empty() || {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            self.gpu_out_ring[0].GetDesc(&mut d);
            d.Width != w || d.Height != h || d.Format != dxgi_fmt
        };
        if need_alloc {
            self.gpu_out_ring.clear();
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: dxgi_fmt,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            for _ in 0..3 {
                let mut tex = None;
                if dev.CreateTexture2D(&desc, None, Some(&mut tex)).is_err() {
                    self.gpu_out_ring.clear();
                    return None;
                }
                self.gpu_out_ring.push(tex?);
            }
            self.ring_idx = 0;
        }
        let slot = self.ring_idx % self.gpu_out_ring.len();
        self.ring_idx = self.ring_idx.wrapping_add(1);
        Some(self.gpu_out_ring[slot].clone())
    }

    unsafe fn try_extract_d3d11_frame(&mut self, produced: &IMFSample) -> Option<DecodedFrame> {
        let dev = self.d3d_device.clone()?;
        let ctx = self.d3d_context.clone()?;
        let buf = produced.GetBufferByIndex(0).ok()?;
        let dxgi_buf: IMFDXGIBuffer = buf.cast().ok()?;
        let mut raw_tex: *mut std::ffi::c_void = std::ptr::null_mut();
        dxgi_buf
            .GetResource(&ID3D11Texture2D::IID, &mut raw_tex)
            .ok()?;
        if raw_tex.is_null() {
            return None;
        }
        let src_tex = ID3D11Texture2D::from_raw(raw_tex);
        let subresource = dxgi_buf.GetSubresourceIndex().unwrap_or(0);
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        src_tex.GetDesc(&mut src_desc);
        let is_p010 = src_desc.Format == DXGI_FORMAT_P010;
        let dxgi_fmt = if is_p010 {
            DXGI_FORMAT_P010
        } else {
            DXGI_FORMAT_NV12
        };

        let w = (self.width as u32 & !1).max(2);
        let h = (self.height as u32 & !1).max(2);
        let dst_tex = self.ensure_gpu_out_ring(w, h, dxgi_fmt)?;

        let src_box = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: w,
            bottom: h,
            back: 1,
        };
        // GPU-to-GPU VRAM copy (<0.08ms) decouples downstream rendering from D3D11VA DPB pool!
        ctx.CopySubresourceRegion(&dst_tex, 0, 0, 0, 0, &src_tex, subresource, Some(&src_box));

        Some(DecodedFrame {
            width: w as u16,
            height: h as u16,
            stride: w,
            format: if is_p010 {
                DecodedPixelFormat::P010
            } else {
                DecodedPixelFormat::Nv12
            },
            data: Bytes::new(),
            surface: DecodedSurface::WinD3d11(WinDecodedD3d11Texture {
                device: dev,
                texture: dst_tex,
                width: w as u16,
                height: h as u16,
            }),
        })
    }

    fn decode_inner(&mut self, annexb_bitstream: &[u8], prefer_zero_copy: bool) -> Result<DecodedFrame> {
        unsafe {
            let sample = MFCreateSample()
                .map_err(|e| CodecError::Decode(format!("MFCreateSample: {e}")))?;
            let buffer = MFCreateMemoryBuffer(annexb_bitstream.len() as u32)
                .map_err(|e| CodecError::Decode(format!("MFCreateMemoryBuffer: {e}")))?;
            let mut ptr = std::ptr::null_mut();
            buffer
                .Lock(&mut ptr, None, None)
                .map_err(|e| CodecError::Decode(format!("dec Lock: {e}")))?;
            std::ptr::copy_nonoverlapping(annexb_bitstream.as_ptr(), ptr, annexb_bitstream.len());
            buffer.Unlock().ok();
            buffer.SetCurrentLength(annexb_bitstream.len() as u32).ok();
            sample.AddBuffer(&buffer).ok();

            self.mft
                .ProcessInput(0, &sample, 0)
                .map_err(|e| CodecError::Decode(format!("dec ProcessInput: {e}")))?;

            for _attempt in 0..2 {
                let provided = if self.mft_provides_samples || self.d3d_device.is_some() {
                    None
                } else {
                    let out_sample = MFCreateSample()
                        .map_err(|e| CodecError::Decode(format!("dec out sample: {e}")))?;
                    let nv12_len = (self.width as usize) * (self.height as usize) * 3 / 2 + 4096;
                    let out_buf = MFCreateMemoryBuffer(nv12_len as u32)
                        .map_err(|e| CodecError::Decode(format!("dec out buf: {e}")))?;
                    out_sample.AddBuffer(&out_buf).ok();
                    Some(out_sample)
                };

                let mut out_data = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: std::mem::ManuallyDrop::new(provided),
                    dwStatus: 0,
                    pEvents: std::mem::ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                match self.mft.ProcessOutput(0, &mut out_data, &mut status) {
                    Ok(()) => {
                        let produced = std::mem::ManuallyDrop::take(&mut out_data[0].pSample)
                            .ok_or_else(|| CodecError::Decode("null decoded sample".into()))?;

                        // Fast path: 0-copy D3D11VA VRAM NV12 texture handoff to DirectComposition!
                        if prefer_zero_copy && self.d3d_device.is_some() {
                            if let Some(gpu_frame) = self.try_extract_d3d11_frame(&produced) {
                                return Ok(gpu_frame);
                            }
                        }

                        let media_buf = produced.ConvertToContiguousBuffer().map_err(|e| {
                            CodecError::Decode(format!("ConvertToContiguousBuffer: {e}"))
                        })?;
                        let mut out_ptr = std::ptr::null_mut();
                        let mut cur_len = 0u32;
                        media_buf
                            .Lock(&mut out_ptr, None, Some(&mut cur_len))
                            .map_err(|e| CodecError::Decode(format!("dec out Lock: {e}")))?;
                        let nv12 = std::slice::from_raw_parts(out_ptr, cur_len as usize);
                        let w = self.width as usize;
                        let h = self.height as usize;
                        let tight_len = w * h * 3 / 2;
                        let (out_stride, alloc_h) = self
                            .mft
                            .GetOutputCurrentType(0)
                            .ok()
                            .map(|mt| {
                                let st = mt
                                    .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                                    .map(|v| (v as i32).unsigned_abs() as usize)
                                    .unwrap_or(w)
                                    .max(w);
                                let ah = mt
                                    .GetUINT64(&MF_MT_FRAME_SIZE)
                                    .map(|fs| (fs & 0xFFFF_FFFF) as usize)
                                    .unwrap_or(h)
                                    .max(h);
                                (st, ah)
                            })
                            .unwrap_or((w, h));

                        let packed = if out_stride == w && nv12.len() >= tight_len && alloc_h == h {
                            Bytes::copy_from_slice(&nv12[..tight_len])
                        } else {
                            let mut out = vec![0u8; tight_len];
                            let y_rows = h.min(nv12.len() / out_stride.max(1));
                            for row in 0..y_rows {
                                let src_off = row * out_stride;
                                out[row * w..row * w + w]
                                    .copy_from_slice(&nv12[src_off..src_off + w]);
                            }
                            let uv_base = if nv12.len() >= out_stride * alloc_h * 3 / 2 {
                                out_stride * alloc_h
                            } else {
                                out_stride * h
                            };
                            let uv_dst_base = w * h;
                            let uv_h = h / 2;
                            for row in 0..uv_h {
                                let src_off = uv_base + row * out_stride;
                                if src_off + w <= nv12.len() {
                                    out[uv_dst_base + row * w..uv_dst_base + row * w + w]
                                        .copy_from_slice(&nv12[src_off..src_off + w]);
                                }
                            }
                            Bytes::from(out)
                        };
                        media_buf.Unlock().ok();
                        return Ok(DecodedFrame {
                            width: self.width,
                            height: self.height,
                            stride: self.width as u32,
                            format: DecodedPixelFormat::Nv12,
                            surface: DecodedSurface::Cpu(packed.clone()),
                            data: packed,
                        });
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        let _ = std::mem::ManuallyDrop::take(&mut out_data[0].pSample);
                        Self::configure_output_format(
                            &self.mft,
                            self.width,
                            self.height,
                            self.d3d_device.is_some(),
                        );
                        continue;
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                        let _ = std::mem::ManuallyDrop::take(&mut out_data[0].pSample);
                        return Err(CodecError::Decode("decoder priming (need more input)".into()));
                    }
                    Err(e) => {
                        let _ = std::mem::ManuallyDrop::take(&mut out_data[0].pSample);
                        return Err(CodecError::Decode(format!("dec ProcessOutput: {e}")));
                    }
                }
            }
            Err(CodecError::Decode(
                "decoder stream change retry exhausted".into(),
            ))
        }
    }

    unsafe fn configure_output_format(
        mft: &IMFTransform,
        width: u16,
        height: u16,
        allow_p010: bool,
    ) {
        let mut idx = 0u32;
        let mut p010_cand: Option<(u32, IMFMediaType)> = None;
        let mut nv12_cand: Option<(u32, IMFMediaType)> = None;
        while let Ok(avail) = mft.GetOutputAvailableType(0, idx) {
            if let Ok(sub) = avail.GetGUID(&MF_MT_SUBTYPE) {
                if allow_p010 && sub == MFVideoFormat_P010 && p010_cand.is_none() {
                    p010_cand = Some((idx, avail));
                } else if sub == MFVideoFormat_NV12 && nv12_cand.is_none() {
                    nv12_cand = Some((idx, avail));
                }
            }
            idx += 1;
        }
        // Media Foundation exposes the bitstream's native surface format first (P010 for 10-bit Main10,
        // NV12 for 8-bit). Preserve native 10-bit P010 end-to-end when D3D11VA zero-copy is active.
        if let Some((p_idx, p_mt)) = p010_cand {
            let prefer_p010 = nv12_cand.as_ref().map(|(n_idx, _)| p_idx < *n_idx).unwrap_or(true);
            if prefer_p010 && mft.SetOutputType(0, &p_mt, 0).is_ok() {
                return;
            }
        }
        if let Some((_, n_mt)) = nv12_cand {
            if mft.SetOutputType(0, &n_mt, 0).is_ok() {
                return;
            }
        }
        if let Ok(out_type) = MFCreateMediaType() {
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok();
            out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).ok();
            out_type
                .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width as u32, height as u32))
                .ok();
            let _ = mft.SetOutputType(0, &out_type, 0);
        }
    }
}

impl VideoDecoder for WindowsMfDecoder {
    fn codec(&self) -> VideoCodec {
        self.codec
    }

    fn decode(&mut self, annexb_bitstream: &[u8]) -> Result<DecodedFrame> {
        self.decode_inner(annexb_bitstream, false)
    }

    fn decode_zero_copy(&mut self, annexb_bitstream: &[u8]) -> Result<DecodedFrame> {
        self.decode_inner(annexb_bitstream, true)
    }
}
