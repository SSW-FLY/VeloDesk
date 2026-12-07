use bytes::Bytes;
use velodesk_protocol::VideoCodec;
use windows::core::Interface;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFMediaType, IMFTransform, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFTEnumEx, MFStartup, MFT_CATEGORY_VIDEO_DECODER, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_OUTPUT_DATA_BUFFER,
    MFT_REGISTER_TYPE_INFO, MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12,
    MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_SUBTYPE, MFMediaType_Video, MFSTARTUP_NOSOCKET, MF_VERSION,
};
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};

use crate::{CodecError, DecodedFrame, EncodedPacket, EncoderConfig, Result, VideoDecoder, VideoEncoder};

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

/// Fast BGRA8 -> NV12 converter for Windows Media Foundation hardware encoders (NVENC/QSV/AMF).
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

/// Fast NV12 -> BGRA8 converter for Windows Media Foundation hardware decoder output.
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

/// Native Windows Media Foundation hardware H.265/H.264 encoder (auto-selects NVENC / QSV / AMF).
pub struct WindowsMfEncoder {
    mft: IMFTransform,
    codec: VideoCodec,
    width: u16,
    height: u16,
    frame_idx: i64,
    fps: u8,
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
                .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(cfg.width as u32, cfg.height as u32))
                .ok();
            out_type
                .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(cfg.fps.max(1) as u32, 1))
                .ok();
            out_type.SetUINT32(&MF_MT_INTERLACE_MODE, 2).ok(); // Progressive
            mft.SetOutputType(0, &out_type, 0)
                .map_err(|e| CodecError::Init(format!("SetOutputType: {e}")))?;

            let in_type: IMFMediaType = MFCreateMediaType()
                .map_err(|e| CodecError::Init(format!("MFCreateMediaType in: {e}")))?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok();
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).ok();
            in_type
                .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(cfg.width as u32, cfg.height as u32))
                .ok();
            in_type
                .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(cfg.fps.max(1) as u32, 1))
                .ok();
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, 2).ok();
            mft.SetInputType(0, &in_type, 0)
                .map_err(|e| CodecError::Init(format!("SetInputType: {e}")))?;

            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .ok();
        }

        Ok(Self {
            mft,
            codec: actual_codec,
            width: cfg.width,
            height: cfg.height,
            frame_idx: 0,
            fps: cfg.fps.max(1),
        })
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
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                None,
                Some(&out_info),
                &mut activates,
                &mut count,
            )
            .map_err(|e| CodecError::Init(format!("MFTEnumEx encoder failed: {e}")))?;

            if count == 0 || activates.is_null() {
                return Err(CodecError::Init("no Media Foundation hardware/sync video encoder found".into()));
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

    fn set_bitrate(&mut self, _bitrate_bps: u32) -> Result<()> {
        Ok(())
    }

    fn encode_bgra(
        &mut self,
        bgra: &[u8],
        stride: u32,
        _force_keyframe: bool,
    ) -> Result<EncodedPacket> {
        let nv12 = bgra_to_nv12(bgra, self.width as usize, self.height as usize, stride as usize);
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

            let dur = 10_000_000i64 / (self.fps as i64);
            sample.SetSampleTime(self.frame_idx * dur).ok();
            sample.SetSampleDuration(dur).ok();
            self.frame_idx += 1;

            self.mft
                .ProcessInput(0, &sample, 0)
                .map_err(|e| CodecError::Encode(format!("ProcessInput: {e}")))?;

            let out_sample = MFCreateSample()
                .map_err(|e| CodecError::Encode(format!("out MFCreateSample: {e}")))?;
            let out_buf = MFCreateMemoryBuffer(512 * 1024)
                .map_err(|e| CodecError::Encode(format!("out MFCreateMemoryBuffer: {e}")))?;
            out_sample.AddBuffer(&out_buf).ok();

            let mut out_data = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(Some(out_sample)),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            self.mft
                .ProcessOutput(0, &mut out_data, &mut status)
                .map_err(|e| CodecError::Encode(format!("ProcessOutput: {e}")))?;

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

            Ok(EncodedPacket {
                codec: self.codec,
                is_keyframe: self.frame_idx == 1,
                bitstream: bytes,
            })
        }
    }
}

/// Native Windows Media Foundation hardware H.265/H.264 decoder.
pub struct WindowsMfDecoder {
    mft: IMFTransform,
    codec: VideoCodec,
    width: u16,
    height: u16,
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
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&in_info),
                None,
                &mut activates,
                &mut count,
            )
            .map_err(|e| CodecError::Init(format!("MFTEnumEx decoder failed: {e}")))?;
            if count == 0 || activates.is_null() {
                return Err(CodecError::Init("no Media Foundation decoder found".into()));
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
            let mft = found.ok_or_else(|| CodecError::Init("failed to activate MFT decoder".into()))?;

            let in_type = MFCreateMediaType()
                .map_err(|e| CodecError::Init(format!("MFCreateMediaType dec in: {e}")))?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok();
            in_type.SetGUID(&MF_MT_SUBTYPE, &subtype).ok();
            in_type
                .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width as u32, height as u32))
                .ok();
            mft.SetInputType(0, &in_type, 0)
                .map_err(|e| CodecError::Init(format!("dec SetInputType: {e}")))?;

            let out_type = MFCreateMediaType()
                .map_err(|e| CodecError::Init(format!("MFCreateMediaType dec out: {e}")))?;
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok();
            out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).ok();
            out_type
                .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width as u32, height as u32))
                .ok();
            mft.SetOutputType(0, &out_type, 0).ok();
            mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0).ok();
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .ok();

            Ok(Self {
                mft,
                codec,
                width,
                height,
            })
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

            let out_sample = MFCreateSample()
                .map_err(|e| CodecError::Decode(format!("dec out sample: {e}")))?;
            let nv12_len = (self.width as usize) * (self.height as usize) * 3 / 2;
            let out_buf = MFCreateMemoryBuffer(nv12_len as u32)
                .map_err(|e| CodecError::Decode(format!("dec out buf: {e}")))?;
            out_sample.AddBuffer(&out_buf).ok();

            let mut out_data = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(Some(out_sample)),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            self.mft
                .ProcessOutput(0, &mut out_data, &mut status)
                .map_err(|e| CodecError::Decode(format!("dec ProcessOutput: {e}")))?;

            let produced = std::mem::ManuallyDrop::take(&mut out_data[0].pSample)
                .ok_or_else(|| CodecError::Decode("null decoded sample".into()))?;
            let media_buf = produced
                .ConvertToContiguousBuffer()
                .map_err(|e| CodecError::Decode(format!("ConvertToContiguousBuffer: {e}")))?;
            let mut out_ptr = std::ptr::null_mut();
            let mut cur_len = 0u32;
            media_buf
                .Lock(&mut out_ptr, None, Some(&mut cur_len))
                .map_err(|e| CodecError::Decode(format!("dec out Lock: {e}")))?;
            let nv12 = std::slice::from_raw_parts(out_ptr, cur_len as usize);
            let bgra = nv12_to_bgra(nv12, self.width as usize, self.height as usize);
            media_buf.Unlock().ok();

            Ok(DecodedFrame {
                width: self.width,
                height: self.height,
                stride: (self.width as u32) * 4,
                bgra: Bytes::from(bgra),
            })
        }
    }
}
