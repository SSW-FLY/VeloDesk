use std::collections::{HashMap, VecDeque};

use bytes::{Bytes, BytesMut};
use reed_solomon_erasure::galois_8::ReedSolomon;

use crate::error::{ProtocolError, Result};
use crate::header::{MsgType, PacketFlags, PacketHeader, WirePacket, MAX_PLAINTEXT_PAYLOAD_LEN};

/// Maximum payload bytes per FEC shard (leaves headroom under MAX_PLAINTEXT_PAYLOAD_LEN = 1168B).
pub const MAX_SHARD_LEN: usize = MAX_PLAINTEXT_PAYLOAD_LEN;

/// GF(2^8) Reed-Solomon supports at most 255 total shards (data + parity) per single RS block.
pub const MAX_TOTAL_RS_SHARDS: usize = 255;
pub const MAX_RS_DATA_SHARDS: usize = 200;
/// Maximum data shards supported for giant 4K/8K high-entropy IDR keyframes (~4.7 MB per frame).
pub const MAX_DATA_SHARDS: usize = 4096;

/// Adaptive FEC policy driven by real-time loss rate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AdaptiveFecPolicy {
    pub max_parity_ratio: f32,
}

impl Default for AdaptiveFecPolicy {
    fn default() -> Self {
        Self {
            max_parity_ratio: 0.30,
        }
    }
}

impl AdaptiveFecPolicy {
    /// Computes zero-waste parity ratio from measured packet loss permille (0..=1000).
    /// - 0% loss       -> 0% FEC (zero bandwidth overhead on clean networks)
    /// - 0.5% - 3%     -> 10% FEC
    /// - 3% - 8%       -> 20% FEC
    /// - > 8%          -> 30% FEC (clamped to `max_parity_ratio`)
    pub fn ratio_for_loss_permille(&self, loss_permille: u16) -> f32 {
        let ratio: f32 = if loss_permille == 0 {
            0.0
        } else if loss_permille <= 30 {
            0.10
        } else if loss_permille <= 80 {
            0.20
        } else {
            0.30
        };
        ratio.min(self.max_parity_ratio)
    }

    pub fn parity_count(&self, data_shards: usize, fec_ratio: f32) -> usize {
        if fec_ratio <= 0.0 || data_shards == 0 || data_shards >= MAX_TOTAL_RS_SHARDS {
            return 0;
        }
        let desired = ((data_shards as f32) * fec_ratio).ceil() as usize;
        let max_allowed = MAX_TOTAL_RS_SHARDS - data_shards;
        desired.clamp(1, max_allowed)
    }
}

/// Fragments a video frame into MTU-safe `VideoData` + optional adaptive `VideoFec` packets.
pub fn fragment_frame(
    session_id: u32,
    frame_id: u32,
    frame_flags: PacketFlags,
    time_delta_ms: u16,
    frame_bytes: &[u8],
    fec_ratio: f32,
) -> Result<Vec<WirePacket>> {
    if frame_bytes.is_empty() {
        return Err(ProtocolError::InvalidField("empty video frame"));
    }
    if frame_bytes.len() > u32::MAX as usize - 4 {
        return Err(ProtocolError::PayloadTooLarge {
            actual: frame_bytes.len(),
            max: u32::MAX as usize - 4,
        });
    }

    // Prefix 4-byte original length so Reed-Solomon padding is stripped exact-to-the-byte.
    let total_len = 4 + frame_bytes.len();
    let data_shards = total_len.div_ceil(MAX_SHARD_LEN);
    if data_shards > MAX_DATA_SHARDS {
        return Err(ProtocolError::PayloadTooLarge {
            actual: frame_bytes.len(),
            max: MAX_DATA_SHARDS * MAX_SHARD_LEN - 4,
        });
    }

    // Compact shard size for small frames so we never pad a 200B frame to 1168B.
    let shard_len = if data_shards == 1 {
        total_len
    } else {
        total_len.div_ceil(data_shards)
    };

    let policy = AdaptiveFecPolicy::default();
    // Apply single-block GF(2^8) RS-FEC for frames <= 200 shards (~233 KB);
    // giant 4K/8K IDR frames (> 200 shards) stream cleanly and rely on 200ms selective NACK.
    let parity_shards = if data_shards <= MAX_RS_DATA_SHARDS {
        policy.parity_count(data_shards, fec_ratio)
    } else {
        0
    };

    let mut shards: Vec<Vec<u8>> = Vec::with_capacity(data_shards + parity_shards);
    let mut padded = Vec::with_capacity(data_shards * shard_len);
    padded.extend_from_slice(&(frame_bytes.len() as u32).to_be_bytes());
    padded.extend_from_slice(frame_bytes);
    padded.resize(data_shards * shard_len, 0u8);

    for chunk in padded.chunks_exact(shard_len) {
        shards.push(chunk.to_vec());
    }

    if parity_shards > 0 {
        for _ in 0..parity_shards {
            shards.push(vec![0u8; shard_len]);
        }
        let rs = ReedSolomon::new(data_shards, parity_shards)
            .map_err(|e| ProtocolError::Fec(e.to_string()))?;
        rs.encode(&mut shards)
            .map_err(|e| ProtocolError::Fec(e.to_string()))?;
    }

    let mut packets = Vec::with_capacity(data_shards + parity_shards);
    for (idx, shard) in shards.into_iter().enumerate() {
        let msg_type = if idx < data_shards {
            MsgType::VideoData
        } else {
            MsgType::VideoFec
        };
        let header = PacketHeader::new(
            msg_type,
            frame_flags,
            session_id,
            frame_id,
            idx as u16,
            data_shards as u16,
            time_delta_ms,
        );
        packets.push(WirePacket::new(header, Bytes::from(shard)));
    }
    Ok(packets)
}

/// Completed video frame emitted by `FrameReassembler`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReassembledFrame {
    pub frame_id: u32,
    pub flags: PacketFlags,
    pub time_delta_ms: u16,
    pub data: Bytes,
    pub recovered_via_fec: bool,
}

struct InFlightFrame {
    flags: PacketFlags,
    time_delta_ms: u16,
    data_shards: usize,
    shard_len: usize,
    received_data: usize,
    received_parity: usize,
    max_parity_idx: usize,
    shards: HashMap<usize, Vec<u8>>,
    first_seen_ms: u64,
    completed: bool,
}

/// Zero-buffer receiver-side frame reassembler with instant Reed-Solomon FEC recovery.
pub struct FrameReassembler {
    max_wait_ms: u64,
    frames: HashMap<u32, InFlightFrame>,
    order: VecDeque<u32>,
    last_completed_frame: Option<u32>,
}

impl FrameReassembler {
    pub fn new(max_wait_ms: u64) -> Self {
        Self {
            max_wait_ms,
            frames: HashMap::new(),
            order: VecDeque::new(),
            last_completed_frame: None,
        }
    }

    pub fn set_max_wait_ms(&mut self, max_wait_ms: u64) {
        self.max_wait_ms = max_wait_ms.max(40);
    }

    /// Inserts an incoming `VideoData` or `VideoFec` packet.
    /// Returns `Ok(Some(ReassembledFrame))` immediately once enough shards arrive (0ms buffering).
    pub fn push(&mut self, packet: &WirePacket, now_ms: u64) -> Result<Option<ReassembledFrame>> {
        let h = packet.header;
        if !matches!(h.msg_type, MsgType::VideoData | MsgType::VideoFec) {
            return Err(ProtocolError::InvalidField("expected VideoData or VideoFec"));
        }
        let data_shards = h.frag_cnt as usize;
        let idx = h.frag_idx as usize;
        if data_shards == 0 || data_shards > MAX_DATA_SHARDS {
            return Err(ProtocolError::InvalidField("invalid shard count"));
        }
        if h.msg_type == MsgType::VideoData && idx >= data_shards {
            return Err(ProtocolError::InvalidField("VideoData frag_idx >= frag_cnt"));
        }
        if h.msg_type == MsgType::VideoFec
            && (idx < data_shards || idx >= MAX_TOTAL_RS_SHARDS || data_shards > MAX_RS_DATA_SHARDS)
        {
            return Err(ProtocolError::InvalidField("invalid VideoFec frag_idx"));
        }

        // Ignore stale frames older than already-delivered frame.
        if let Some(last) = self.last_completed_frame {
            if h.frame_id <= last {
                return Ok(None);
            }
        }

        let entry = self.frames.entry(h.frame_id).or_insert_with(|| {
            self.order.push_back(h.frame_id);
            InFlightFrame {
                flags: h.flags,
                time_delta_ms: h.time_delta_ms,
                data_shards,
                shard_len: packet.payload.len(),
                received_data: 0,
                received_parity: 0,
                max_parity_idx: data_shards,
                shards: HashMap::with_capacity(data_shards),
                first_seen_ms: now_ms,
                completed: false,
            }
        });

        if entry.completed {
            return Ok(None);
        }
        if entry.data_shards != data_shards || entry.shard_len != packet.payload.len() {
            return Err(ProtocolError::Fec("inconsistent shard geometry within frame".into()));
        }

        if let std::collections::hash_map::Entry::Vacant(slot) = entry.shards.entry(idx) {
            slot.insert(packet.payload.to_vec());
            if idx < data_shards {
                entry.received_data += 1;
            } else {
                entry.received_parity += 1;
                if idx + 1 > entry.max_parity_idx {
                    entry.max_parity_idx = idx + 1;
                }
            }
        }

        // Fast path: all data shards arrived -> zero Reed-Solomon overhead!
        if entry.received_data == data_shards {
            let data = extract_frame_bytes(&entry.shards, data_shards, entry.shard_len)?;
            let result = ReassembledFrame {
                frame_id: h.frame_id,
                flags: entry.flags,
                time_delta_ms: entry.time_delta_ms,
                data,
                recovered_via_fec: false,
            };
            entry.completed = true;
            self.advance_completed(h.frame_id);
            return Ok(Some(result));
        }

        // FEC recovery path: any K of (K + M) shards arrived -> instant recovery!
        if entry.received_data + entry.received_parity >= data_shards {
            let total_shards = entry.max_parity_idx;
            let parity_shards = total_shards - data_shards;
            let rs = ReedSolomon::new(data_shards, parity_shards)
                .map_err(|e| ProtocolError::Fec(e.to_string()))?;

            let mut rs_shards: Vec<Option<Vec<u8>>> = Vec::with_capacity(total_shards);
            for i in 0..total_shards {
                rs_shards.push(entry.shards.get(&i).cloned());
            }
            rs.reconstruct_data(&mut rs_shards)
                .map_err(|e| ProtocolError::Fec(e.to_string()))?;

            let mut recovered_map = HashMap::with_capacity(data_shards);
            for (i, shard) in rs_shards.into_iter().take(data_shards).enumerate() {
                let s = shard.ok_or_else(|| ProtocolError::Fec("missing data shard after RS".into()))?;
                recovered_map.insert(i, s);
            }
            let data = extract_frame_bytes(&recovered_map, data_shards, entry.shard_len)?;
            let result = ReassembledFrame {
                frame_id: h.frame_id,
                flags: entry.flags,
                time_delta_ms: entry.time_delta_ms,
                data,
                recovered_via_fec: true,
            };
            entry.completed = true;
            self.advance_completed(h.frame_id);
            return Ok(Some(result));
        }

        Ok(None)
    }

    /// Returns missing data shard indices for frames that have gaps (for selective NACK).
    pub fn missing_shards(&self, frame_id: u32) -> Vec<u16> {
        let Some(f) = self.frames.get(&frame_id) else {
            return Vec::new();
        };
        if f.completed {
            return Vec::new();
        }
        let mut missing = Vec::new();
        for i in 0..f.data_shards {
            if !f.shards.contains_key(&i) {
                missing.push(i as u16);
            }
        }
        missing
    }

    /// Evicts incomplete frames that exceeded `max_wait_ms` (zero head-of-line blocking!).
    /// Returns the list of dropped frame IDs so the transport can trigger LTR / IDR recovery.
    pub fn expire_stale(&mut self, now_ms: u64) -> Vec<u32> {
        let mut dropped = Vec::new();
        while let Some(&front_id) = self.order.front() {
            let should_drop = match self.frames.get(&front_id) {
                None => true,
                Some(f) if f.completed => true,
                Some(f) => now_ms.saturating_sub(f.first_seen_ms) >= self.max_wait_ms,
            };
            if should_drop {
                self.order.pop_front();
                if let Some(f) = self.frames.remove(&front_id) {
                    if !f.completed {
                        dropped.push(front_id);
                    }
                }
            } else {
                break;
            }
        }
        dropped
    }

    pub fn in_flight_frame_ids(&self) -> Vec<u32> {
        self.order
            .iter()
            .copied()
            .filter(|id| self.frames.get(id).is_some_and(|f| !f.completed))
            .collect()
    }

    fn advance_completed(&mut self, frame_id: u32) {
        self.last_completed_frame = Some(frame_id);
        // Drop older incomplete frames so we never block new frames behind old lost ones.
        while let Some(&front) = self.order.front() {
            if front <= frame_id {
                self.order.pop_front();
                self.frames.remove(&front);
            } else {
                break;
            }
        }
    }
}

fn extract_frame_bytes(
    shards: &HashMap<usize, Vec<u8>>,
    data_shards: usize,
    shard_len: usize,
) -> Result<Bytes> {
    let mut joined = BytesMut::with_capacity(data_shards * shard_len);
    for i in 0..data_shards {
        let s = shards
            .get(&i)
            .ok_or_else(|| ProtocolError::Fec("missing shard during assembly".into()))?;
        joined.extend_from_slice(s);
    }
    if joined.len() < 4 {
        return Err(ProtocolError::Fec("reassembled payload shorter than length prefix".into()));
    }
    let orig_len = u32::from_be_bytes([joined[0], joined[1], joined[2], joined[3]]) as usize;
    if 4 + orig_len > joined.len() {
        return Err(ProtocolError::Fec(format!(
            "corrupt length prefix: {orig_len} > {}",
            joined.len() - 4
        )));
    }
    let mut frozen = joined.freeze();
    Ok(frozen.split_off(4).slice(..orig_len))
}
