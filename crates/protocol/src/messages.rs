use bytes::{Buf, BufMut, Bytes, BytesMut};
use rand::Rng;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::net::SocketAddr;

use crate::error::{ProtocolError, Result};

/// 9-digit randomized device identifier (like ToDesk: `382 910 465`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DeviceId(u32);

impl DeviceId {
    pub const MIN: u32 = 100_000_000;
    pub const MAX: u32 = 999_999_999;

    pub fn new(raw: u32) -> Result<Self> {
        if (Self::MIN..=Self::MAX).contains(&raw) {
            Ok(Self(raw))
        } else {
            Err(ProtocolError::InvalidDeviceId(raw))
        }
    }

    /// Generates a cryptographically randomized 9-digit device code (non-sequential).
    pub fn random() -> Self {
        let mut rng = rand::thread_rng();
        Self(rng.gen_range(Self::MIN..=Self::MAX))
    }

    pub fn as_u32(self) -> u32 {
        self.0
    }

    pub fn parse_str(input: &str) -> Result<Self> {
        let compact: String = input.chars().filter(|c| !c.is_whitespace() && *c != '-').collect();
        let val: u32 = compact
            .parse()
            .map_err(|_| ProtocolError::InvalidDeviceId(0))?;
        Self::new(val)
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let a = self.0 / 1_000_000;
        let b = (self.0 / 1_000) % 1_000;
        let c = self.0 % 1_000;
        write!(f, "{a:03} {b:03} {c:03}")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum VideoCodec {
    H264 = 1,
    H265 = 2,
    Av1 = 3,
}

impl TryFrom<u8> for VideoCodec {
    type Error = ProtocolError;
    fn try_from(v: u8) -> Result<Self> {
        match v {
            1 => Ok(Self::H264),
            2 => Ok(Self::H265),
            3 => Ok(Self::Av1),
            _ => Err(ProtocolError::InvalidField("video_codec")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ChromaFormat {
    Yuv420 = 1,
    Yuv444 = 2,
    Yuv420P10 = 3,
    Yuv422P10 = 4,
}

impl TryFrom<u8> for ChromaFormat {
    type Error = ProtocolError;
    fn try_from(v: u8) -> Result<Self> {
        match v {
            1 => Ok(Self::Yuv420),
            2 => Ok(Self::Yuv444),
            3 => Ok(Self::Yuv420P10),
            4 => Ok(Self::Yuv422P10),
            _ => Err(ProtocolError::InvalidField("chroma_format")),
        }
    }
}

/// Bitmask of supported video codecs advertised during session capability negotiation.
pub mod codec_flags {
    pub const H264: u8 = 1 << 0;
    pub const H265: u8 = 1 << 1;
    pub const AV1: u8 = 1 << 2;
}

/// Bitmask of supported chroma/bit-depth formats.
pub mod chroma_flags {
    use super::ChromaFormat;

    pub const YUV420_8: u8 = 1 << 0;
    pub const YUV420_10: u8 = 1 << 1;
    pub const YUV444_8: u8 = 1 << 2;
    pub const YUV422_10: u8 = 1 << 3;

    pub fn flag_for(chroma: ChromaFormat) -> u8 {
        match chroma {
            ChromaFormat::Yuv420 => YUV420_8,
            ChromaFormat::Yuv420P10 => YUV420_10,
            ChromaFormat::Yuv444 => YUV444_8,
            ChromaFormat::Yuv422P10 => YUV422_10,
        }
    }

    /// `requested` if `supported` contains it, otherwise 8-bit 4:2:0 (always supported).
    pub fn clamp(requested: ChromaFormat, supported: u8) -> ChromaFormat {
        if supported & flag_for(requested) != 0 {
            requested
        } else {
            ChromaFormat::Yuv420
        }
    }
}

/// Bitmask of high-performance transport & codec features.
pub mod feature_flags {
    pub const STRIPED_FEC: u16 = 1 << 0;
    pub const HARDWARE_CURSOR: u16 = 1 << 1;
    pub const INTRA_REFRESH: u16 = 1 << 2;
    pub const LTR_RECOVERY: u16 = 1 << 3;
    pub const SLICE_STREAMING: u16 = 1 << 4;
    pub const DYNAMIC_RESOLUTION: u16 = 1 << 5;
    pub const FULL_RANGE_COLOR: u16 = 1 << 6;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum ScalingMode {
    /// Stream at the host's native display pixel resolution (e.g. 1:1 4K).
    #[default]
    Native = 0,
    /// Scale on host GPU to match viewer's physical viewport dimensions.
    FitViewport = 1,
}

impl TryFrom<u8> for ScalingMode {
    type Error = ProtocolError;
    fn try_from(v: u8) -> Result<Self> {
        match v {
            0 => Ok(Self::Native),
            1 => Ok(Self::FitViewport),
            _ => Err(ProtocolError::InvalidField("scaling_mode")),
        }
    }
}

/// Endpoint hardware & display capability advertisement exchanged via `MsgType::DisplayConfig`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionCapabilities {
    pub codecs: u8,
    pub chromas: u8,
    pub features: u16,
    pub max_width: u16,
    pub max_height: u16,
    pub max_fps: u8,
    pub viewport_width: u16,
    pub viewport_height: u16,
    pub scale_factor_x100: u16,
    pub scaling_mode: ScalingMode,
    /// Platform OS wire byte (1=macOS, 2=Windows, 3=Linux, 0=Unknown).
    pub platform_os: u8,
}

impl Default for SessionCapabilities {
    fn default() -> Self {
        Self {
            codecs: codec_flags::H264 | codec_flags::H265,
            chromas: chroma_flags::YUV420_8,
            features: feature_flags::STRIPED_FEC | feature_flags::DYNAMIC_RESOLUTION,
            max_width: 3840,
            max_height: 2160,
            max_fps: 120,
            viewport_width: 0,
            viewport_height: 0,
            scale_factor_x100: 100,
            scaling_mode: ScalingMode::Native,
            platform_os: 0,
        }
    }
}

/// Result of intersecting Host and Viewer `SessionCapabilities`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NegotiatedStreamConfig {
    pub codec: VideoCodec,
    pub chroma: ChromaFormat,
    pub max_width: u16,
    pub max_height: u16,
    pub max_fps: u8,
    pub features: u16,
    pub scaling_mode: ScalingMode,
    pub viewport_width: u16,
    pub viewport_height: u16,
}

impl SessionCapabilities {
    pub const WIRE_LEN: usize = 17;

    /// Intersects Host encode capabilities and Viewer decode/display capabilities.
    /// Codec preference: AV1 -> H.265 -> H.264 (highest 4K/120fps efficiency first).
    pub fn negotiate(host: &Self, viewer: &Self) -> NegotiatedStreamConfig {
        let common_codecs = host.codecs & viewer.codecs;
        let codec = if (common_codecs & codec_flags::AV1) != 0 {
            VideoCodec::Av1
        } else if (common_codecs & codec_flags::H265) != 0 {
            VideoCodec::H265
        } else {
            VideoCodec::H264
        };

        let common_chromas = host.chromas & viewer.chromas;
        let chroma = if (common_chromas & chroma_flags::YUV444_8) != 0 {
            ChromaFormat::Yuv444
        } else if (common_chromas & chroma_flags::YUV422_10) != 0 {
            ChromaFormat::Yuv422P10
        } else if (common_chromas & chroma_flags::YUV420_10) != 0 {
            ChromaFormat::Yuv420P10
        } else {
            ChromaFormat::Yuv420
        };

        let max_width = host.max_width.min(viewer.max_width).max(640);
        let max_height = host.max_height.min(viewer.max_height).max(480);
        let max_fps = host.max_fps.min(viewer.max_fps).clamp(15, 144);
        let features = host.features & viewer.features;

        NegotiatedStreamConfig {
            codec,
            chroma,
            max_width,
            max_height,
            max_fps,
            features,
            scaling_mode: viewer.scaling_mode,
            viewport_width: viewer.viewport_width,
            viewport_height: viewer.viewport_height,
        }
    }

    pub fn encode(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(Self::WIRE_LEN);
        buf.put_u8(self.codecs);
        buf.put_u8(self.chromas);
        buf.put_u16(self.features);
        buf.put_u16(self.max_width);
        buf.put_u16(self.max_height);
        buf.put_u8(self.max_fps);
        buf.put_u16(self.viewport_width);
        buf.put_u16(self.viewport_height);
        buf.put_u16(self.scale_factor_x100);
        buf.put_u8(self.scaling_mode as u8);
        buf.put_u8(self.platform_os);
        buf.freeze()
    }

    pub fn decode(mut data: &[u8]) -> Result<Self> {
        ensure_len(data, Self::WIRE_LEN)?;
        let codecs = data.get_u8();
        let chromas = data.get_u8();
        let features = data.get_u16();
        let max_width = data.get_u16();
        let max_height = data.get_u16();
        let max_fps = data.get_u8();
        let viewport_width = data.get_u16();
        let viewport_height = data.get_u16();
        let scale_factor_x100 = data.get_u16();
        let scaling_mode = ScalingMode::try_from(data.get_u8())?;
        let platform_os = data.get_u8();
        Ok(Self {
            codecs,
            chromas,
            features,
            max_width,
            max_height,
            max_fps,
            viewport_width,
            viewport_height,
            scale_factor_x100,
            scaling_mode,
            platform_os,
        })
    }
}

/// Physical monitor descriptor advertised by Host for multi-display 4K switching.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayDescriptor {
    pub id: u32,
    pub width: u16,
    pub height: u16,
    pub scale_factor_x100: u16,
    pub is_primary: bool,
}

/// Control payload carried in `MsgType::DisplayConfig` (P0 priority).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisplayConfigMsg {
    /// Initial or updated endpoint hardware/display capabilities.
    Capabilities(SessionCapabilities),
    /// Viewer viewport / refresh preference changed at runtime.
    ViewportUpdate {
        viewport_width: u16,
        viewport_height: u16,
        scale_factor_x100: u16,
        scaling_mode: ScalingMode,
        max_fps: u8,
    },
    /// Host announces active video stream parameters.
    StreamParams {
        width: u16,
        height: u16,
        fps: u8,
        codec: VideoCodec,
        chroma: ChromaFormat,
    },
    /// Host advertises all available displays and which one is currently streamed.
    DisplayList {
        active_display_id: u32,
        displays: Vec<DisplayDescriptor>,
    },
    /// Viewer requests switching capture to a specific Host display ID.
    SelectDisplay { display_id: u32 },
    /// Viewer requests runtime chroma / bit-depth mode (4:2:0 / 4:4:4 / 10-bit P010).
    RequestChroma { chroma: ChromaFormat },
}

impl DisplayConfigMsg {
    pub fn encode(&self) -> Bytes {
        match self {
            Self::Capabilities(caps) => {
                let mut buf = BytesMut::with_capacity(1 + SessionCapabilities::WIRE_LEN);
                buf.put_u8(1);
                buf.put_slice(&caps.encode());
                buf.freeze()
            }
            Self::ViewportUpdate {
                viewport_width,
                viewport_height,
                scale_factor_x100,
                scaling_mode,
                max_fps,
            } => {
                let mut buf = BytesMut::with_capacity(9);
                buf.put_u8(2);
                buf.put_u16(*viewport_width);
                buf.put_u16(*viewport_height);
                buf.put_u16(*scale_factor_x100);
                buf.put_u8(*scaling_mode as u8);
                buf.put_u8(*max_fps);
                buf.freeze()
            }
            Self::StreamParams {
                width,
                height,
                fps,
                codec,
                chroma,
            } => {
                let mut buf = BytesMut::with_capacity(8);
                buf.put_u8(3);
                buf.put_u16(*width);
                buf.put_u16(*height);
                buf.put_u8(*fps);
                buf.put_u8(*codec as u8);
                buf.put_u8(*chroma as u8);
                buf.freeze()
            }
            Self::DisplayList {
                active_display_id,
                displays,
            } => {
                let cnt = displays.len().min(32);
                let mut buf = BytesMut::with_capacity(6 + cnt * 11);
                buf.put_u8(4);
                buf.put_u32(*active_display_id);
                buf.put_u8(cnt as u8);
                for d in displays.iter().take(cnt) {
                    buf.put_u32(d.id);
                    buf.put_u16(d.width);
                    buf.put_u16(d.height);
                    buf.put_u16(d.scale_factor_x100);
                    buf.put_u8(u8::from(d.is_primary));
                }
                buf.freeze()
            }
            Self::SelectDisplay { display_id } => {
                let mut buf = BytesMut::with_capacity(5);
                buf.put_u8(5);
                buf.put_u32(*display_id);
                buf.freeze()
            }
            Self::RequestChroma { chroma } => {
                let mut buf = BytesMut::with_capacity(2);
                buf.put_u8(6);
                buf.put_u8(*chroma as u8);
                buf.freeze()
            }
        }
    }

    pub fn decode(mut data: &[u8]) -> Result<Self> {
        ensure_len(data, 1)?;
        match data.get_u8() {
            1 => Ok(Self::Capabilities(SessionCapabilities::decode(data)?)),
            2 => {
                ensure_len(data, 8)?;
                Ok(Self::ViewportUpdate {
                    viewport_width: data.get_u16(),
                    viewport_height: data.get_u16(),
                    scale_factor_x100: data.get_u16(),
                    scaling_mode: ScalingMode::try_from(data.get_u8())?,
                    max_fps: data.get_u8(),
                })
            }
            3 => {
                ensure_len(data, 7)?;
                Ok(Self::StreamParams {
                    width: data.get_u16(),
                    height: data.get_u16(),
                    fps: data.get_u8(),
                    codec: VideoCodec::try_from(data.get_u8())?,
                    chroma: ChromaFormat::try_from(data.get_u8())?,
                })
            }
            4 => {
                ensure_len(data, 5)?;
                let active_display_id = data.get_u32();
                let cnt = data.get_u8() as usize;
                ensure_len(data, cnt * 11)?;
                let mut displays = Vec::with_capacity(cnt);
                for _ in 0..cnt {
                    displays.push(DisplayDescriptor {
                        id: data.get_u32(),
                        width: data.get_u16(),
                        height: data.get_u16(),
                        scale_factor_x100: data.get_u16(),
                        is_primary: data.get_u8() != 0,
                    });
                }
                Ok(Self::DisplayList {
                    active_display_id,
                    displays,
                })
            }
            5 => {
                ensure_len(data, 4)?;
                Ok(Self::SelectDisplay {
                    display_id: data.get_u32(),
                })
            }
            6 => {
                ensure_len(data, 1)?;
                Ok(Self::RequestChroma {
                    chroma: ChromaFormat::try_from(data.get_u8())?,
                })
            }
            _ => Err(ProtocolError::InvalidField("display_config_kind")),
        }
    }
}

/// Safe Path MTU Discovery probe carried in `MsgType::MtuProbe`.
/// Ping is zero-padded so the encrypted wire datagram equals `target_mtu`; Pong is unpadded (7 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MtuProbePacket {
    pub probe_id: u32,
    pub target_mtu: u16,
    pub is_pong: bool,
}

impl MtuProbePacket {
    pub const MIN_WIRE_LEN: usize = 7;

    pub fn encode(&self) -> Bytes {
        let wire_overhead = crate::header::HEADER_LEN + crate::header::AEAD_TAG_LEN;
        let payload_len = if self.is_pong {
            Self::MIN_WIRE_LEN
        } else {
            (self.target_mtu as usize)
                .clamp(wire_overhead + Self::MIN_WIRE_LEN, crate::header::MAX_UDP_PACKET_LEN)
                - wire_overhead
        };
        let mut buf = BytesMut::with_capacity(payload_len);
        buf.put_u32(self.probe_id);
        buf.put_u16(self.target_mtu);
        buf.put_u8(u8::from(self.is_pong));
        if payload_len > Self::MIN_WIRE_LEN {
            buf.put_bytes(0, payload_len - Self::MIN_WIRE_LEN);
        }
        buf.freeze()
    }

    pub fn decode(mut data: &[u8]) -> Result<Self> {
        ensure_len(data, Self::MIN_WIRE_LEN)?;
        Ok(Self {
            probe_id: data.get_u32(),
            target_mtu: data.get_u16(),
            is_pong: data.get_u8() != 0,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirtyRect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

/// Sub-frame slice payload carried inside `MsgType::VideoData` when `PacketFlags::SLICE_MODE` is set.
/// Each horizontal slice is FEC-protected and transmitted independently the moment the GPU finishes
/// encoding that band, cutting first-packet-to-wire latency and isolating packet loss to 1/N frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoSlicePayload {
    pub picture_id: u32,
    pub slice_idx: u8,
    pub slice_count: u8,
    pub frame: VideoFramePayload,
}

impl VideoSlicePayload {
    pub fn encode(&self) -> Result<Bytes> {
        let inner = self.frame.encode()?;
        let mut buf = BytesMut::with_capacity(6 + inner.len());
        buf.put_u32(self.picture_id);
        buf.put_u8(self.slice_idx);
        buf.put_u8(self.slice_count);
        buf.put_slice(&inner);
        Ok(buf.freeze())
    }

    pub fn decode(mut data: Bytes) -> Result<Self> {
        if data.len() < 6 {
            return Err(ProtocolError::BufferTooShort {
                expected: 6,
                actual: data.len(),
            });
        }
        let picture_id = data.get_u32();
        let slice_idx = data.get_u8();
        let slice_count = data.get_u8();
        if slice_count == 0 || slice_idx >= slice_count {
            return Err(ProtocolError::InvalidField("video_slice_bounds"));
        }
        let frame = VideoFramePayload::decode(data)?;
        Ok(Self {
            picture_id,
            slice_idx,
            slice_count,
            frame,
        })
    }
}

/// Splits an Annex-B bitstream containing multiple VCL slices (H.264/HEVC) into independent slice
/// chunks, keeping any leading parameter sets (VPS/SPS/PPS/SEI) attached to slice 0.
/// Returns `None` if the frame only contains a single slice (no slicing overhead needed).
pub fn split_annexb_vcl_slices(bitstream: &[u8], codec: VideoCodec) -> Option<Vec<Bytes>> {
    if codec == VideoCodec::Av1 || bitstream.len() < 8 {
        return None;
    }
    let mut nalu_starts = Vec::with_capacity(8);
    let mut i = 0usize;
    while i + 3 < bitstream.len() {
        if bitstream[i] == 0 && bitstream[i + 1] == 0 {
            if bitstream[i + 2] == 1 {
                nalu_starts.push((i, i + 3));
                i += 3;
                continue;
            }
            if i + 4 < bitstream.len() && bitstream[i + 2] == 0 && bitstream[i + 3] == 1 {
                nalu_starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    if nalu_starts.len() < 2 {
        return None;
    }

    let mut vcl_offsets = Vec::with_capacity(nalu_starts.len());
    for &(sc_pos, nalu_pos) in &nalu_starts {
        let b = bitstream[nalu_pos];
        let is_vcl = match codec {
            VideoCodec::H264 => matches!(b & 0x1F, 1..=5),
            VideoCodec::H265 => ((b >> 1) & 0x3F) < 32,
            VideoCodec::Av1 => false,
        };
        if is_vcl {
            vcl_offsets.push(sc_pos);
        }
    }
    if vcl_offsets.len() < 2 {
        return None;
    }

    let mut slices = Vec::with_capacity(vcl_offsets.len());
    for idx in 0..vcl_offsets.len() {
        let start = if idx == 0 { 0 } else { vcl_offsets[idx] };
        let end = if idx + 1 < vcl_offsets.len() {
            vcl_offsets[idx + 1]
        } else {
            bitstream.len()
        };
        if end > start {
            slices.push(Bytes::copy_from_slice(&bitstream[start..end]));
        }
    }
    if slices.len() >= 2 {
        Some(slices)
    } else {
        None
    }
}

/// Complete logical video frame before MTU fragmentation / after FEC reassembly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFramePayload {
    pub codec: VideoCodec,
    pub chroma: ChromaFormat,
    pub width: u16,
    pub height: u16,
    /// Non-zero when this frame should be stored as a Long-Term Reference (LTR) frame.
    pub ltr_mark_id: u16,
    /// Non-zero when this frame is delta-coded against a previously confirmed LTR frame.
    pub ltr_ref_id: u16,
    /// Host-side latency in microseconds from screen capture until the frame was handed to the
    /// transport (capture + encode + queueing). 0 = not measured (e.g. a refinement re-encode).
    pub host_latency_us: u32,
    pub dirty_rects: Vec<DirtyRect>,
    pub bitstream: Bytes,
}

impl VideoFramePayload {
    const FIXED_META_LEN: usize = 15;

    pub fn encode(&self) -> Result<Bytes> {
        if self.dirty_rects.len() > u8::MAX as usize {
            return Err(ProtocolError::InvalidField("too many dirty_rects"));
        }
        let meta_len = Self::FIXED_META_LEN + self.dirty_rects.len() * 8;
        let mut buf = BytesMut::with_capacity(meta_len + self.bitstream.len());
        buf.put_u8(self.codec as u8);
        buf.put_u8(self.chroma as u8);
        buf.put_u16(self.width);
        buf.put_u16(self.height);
        buf.put_u16(self.ltr_mark_id);
        buf.put_u16(self.ltr_ref_id);
        buf.put_u32(self.host_latency_us);
        buf.put_u8(self.dirty_rects.len() as u8);
        for r in &self.dirty_rects {
            buf.put_u16(r.x);
            buf.put_u16(r.y);
            buf.put_u16(r.width);
            buf.put_u16(r.height);
        }
        buf.put_slice(&self.bitstream);
        Ok(buf.freeze())
    }

    pub fn decode(mut data: Bytes) -> Result<Self> {
        if data.len() < Self::FIXED_META_LEN {
            return Err(ProtocolError::BufferTooShort {
                expected: Self::FIXED_META_LEN,
                actual: data.len(),
            });
        }
        let codec = VideoCodec::try_from(data.get_u8())?;
        let chroma = ChromaFormat::try_from(data.get_u8())?;
        let width = data.get_u16();
        let height = data.get_u16();
        let ltr_mark_id = data.get_u16();
        let ltr_ref_id = data.get_u16();
        let host_latency_us = data.get_u32();
        let rect_cnt = data.get_u8() as usize;
        let need = rect_cnt * 8;
        if data.len() < need {
            return Err(ProtocolError::BufferTooShort {
                expected: Self::FIXED_META_LEN + need,
                actual: Self::FIXED_META_LEN + data.len(),
            });
        }
        let mut dirty_rects = Vec::with_capacity(rect_cnt);
        for _ in 0..rect_cnt {
            dirty_rects.push(DirtyRect {
                x: data.get_u16(),
                y: data.get_u16(),
                width: data.get_u16(),
                height: data.get_u16(),
            });
        }
        Ok(Self {
            codec,
            chroma,
            width,
            height,
            ltr_mark_id,
            ltr_ref_id,
            host_latency_us,
            dirty_rects,
            bitstream: data,
        })
    }
}

/// High-priority P0 interactive input events (ultra-compact binary encoding).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecialAction {
    CtrlAltDel = 1,
    LockScreen = 2,
    SwitchDisplay = 3,
}

impl TryFrom<u8> for SpecialAction {
    type Error = ProtocolError;
    fn try_from(v: u8) -> Result<Self> {
        match v {
            1 => Ok(Self::CtrlAltDel),
            2 => Ok(Self::LockScreen),
            3 => Ok(Self::SwitchDisplay),
            _ => Err(ProtocolError::InvalidField("special_action")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    /// Relative mouse delta (coalescable) - 5 bytes on wire.
    MouseMoveRel { dx: i16, dy: i16 },
    /// Normalized absolute coordinates [0..=65535] across target monitor - 6 bytes on wire.
    MouseMoveAbs { display_id: u8, x_norm: u16, y_norm: u16 },
    /// Mouse button press/release (1=Left, 2=Right, 3=Middle, 4=Back, 5=Forward).
    MouseButton { button: u8, pressed: bool },
    /// High-precision smooth or stepped scroll wheel (Mac trackpad <-> Windows wheel).
    MouseWheel { dx: i16, dy: i16, smooth: bool },
    /// Physical USB HID / OS-neutral scancode + modifier bitmask.
    Key { scancode: u32, pressed: bool, modifiers: u8 },
    /// Privileged system actions (e.g., Ctrl+Alt+Del on Windows Winlogon).
    Special { action: SpecialAction, arg: u8 },
}

impl InputEvent {
    pub fn encode(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(8);
        match *self {
            Self::MouseMoveRel { dx, dy } => {
                buf.put_u8(1);
                buf.put_i16(dx);
                buf.put_i16(dy);
            }
            Self::MouseMoveAbs {
                display_id,
                x_norm,
                y_norm,
            } => {
                buf.put_u8(2);
                buf.put_u8(display_id);
                buf.put_u16(x_norm);
                buf.put_u16(y_norm);
            }
            Self::MouseButton { button, pressed } => {
                buf.put_u8(3);
                buf.put_u8(button);
                buf.put_u8(u8::from(pressed));
            }
            Self::MouseWheel { dx, dy, smooth } => {
                buf.put_u8(4);
                buf.put_i16(dx);
                buf.put_i16(dy);
                buf.put_u8(u8::from(smooth));
            }
            Self::Key {
                scancode,
                pressed,
                modifiers,
            } => {
                buf.put_u8(5);
                buf.put_u32(scancode);
                buf.put_u8(u8::from(pressed));
                buf.put_u8(modifiers);
            }
            Self::Special { action, arg } => {
                buf.put_u8(6);
                buf.put_u8(action as u8);
                buf.put_u8(arg);
            }
        }
        buf.freeze()
    }

    pub fn decode(mut data: &[u8]) -> Result<Self> {
        if data.is_empty() {
            return Err(ProtocolError::BufferTooShort {
                expected: 1,
                actual: 0,
            });
        }
        let kind = data.get_u8();
        match kind {
            1 => {
                ensure_len(data, 4)?;
                Ok(Self::MouseMoveRel {
                    dx: data.get_i16(),
                    dy: data.get_i16(),
                })
            }
            2 => {
                ensure_len(data, 5)?;
                Ok(Self::MouseMoveAbs {
                    display_id: data.get_u8(),
                    x_norm: data.get_u16(),
                    y_norm: data.get_u16(),
                })
            }
            3 => {
                ensure_len(data, 2)?;
                Ok(Self::MouseButton {
                    button: data.get_u8(),
                    pressed: data.get_u8() != 0,
                })
            }
            4 => {
                ensure_len(data, 5)?;
                Ok(Self::MouseWheel {
                    dx: data.get_i16(),
                    dy: data.get_i16(),
                    smooth: data.get_u8() != 0,
                })
            }
            5 => {
                ensure_len(data, 6)?;
                Ok(Self::Key {
                    scancode: data.get_u32(),
                    pressed: data.get_u8() != 0,
                    modifiers: data.get_u8(),
                })
            }
            6 => {
                ensure_len(data, 2)?;
                Ok(Self::Special {
                    action: SpecialAction::try_from(data.get_u8())?,
                    arg: data.get_u8(),
                })
            }
            _ => Err(ProtocolError::InvalidField("input_event_kind")),
        }
    }
}

/// Hardware cursor image payload (deduplicated via 8-byte BLAKE3 hash + Zstd compressed RGBA).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorImage {
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub rgba_zstd: Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorUpdate {
    pub hash: u64,
    pub visible: bool,
    /// `None` when switching to a previously cached cursor shape (only 9 bytes on wire!).
    pub image: Option<CursorImage>,
}

impl CursorUpdate {
    pub fn from_rgba(
        width: u16,
        height: u16,
        hotspot_x: u16,
        hotspot_y: u16,
        rgba: &[u8],
    ) -> Result<Self> {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&width.to_be_bytes());
        hasher.update(&height.to_be_bytes());
        hasher.update(&hotspot_x.to_be_bytes());
        hasher.update(&hotspot_y.to_be_bytes());
        hasher.update(rgba);
        let h = hasher.finalize();
        let hash = u64::from_be_bytes(h.as_bytes()[0..8].try_into().unwrap());
        let compressed = lz4_flex::compress_prepend_size(rgba);
        Ok(Self {
            hash,
            visible: true,
            image: Some(CursorImage {
                width,
                height,
                hotspot_x,
                hotspot_y,
                rgba_zstd: Bytes::from(compressed),
            }),
        })
    }

    pub fn cached(hash: u64, visible: bool) -> Self {
        Self {
            hash,
            visible,
            image: None,
        }
    }

    pub fn decompress_rgba(&self) -> Result<Option<Vec<u8>>> {
        let Some(img) = &self.image else {
            return Ok(None);
        };
        let raw = lz4_flex::decompress_size_prepended(&img.rgba_zstd)
            .map_err(|e| ProtocolError::Compression(e.to_string()))?;
        Ok(Some(raw))
    }

    pub fn encode(&self) -> Bytes {
        let extra = self.image.as_ref().map_or(0, |i| 8 + i.rgba_zstd.len());
        let mut buf = BytesMut::with_capacity(10 + extra);
        buf.put_u64(self.hash);
        let flags = (u8::from(self.visible)) | (u8::from(self.image.is_some()) << 1);
        buf.put_u8(flags);
        if let Some(img) = &self.image {
            buf.put_u16(img.width);
            buf.put_u16(img.height);
            buf.put_u16(img.hotspot_x);
            buf.put_u16(img.hotspot_y);
            buf.put_slice(&img.rgba_zstd);
        }
        buf.freeze()
    }

    pub fn decode(mut data: Bytes) -> Result<Self> {
        if data.len() < 9 {
            return Err(ProtocolError::BufferTooShort {
                expected: 9,
                actual: data.len(),
            });
        }
        let hash = data.get_u64();
        let flags = data.get_u8();
        let visible = (flags & 1) != 0;
        let has_img = (flags & 2) != 0;
        let image = if has_img {
            if data.len() < 8 {
                return Err(ProtocolError::BufferTooShort {
                    expected: 17,
                    actual: 9 + data.len(),
                });
            }
            let width = data.get_u16();
            let height = data.get_u16();
            let hotspot_x = data.get_u16();
            let hotspot_y = data.get_u16();
            Some(CursorImage {
                width,
                height,
                hotspot_x,
                hotspot_y,
                rgba_zstd: data,
            })
        } else {
            None
        };
        Ok(Self {
            hash,
            visible,
            image,
        })
    }
}

/// Selective NACK requesting missing fragment indices of a video frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NackPacket {
    pub frame_id: u32,
    pub missing_indices: Vec<u16>,
}

impl NackPacket {
    pub fn encode(&self) -> Bytes {
        let count = self.missing_indices.len().min(u16::MAX as usize);
        let mut buf = BytesMut::with_capacity(6 + count * 2);
        buf.put_u32(self.frame_id);
        buf.put_u16(count as u16);
        for &idx in self.missing_indices.iter().take(count) {
            buf.put_u16(idx);
        }
        buf.freeze()
    }

    pub fn decode(mut data: &[u8]) -> Result<Self> {
        ensure_len(data, 6)?;
        let frame_id = data.get_u32();
        let count = data.get_u16() as usize;
        ensure_len(data, count * 2)?;
        let mut missing_indices = Vec::with_capacity(count);
        for _ in 0..count {
            missing_indices.push(data.get_u16());
        }
        Ok(Self {
            frame_id,
            missing_indices,
        })
    }
}

/// Periodic receiver-to-sender congestion & LTR acknowledgement report (26 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FeedbackPacket {
    pub rtt_ms: u16,
    /// Queuing delay trend in milliseconds (positive means queue is building up).
    pub delay_gradient_ms: i16,
    /// Packet loss ratio in permille (0..=1000, where 50 = 5.0% loss).
    pub loss_permille: u16,
    /// Receiver-measured goodput in bits per second.
    pub recv_bps: u32,
    /// Latest intact Long-Term Reference frame ID held by the decoder.
    pub acked_ltr_id: u16,
    /// Latest fully reconstructed video frame ID.
    pub acked_frame_id: u32,
    /// Sender's clock (ms, wrapping) when this feedback was sent.
    pub send_ts_ms: u32,
    /// `send_ts_ms` of the latest feedback received from the peer (0 = none yet).
    pub echo_ts_ms: u32,
    /// Time between receiving that feedback and sending this one. The peer computes
    /// `rtt = now - echo_ts_ms - echo_delay_ms` on its own clock, every feedback interval.
    pub echo_delay_ms: u16,
}

impl FeedbackPacket {
    pub const ENCODED_LEN: usize = 26;

    pub fn encode(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(Self::ENCODED_LEN);
        buf.put_u16(self.rtt_ms);
        buf.put_i16(self.delay_gradient_ms);
        buf.put_u16(self.loss_permille);
        buf.put_u32(self.recv_bps);
        buf.put_u16(self.acked_ltr_id);
        buf.put_u32(self.acked_frame_id);
        buf.put_u32(self.send_ts_ms);
        buf.put_u32(self.echo_ts_ms);
        buf.put_u16(self.echo_delay_ms);
        buf.freeze()
    }

    pub fn decode(mut data: &[u8]) -> Result<Self> {
        ensure_len(data, Self::ENCODED_LEN)?;
        Ok(Self {
            rtt_ms: data.get_u16(),
            delay_gradient_ms: data.get_i16(),
            loss_permille: data.get_u16(),
            recv_bps: data.get_u32(),
            acked_ltr_id: data.get_u16(),
            acked_frame_id: data.get_u32(),
            send_ts_ms: data.get_u32(),
            echo_ts_ms: data.get_u32(),
            echo_delay_ms: data.get_u16(),
        })
    }
}

/// Requests either lightweight LTR delta recovery (preferred_ltr_id != 0) or full IDR (0).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyframeReq {
    pub preferred_ltr_id: u16,
}

impl KeyframeReq {
    pub fn encode(&self) -> Bytes {
        Bytes::copy_from_slice(&self.preferred_ltr_id.to_be_bytes())
    }

    pub fn decode(mut data: &[u8]) -> Result<Self> {
        ensure_len(data, 2)?;
        Ok(Self {
            preferred_ltr_id: data.get_u16(),
        })
    }
}

/// 15-second NAT keepalive + RTT probe (9 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeepalivePacket {
    pub timestamp_ms: u64,
    pub is_pong: bool,
}

impl KeepalivePacket {
    pub fn encode(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(9);
        buf.put_u64(self.timestamp_ms);
        buf.put_u8(u8::from(self.is_pong));
        buf.freeze()
    }

    pub fn decode(mut data: &[u8]) -> Result<Self> {
        ensure_len(data, 9)?;
        Ok(Self {
            timestamp_ms: data.get_u64(),
            is_pong: data.get_u8() != 0,
        })
    }
}

/// Zstd-compressed clipboard payload (P2 background priority).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ClipboardKind {
    Utf8Text = 1,
    PngImage = 2,
}

impl TryFrom<u8> for ClipboardKind {
    type Error = ProtocolError;
    fn try_from(v: u8) -> Result<Self> {
        match v {
            1 => Ok(Self::Utf8Text),
            2 => Ok(Self::PngImage),
            _ => Err(ProtocolError::InvalidField("clipboard_kind")),
        }
    }
}

/// Maximum uncompressed clipboard payload accepted by default (2 MiB).
pub const MAX_CLIPBOARD_UNCOMPRESSED_LEN: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardPayload {
    pub kind: ClipboardKind,
    pub uncompressed_len: u32,
    pub zstd_data: Bytes,
}

impl ClipboardPayload {
    pub fn compress(kind: ClipboardKind, raw: &[u8]) -> Result<Self> {
        if raw.len() > MAX_CLIPBOARD_UNCOMPRESSED_LEN {
            return Err(ProtocolError::PayloadTooLarge {
                actual: raw.len(),
                max: MAX_CLIPBOARD_UNCOMPRESSED_LEN,
            });
        }
        let compressed = lz4_flex::compress_prepend_size(raw);
        Ok(Self {
            kind,
            uncompressed_len: raw.len() as u32,
            zstd_data: Bytes::from(compressed),
        })
    }

    pub fn from_utf8_text(text: &str) -> Result<Self> {
        Self::compress(ClipboardKind::Utf8Text, text.as_bytes())
    }

    pub fn decompress(&self) -> Result<Vec<u8>> {
        if self.uncompressed_len as usize > MAX_CLIPBOARD_UNCOMPRESSED_LEN {
            return Err(ProtocolError::PayloadTooLarge {
                actual: self.uncompressed_len as usize,
                max: MAX_CLIPBOARD_UNCOMPRESSED_LEN,
            });
        }
        let raw = lz4_flex::decompress_size_prepended(&self.zstd_data)
            .map_err(|e| ProtocolError::Compression(e.to_string()))?;
        if raw.len() > MAX_CLIPBOARD_UNCOMPRESSED_LEN {
            return Err(ProtocolError::PayloadTooLarge {
                actual: raw.len(),
                max: MAX_CLIPBOARD_UNCOMPRESSED_LEN,
            });
        }
        Ok(raw)
    }

    pub fn decode_utf8_text(&self) -> Result<Option<String>> {
        if self.kind != ClipboardKind::Utf8Text {
            return Ok(None);
        }
        let raw = self.decompress()?;
        String::from_utf8(raw)
            .map(Some)
            .map_err(|_| ProtocolError::InvalidField("clipboard_utf8"))
    }

    pub fn encode(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(5 + self.zstd_data.len());
        buf.put_u8(self.kind as u8);
        buf.put_u32(self.uncompressed_len);
        buf.put_slice(&self.zstd_data);
        buf.freeze()
    }

    pub fn decode(mut data: Bytes) -> Result<Self> {
        if data.len() < 5 {
            return Err(ProtocolError::BufferTooShort {
                expected: 5,
                actual: data.len(),
            });
        }
        let kind = ClipboardKind::try_from(data.get_u8())?;
        let uncompressed_len = data.get_u32();
        Ok(Self {
            kind,
            uncompressed_len,
            zstd_data: data,
        })
    }
}

/// Reliable ACK / selective NACK for chunked `MsgType::Clipboard` transfers.
/// When `missing_indices` is empty, the entire `transfer_id` has been received cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardAckPacket {
    pub transfer_id: u32,
    pub missing_indices: Vec<u16>,
}

impl ClipboardAckPacket {
    pub fn encode(&self) -> Bytes {
        let count = self.missing_indices.len().min(512);
        let mut buf = BytesMut::with_capacity(6 + count * 2);
        buf.put_u32(self.transfer_id);
        buf.put_u16(count as u16);
        for &idx in self.missing_indices.iter().take(count) {
            buf.put_u16(idx);
        }
        buf.freeze()
    }

    pub fn decode(mut data: &[u8]) -> Result<Self> {
        ensure_len(data, 6)?;
        let transfer_id = data.get_u32();
        let count = data.get_u16() as usize;
        ensure_len(data, count * 2)?;
        let mut missing_indices = Vec::with_capacity(count);
        for _ in 0..count {
            missing_indices.push(data.get_u16());
        }
        Ok(Self {
            transfer_id,
            missing_indices,
        })
    }
}

/// Authenticated short-lived HMAC relay token issued by Signaling and verified by Relay.
/// Prevents unauthorized public users from freeloading on your Alibaba Cloud relay bandwidth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelayToken {
    pub session_id: u32,
    pub expiry_unix: u64,
    pub max_bps: u32,
    pub mac: [u8; 16],
}

impl RelayToken {
    pub const WIRE_LEN: usize = 32;

    /// Issues a role-bound relay token (`is_host` is authenticated inside the MAC so an observer
    /// cannot flip the role bit in a sniffed `RelayBindPacket` to claim the opposite peer's slot).
    pub fn issue(
        secret: &[u8; 32],
        session_id: u32,
        expiry_unix: u64,
        max_bps: u32,
        is_host: bool,
    ) -> Self {
        let mac = Self::compute_mac(secret, session_id, expiry_unix, max_bps, is_host);
        Self {
            session_id,
            expiry_unix,
            max_bps,
            mac,
        }
    }

    pub fn verify(&self, secret: &[u8; 32], now_unix: u64, is_host: bool) -> bool {
        if now_unix > self.expiry_unix {
            return false;
        }
        let expected =
            Self::compute_mac(secret, self.session_id, self.expiry_unix, self.max_bps, is_host);
        constant_time_eq(&self.mac, &expected)
    }

    fn compute_mac(
        secret: &[u8; 32],
        session_id: u32,
        expiry_unix: u64,
        max_bps: u32,
        is_host: bool,
    ) -> [u8; 16] {
        let mut h = blake3::Hasher::new_keyed(secret);
        h.update(b"velodesk-relay-token-v2");
        h.update(&session_id.to_be_bytes());
        h.update(&expiry_unix.to_be_bytes());
        h.update(&max_bps.to_be_bytes());
        h.update(&[u8::from(is_host)]);
        let out = h.finalize();
        let mut mac = [0u8; 16];
        mac.copy_from_slice(&out.as_bytes()[..16]);
        mac
    }

    pub fn to_bytes(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..4].copy_from_slice(&self.session_id.to_be_bytes());
        out[4..12].copy_from_slice(&self.expiry_unix.to_be_bytes());
        out[12..16].copy_from_slice(&self.max_bps.to_be_bytes());
        out[16..32].copy_from_slice(&self.mac);
        out
    }

    pub fn from_bytes(data: &[u8]) -> Result<Self> {
        ensure_len(data, Self::WIRE_LEN)?;
        let session_id = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
        let expiry_unix = u64::from_be_bytes(data[4..12].try_into().unwrap());
        let max_bps = u32::from_be_bytes([data[12], data[13], data[14], data[15]]);
        let mut mac = [0u8; 16];
        mac.copy_from_slice(&data[16..32]);
        Ok(Self {
            session_id,
            expiry_unix,
            max_bps,
            mac,
        })
    }
}

/// 37-byte control datagram sent by Viewer/Host to bind a session on the Relay node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelayBindPacket {
    pub is_host: bool,
    pub token: RelayToken,
}

impl RelayBindPacket {
    pub const MAGIC: [u8; 4] = *b"VLRB";
    pub const ACK_MAGIC: [u8; 4] = *b"VLRO";
    pub const WIRE_LEN: usize = 37;

    pub fn encode(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..4].copy_from_slice(&Self::MAGIC);
        out[4] = u8::from(self.is_host);
        out[5..37].copy_from_slice(&self.token.to_bytes());
        out
    }

    pub fn verify(&self, secret: &[u8; 32], now_unix: u64) -> bool {
        self.token.verify(secret, now_unix, self.is_host)
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() != Self::WIRE_LEN || data[0..4] != Self::MAGIC {
            return None;
        }
        let is_host = data[4] != 0;
        let token = RelayToken::from_bytes(&data[5..37]).ok()?;
        Some(Self { is_host, token })
    }
}

/// Authenticated P2P UDP hole-punching packet (28 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PunchPacket {
    pub session_id: u32,
    pub nonce: u64,
    pub mac: [u8; 16],
}

impl PunchPacket {
    pub fn new(punch_key: &[u8; 32], session_id: u32, nonce: u64) -> Self {
        let mac = Self::compute_mac(punch_key, session_id, nonce);
        Self {
            session_id,
            nonce,
            mac,
        }
    }

    pub fn verify(&self, punch_key: &[u8; 32]) -> bool {
        let expected = Self::compute_mac(punch_key, self.session_id, self.nonce);
        constant_time_eq(&self.mac, &expected)
    }

    fn compute_mac(key: &[u8; 32], session_id: u32, nonce: u64) -> [u8; 16] {
        let mut h = blake3::Hasher::new_keyed(key);
        h.update(b"velodesk-punch-v1");
        h.update(&session_id.to_be_bytes());
        h.update(&nonce.to_be_bytes());
        let out = h.finalize();
        let mut mac = [0u8; 16];
        mac.copy_from_slice(&out.as_bytes()[..16]);
        mac
    }

    pub fn encode(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(28);
        buf.put_u32(self.session_id);
        buf.put_u64(self.nonce);
        buf.put_slice(&self.mac);
        buf.freeze()
    }

    pub fn decode(mut data: &[u8]) -> Result<Self> {
        ensure_len(data, 28)?;
        let session_id = data.get_u32();
        let nonce = data.get_u64();
        let mut mac = [0u8; 16];
        data.copy_to_slice(&mut mac);
        Ok(Self {
            session_id,
            nonce,
            mac,
        })
    }
}

// --- Signaling JSON messages (WSS 443 control plane, NOT on UDP media path) ---

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CandidateKind {
    Lan,
    StunReflexive,
    UpnpMapped,
    Relay,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IceCandidate {
    pub kind: CandidateKind,
    pub addr: SocketAddr,
    pub priority: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SignalingMessage {
    /// Host registers or reconnects with its Ed25519 public key.
    Register {
        device_id: Option<DeviceId>,
        public_key_hex: String,
    },
    /// Server responds with challenge nonce to prove Ed25519 private key ownership.
    RegisterChallenge {
        device_id: DeviceId,
        nonce_hex: String,
    },
    /// Host signs the challenge nonce.
    RegisterVerify {
        device_id: DeviceId,
        signature_hex: String,
    },
    RegisterOk {
        device_id: DeviceId,
    },
    /// Viewer requests to connect to a 9-digit target device ID.
    ConnectRequest {
        target_device_id: DeviceId,
        viewer_candidates: Vec<IceCandidate>,
    },
    /// Server forwards connection intent + short-lived relay token + punch key.
    SessionOffer {
        session_id: u32,
        peer_public_key_hex: String,
        peer_candidates: Vec<IceCandidate>,
        punch_key_hex: String,
        relay_addr: SocketAddr,
        relay_token_hex: String,
    },
    /// Host replies with its gathered LAN + STUN IPv4 candidates.
    SessionAnswer {
        session_id: u32,
        host_candidates: Vec<IceCandidate>,
    },
    Error {
        code: u16,
        message: String,
    },
}

fn ensure_len(data: &[u8], expected: usize) -> Result<()> {
    if data.len() < expected {
        Err(ProtocolError::BufferTooShort {
            expected,
            actual: data.len(),
        })
    } else {
        Ok(())
    }
}

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
