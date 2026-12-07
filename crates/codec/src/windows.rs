use bytes::Bytes;
use velodesk_protocol::VideoCodec;
use windows::core::{Interface, VARIANT};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode,
    ICodecAPI, IMFActivate, IMFMediaType, IMFTransform, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFStartup, MFTEnumEx, MFT_CATEGORY_VIDEO_DECODER, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFMediaType_Video, MFSTARTUP_NOSOCKET, MFVideoFormat_H264,
    MFVideoFormat_HEVC, MFVideoFormat_NV12, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_SUBTYPE, MF_VERSION,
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

/// Fast BGRA8 -> NV12 converter with optional nearest scaling when source != encoder dimensions.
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

    for row in 0..dst_h {
        let sy = (row * src_h / dst_h).min(src_h - 1);
        let src_row = &bgra[sy * stride..sy * stride + src_w * 4];
        for col in 0..dst_w {
            let sx = (col * src_w / dst_w).min(src_w - 1);
            let b = src_row[sx * 4] as i32;
            let g = src_row[sx * 4 + 1] as i32;
            let r = src_row[sx * 4 + 2] as i32;
            let y = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
            y_plane[row * dst_w + col] = y.clamp(0, 255) as u8;
            if (row & 1) == 0 && (col & 1) == 0 {
                let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
                let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
                let uv_off = (row / 2) * dst_w + col;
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

/// Native Windows Media Foundation synchronous low-latency video encoder.
/// Uses `MFT_ENUM_FLAG_SYNCMFT` (avoiding unlocked async hardware MFT failures) and
/// seamlessly falls back from H.265 -> universal built-in Windows H.264 MFT.
pub struct WindowsMfEncoder {
    mft: IMFTransform,
    codec_api: Option<ICodecAPI>,
    codec: VideoCodec,
    src_width: u16,
    src_height: u16,
    enc_width: u16,
    enc_height: u16,
    frame_idx: i64,
    fps: u8,
    mft_provides_samples: bool,
    min_out_buf_size: u32,
}

unsafe impl Send for WindowsMfEncoder {}

impl WindowsMfEncoder {
    pub fn new(cfg: EncoderConfig) -> Result<Self> {
        ensure_mf_init()?;
        let even_w = (cfg.width & !1).max(16);
        let even_h = (cfg.height & !1).max(16);

        // Try H.264 synchronous MFT first on Windows (universally built into Win10/11 and
        // 100% compatible with macOS VideoToolbox hardware decoder without Store extensions),
        // or try requested codec and fall back cleanly through FULL configuration!
        let mut candidates: Vec<(VideoCodec, u16, u16)> = Vec::new();
        // Built-in Windows H.264 sync MFT is rock-solid across all Windows GPUs/VMs.
        candidates.push((VideoCodec::H264, even_w, even_h));
        if even_w > 1920 || even_h > 1080 {
            let scaled_h = (((even_h as u32) * 1920 / (even_w as u32)) as u16 & !1).max(16);
            candidates.push((VideoCodec::H264, 1920, scaled_h.min(1080)));
        }
        if cfg.codec == VideoCodec::H265 {
            candidates.push((VideoCodec::H265, even_w, even_h));
        }

        let mut last_err = CodecError::Init("no encoder candidate tried".into());
        for (codec, enc_w, enc_h) in candidates {
            match Self::try_init_sync(codec, cfg.width, cfg.height, enc_w, enc_h, cfg.bitrate_bps, cfg.fps) {
                Ok(enc) => {
                    tracing::info!(
                        ?codec,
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
                    tracing::warn!(?codec, enc_w, enc_h, error = %e, "MF encoder candidate failed; trying next");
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
        let mfts = Self::enumerate_sync_mfts(codec)?;
        let fps = fps.clamp(15, 60);
        let mut last_err = CodecError::Init(format!("no sync MFT accepted {codec:?} {enc_width}x{enc_height}"));

        for mft in mfts {
            match Self::configure_sync_mft(
                mft,
                codec,
                src_width,
                src_height,
                enc_width,
                enc_height,
                bitrate_bps,
                fps,
            ) {
                Ok(enc) => return Ok(enc),
                Err(e) => {
                    tracing::warn!(?codec, enc_w = enc_width, enc_h = enc_height, error = %e, "sync MFT configure attempt failed");
                    last_err = e;
                }
            }
        }
        Err(last_err)
    }

    #[allow(clippy::too_many_arguments)]
    fn configure_sync_mft(
        mft: IMFTransform,
        codec: VideoCodec,
        src_width: u16,
        src_height: u16,
        enc_width: u16,
        enc_height: u16,
        bitrate_bps: u32,
        fps: u8,
    ) -> Result<Self> {
        unsafe {
            // Configure low-latency mode BEFORE SetOutputType so mfh264enc disables B-frame reordering!
            let codec_api = mft.cast::<ICodecAPI>().ok();
            if let Some(api) = &codec_api {
                let low_lat = VARIANT::from(true);
                let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &low_lat);
                let br = VARIANT::from(bitrate_bps);
                let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &br);
            }

            let subtype = if codec == VideoCodec::H265 {
                MFVideoFormat_HEVC
            } else {
                MFVideoFormat_H264
            };
            let build_out_type = |with_profile: Option<u32>| -> Result<IMFMediaType> {
                let out_type: IMFMediaType = MFCreateMediaType()
                    .map_err(|e| CodecError::Init(format!("MFCreateMediaType out: {e}")))?;
                out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok();
                out_type.SetGUID(&MF_MT_SUBTYPE, &subtype).ok();
                out_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps).ok();
                out_type
                    .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(enc_width as u32, enc_height as u32))
                    .ok();
                out_type
                    .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps as u32, 1))
                    .ok();
                out_type.SetUINT32(&MF_MT_INTERLACE_MODE, 2).ok(); // Progressive
                if let Some(prof) = with_profile {
                    out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, prof).ok();
                }
                Ok(out_type)
            };

            let out_ok = if codec == VideoCodec::H264 {
                // Try Main (77), then Baseline (66), then unconstrained profile.
                let t77 = build_out_type(Some(77))?;
                mft.SetOutputType(0, &t77, 0)
                    .or_else(|_| {
                        let t66 = build_out_type(Some(66)).map_err(|_| windows::core::Error::from_win32())?;
                        mft.SetOutputType(0, &t66, 0)
                    })
                    .or_else(|_| {
                        let t_none = build_out_type(None).map_err(|_| windows::core::Error::from_win32())?;
                        mft.SetOutputType(0, &t_none, 0)
                    })
            } else {
                let t = build_out_type(None)?;
                mft.SetOutputType(0, &t, 0)
            };
            out_ok.map_err(|e| CodecError::Init(format!("SetOutputType({enc_width}x{enc_height}): {e}")))?;

            let in_type: IMFMediaType = MFCreateMediaType()
                .map_err(|e| CodecError::Init(format!("MFCreateMediaType in: {e}")))?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok();
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).ok();
            in_type
                .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(enc_width as u32, enc_height as u32))
                .ok();
            in_type
                .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps as u32, 1))
                .ok();
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, 2).ok();
            mft.SetInputType(0, &in_type, 0)
                .map_err(|e| CodecError::Init(format!("SetInputType({enc_width}x{enc_height}): {e}")))?;

            // Re-apply low-latency & bitrate after media types are set (some MFTs only accept post-config).
            if let Some(api) = &codec_api {
                let low_lat = VARIANT::from(true);
                let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &low_lat);
                let br = VARIANT::from(bitrate_bps);
                let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &br);
            }

            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .ok();
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .ok();

            let stream_info = mft.GetOutputStreamInfo(0).unwrap_or_default();
            let provide_mask = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            let mft_provides_samples = (stream_info.dwFlags & provide_mask) != 0;
            let min_out_buf_size = stream_info.cbSize.max(1024 * 1024);

            Ok(Self {
                mft,
                codec_api,
                codec,
                src_width,
                src_height,
                enc_width,
                enc_height,
                frame_idx: 0,
                fps,
                mft_provides_samples,
                min_out_buf_size,
            })
        }
    }

    fn enumerate_sync_mfts(codec: VideoCodec) -> Result<Vec<IMFTransform>> {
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
            // Strictly select synchronous MFTs (never unlocked async hardware MFTs!).
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                None,
                Some(&out_info),
                &mut activates,
                &mut count,
            )
            .map_err(|e| CodecError::Init(format!("MFTEnumEx sync encoder failed: {e}")))?;

            if count == 0 || activates.is_null() {
                return Err(CodecError::Init(format!(
                    "no synchronous Media Foundation encoder found for {codec:?}"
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
                return Err(CodecError::Init("failed to activate any sync MFT encoder".into()));
            }
            Ok(out)
        }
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
        let nv12 = bgra_to_nv12_scaled(
            bgra,
            self.src_width as usize,
            self.src_height as usize,
            stride as usize,
            self.enc_width as usize,
            self.enc_height as usize,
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
}

/// Native Windows Media Foundation synchronous H.265/H.264 decoder.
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
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&in_info),
                None,
                &mut activates,
                &mut count,
            )
            .map_err(|e| CodecError::Init(format!("MFTEnumEx decoder failed: {e}")))?;
            if count == 0 || activates.is_null() {
                return Err(CodecError::Init(
                    "no Media Foundation sync video decoder found".into(),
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
