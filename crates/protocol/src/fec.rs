use std::collections::HashMap;

use bytes::{Bytes, BytesMut};
use reed_solomon_simd::{ReedSolomonDecoder, ReedSolomonEncoder};

use crate::error::{ProtocolError, Result};
use crate::header::{
    MsgType, PacketFlags, PacketHeader, WirePacket, DEFAULT_PLAINTEXT_PAYLOAD_LEN,
    MAX_PLAINTEXT_PAYLOAD_LEN,
};

/// Default conservative shard payload size (1164B -> 1200B encrypted UDP packet).
pub const DEFAULT_SHARD_LEN: usize = DEFAULT_PLAINTEXT_PAYLOAD_LEN;

/// Maximum shard payload size when PMTUD confirms 1440B+ path MTU.
pub const MAX_SHARD_LEN: usize = MAX_PLAINTEXT_PAYLOAD_LEN;

/// Fixed data shards per Striped SIMD Reed-Solomon block.
/// Splitting 4K/5K IDR keyframes into 64-shard stripes gives full FEC protection up to ~5.8 MB/frame
/// while keeping SIMD encode/decode latency under 0.1ms per stripe.
pub const STRIPE_DATA_SHARDS: usize = 64;

/// Maximum parity shards per stripe (5 bits in `VideoFec.frag_idx`: 1..=32, up to 50% redundancy).
pub const MAX_STRIPE_PARITY: usize = 32;

/// Maximum stripes per single video frame (6 bits in `VideoFec.frag_idx`: 0..64).
pub const MAX_STRIPES: usize = 64;

/// Maximum data shards supported for giant 4K/8K high-entropy IDR keyframes (4096 shards, ~4.7-5.8 MB).
pub const MAX_DATA_SHARDS: usize = STRIPE_DATA_SHARDS * MAX_STRIPES;

/// Encodes `(stripe_idx, parity_idx, parity_cnt)` into `VideoFec`'s 16-bit `frag_idx` with 0 header bloat.
/// Bit layout: `[stripe_idx: 6b (0..64)][parity_cnt - 1: 5b (0..32)][parity_idx: 5b (0..32)]`.
#[inline]
pub fn encode_fec_frag_idx(stripe_idx: usize, parity_idx: usize, parity_cnt: usize) -> u16 {
    debug_assert!(stripe_idx < MAX_STRIPES);
    debug_assert!(parity_cnt > 0 && parity_cnt <= MAX_STRIPE_PARITY);
    debug_assert!(parity_idx < parity_cnt);
    ((stripe_idx as u16) << 10)
        | ((((parity_cnt - 1) as u16) & 0x1F) << 5)
        | ((parity_idx as u16) & 0x1F)
}

/// Decodes `VideoFec`'s 16-bit `frag_idx` back into `(stripe_idx, parity_idx, parity_cnt)`.
#[inline]
pub fn decode_fec_frag_idx(frag_idx: u16) -> (usize, usize, usize) {
    let stripe_idx = (frag_idx >> 10) as usize;
    let parity_cnt = (((frag_idx >> 5) & 0x1F) as usize) + 1;
    let parity_idx = (frag_idx & 0x1F) as usize;
    (stripe_idx, parity_idx, parity_cnt)
}

/// Adaptive FEC policy driven by real-time loss rate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AdaptiveFecPolicy {
    pub max_parity_ratio: f32,
}

impl Default for AdaptiveFecPolicy {
    fn default() -> Self {
        Self {
            max_parity_ratio: 0.35,
        }
    }
}

impl AdaptiveFecPolicy {
    /// Computes zero-waste parity ratio from measured packet loss permille (0..=1000).
    /// - 0% loss       -> 0% FEC (zero bandwidth overhead on clean links)
    /// - 0.1% - 3%     -> 10% FEC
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

    pub fn parity_count(&self, stripe_data_shards: usize, fec_ratio: f32) -> usize {
        if fec_ratio <= 0.0 || stripe_data_shards == 0 {
            return 0;
        }
        let desired = ((stripe_data_shards as f32) * fec_ratio).ceil() as usize;
        desired.clamp(1, MAX_STRIPE_PARITY)
    }
}

/// Fragments a video frame using conservative 1200B MTU (`DEFAULT_SHARD_LEN = 1164B`).
pub fn fragment_frame(
    session_id: u32,
    frame_id: u32,
    frame_flags: PacketFlags,
    time_delta_ms: u16,
    frame_bytes: &[u8],
    fec_ratio: f32,
) -> Result<Vec<WirePacket>> {
    fragment_frame_with_mtu(
        session_id,
        frame_id,
        frame_flags,
        time_delta_ms,
        frame_bytes,
        fec_ratio,
        DEFAULT_SHARD_LEN,
    )
}

/// Fragments a video frame into MTU-safe `VideoData` + Striped SIMD `VideoFec` packets.
/// Unlike legacy single-block GF(2^8) RS, Striped FEC protects arbitrarily large 4K/5K IDR frames
/// (up to 4096 shards / ~5.8 MB) with AVX2/NEON-accelerated O(n log n) Leopard-RS.
pub fn fragment_frame_with_mtu(
    session_id: u32,
    frame_id: u32,
    frame_flags: PacketFlags,
    time_delta_ms: u16,
    frame_bytes: &[u8],
    fec_ratio: f32,
    max_shard_len: usize,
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

    // Even max shard length guarantees Leopard-RS even-byte shard alignment without overflowing MTU.
    let eff_max_shard = max_shard_len.clamp(64, MAX_SHARD_LEN) & !1;
    let total_len = 4 + frame_bytes.len();
    let data_shards = total_len.div_ceil(eff_max_shard);
    if data_shards > MAX_DATA_SHARDS {
        return Err(ProtocolError::PayloadTooLarge {
            actual: frame_bytes.len(),
            max: MAX_DATA_SHARDS * eff_max_shard - 4,
        });
    }

    let policy = AdaptiveFecPolicy::default();
    let fec_enabled = fec_ratio > 0.0;

    let mut shard_len = if data_shards == 1 {
        total_len
    } else {
        total_len.div_ceil(data_shards)
    };
    if fec_enabled {
        shard_len = shard_len.max(2);
        if (shard_len & 1) != 0 {
            shard_len += 1;
        }
    }

    // Build contiguous length-prefixed frame once, then zero-copy slice `Bytes` for every data shard!
    let mut framed = BytesMut::with_capacity(data_shards * shard_len);
    framed.extend_from_slice(&(frame_bytes.len() as u32).to_be_bytes());
    framed.extend_from_slice(frame_bytes);
    framed.resize(data_shards * shard_len, 0u8);
    let framed_bytes = framed.freeze();

    let num_stripes = data_shards.div_ceil(STRIPE_DATA_SHARDS);
    let est_parity = if fec_enabled {
        ((data_shards as f32) * fec_ratio).ceil() as usize + num_stripes
    } else {
        0
    };
    let mut packets = Vec::with_capacity(data_shards + est_parity);

    for idx in 0..data_shards {
        let start = idx * shard_len;
        let shard = framed_bytes.slice(start..start + shard_len);
        let header = PacketHeader::new(
            MsgType::VideoData,
            frame_flags,
            session_id,
            frame_id,
            idx as u16,
            data_shards as u16,
            time_delta_ms,
        );
        packets.push(WirePacket::new(header, shard));
    }

    if fec_enabled {
        let mut encoder: Option<ReedSolomonEncoder> = None;
        for stripe_idx in 0..num_stripes {
            let stripe_start = stripe_idx * STRIPE_DATA_SHARDS;
            let stripe_k = (data_shards - stripe_start).min(STRIPE_DATA_SHARDS);
            let stripe_m = policy.parity_count(stripe_k, fec_ratio);
            if stripe_m == 0 {
                continue;
            }

            let enc = match &mut encoder {
                Some(e) => {
                    e.reset(stripe_k, stripe_m, shard_len)
                        .map_err(|err| ProtocolError::Fec(err.to_string()))?;
                    e
                }
                None => {
                    let e = ReedSolomonEncoder::new(stripe_k, stripe_m, shard_len)
                        .map_err(|err| ProtocolError::Fec(err.to_string()))?;
                    encoder.insert(e)
                }
            };

            for local_i in 0..stripe_k {
                let off = (stripe_start + local_i) * shard_len;
                enc.add_original_shard(&framed_bytes[off..off + shard_len])
                    .map_err(|err| ProtocolError::Fec(err.to_string()))?;
            }

            let res = enc
                .encode()
                .map_err(|err| ProtocolError::Fec(err.to_string()))?;
            for (parity_idx, recovery_slice) in res.recovery_iter().enumerate() {
                let header = PacketHeader::new(
                    MsgType::VideoFec,
                    frame_flags,
                    session_id,
                    frame_id,
                    encode_fec_frag_idx(stripe_idx, parity_idx, stripe_m),
                    data_shards as u16,
                    time_delta_ms,
                );
                packets.push(WirePacket::new(header, Bytes::copy_from_slice(recovery_slice)));
            }
        }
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
    /// Local time the first packet of this frame arrived (for receive-latency measurement).
    pub first_seen_ms: u64,
}

struct InFlightStripe {
    data_count: usize,
    data: Vec<Option<Bytes>>,
    received_data: usize,
    parity_count: usize,
    parity: Vec<(usize, Bytes)>,
    completed: bool,
}

impl InFlightStripe {
    fn new(data_count: usize) -> Self {
        Self {
            data_count,
            data: vec![None; data_count],
            received_data: 0,
            parity_count: 0,
            parity: Vec::new(),
            completed: false,
        }
    }

    fn insert_data(&mut self, local_idx: usize, payload: Bytes) {
        if self.completed || local_idx >= self.data_count {
            return;
        }
        if self.data[local_idx].is_none() {
            self.data[local_idx] = Some(payload);
            self.received_data += 1;
            if self.received_data == self.data_count {
                self.completed = true;
            }
        }
    }

    fn insert_parity(&mut self, parity_idx: usize, parity_cnt: usize, payload: Bytes) -> Result<()> {
        if self.completed {
            return Ok(());
        }
        if self.parity_count == 0 {
            self.parity_count = parity_cnt;
        } else if self.parity_count != parity_cnt {
            return Err(ProtocolError::Fec(
                "inconsistent parity_cnt within FEC stripe".into(),
            ));
        }
        if !self.parity.iter().any(|(idx, _)| *idx == parity_idx) {
            self.parity.push((parity_idx, payload));
        }
        Ok(())
    }

    /// Attempts immediate SIMD RS reconstruction if `received_data + received_parity >= data_count`.
    fn try_recover_fec(&mut self, shard_len: usize, decoder: &mut Option<ReedSolomonDecoder>) -> Result<bool> {
        if self.completed
            || self.parity_count == 0
            || self.received_data + self.parity.len() < self.data_count
        {
            return Ok(false);
        }
        if shard_len == 0 || (shard_len & 1) != 0 {
            return Err(ProtocolError::Fec(format!(
                "invalid FEC shard_len {shard_len} (must be positive even)"
            )));
        }

        let dec = match decoder {
            Some(d) => {
                d.reset(self.data_count, self.parity_count, shard_len)
                    .map_err(|e| ProtocolError::Fec(e.to_string()))?;
                d
            }
            None => {
                let d = ReedSolomonDecoder::new(self.data_count, self.parity_count, shard_len)
                    .map_err(|e| ProtocolError::Fec(e.to_string()))?;
                decoder.insert(d)
            }
        };

        for (i, slot) in self.data.iter().enumerate() {
            if let Some(shard) = slot {
                dec.add_original_shard(i, shard.as_ref())
                    .map_err(|e| ProtocolError::Fec(e.to_string()))?;
            }
        }
        for (p_idx, shard) in &self.parity {
            dec.add_recovery_shard(*p_idx, shard.as_ref())
                .map_err(|e| ProtocolError::Fec(e.to_string()))?;
        }

        let restored = dec
            .decode()
            .map_err(|e| ProtocolError::Fec(e.to_string()))?;
        for (idx, bytes) in restored.restored_original_iter() {
            if idx < self.data_count && self.data[idx].is_none() {
                self.data[idx] = Some(Bytes::copy_from_slice(bytes));
                self.received_data += 1;
            }
        }

        if self.received_data != self.data_count {
            return Err(ProtocolError::Fec(
                "incomplete data shards after SIMD RS decode".into(),
            ));
        }
        self.completed = true;
        Ok(true)
    }
}

struct InFlightFrame {
    flags: PacketFlags,
    time_delta_ms: u16,
    data_shards: usize,
    shard_len: usize,
    stripes: Vec<InFlightStripe>,
    completed_stripes: usize,
    recovered_via_fec: bool,
    first_seen_ms: u64,
    last_packet_ms: u64,
    /// Completed frames stay as lightweight tombstones (stripe buffers released) so late duplicate
    /// shards / NACK retransmits can never re-complete and re-deliver the same frame.
    completed: bool,
}

impl InFlightFrame {
    fn new(
        flags: PacketFlags,
        time_delta_ms: u16,
        data_shards: usize,
        shard_len: usize,
        first_seen_ms: u64,
    ) -> Self {
        let num_stripes = data_shards.div_ceil(STRIPE_DATA_SHARDS);
        let mut stripes = Vec::with_capacity(num_stripes);
        for s in 0..num_stripes {
            let k = (data_shards - s * STRIPE_DATA_SHARDS).min(STRIPE_DATA_SHARDS);
            stripes.push(InFlightStripe::new(k));
        }
        Self {
            flags,
            time_delta_ms,
            data_shards,
            shard_len,
            stripes,
            completed_stripes: 0,
            recovered_via_fec: false,
            first_seen_ms,
            last_packet_ms: first_seen_ms,
            completed: false,
        }
    }

    fn extract_bytes(&self) -> Result<Bytes> {
        let mut joined = BytesMut::with_capacity(self.data_shards * self.shard_len);
        for stripe in &self.stripes {
            for slot in &stripe.data {
                let s = slot
                    .as_ref()
                    .ok_or_else(|| ProtocolError::Fec("missing shard during assembly".into()))?;
                joined.extend_from_slice(s);
            }
        }
        if joined.len() < 4 {
            return Err(ProtocolError::Fec(
                "reassembled payload shorter than length prefix".into(),
            ));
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
}

/// Receiver-side frame reassembler with per-stripe SIMD Reed-Solomon FEC recovery.
///
/// Frames complete independently and may complete out of order: completing frame `N+1` never
/// discards an incomplete frame `N` (it may still be finished by FEC or a NACK retransmit).
/// Deciding which completed frames are decodable is the caller's job; the caller advances the
/// `floor` once frames are delivered or abandoned, and packets below the floor are ignored.
pub struct FrameReassembler {
    max_wait_ms: u64,
    frames: HashMap<u32, InFlightFrame>,
    floor: u32,
    rs_decoder: Option<ReedSolomonDecoder>,
}

impl FrameReassembler {
    /// Completed-frame tombstones older than this are dropped even if the floor has not passed them.
    const TOMBSTONE_TTL_MS: u64 = 2_000;

    pub fn new(max_wait_ms: u64) -> Self {
        Self {
            max_wait_ms,
            frames: HashMap::with_capacity(16),
            floor: 0,
            rs_decoder: None,
        }
    }

    pub fn set_max_wait_ms(&mut self, max_wait_ms: u64) {
        self.max_wait_ms = max_wait_ms.max(40);
    }

    pub fn max_wait_ms(&self) -> u64 {
        self.max_wait_ms
    }

    /// Frames with an ID below `floor` are finished (delivered or abandoned): their state is
    /// released and any later packet for them is ignored. The floor never moves backwards.
    pub fn set_floor(&mut self, floor: u32) {
        if floor <= self.floor {
            return;
        }
        self.floor = floor;
        self.frames.retain(|&id, _| id >= floor);
    }

    pub fn floor(&self) -> u32 {
        self.floor
    }

    /// True if any packet of `frame_id` has been seen and the frame is still tracked
    /// (incomplete, or completed and not yet below the floor).
    pub fn contains(&self, frame_id: u32) -> bool {
        self.frames.contains_key(&frame_id)
    }

    /// Header flags of a tracked frame (taken from its first received packet).
    pub fn frame_flags(&self, frame_id: u32) -> Option<PacketFlags> {
        self.frames.get(&frame_id).map(|f| f.flags)
    }

    /// Local time of the most recent packet received for a tracked frame.
    pub fn last_packet_ms(&self, frame_id: u32) -> Option<u64> {
        self.frames.get(&frame_id).map(|f| f.last_packet_ms)
    }

    /// Inserts an incoming `VideoData` or `VideoFec` packet.
    /// Returns `Ok(Some(ReassembledFrame))` the moment all stripes complete (0ms buffering).
    pub fn push(&mut self, packet: &WirePacket, now_ms: u64) -> Result<Option<ReassembledFrame>> {
        let h = packet.header;
        if !matches!(h.msg_type, MsgType::VideoData | MsgType::VideoFec) {
            return Err(ProtocolError::InvalidField("expected VideoData or VideoFec"));
        }
        let data_shards = h.frag_cnt as usize;
        if data_shards == 0 || data_shards > MAX_DATA_SHARDS {
            return Err(ProtocolError::InvalidField("invalid shard count"));
        }
        let num_stripes = data_shards.div_ceil(STRIPE_DATA_SHARDS);

        if h.msg_type == MsgType::VideoData && (h.frag_idx as usize) >= data_shards {
            return Err(ProtocolError::InvalidField("VideoData frag_idx >= frag_cnt"));
        }
        if h.msg_type == MsgType::VideoFec {
            let (stripe_idx, parity_idx, parity_cnt) = decode_fec_frag_idx(h.frag_idx);
            if stripe_idx >= num_stripes
                || parity_cnt == 0
                || parity_cnt > MAX_STRIPE_PARITY
                || parity_idx >= parity_cnt
            {
                return Err(ProtocolError::InvalidField("invalid VideoFec frag_idx"));
            }
        }

        // Frames below the floor were already delivered or abandoned by the caller.
        if h.frame_id < self.floor {
            return Ok(None);
        }

        let entry = self.frames.entry(h.frame_id).or_insert_with(|| {
            InFlightFrame::new(
                h.flags,
                h.time_delta_ms,
                data_shards,
                packet.payload.len(),
                now_ms,
            )
        });

        if entry.completed {
            return Ok(None);
        }
        if entry.data_shards != data_shards || entry.shard_len != packet.payload.len() {
            return Err(ProtocolError::Fec(
                "inconsistent shard geometry within frame".into(),
            ));
        }
        entry.last_packet_ms = now_ms;

        let stripe_idx = if h.msg_type == MsgType::VideoData {
            let idx = h.frag_idx as usize;
            let s = idx / STRIPE_DATA_SHARDS;
            let local = idx % STRIPE_DATA_SHARDS;
            let was_done = entry.stripes[s].completed;
            entry.stripes[s].insert_data(local, packet.payload.clone());
            if !was_done && entry.stripes[s].completed {
                entry.completed_stripes += 1;
            }
            s
        } else {
            let (s, p_idx, p_cnt) = decode_fec_frag_idx(h.frag_idx);
            entry.stripes[s].insert_parity(p_idx, p_cnt, packet.payload.clone())?;
            s
        };

        if !entry.stripes[stripe_idx].completed
            && entry.stripes[stripe_idx].try_recover_fec(entry.shard_len, &mut self.rs_decoder)?
        {
            entry.completed_stripes += 1;
            entry.recovered_via_fec = true;
        }

        if entry.completed_stripes == entry.stripes.len() {
            let data = entry.extract_bytes()?;
            let result = ReassembledFrame {
                frame_id: h.frame_id,
                flags: entry.flags,
                time_delta_ms: entry.time_delta_ms,
                data,
                recovered_via_fec: entry.recovered_via_fec,
                first_seen_ms: entry.first_seen_ms,
            };
            // Keep a tombstone only: release all shard buffers immediately.
            entry.completed = true;
            entry.stripes = Vec::new();
            return Ok(Some(result));
        }

        Ok(None)
    }

    /// Returns missing data shard indices for incomplete stripes (already FEC-recovered stripes are skipped!).
    pub fn missing_shards(&self, frame_id: u32) -> Vec<u16> {
        let Some(f) = self.frames.get(&frame_id) else {
            return Vec::new();
        };
        if f.completed {
            return Vec::new();
        }
        let mut missing = Vec::new();
        for (s_idx, stripe) in f.stripes.iter().enumerate() {
            if stripe.completed {
                continue;
            }
            let base = s_idx * STRIPE_DATA_SHARDS;
            for (local_i, slot) in stripe.data.iter().enumerate() {
                if slot.is_none() {
                    missing.push((base + local_i) as u16);
                }
            }
        }
        missing
    }

    /// Evicts incomplete frames that exceeded `max_wait_ms` since their first packet and returns
    /// their IDs (ascending). Also prunes old completed-frame tombstones.
    pub fn expire_stale(&mut self, now_ms: u64) -> Vec<u32> {
        let max_wait = self.max_wait_ms;
        let mut dropped = Vec::new();
        self.frames.retain(|&id, f| {
            let age = now_ms.saturating_sub(f.first_seen_ms);
            if f.completed {
                age < Self::TOMBSTONE_TTL_MS
            } else if age >= max_wait {
                dropped.push(id);
                false
            } else {
                true
            }
        });
        dropped.sort_unstable();
        dropped
    }

    /// IDs of tracked frames that are still incomplete, ascending.
    pub fn in_flight_frame_ids(&self) -> Vec<u32> {
        let mut ids: Vec<u32> = self
            .frames
            .iter()
            .filter(|(_, f)| !f.completed)
            .map(|(&id, _)| id)
            .collect();
        ids.sort_unstable();
        ids
    }
}
