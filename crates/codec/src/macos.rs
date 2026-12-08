use std::ffi::c_void;

use bytes::Bytes;
use velodesk_protocol::VideoCodec;

use crate::{
    CodecError, DecodedFrame, DecodedPixelFormat, EncodedPacket, EncoderConfig, Result,
    VideoDecoder, VideoEncoder,
};

extern "C" {
    fn vd_vt_encoder_create(
        width: u16,
        height: u16,
        bitrate_bps: u32,
        fps: u8,
        use_hevc: bool,
    ) -> *mut c_void;
    fn vd_vt_encoder_set_bitrate(enc: *mut c_void, bitrate_bps: u32);
    fn vd_vt_encoder_encode_bgra(
        enc: *mut c_void,
        bgra: *const u8,
        stride: u32,
        force_keyframe: bool,
        out_ptr: *mut *const u8,
        out_len: *mut usize,
        out_is_keyframe: *mut bool,
    ) -> bool;
    fn vd_vt_encoder_destroy(enc: *mut c_void);

    fn vd_vt_decoder_create(is_hevc: bool) -> *mut c_void;
    fn vd_vt_decoder_decode_annexb(
        dec: *mut c_void,
        bitstream: *const u8,
        len: usize,
        out_bgra: *mut *const u8,
        out_len: *mut usize,
        out_w: *mut u16,
        out_h: *mut u16,
    ) -> bool;
    fn vd_vt_decoder_destroy(dec: *mut c_void);
}

/// Apple VideoToolbox zero-B-frame hardware H.265/H.264 encoder.
pub struct MacVideoToolboxEncoder {
    handle: *mut c_void,
    codec: VideoCodec,
    width: u16,
    height: u16,
}

unsafe impl Send for MacVideoToolboxEncoder {}

impl MacVideoToolboxEncoder {
    pub fn new(cfg: EncoderConfig) -> Result<Self> {
        let want_hevc = cfg.codec == VideoCodec::H265;
        let handle = unsafe {
            vd_vt_encoder_create(cfg.width, cfg.height, cfg.bitrate_bps, cfg.fps, want_hevc)
        };
        if !handle.is_null() {
            return Ok(Self {
                handle,
                codec: if want_hevc {
                    VideoCodec::H265
                } else {
                    VideoCodec::H264
                },
                width: cfg.width,
                height: cfg.height,
            });
        }
        // Automatic fallback to H.264 hardware encoder if HEVC fails on older Intel Macs.
        if want_hevc {
            let h264_handle = unsafe {
                vd_vt_encoder_create(cfg.width, cfg.height, cfg.bitrate_bps, cfg.fps, false)
            };
            if !h264_handle.is_null() {
                return Ok(Self {
                    handle: h264_handle,
                    codec: VideoCodec::H264,
                    width: cfg.width,
                    height: cfg.height,
                });
            }
        }
        Err(CodecError::Init(
            "VideoToolbox failed to create hardware encoder session".into(),
        ))
    }
}

impl VideoEncoder for MacVideoToolboxEncoder {
    fn codec(&self) -> VideoCodec {
        self.codec
    }

    fn output_size(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<()> {
        unsafe { vd_vt_encoder_set_bitrate(self.handle, bitrate_bps) };
        Ok(())
    }

    fn encode_bgra(
        &mut self,
        bgra: &[u8],
        stride: u32,
        force_keyframe: bool,
    ) -> Result<EncodedPacket> {
        let mut out_ptr: *const u8 = std::ptr::null();
        let mut out_len: usize = 0;
        let mut is_keyframe = false;

        let ok = unsafe {
            vd_vt_encoder_encode_bgra(
                self.handle,
                bgra.as_ptr(),
                stride,
                force_keyframe,
                &mut out_ptr,
                &mut out_len,
                &mut is_keyframe,
            )
        };
        if !ok || out_ptr.is_null() || out_len == 0 {
            return Err(CodecError::Encode(
                "VideoToolbox encode failed or returned empty bitstream".into(),
            ));
        }
        let slice = unsafe { std::slice::from_raw_parts(out_ptr, out_len) };
        Ok(EncodedPacket {
            codec: self.codec,
            is_keyframe,
            bitstream: Bytes::copy_from_slice(slice),
        })
    }
}

impl Drop for MacVideoToolboxEncoder {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { vd_vt_encoder_destroy(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

/// Apple VideoToolbox zero-buffer hardware H.265/H.264 decoder outputting BGRA pixels.
pub struct MacVideoToolboxDecoder {
    handle: *mut c_void,
    codec: VideoCodec,
}

unsafe impl Send for MacVideoToolboxDecoder {}

impl MacVideoToolboxDecoder {
    pub fn new(codec: VideoCodec) -> Result<Self> {
        let is_hevc = codec == VideoCodec::H265;
        let handle = unsafe { vd_vt_decoder_create(is_hevc) };
        if handle.is_null() {
            return Err(CodecError::Init(
                "VideoToolbox failed to allocate decoder".into(),
            ));
        }
        Ok(Self { handle, codec })
    }
}

impl VideoDecoder for MacVideoToolboxDecoder {
    fn codec(&self) -> VideoCodec {
        self.codec
    }

    fn decode(&mut self, annexb_bitstream: &[u8]) -> Result<DecodedFrame> {
        let mut out_ptr: *const u8 = std::ptr::null();
        let mut out_len: usize = 0;
        let mut out_w: u16 = 0;
        let mut out_h: u16 = 0;

        let ok = unsafe {
            vd_vt_decoder_decode_annexb(
                self.handle,
                annexb_bitstream.as_ptr(),
                annexb_bitstream.len(),
                &mut out_ptr,
                &mut out_len,
                &mut out_w,
                &mut out_h,
            )
        };
        if !ok || out_ptr.is_null() || out_len == 0 {
            return Err(CodecError::Decode(
                "VideoToolbox decode failed (waiting for IDR keyframe with VPS/SPS/PPS)".into(),
            ));
        }
        let slice = unsafe { std::slice::from_raw_parts(out_ptr, out_len) };
        Ok(DecodedFrame {
            width: out_w,
            height: out_h,
            stride: out_w as u32,
            format: DecodedPixelFormat::Nv12,
            data: Bytes::copy_from_slice(slice),
        })
    }
}

impl Drop for MacVideoToolboxDecoder {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { vd_vt_decoder_destroy(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}
