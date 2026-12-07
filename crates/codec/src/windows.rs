use bytes::Bytes;
use velodesk_protocol::VideoCodec;
use windows::core::{Interface, VARIANT};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode,
    ICodecAPI, IMFActivate, IMFMediaType, IMFTransform, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFStartup, MFTEnumEx, MFT_CATEGORY_VIDEO_DECODER, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFMediaType_Video, MFSTARTUP_NOSOCKET, MFVideoFormat_H264,
    MFVideoFormat_HEVC, MFVideoFormat_NV12, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_VERSION,
};
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};

use crate::{
    CodecError, DecodedFrame, EncodedPacket, EncoderConfig, Result, VideoDecoder, VideoEncoder,
};

fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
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
fn is_annexb_keyframe(data: &[u8], codec: VideoCodec) -> bool {
    let mut i = 0usize;
    while i + 4 < data.len() {
        let sc = if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            3
        } else if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 0 && data[i + 3] == 1 {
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
                if matches!(nalu_type, 19 | 20 | 21) {
                    return true;
                }
            }
            VideoCodec::Av1 => return true,
        }
        i += sc + 1;
    }
    false
}

/// Fast BGRA8 -> NV12 converter for Windows Media Foundation encoders.
pub fn bgra_to_nv12(bgra: &[u8], width: usize, height: usize, stride: usize) -> Vec<u8> {
    let y_size = width * height;
    let mut nv12 = vec![0u8; y_size + y_size / 2];
    let (y_plane, uv_plane) = nv12.split_at_mut(y_size);

    for row in 0..height {
        let src_row = &bgra[row * stride..row * stride + width * 4];
        for col in 0..width {
            let b = src_row[col * 4] as i32;
            let g = src_row[col * 4 + 1] as i32;
            let r = src_row[col * 4 + 2] as i32;
            let y = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
            y_plane[row * width + col] = y.clamp(0, 255) as u8;
            if (row & 1) == 0 && (col & 1) == 0 {
                let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
                let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
                let uv_off = (row / 2) * width + col;
                uv_plane[uv_off] = u.clamp(0, 255) as u8;
                uv_plane[uv_off + 1] = v.clamp(0, 255) as u8;
            }
        }
    }
    nv12
}

/// Fast NV12 -> BGRA8 converter for Windows Media Foundation decoder output.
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
            let r = (298 * y + 409 * v + 128) >> 8;
            let g = (298 * y - 100 * u - 208 * v + 128) >> 8;
            let b = (298 * y + 516 * u + 128) >> 8;
            let dst = (row * width + col) * 4;
            bgra[dst] = b.clamp(0, 255) as u8;
            bgra[dst + 1] = g.clamp(0, 255) as u8;
            bgra[dst + 2] = r.clamp(0, 255) as u8;
            bgra[dst + 3] = 255;
        }
    }
    bgra
}

/// Native Windows Media Foundation H.265/H.264 low-latency encoder
/// (prefers HEVC if installed, seamlessly falls back to universal built-in Windows H.264 MFT).
pub struct WindowsMfEncoder {
    mft: IMFTransform,
    codec_api: Option<ICodecAPI>,
    codec: VideoCodec,
    width: u16,
    height: u16,
    frame_idx: i64,
    fps: u8,
    mft_provides_samples: bool,
}

unsafe impl Send for WindowsMfEncoder {}

impl WindowsMfEncoder {
    pub fn new(cfg: EncoderConfig) -> Result<Self> {
        ensure_mf_init()?;
        let (mft, actual_codec) = match Self::activate_mft(cfg.codec) {
            Ok(m) => (m, cfg.codec),
            Err(_) if cfg.codec == VideoCodec::H265 => {
                (Self::activate_mft(VideoCodec::H264)?, VideoCodec::H264)
            }
            Err(e) => return Err(e),
        };

        unsafe {
            let out_type: IMFMediaType = MFCreateMediaType()
                .map_err(|e| CodecError::Init(format!("MFCreateMediaType out: {e}")))?;
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok();
            let subtype = if actual_codec == VideoCodec::H265 {
                MFVideoFormat_HEVC
            } else {
                MFVideoFormat_H264
            };
            out_type.SetGUID(&MF_MT_SUBTYPE, &subtype).ok();
            out_type.SetUINT32(&MF_MT_AVG_BITRATE, cfg.bitrate_bps).ok();
            out_type
                .SetUINT64(
                    &MF_MT_FRAME_SIZE,
                    pack_u64(cfg.width as u32, cfg.height as u32),
                )
                .ok();
            out_type
                .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(cfg.fps.max(1) as u32, 1))
                .ok();
            out_type.SetUINT32(&MF_MT_INTERLACE_MODE, 2).ok();
            mft.SetOutputType(0, &out_type, 0)
                .map_err(|e| CodecError::Init(format!("SetOutputType: {e}")))?;

            let in_type: IMFMediaType = MFCreateMediaType()
                .map_err(|e| CodecError::Init(format!("MFCreateMediaType in: {e}")))?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok();
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).ok();
            in_type
                .SetUINT64(
                    &MF_MT_FRAME_SIZE,
                    pack_u64(cfg.width as u32, cfg.height as u32),
                )
                .ok();
            in_type
                .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(cfg.fps.max(1) as u32, 1))
                .ok();
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, 2).ok();
            mft.SetInputType(0, &in_type, 0)
                .map_err(|e| CodecError::Init(format!("SetInputType: {e}")))?;

            // Enable ultra-low-latency zero-B-frame mode via ICodecAPI.
            let codec_api = mft.cast::<ICodecAPI>().ok();
            if let Some(api) = &codec_api {
                let low_lat = VARIANT::from(true);
                let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &low_lat);
                let br = VARIANT::from(cfg.bitrate_bps);
                let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &br);
            }

            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .ok();

            let stream_info = mft.GetOutputStreamInfo(0).unwrap_or_default();
            let provide_mask = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            let mft_provides_samples = (stream_info.dwFlags & provide_mask) != 0;

            Ok(Self {
                mft,
                codec_api,
                codec: actual_codec,
                width: cfg.width,
                height: cfg.height,
                frame_idx: 0,
                fps: cfg.fps.max(1),
                mft_provides_samples,
            })
        }
    }

    fn activate_mft(codec: VideoCodec) -> Result<IMFTransform> {
        unsafe {
            let subtype = if codec == VideoCodec::H265 {
                MFVideoFormat_HEVC
            } else {
                MFVideoFormat_H264
            };
            let out_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: subtype,
            };
            let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                None,
                Some(&out_info),
                &mut activates,
                &mut count,
            )
            .map_err(|e| CodecError::Init(format!("MFTEnumEx encoder failed: {e}")))?;

            if count == 0 || activates.is_null() {
                return Err(CodecError::Init(
                    "no Media Foundation sync/hardware video encoder found".into(),
                ));
            }
            let slice = std::slice::from_raw_parts(activates, count as usize);
            let mut result = Err(CodecError::Init("failed to activate MFT encoder".into()));
            for act in slice.iter().flatten() {
                if let Ok(mft) = act.ActivateObject::<IMFTransform>() {
                    result = Ok(mft);
                    break;
                }
            }
            CoTaskMemFree(Some(activates as *const _));
            result
        }
    }
}

impl VideoEncoder for WindowsMfEncoder {
    fn codec(&self) -> VideoCodec {
        self.codec
    }

    fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<()> {
        if let Some(api) = &self.codec_api {
            unsafe {
                let br = VARIANT::from(bitrate_bps);
                let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &br);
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
        let nv12 = bgra_to_nv12(
            bgra,
            self.width as usize,
            self.height as usize,
            stride as usize,
        );
        unsafe {
            if force_keyframe {
                if let Some(api) = &self.codec_api {
                    let kf = VARIANT::from(1u32);
                    let _ = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &kf);
                }
            }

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

            let dur = 10_000_000i64 / (self.fps as i64);
            sample.SetSampleTime(self.frame_idx * dur).ok();
            sample.SetSampleDuration(dur).ok();
            self.frame_idx += 1;

            self.mft
                .ProcessInput(0, &sample, 0)
                .map_err(|e| CodecError::Encode(format!("ProcessInput: {e}")))?;

            let provided = if self.mft_provides_samples {
                None
            } else {
                let out_sample = MFCreateSample()
                    .map_err(|e| CodecError::Encode(format!("out MFCreateSample: {e}")))?;
                let out_buf = MFCreateMemoryBuffer(1024 * 1024)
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
                    return Err(CodecError::Encode("MFT warming up (need more input)".into()));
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
            let bytes = Bytes::copy_from_slice(std::slice::from_raw_parts(ptr, cur_len as usize));
            media_buf.Unlock().ok();

            let is_kf = force_keyframe || is_annexb_keyframe(&bytes, self.codec);
            Ok(EncodedPacket {
                codec: self.codec,
                is_keyframe: is_kf,
                bitstream: bytes,
            })
        }
    }
}

/// Native Windows Media Foundation H.265/H.264 decoder.
pub struct WindowsMfDecoder {
    mft: IMFTransform,
    codec: VideoCodec,
    width: u16,
    height: u16,
    mft_provides_samples: bool,
}

unsafe impl Send for WindowsMfDecoder {}

impl WindowsMfDecoder {
    pub fn new(codec: VideoCodec, width: u16, height: u16) -> Result<Self> {
        ensure_mf_init()?;
        unsafe {
            let subtype = if codec == VideoCodec::H265 {
                MFVideoFormat_HEVC
            } else {
                MFVideoFormat_H264
            };
            let in_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: subtype,
            };
            let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_DECODER,
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&in_info),
                None,
                &mut activates,
                &mut count,
            )
            .map_err(|e| CodecError::Init(format!("MFTEnumEx decoder failed: {e}")))?;
            if count == 0 || activates.is_null() {
                return Err(CodecError::Init(
                    "no Media Foundation video decoder found".into(),
                ));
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
            let mft =
                found.ok_or_else(|| CodecError::Init("failed to activate MFT decoder".into()))?;

            let in_type = MFCreateMediaType()
                .map_err(|e| CodecError::Init(format!("MFCreateMediaType dec in: {e}")))?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok();
            in_type.SetGUID(&MF_MT_SUBTYPE, &subtype).ok();
            in_type
                .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width as u32, height as u32))
                .ok();
            mft.SetInputType(0, &in_type, 0)
                .map_err(|e| CodecError::Init(format!("dec SetInputType: {e}")))?;

            Self::configure_nv12_output(&mft, width, height);
            mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0).ok();
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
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
            })
        }
    }

    unsafe fn configure_nv12_output(mft: &IMFTransform, width: u16, height: u16) {
        let mut idx = 0u32;
        while let Ok(avail) = mft.GetOutputAvailableType(0, idx) {
            if let Ok(sub) = avail.GetGUID(&MF_MT_SUBTYPE) {
                if sub == MFVideoFormat_NV12 {
                    let _ = mft.SetOutputType(0, &avail, 0);
                    return;
                }
            }
            idx += 1;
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
                let provided = if self.mft_provides_samples {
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
                        let media_buf = produced.ConvertToContiguousBuffer().map_err(|e| {
                            CodecError::Decode(format!("ConvertToContiguousBuffer: {e}"))
                        })?;
                        let mut out_ptr = std::ptr::null_mut();
                        let mut cur_len = 0u32;
                        media_buf
                            .Lock(&mut out_ptr, None, Some(&mut cur_len))
                            .map_err(|e| CodecError::Decode(format!("dec out Lock: {e}")))?;
                        let nv12 = std::slice::from_raw_parts(out_ptr, cur_len as usize);
                        let bgra = nv12_to_bgra(nv12, self.width as usize, self.height as usize);
                        media_buf.Unlock().ok();
                        return Ok(DecodedFrame {
                            width: self.width,
                            height: self.height,
                            stride: (self.width as u32) * 4,
                            bgra: Bytes::from(bgra),
                        });
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        let _ = std::mem::ManuallyDrop::take(&mut out_data[0].pSample);
                        Self::configure_nv12_output(&self.mft, self.width, self.height);
                        continue;
                    }
                    Err(e) => {
                        let _ = std::mem::ManuallyDrop::take(&mut out_data[0].pSample);
                        return Err(CodecError::Decode(format!("dec ProcessOutput: {e}")));
                    }
                }
            }
            Err(CodecError::Decode("decoder stream change retry exhausted".into()))
        }
    }
}
