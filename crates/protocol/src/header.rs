use bytes::{BufMut, Bytes, BytesMut};

use crate::error::{ProtocolError, Result};

/// Current wire protocol version (checked during handshake).
/// v2 adds cipher-suite negotiation (AES-128-GCM / ChaCha20), Striped SIMD RS-FEC,
/// PMTUD (up to 1440B LAN datagrams), and structured capability negotiation.
/// v3 adds a per-direction transport sequence number assigned at send time: it drives the AEAD
/// nonce and anti-replay window, and lets receivers measure real packet loss (including losses
/// FEC repaired) instead of guessing from NACKs. Feedback carries timestamp echoes for RTT.
pub const PROTOCOL_VERSION: u8 = 3;

/// Fixed 20-byte VeloProto header size.
pub const HEADER_LEN: usize = 20;

/// AEAD authentication tag length (16 bytes for both AES-128-GCM and ChaCha20-Poly1305).
pub const AEAD_TAG_LEN: usize = 16;

/// Conservative WAN/PPPoE/VPN-safe UDP datagram size.
pub const DEFAULT_UDP_PACKET_LEN: usize = 1200;

/// High-efficiency LAN / PMTUD-verified UDP datagram size (~20% fewer packets at 4K@120fps).
pub const LAN_UDP_PACKET_LEN: usize = 1440;

/// Maximum IPv4 non-fragmented Ethernet UDP datagram size (1500 - 20B IP - 8B UDP).
pub const MAX_UDP_PACKET_LEN: usize = 1472;

/// Default conservative plaintext payload per UDP datagram (1164 bytes).
pub const DEFAULT_PLAINTEXT_PAYLOAD_LEN: usize = DEFAULT_UDP_PACKET_LEN - HEADER_LEN - AEAD_TAG_LEN;

/// Maximum plaintext payload per single UDP datagram after 20B header + 16B AEAD tag (1436 bytes).
pub const MAX_PLAINTEXT_PAYLOAD_LEN: usize = MAX_UDP_PACKET_LEN - HEADER_LEN - AEAD_TAG_LEN;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum MsgType {
    // Handshake & zero-plaintext authentication
    HandshakeInit = 0x01,
    HandshakeResp = 0x02,
    AuthChallenge = 0x03,
    AuthProof = 0x04,
    AuthResult = 0x05,

    // Real-time media (P1)
    VideoData = 0x10,
    VideoFec = 0x11,
    AudioOpus = 0x12,

    // Interactive control (P0)
    InputEvent = 0x20,
    CursorUpdate = 0x21,
    DisplayConfig = 0x22,

    // Transport control & congestion feedback (P0)
    Nack = 0x30,
    Feedback = 0x31,
    KeyframeReq = 0x32,
    Keepalive = 0x33,
    MtuProbe = 0x34,

    // Bulk background channels (P2)
    Clipboard = 0x40,
    FileChunk = 0x41,
    ClipboardAck = 0x42,

    // NAT traversal / P2P hole punching
    PunchPing = 0x50,
    PunchPong = 0x51,
}

impl TryFrom<u8> for MsgType {
    type Error = ProtocolError;

    fn try_from(value: u8) -> Result<Self> {
        match value {
            0x01 => Ok(Self::HandshakeInit),
            0x02 => Ok(Self::HandshakeResp),
            0x03 => Ok(Self::AuthChallenge),
            0x04 => Ok(Self::AuthProof),
            0x05 => Ok(Self::AuthResult),
            0x10 => Ok(Self::VideoData),
            0x11 => Ok(Self::VideoFec),
            0x12 => Ok(Self::AudioOpus),
            0x20 => Ok(Self::InputEvent),
            0x21 => Ok(Self::CursorUpdate),
            0x22 => Ok(Self::DisplayConfig),
            0x30 => Ok(Self::Nack),
            0x31 => Ok(Self::Feedback),
            0x32 => Ok(Self::KeyframeReq),
            0x33 => Ok(Self::Keepalive),
            0x34 => Ok(Self::MtuProbe),
            0x40 => Ok(Self::Clipboard),
            0x41 => Ok(Self::FileChunk),
            0x42 => Ok(Self::ClipboardAck),
            0x50 => Ok(Self::PunchPing),
            0x51 => Ok(Self::PunchPong),
            other => Err(ProtocolError::UnknownMsgType(other)),
        }
    }
}

impl MsgType {
    /// Returns true if this message belongs to the highest-priority P0 control channel.
    pub fn is_p0_control(self) -> bool {
        matches!(
            self,
            Self::HandshakeInit
                | Self::HandshakeResp
                | Self::AuthChallenge
                | Self::AuthProof
                | Self::AuthResult
                | Self::InputEvent
                | Self::CursorUpdate
                | Self::DisplayConfig
                | Self::Nack
                | Self::Feedback
                | Self::KeyframeReq
                | Self::Keepalive
                | Self::MtuProbe
                | Self::ClipboardAck
                | Self::PunchPing
                | Self::PunchPong
        )
    }

    /// Returns true if this message is real-time media (P1).
    pub fn is_p1_media(self) -> bool {
        matches!(self, Self::VideoData | Self::VideoFec | Self::AudioOpus)
    }
}

/// Compact 8-bit header flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PacketFlags(pub u8);

impl PacketFlags {
    pub const NONE: Self = Self(0);
    pub const ENCRYPTED: u8 = 1 << 0;
    pub const KEYFRAME: u8 = 1 << 1;
    pub const REFINEMENT: u8 = 1 << 2;
    pub const LTR_MARK: u8 = 1 << 3;
    pub const COMPRESSED: u8 = 1 << 4;
    pub const SLICE_MODE: u8 = 1 << 5;
    /// LTR refresh: a P-frame predicted only from a Long Term Reference the receiver confirmed,
    /// so a receiver that lost frames can resume decoding here without an IDR.
    pub const LTR_RECOVERY: u8 = 1 << 6;
    /// Video pixels in this frame are full-range (0..255 / 0..1023) rather than studio/video range.
    pub const FULL_RANGE: u8 = 1 << 7;

    pub fn with(self, flag: u8) -> Self {
        Self(self.0 | flag)
    }

    pub fn without(self, flag: u8) -> Self {
        Self(self.0 & !flag)
    }

    pub fn has(self, flag: u8) -> bool {
        (self.0 & flag) != 0
    }

    pub fn is_encrypted(self) -> bool {
        self.has(Self::ENCRYPTED)
    }

    pub fn is_keyframe(self) -> bool {
        self.has(Self::KEYFRAME)
    }

    pub fn is_refinement(self) -> bool {
        self.has(Self::REFINEMENT)
    }

    pub fn is_ltr_mark(self) -> bool {
        self.has(Self::LTR_MARK)
    }

    pub fn is_compressed(self) -> bool {
        self.has(Self::COMPRESSED)
    }

    pub fn is_slice_mode(self) -> bool {
        self.has(Self::SLICE_MODE)
    }

    pub fn is_ltr_recovery(self) -> bool {
        self.has(Self::LTR_RECOVERY)
    }

    pub fn is_full_range(self) -> bool {
        self.has(Self::FULL_RANGE)
    }
}

/// 20-byte fixed big-endian wire header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketHeader {
    pub msg_type: MsgType,
    pub flags: PacketFlags,
    pub session_id: u32,
    /// Per-direction transport sequence (low 32 bits), assigned by `SessionCrypto` when sealing.
    /// Every datagram, retransmissions included, gets a fresh one.
    pub seq: u32,
    pub frame_id: u32,
    pub frag_idx: u16,
    pub frag_cnt: u16,
    pub time_delta_ms: u16,
}

impl PacketHeader {
    pub fn new(
        msg_type: MsgType,
        flags: PacketFlags,
        session_id: u32,
        frame_id: u32,
        frag_idx: u16,
        frag_cnt: u16,
        time_delta_ms: u16,
    ) -> Self {
        Self {
            msg_type,
            flags,
            session_id,
            seq: 0,
            frame_id,
            frag_idx,
            frag_cnt,
            time_delta_ms,
        }
    }

    pub fn to_bytes(&self) -> [u8; HEADER_LEN] {
        let mut out = [0u8; HEADER_LEN];
        out[0] = self.msg_type as u8;
        out[1] = self.flags.0;
        out[2..6].copy_from_slice(&self.session_id.to_be_bytes());
        out[6..10].copy_from_slice(&self.seq.to_be_bytes());
        out[10..14].copy_from_slice(&self.frame_id.to_be_bytes());
        out[14..16].copy_from_slice(&self.frag_idx.to_be_bytes());
        out[16..18].copy_from_slice(&self.frag_cnt.to_be_bytes());
        out[18..20].copy_from_slice(&self.time_delta_ms.to_be_bytes());
        out
    }

    pub fn decode(buf: &[u8]) -> Result<Self> {
        if buf.len() < HEADER_LEN {
            return Err(ProtocolError::BufferTooShort {
                expected: HEADER_LEN,
                actual: buf.len(),
            });
        }
        let msg_type = MsgType::try_from(buf[0])?;
        let flags = PacketFlags(buf[1]);
        let session_id = u32::from_be_bytes([buf[2], buf[3], buf[4], buf[5]]);
        let seq = u32::from_be_bytes([buf[6], buf[7], buf[8], buf[9]]);
        let frame_id = u32::from_be_bytes([buf[10], buf[11], buf[12], buf[13]]);
        let frag_idx = u16::from_be_bytes([buf[14], buf[15]]);
        let frag_cnt = u16::from_be_bytes([buf[16], buf[17]]);
        let time_delta_ms = u16::from_be_bytes([buf[18], buf[19]]);
        Ok(Self {
            msg_type,
            flags,
            session_id,
            seq,
            frame_id,
            frag_idx,
            frag_cnt,
            time_delta_ms,
        })
    }
}

/// Decoded logical packet (header + plaintext payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WirePacket {
    pub header: PacketHeader,
    pub payload: Bytes,
}

impl WirePacket {
    pub fn new(header: PacketHeader, payload: impl Into<Bytes>) -> Self {
        Self {
            header,
            payload: payload.into(),
        }
    }

    /// Encodes an unencrypted packet (used for handshake & P2P punch packets).
    pub fn encode_plain(&self) -> Result<Bytes> {
        if self.payload.len() > MAX_UDP_PACKET_LEN - HEADER_LEN {
            return Err(ProtocolError::PayloadTooLarge {
                actual: self.payload.len(),
                max: MAX_UDP_PACKET_LEN - HEADER_LEN,
            });
        }
        let mut header = self.header;
        header.flags = header.flags.without(PacketFlags::ENCRYPTED);
        let mut buf = BytesMut::with_capacity(HEADER_LEN + self.payload.len());
        buf.put_slice(&header.to_bytes());
        buf.put_slice(&self.payload);
        Ok(buf.freeze())
    }

    /// Decodes an unencrypted packet.
    pub fn decode_plain(raw: &[u8]) -> Result<Self> {
        let header = PacketHeader::decode(raw)?;
        if header.flags.is_encrypted() {
            return Err(ProtocolError::Crypto("expected plaintext packet, got encrypted"));
        }
        Ok(Self {
            header,
            payload: Bytes::copy_from_slice(&raw[HEADER_LEN..]),
        })
    }
}
