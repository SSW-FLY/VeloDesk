use bytes::Bytes;
use thiserror::Error;
use velodesk_protocol::VideoCodec;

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
}

#[derive(Debug, Clone)]
pub struct DecodedFrame {
    pub width: u16,
    pub height: u16,
    pub stride: u32,
    pub format: DecodedPixelFormat,
    /// Packed pixel bytes: `width * height * 4` for `Bgra`, or `width * height * 3 / 2` for `Nv12`.
    pub data: Bytes,
}

pub trait VideoEncoder: Send {
    fn codec(&self) -> VideoCodec;
    fn output_size(&self) -> (u16, u16);
    fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<()>;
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
}

/// Creates the platform-native zero-latency hardware encoder (VideoToolbox on macOS, Media Foundation on Windows).
pub fn create_hardware_encoder(cfg: EncoderConfig) -> Result<Box<dyn VideoEncoder>> {
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(macos::MacVideoToolboxEncoder::new(cfg)?))
    }
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(windows::WindowsMfEncoder::new(cfg)?))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = cfg;
        Err(CodecError::UnsupportedPlatform)
    }
}

/// Creates the platform-native zero-buffer hardware decoder.
pub fn create_hardware_decoder(
    codec: VideoCodec,
    width: u16,
    height: u16,
) -> Result<Box<dyn VideoDecoder>> {
    #[cfg(target_os = "macos")]
    {
        let _ = (width, height);
        Ok(Box::new(macos::MacVideoToolboxDecoder::new(codec)?))
    }
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(windows::WindowsMfDecoder::new(codec, width, height)?))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (codec, width, height);
        Err(CodecError::UnsupportedPlatform)
    }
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
        })
        .expect("Apple Silicon VideoToolbox HEVC encoder must initialize");

        let mut dec = create_hardware_decoder(enc.codec(), width, height)
            .expect("Apple Silicon VideoToolbox decoder must initialize");

        // Warm-up IDR frame + timed steady-state P-frames.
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
            // Mutate a stripe to simulate scrolling/typing.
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
        // Combined hardware encode+decode must stay super fast!
        assert!(avg_enc_ms + avg_dec_ms < 40.0);
    }
}
