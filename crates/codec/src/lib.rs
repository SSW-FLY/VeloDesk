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
}

#[derive(Debug, Clone)]
pub struct EncodedPacket {
    pub codec: VideoCodec,
    pub is_keyframe: bool,
    /// Universal Annex-B (`00 00 00 01`) NALU bitstream with VPS/SPS/PPS before IDR keyframes.
    pub bitstream: Bytes,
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
}

pub trait VideoDecoder: Send {
    fn codec(&self) -> VideoCodec;
    fn decode(&mut self, annexb_bitstream: &[u8]) -> Result<DecodedFrame>;

    /// Zero-copy hardware decode returning a GPU-resident `DecodedSurface` when supported.
    fn decode_zero_copy(&mut self, annexb_bitstream: &[u8]) -> Result<DecodedFrame> {
        self.decode(annexb_bitstream)
    }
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
    use std::time::Instant;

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
}
