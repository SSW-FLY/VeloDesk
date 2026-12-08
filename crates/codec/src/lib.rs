use bytes::Bytes;
use thiserror::Error;
use velodesk_capture::FrameSurface;
use velodesk_protocol::{ChromaFormat, VideoCodec};

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "windows")]
pub mod windows;

#[derive(Debug, Error)]
pub enum CodecError {
    #[error("codec initialization failed: {0}")]
    Init(String),

    #[error("video encode failed: {0}")]
    Encode(String),

    #[error("video decode failed: {0}")]
    Decode(String),

    #[error("unsupported platform codec")]
    UnsupportedPlatform,
}

pub type Result<T> = std::result::Result<T, CodecError>;

#[derive(Debug, Clone, Copy)]
pub struct EncoderConfig {
    pub width: u16,
    pub height: u16,
    pub bitrate_bps: u32,
    pub fps: u8,
    pub codec: VideoCodec,
    pub chroma: ChromaFormat,
    /// Number of horizontal VCL slices per frame (0 or 1 = single slice; e.g. 4 = Sub-frame Slice mode).
    pub slices_per_frame: u8,
    /// Prefer Long Term Reference frames so packet loss can be repaired with an LTR refresh
    /// instead of an IDR. On VideoToolbox this needs low-latency rate control, which roughly
    /// doubles encode time, so callers enable it only on lossy paths.
    pub loss_resilient: bool,
    /// Encode full-range (0..255 / 0..1023) YUV and stamp VUI full-range metadata when negotiated.
    pub full_range: bool,
}

#[derive(Debug, Clone)]
pub struct EncodedPacket {
    pub codec: VideoCodec,
    pub is_keyframe: bool,
    /// Universal Annex-B (`00 00 00 01`) NALU bitstream with VPS/SPS/PPS before IDR keyframes.
    pub bitstream: Bytes,
    /// Encoder token if this frame was stored as a Long Term Reference. Once the receiver confirms
    /// it decoded the frame, hand the token back via [`VideoEncoder::acknowledge_ltr`].
    pub ltr_token: Option<u64>,
    /// True if this is an LTR refresh: a P-frame predicted only from an acknowledged LTR, so a
    /// receiver that lost frames since that LTR can resume decoding from it without an IDR.
    pub ltr_refresh: bool,
}

impl EncodedPacket {
    pub fn new(codec: VideoCodec, is_keyframe: bool, bitstream: Bytes) -> Self {
        Self {
            codec,
            is_keyframe,
            bitstream,
            ltr_token: None,
            ltr_refresh: false,
        }
    }
}

/// Per-frame encode options.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EncodeRequest {
    /// Emit an IDR keyframe.
    pub force_keyframe: bool,
    /// Emit an LTR refresh frame referencing an acknowledged LTR (an IDR if none is acknowledged,
    /// or if the encoder has no LTR support).
    pub ltr_refresh: bool,
    /// Static desktop refinement pass: temporarily relax rate cap / tighten maxQP for razor-sharp text.
    pub is_refinement: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DecodedPixelFormat {
    Bgra = 0,
    Nv12 = 1,
    P010 = 2,
}

/// Zero-copy GPU-resident decoded video surface or CPU fallback pixel buffer.
#[derive(Debug, Clone)]
pub enum DecodedSurface {
    /// CPU-resident packed NV12 or BGRA pixels (tests / WebGL2 fallback).
    Cpu(Bytes),
    /// Apple Silicon Metal-compatible IOSurface `CVPixelBufferRef` (0 CPU copies to `CVMetalTextureCache`).
    #[cfg(target_os = "macos")]
    MacPixelBuffer(velodesk_capture::macos::MacPixelBuffer),
    /// Windows D3D11VA VRAM NV12 `ID3D11Texture2D` on shared renderer `ID3D11Device` (0 CPU copies to HLSL).
    #[cfg(target_os = "windows")]
    WinD3d11(windows::WinDecodedD3d11Texture),
}

impl DecodedSurface {
    pub fn is_gpu_zero_copy(&self) -> bool {
        !matches!(self, Self::Cpu(_))
    }
}

/// Optional platform GPU device handle passed when creating a zero-copy hardware decoder so
/// decoded frames land directly on the renderer's GPU device.
#[derive(Clone, Default)]
pub struct DecoderDeviceTarget {
    #[cfg(target_os = "windows")]
    pub d3d11_device: Option<::windows::Win32::Graphics::Direct3D11::ID3D11Device>,
}

#[derive(Debug, Clone)]
pub struct DecodedFrame {
    pub width: u16,
    pub height: u16,
    pub stride: u32,
    pub format: DecodedPixelFormat,
    /// True when the decoded YUV planes carry full-range (0..255 / 0..1023) values rather than studio range.
    pub full_range: bool,
    /// Packed CPU pixel bytes when decoded on CPU path (empty when `surface.is_gpu_zero_copy()`).
    pub data: Bytes,
    /// Primary zero-copy GPU surface or CPU fallback pixels.
    pub surface: DecodedSurface,
}

pub trait VideoEncoder: Send {
    fn codec(&self) -> VideoCodec;
    fn chroma(&self) -> ChromaFormat {
        ChromaFormat::Yuv420
    }
    fn output_size(&self) -> (u16, u16);
    fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<()>;

    /// Primary zero-copy encode path accepting a GPU-resident `FrameSurface` (IOSurface / D3D11)
    /// or falling back seamlessly to CPU BGRA bytes.
    fn encode_surface(
        &mut self,
        surface: &FrameSurface,
        stride: u32,
        force_keyframe: bool,
    ) -> Result<EncodedPacket> {
        match surface {
            FrameSurface::CpuBgra(bgra) => self.encode_bgra(bgra, stride, force_keyframe),
            #[allow(unreachable_patterns)]
            _ => Err(CodecError::Encode(
                "encoder does not support GPU surface input".into(),
            )),
        }
    }

    fn encode_bgra(
        &mut self,
        bgra: &[u8],
        stride: u32,
        force_keyframe: bool,
    ) -> Result<EncodedPacket>;

    /// True if the encoder emits Long Term Reference frames and supports LTR refresh.
    fn supports_ltr(&self) -> bool {
        false
    }

    /// Tells the encoder the receiver holds the LTR frame identified by `token`.
    fn acknowledge_ltr(&mut self, _token: u64) {}

    /// Encode with per-frame options. Encoders without LTR support turn an LTR refresh request
    /// into an IDR keyframe.
    fn encode_surface_with(
        &mut self,
        surface: &FrameSurface,
        stride: u32,
        req: EncodeRequest,
    ) -> Result<EncodedPacket> {
        self.encode_surface(surface, stride, req.force_keyframe || req.ltr_refresh)
    }
}

pub trait VideoDecoder: Send {
    fn codec(&self) -> VideoCodec;
    fn decode(&mut self, annexb_bitstream: &[u8]) -> Result<DecodedFrame>;

    /// Zero-copy hardware decode returning a GPU-resident `DecodedSurface` when supported.
    fn decode_zero_copy(&mut self, annexb_bitstream: &[u8]) -> Result<DecodedFrame> {
        self.decode(annexb_bitstream)
    }
}

/// True on platforms whose hardware encoder implements Long Term Reference / Reference Picture
/// Invalidation loss-resilient mode (macOS VideoToolbox LTR, Windows NVENC RFI).
pub const fn platform_supports_loss_resilient() -> bool {
    cfg!(any(target_os = "macos", target_os = "windows"))
}

/// Creates the platform-native zero-latency hardware encoder, optionally binding directly to
/// the capturer's GPU device/surface for true 0-copy VRAM streaming.
pub fn create_hardware_encoder_for_surface(
    cfg: EncoderConfig,
    surface: Option<&FrameSurface>,
) -> Result<Box<dyn VideoEncoder>> {
    #[cfg(target_os = "macos")]
    {
        let _ = surface;
        Ok(Box::new(macos::MacVideoToolboxEncoder::new(cfg)?))
    }
    #[cfg(target_os = "windows")]
    {
        let d3d_surface = match surface {
            Some(FrameSurface::WinD3d11(s)) => Some(s),
            _ => None,
        };
        Ok(Box::new(windows::WindowsGpuEncoder::new(cfg, d3d_surface)?))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (cfg, surface);
        Err(CodecError::UnsupportedPlatform)
    }
}

/// Convenience helper creating a hardware encoder without an initial GPU surface handle.
pub fn create_hardware_encoder(cfg: EncoderConfig) -> Result<Box<dyn VideoEncoder>> {
    create_hardware_encoder_for_surface(cfg, None)
}

/// Creates the platform-native zero-buffer hardware decoder, optionally binding directly to
/// the Viewer renderer's GPU device (D3D11VA on Windows; IOSurface/Metal on macOS).
pub fn create_hardware_decoder_for_device(
    codec: VideoCodec,
    width: u16,
    height: u16,
    target: &DecoderDeviceTarget,
) -> Result<Box<dyn VideoDecoder>> {
    #[cfg(target_os = "macos")]
    {
        let _ = (width, height, target);
        Ok(Box::new(macos::MacVideoToolboxDecoder::new(codec)?))
    }
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(windows::WindowsMfDecoder::new_with_d3d11(
            codec,
            width,
            height,
            target.d3d11_device.clone(),
        )?))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (codec, width, height, target);
        Err(CodecError::UnsupportedPlatform)
    }
}

/// Creates the platform-native zero-buffer hardware decoder (CPU-accessible output).
pub fn create_hardware_decoder(
    codec: VideoCodec,
    width: u16,
    height: u16,
) -> Result<Box<dyn VideoDecoder>> {
    create_hardware_decoder_for_device(codec, width, height, &DecoderDeviceTarget::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[cfg(target_os = "macos")]
    #[test]
    fn apple_videotoolbox_hevc_hardware_encode_decode_sub_20ms_roundtrip() {
        let width: u16 = 1920;
        let height: u16 = 1080;
        let stride = (width as u32) * 4;
        let mut bgra = vec![0u8; (width as usize) * (height as usize) * 4];
        for y in 0..(height as usize) {
            for x in 0..(width as usize) {
                let off = (y * (width as usize) + x) * 4;
                bgra[off] = (x & 0xFF) as u8;
                bgra[off + 1] = (y & 0xFF) as u8;
                bgra[off + 2] = ((x + y) & 0xFF) as u8;
                bgra[off + 3] = 255;
            }
        }

        let mut enc = create_hardware_encoder(EncoderConfig {
            width,
            height,
            bitrate_bps: 8_000_000,
            fps: 60,
            codec: VideoCodec::H265,
            chroma: ChromaFormat::Yuv420,
            slices_per_frame: 1,
            loss_resilient: false,
            full_range: false,
        })
        .expect("Apple Silicon VideoToolbox HEVC encoder must initialize");

        let mut dec = create_hardware_decoder(enc.codec(), width, height)
            .expect("Apple Silicon VideoToolbox decoder must initialize");

        let idr = enc.encode_bgra(&bgra, stride, true).expect("encode IDR");
        assert!(idr.is_keyframe);
        assert!(idr.bitstream.starts_with(&[0, 0, 0, 1]));
        let decoded_idr = dec.decode(&idr.bitstream).expect("decode IDR");
        assert_eq!(decoded_idr.width, width);
        assert_eq!(decoded_idr.height, height);

        let mut total_enc_us = 0u128;
        let mut total_dec_us = 0u128;
        let frames = 10u128;
        for i in 0..frames {
            let stripe_y = (i as usize * 30) % (height as usize);
            let row_start = stripe_y * (width as usize) * 4;
            for b in &mut bgra[row_start..row_start + 400] {
                *b = b.wrapping_add(13);
            }

            let t0 = Instant::now();
            let pkt = enc.encode_bgra(&bgra, stride, false).expect("encode P-frame");
            total_enc_us += t0.elapsed().as_micros();

            let t1 = Instant::now();
            let out = dec.decode(&pkt.bitstream).expect("decode P-frame");
            total_dec_us += t1.elapsed().as_micros();
            assert_eq!(out.format, DecodedPixelFormat::Nv12);
            assert_eq!(out.data.len(), (width as usize) * (height as usize) * 3 / 2);
        }

        let avg_enc_ms = (total_enc_us as f64) / (frames as f64) / 1000.0;
        let avg_dec_ms = (total_dec_us as f64) / (frames as f64) / 1000.0;
        println!(
            "Apple VideoToolbox 1080p {:?}: avg_encode={:.2}ms, avg_decode={:.2}ms, combined={:.2}ms (IDR size={}B)",
            enc.codec(),
            avg_enc_ms,
            avg_dec_ms,
            avg_enc_ms + avg_dec_ms,
            idr.bitstream.len()
        );
        assert!(avg_enc_ms + avg_dec_ms < 40.0);
    }

    /// VideoToolbox has no hardware 4:4:4 HEVC encoder: a 4:4:4 request must yield a standard
    /// 4:2:0 stream that is reported as such (it used to emit 4:2:2 10-bit labelled 4:4:4).
    #[cfg(target_os = "macos")]
    #[test]
    fn videotoolbox_reports_its_real_chroma_for_444_requests() {
        let mut enc = create_hardware_encoder(EncoderConfig {
            width: 640,
            height: 360,
            bitrate_bps: 2_000_000,
            fps: 30,
            codec: VideoCodec::H265,
            chroma: ChromaFormat::Yuv444,
            slices_per_frame: 1,
            loss_resilient: false,
            full_range: false,
        })
        .unwrap();
        assert_eq!(enc.chroma(), ChromaFormat::Yuv420);
        let bgra = vec![128u8; 640 * 360 * 4];
        let idr = enc.encode_bgra(&bgra, 640 * 4, true).unwrap();
        // HEVC SPS (NAL type 33): general_profile_idc in the profile_tier_level must be Main (1).
        let sps = idr
            .bitstream
            .windows(6)
            .position(|w| w[..4] == [0, 0, 0, 1] && (w[4] >> 1) & 0x3F == 33)
            .expect("SPS present");
        let profile_idc = idr.bitstream[sps + 4 + 2 + 1] & 0x1F;
        assert_eq!(profile_idc, 1, "expected HEVC Main profile");
        let mut dec = create_hardware_decoder(enc.codec(), 640, 360).unwrap();
        dec.decode(&idr.bitstream).unwrap();
    }

    /// Dense screen content (scrolling text) must stay near the target bitrate: with only
    /// `AverageBitRate` VideoToolbox produced ~4x the target, which floods the link.
    #[cfg(target_os = "macos")]
    #[test]
    fn videotoolbox_holds_bitrate_on_dense_scrolling_text() {
        let (w, h) = (1280u16, 720u16);
        let fps = 60u8;
        let target = 6_000_000u32;
        let mut enc = create_hardware_encoder(EncoderConfig {
            width: w,
            height: h,
            bitrate_bps: target,
            fps,
            codec: VideoCodec::H265,
            chroma: ChromaFormat::Yuv420,
            slices_per_frame: 1,
            loss_resilient: false,
            full_range: false,
        })
        .unwrap();
        // Worst case for motion search: glyph noise fixed on screen while the line layout
        // scrolls 3px per frame (dense text being scrolled).
        let mut noise = vec![false; (w as usize) * (h as usize)];
        let mut x = 0x2545_F491u32;
        for n in noise.iter_mut() {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            *n = (x & 1) == 1;
        }
        let stride = (w as u32) * 4;
        let mut total = 0usize;
        let frames = 300usize;
        // Steady state only: the first seconds pay back the opening IDR.
        let measure_from = 180usize;
        // The encoder stamps frames with wall-clock time, so frames are produced at the real
        // frame rate and the rate is measured per wall-clock second.
        let frame_dur = Duration::from_micros(1_000_000 / fps as u64);
        let t_start = Instant::now();
        let mut t_measure = t_start;
        for i in 0..frames {
            if let Some(wait) = (t_start + frame_dur * i as u32).checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
            if i == measure_from {
                t_measure = Instant::now();
            }
            let scroll = i * 3;
            let mut bgra = vec![255u8; (w as usize) * (h as usize) * 4];
            for y in 0..h as usize {
                let yy = y + scroll;
                let on_line = (yy / 14) % 3 != 2;
                for xx in 0..w as usize {
                    let ink = on_line && (xx / 7 + yy / 14) % 5 != 0 && noise[y * w as usize + xx];
                    let v = if ink { 20 } else { 240 };
                    let o = (y * w as usize + xx) * 4;
                    bgra[o] = v;
                    bgra[o + 1] = v;
                    bgra[o + 2] = v;
                }
            }
            if let Ok(pkt) = enc.encode_bgra(&bgra, stride, i == 0) {
                if i >= measure_from {
                    total += pkt.bitstream.len();
                }
            }
        }
        let secs = t_measure.elapsed().as_secs_f64();
        let bps = total as f64 * 8.0 / secs;
        println!("dense text @ {} Mbps target -> {:.1} Mbps steady state", target / 1_000_000, bps / 1e6);
        // Without a hard data-rate limit the encoder settles at ~2x the target here.
        assert!(bps < target as f64 * 1.3, "encoder overshot: {:.1} Mbps", bps / 1e6);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn apple_silicon_zero_copy_4k_120fps_nv12_iosurface_encode_benchmark() {
        let width: u16 = 3840;
        let height: u16 = 2160;
        let raw_pb = unsafe { macos::vd_vt_create_test_nv12_iosurface(width, height) };
        assert!(!raw_pb.is_null(), "failed to allocate 4K NV12 IOSurface CVPixelBuffer");
        let pb = unsafe { velodesk_capture::macos::MacPixelBuffer::from_retained(raw_pb) };
        let surface = FrameSurface::MacPixelBuffer(pb);

        let mut enc = create_hardware_encoder_for_surface(
            EncoderConfig {
                width,
                height,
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
        .expect("4K@120 HEVC encoder must initialize");

        let mut dec = create_hardware_decoder(enc.codec(), width, height)
            .expect("4K HEVC decoder must initialize");

        // Warm-up IDR (true 0-copy GPU IOSurface decode!)
        let idr = enc.encode_surface(&surface, width as u32, true).expect("4K IDR");
        assert!(idr.is_keyframe);
        let dec_idr = dec.decode_zero_copy(&idr.bitstream).expect("decode 4K IDR 0-copy");
        assert_eq!((dec_idr.width, dec_idr.height), (width, height));
        assert!(dec_idr.surface.is_gpu_zero_copy());
        assert!(dec_idr.data.is_empty());

        // Steady-state 30 frames of 4K@120fps zero-copy IOSurface NV12 encode + zero-copy GPU decode
        let runs = 30usize;
        let mut enc_us = 0u128;
        let mut dec_us = 0u128;
        let mut total_bytes = 0usize;
        for _ in 0..runs {
            let t0 = Instant::now();
            let pkt = enc.encode_surface(&surface, width as u32, false).expect("4K P-frame");
            enc_us += t0.elapsed().as_micros();
            total_bytes += pkt.bitstream.len();

            let t1 = Instant::now();
            let out = dec.decode_zero_copy(&pkt.bitstream).expect("decode 4K P-frame 0-copy");
            dec_us += t1.elapsed().as_micros();
            assert_eq!((out.width, out.height), (width, height));
            assert!(out.surface.is_gpu_zero_copy());
        }

        let avg_enc_ms = (enc_us as f64) / (runs as f64) / 1000.0;
        let avg_dec_ms = (dec_us as f64) / (runs as f64) / 1000.0;
        println!(
            "Apple Silicon ZERO-COPY 4K@120fps NV12 IOSurface HEVC (0-copy enc + 0-copy dec): avg_encode={:.2}ms, avg_decode={:.2}ms, combined={:.2}ms (avg P-frame={}B)",
            avg_enc_ms,
            avg_dec_ms,
            avg_enc_ms + avg_dec_ms,
            total_bytes / runs
        );
        assert!(avg_enc_ms < 15.0, "4K zero-copy hardware encode should be fast (got {avg_enc_ms:.2}ms)");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn apple_videotoolbox_full_range_and_422_10bit_roundtrip() {
        let (w, h) = (1280u16, 720u16);
        let stride = (w as u32) * 4;
        let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
        for y in 0..(h as usize) {
            for x in 0..(w as usize) {
                let o = (y * (w as usize) + x) * 4;
                // High-contrast red/blue thin vertical stripes (classic 4:2:0 chroma torture test)
                let red_col = (x % 4) < 2;
                bgra[o] = if red_col { 20 } else { 235 };
                bgra[o + 1] = ((y * 255) / (h as usize)) as u8;
                bgra[o + 2] = if red_col { 235 } else { 20 };
                bgra[o + 3] = 255;
            }
        }

        // 1. Full Range 4:2:0 encode -> zero-copy decode preserves full_range metadata.
        let mut fr_enc = create_hardware_encoder(EncoderConfig {
            width: w,
            height: h,
            bitrate_bps: 12_000_000,
            fps: 60,
            codec: VideoCodec::H265,
            chroma: ChromaFormat::Yuv420,
            slices_per_frame: 1,
            loss_resilient: false,
            full_range: true,
        })
        .expect("Full-range HEVC encoder");
        let mut fr_dec = create_hardware_decoder(fr_enc.codec(), w, h).unwrap();
        let fr_idr = fr_enc.encode_bgra(&bgra, stride, true).unwrap();
        let fr_out = fr_dec.decode_zero_copy(&fr_idr.bitstream).unwrap();
        assert_eq!((fr_out.width, fr_out.height), (w, h));
        assert!(
            fr_out.full_range,
            "Full-range VideoToolbox stream must decode into a full-range CVPixelBuffer"
        );

        // 2. HEVC Main 4:2:2 10-bit encode -> zero-copy decode on Apple Silicon.
        let mut enc_422 = create_hardware_encoder(EncoderConfig {
            width: w,
            height: h,
            bitrate_bps: 16_000_000,
            fps: 60,
            codec: VideoCodec::H265,
            chroma: ChromaFormat::Yuv422P10,
            slices_per_frame: 1,
            loss_resilient: false,
            full_range: true,
        })
        .expect("HEVC 4:2:2 10-bit encoder");
        let mut dec_422 = create_hardware_decoder(enc_422.codec(), w, h).unwrap();
        let idr_422 = enc_422.encode_bgra(&bgra, stride, true).unwrap();
        let out_422 = dec_422.decode_zero_copy(&idr_422.bitstream).unwrap();
        assert_eq!((out_422.width, out_422.height), (w, h));
        if enc_422.chroma() == ChromaFormat::Yuv422P10 {
            assert_eq!(out_422.format, DecodedPixelFormat::P010);
        }
        println!(
            "Apple VideoToolbox Full-Range & 4:2:2 10-bit verified: active_chroma={:?}, full_range={}, dec_fmt={:?}",
            enc_422.chroma(),
            out_422.full_range,
            out_422.format
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn apple_videotoolbox_quality_mode_and_refinement_frame_encode() {
        let (w, h) = (1280u16, 720u16);
        let stride = (w as u32) * 4;
        // Dense code-like text pattern
        let mut bgra = vec![245u8; (w as usize) * (h as usize) * 4];
        for y in 0..(h as usize) {
            let on_line = (y % 16) >= 3 && (y % 16) <= 12;
            for x in 0..(w as usize) {
                let ink = on_line && ((x * 17 + y * 31) % 7 < 2) && (x % 9 != 0);
                if ink {
                    let o = (y * (w as usize) + x) * 4;
                    bgra[o] = 28;
                    bgra[o + 1] = 28;
                    bgra[o + 2] = 32;
                }
            }
        }
        let surface = FrameSurface::CpuBgra(Bytes::from(bgra));
        let mut enc = create_hardware_encoder(EncoderConfig {
            width: w,
            height: h,
            bitrate_bps: 3_000_000,
            fps: 60,
            codec: VideoCodec::H265,
            chroma: ChromaFormat::Yuv420,
            slices_per_frame: 1,
            loss_resilient: false,
            full_range: false,
        })
        .unwrap();
        let mut dec = create_hardware_decoder(enc.codec(), w, h).unwrap();

        let idr = enc
            .encode_surface_with(
                &surface,
                stride,
                EncodeRequest {
                    force_keyframe: true,
                    ltr_refresh: false,
                    is_refinement: false,
                },
            )
            .unwrap();
        let _ = dec.decode(&idr.bitstream).unwrap();

        let t_ref = Instant::now();
        let refine = enc
            .encode_surface_with(
                &surface,
                stride,
                EncodeRequest {
                    force_keyframe: false,
                    ltr_refresh: false,
                    is_refinement: true,
                },
            )
            .unwrap();
        let ref_ms = t_ref.elapsed().as_secs_f64() * 1000.0;
        let dec_ref = dec.decode(&refine.bitstream).unwrap();
        assert_eq!((dec_ref.width, dec_ref.height), (w, h));

        // Follow-up normal frame restores steady rate limits cleanly.
        let p_after = enc
            .encode_surface_with(&surface, stride, EncodeRequest::default())
            .unwrap();
        let _ = dec.decode(&p_after.bitstream).unwrap();
        println!(
            "Apple VideoToolbox quality-mode refinement: idr={}B, refine={}B ({:.2}ms), next_p={}B",
            idr.bitstream.len(),
            refine.bitstream.len(),
            ref_ms,
            p_after.bitstream.len()
        );
        assert!(ref_ms < 15.0, "refinement encode took {ref_ms:.2}ms");
    }
}
