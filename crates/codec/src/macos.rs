use std::ffi::c_void;

use bytes::Bytes;
use velodesk_capture::FrameSurface;
use velodesk_protocol::{ChromaFormat, VideoCodec};

use crate::{
    CodecError, DecodedFrame, DecodedPixelFormat, DecodedSurface, EncodeRequest, EncodedPacket,
    EncoderConfig, Result, VideoDecoder, VideoEncoder,
};

extern "C" {
    fn vd_vt_encoder_create(
        width: u16,
        height: u16,
        bitrate_bps: u32,
        fps: u8,
        use_hevc: bool,
        chroma_mode: u8,
        loss_resilient: bool,
        full_range: bool,
    ) -> *mut c_void;
    fn vd_vt_encoder_set_bitrate(enc: *mut c_void, bitrate_bps: u32);
    fn vd_vt_encoder_ltr_enabled(enc: *mut c_void) -> bool;
    fn vd_vt_encoder_ack_ltr(enc: *mut c_void, token: i64);
    fn vd_vt_encoder_encode_pixelbuffer(
        enc: *mut c_void,
        raw_pb: *mut c_void,
        force_keyframe: bool,
        force_ltr_refresh: bool,
        is_refinement: bool,
        out_ptr: *mut *const u8,
        out_len: *mut usize,
        out_is_keyframe: *mut bool,
        out_ltr_token: *mut i64,
    ) -> bool;
    fn vd_vt_encoder_encode_bgra(
        enc: *mut c_void,
        bgra: *const u8,
        stride: u32,
        force_keyframe: bool,
        force_ltr_refresh: bool,
        is_refinement: bool,
        out_ptr: *mut *const u8,
        out_len: *mut usize,
        out_is_keyframe: *mut bool,
        out_ltr_token: *mut i64,
    ) -> bool;
    fn vd_vt_encoder_destroy(enc: *mut c_void);

    pub fn vd_vt_create_test_nv12_iosurface(width: u16, height: u16) -> *mut c_void;
    pub fn vd_vt_create_test_p010_iosurface(width: u16, height: u16) -> *mut c_void;
    pub fn vd_vt_create_test_p010_solid_iosurface(
        width: u16,
        height: u16,
        y10: u16,
        u10: u16,
        v10: u16,
        full_range: bool,
    ) -> *mut c_void;

    fn vd_vt_decoder_create(is_hevc: bool) -> *mut c_void;
    fn vd_vt_decoder_decode_annexb(
        dec: *mut c_void,
        bitstream: *const u8,
        len: usize,
        out_bgra: *mut *const u8,
        out_len: *mut usize,
        out_w: *mut u16,
        out_h: *mut u16,
        out_full_range: *mut bool,
    ) -> bool;
    fn vd_vt_decoder_decode_zero_copy(
        dec: *mut c_void,
        bitstream: *const u8,
        len: usize,
        out_pb: *mut *mut c_void,
        out_w: *mut u16,
        out_h: *mut u16,
        out_pix_fmt: *mut u8,
        out_full_range: *mut bool,
    ) -> bool;
    fn vd_vt_decoder_destroy(dec: *mut c_void);
}

/// Apple Silicon VideoToolbox zero-copy, zero-B-frame, LowLatencyRateControl hardware encoder.
pub struct MacVideoToolboxEncoder {
    handle: *mut c_void,
    codec: VideoCodec,
    chroma: ChromaFormat,
    width: u16,
    height: u16,
    /// Long Term Reference frames enabled (needs low-latency rate control, macOS 12+).
    ltr: bool,
}

unsafe impl Send for MacVideoToolboxEncoder {}

impl MacVideoToolboxEncoder {
    pub fn new(cfg: EncoderConfig) -> Result<Self> {
        let want_hevc = cfg.codec == VideoCodec::H265;
        // No hardware 4:4:4 on VideoToolbox: encode (and report) 4:2:0 instead.
        let effective_chroma = match cfg.chroma {
            ChromaFormat::Yuv444 => ChromaFormat::Yuv420,
            c => c,
        };
        let chroma_mode = effective_chroma as u8;
        let handle = unsafe {
            vd_vt_encoder_create(
                cfg.width,
                cfg.height,
                cfg.bitrate_bps,
                cfg.fps,
                want_hevc,
                chroma_mode,
                cfg.loss_resilient,
                cfg.full_range,
            )
        };
        if !handle.is_null() {
            return Ok(Self {
                handle,
                codec: if want_hevc {
                    VideoCodec::H265
                } else {
                    VideoCodec::H264
                },
                chroma: if want_hevc {
                    effective_chroma
                } else {
                    ChromaFormat::Yuv420
                },
                width: cfg.width,
                height: cfg.height,
                ltr: unsafe { vd_vt_encoder_ltr_enabled(handle) },
            });
        }
        // Fallback to standard 4:2:0 HEVC if 10-bit / 4:2:2 failed, then H.264.
        if want_hevc && effective_chroma != ChromaFormat::Yuv420 {
            let h = unsafe {
                vd_vt_encoder_create(
                    cfg.width,
                    cfg.height,
                    cfg.bitrate_bps,
                    cfg.fps,
                    true,
                    1,
                    cfg.loss_resilient,
                    cfg.full_range,
                )
            };
            if !h.is_null() {
                return Ok(Self {
                    handle: h,
                    codec: VideoCodec::H265,
                    chroma: ChromaFormat::Yuv420,
                    width: cfg.width,
                    height: cfg.height,
                    ltr: unsafe { vd_vt_encoder_ltr_enabled(h) },
                });
            }
        }
        if want_hevc {
            let h264_handle = unsafe {
                vd_vt_encoder_create(
                    cfg.width,
                    cfg.height,
                    cfg.bitrate_bps,
                    cfg.fps,
                    false,
                    1,
                    cfg.loss_resilient,
                    cfg.full_range,
                )
            };
            if !h264_handle.is_null() {
                return Ok(Self {
                    handle: h264_handle,
                    codec: VideoCodec::H264,
                    chroma: ChromaFormat::Yuv420,
                    width: cfg.width,
                    height: cfg.height,
                    ltr: unsafe { vd_vt_encoder_ltr_enabled(h264_handle) },
                });
            }
        }
        Err(CodecError::Init(
            "VideoToolbox failed to create hardware encoder session".into(),
        ))
    }

    /// True zero-copy GPU encode from an IOSurface-backed `CVPixelBufferRef`.
    pub fn encode_pixelbuffer(
        &mut self,
        pb: *mut c_void,
        force_keyframe: bool,
    ) -> Result<EncodedPacket> {
        self.encode_pixelbuffer_with(
            pb,
            EncodeRequest {
                force_keyframe,
                ltr_refresh: false,
                is_refinement: false,
            },
        )
    }

    fn encode_pixelbuffer_with(&mut self, pb: *mut c_void, req: EncodeRequest) -> Result<EncodedPacket> {
        let mut out_ptr: *const u8 = std::ptr::null();
        let mut out_len: usize = 0;
        let mut is_keyframe = false;
        let mut ltr_token: i64 = -1;

        let ok = unsafe {
            vd_vt_encoder_encode_pixelbuffer(
                self.handle,
                pb,
                req.force_keyframe,
                req.ltr_refresh,
                req.is_refinement,
                &mut out_ptr,
                &mut out_len,
                &mut is_keyframe,
                &mut ltr_token,
            )
        };
        if !ok || out_ptr.is_null() || out_len == 0 {
            return Err(CodecError::Encode(
                "VideoToolbox zero-copy pixelbuffer encode produced no frame".into(),
            ));
        }
        let slice = unsafe { std::slice::from_raw_parts(out_ptr, out_len) };
        Ok(self.packet(slice, is_keyframe, ltr_token, req))
    }

    fn encode_bgra_with(&mut self, bgra: &[u8], stride: u32, req: EncodeRequest) -> Result<EncodedPacket> {
        let mut out_ptr: *const u8 = std::ptr::null();
        let mut out_len: usize = 0;
        let mut is_keyframe = false;
        let mut ltr_token: i64 = -1;

        let ok = unsafe {
            vd_vt_encoder_encode_bgra(
                self.handle,
                bgra.as_ptr(),
                stride,
                req.force_keyframe,
                req.ltr_refresh,
                req.is_refinement,
                &mut out_ptr,
                &mut out_len,
                &mut is_keyframe,
                &mut ltr_token,
            )
        };
        if !ok || out_ptr.is_null() || out_len == 0 {
            return Err(CodecError::Encode(
                "VideoToolbox encode produced no frame".into(),
            ));
        }
        let slice = unsafe { std::slice::from_raw_parts(out_ptr, out_len) };
        Ok(self.packet(slice, is_keyframe, ltr_token, req))
    }

    fn packet(&self, data: &[u8], is_keyframe: bool, ltr_token: i64, req: EncodeRequest) -> EncodedPacket {
        let mut pkt = EncodedPacket::new(self.codec, is_keyframe, Bytes::copy_from_slice(data));
        pkt.ltr_token = u64::try_from(ltr_token).ok();
        // VideoToolbox falls back to an IDR when no LTR was acknowledged yet.
        pkt.ltr_refresh = req.ltr_refresh && !req.force_keyframe && !is_keyframe && self.ltr;
        pkt
    }
}

impl VideoEncoder for MacVideoToolboxEncoder {
    fn codec(&self) -> VideoCodec {
        self.codec
    }

    fn chroma(&self) -> ChromaFormat {
        self.chroma
    }

    fn output_size(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<()> {
        unsafe { vd_vt_encoder_set_bitrate(self.handle, bitrate_bps) };
        Ok(())
    }

    fn encode_surface(
        &mut self,
        surface: &FrameSurface,
        stride: u32,
        force_keyframe: bool,
    ) -> Result<EncodedPacket> {
        self.encode_surface_with(
            surface,
            stride,
            EncodeRequest {
                force_keyframe,
                ltr_refresh: false,
                is_refinement: false,
            },
        )
    }

    fn encode_bgra(
        &mut self,
        bgra: &[u8],
        stride: u32,
        force_keyframe: bool,
    ) -> Result<EncodedPacket> {
        self.encode_bgra_with(
            bgra,
            stride,
            EncodeRequest {
                force_keyframe,
                ltr_refresh: false,
                is_refinement: false,
            },
        )
    }

    fn supports_ltr(&self) -> bool {
        self.ltr
    }

    fn acknowledge_ltr(&mut self, token: u64) {
        if let Ok(t) = i64::try_from(token) {
            unsafe { vd_vt_encoder_ack_ltr(self.handle, t) };
        }
    }

    fn encode_surface_with(
        &mut self,
        surface: &FrameSurface,
        stride: u32,
        req: EncodeRequest,
    ) -> Result<EncodedPacket> {
        match surface {
            FrameSurface::MacPixelBuffer(pb) => self.encode_pixelbuffer_with(pb.as_ptr(), req),
            FrameSurface::CpuBgra(bgra) => self.encode_bgra_with(bgra, stride, req),
        }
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

/// Apple VideoToolbox zero-buffer hardware H.265/H.264 decoder outputting NV12 pixels.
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
        let mut out_full_range = false;

        let ok = unsafe {
            vd_vt_decoder_decode_annexb(
                self.handle,
                annexb_bitstream.as_ptr(),
                annexb_bitstream.len(),
                &mut out_ptr,
                &mut out_len,
                &mut out_w,
                &mut out_h,
                &mut out_full_range,
            )
        };
        if !ok || out_ptr.is_null() || out_len == 0 {
            return Err(CodecError::Decode(
                "VideoToolbox decode failed (waiting for IDR keyframe with VPS/SPS/PPS)".into(),
            ));
        }
        let slice = unsafe { std::slice::from_raw_parts(out_ptr, out_len) };
        let data = Bytes::copy_from_slice(slice);
        Ok(DecodedFrame {
            width: out_w,
            height: out_h,
            stride: out_w as u32,
            format: DecodedPixelFormat::Nv12,
            full_range: out_full_range,
            surface: DecodedSurface::Cpu(data.clone()),
            data,
        })
    }

    fn decode_zero_copy(&mut self, annexb_bitstream: &[u8]) -> Result<DecodedFrame> {
        let mut out_pb: *mut c_void = std::ptr::null_mut();
        let mut out_w: u16 = 0;
        let mut out_h: u16 = 0;
        let mut out_pix_fmt: u8 = 1;
        let mut out_full_range = false;

        let ok = unsafe {
            vd_vt_decoder_decode_zero_copy(
                self.handle,
                annexb_bitstream.as_ptr(),
                annexb_bitstream.len(),
                &mut out_pb,
                &mut out_w,
                &mut out_h,
                &mut out_pix_fmt,
                &mut out_full_range,
            )
        };
        if !ok || out_pb.is_null() {
            return Err(CodecError::Decode(
                "VideoToolbox zero-copy decode failed (waiting for IDR keyframe with VPS/SPS/PPS)"
                    .into(),
            ));
        }
        let format = match out_pix_fmt {
            0 => DecodedPixelFormat::Bgra,
            2 => DecodedPixelFormat::P010,
            _ => DecodedPixelFormat::Nv12,
        };
        let mac_pb = unsafe { velodesk_capture::macos::MacPixelBuffer::from_retained(out_pb) };
        Ok(DecodedFrame {
            width: out_w,
            height: out_h,
            stride: out_w as u32,
            format,
            full_range: out_full_range,
            data: Bytes::new(),
            surface: DecodedSurface::MacPixelBuffer(mac_pb),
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
