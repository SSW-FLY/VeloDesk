//! Receiver-side video delivery in decode order.
//!
//! Video frames are inter-predicted: a P-frame is only decodable if every frame before it (back
//! to the last keyframe) was decoded. `VideoReceiver` therefore never hands the decoder a frame
//! whose predecessor is missing. It:
//!
//! 1. holds frames that complete out of order until the gap before them is filled by FEC or a
//!    NACK retransmit;
//! 2. declares a frame lost once it stays missing for the reassembly deadline, drops everything
//!    that depends on it and asks the sender for a keyframe;
//! 3. resynchronises on the next keyframe (for slice streaming: slice 0 of a keyframe picture),
//!    jumping straight to a keyframe that completes while an older frame is still missing;
//! 4. rebuilds multi-slice pictures only from complete, in-order slice sequences.

use std::collections::BTreeMap;

use bytes::{Bytes, BytesMut};
use velodesk_protocol::{
    FrameReassembler, PacketFlags, ReassembledFrame, VideoFramePayload, VideoSlicePayload,
    WirePacket,
};

use crate::error::Result;

/// A complete, decodable video frame in decode order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeliveredFrame {
    pub frame_id: u32,
    pub flags: PacketFlags,
    pub recovered_via_fec: bool,
    /// Number of transport units (slices) the frame was rebuilt from.
    pub slice_count: usize,
    pub frame: VideoFramePayload,
}

enum RxBody {
    Frame(VideoFramePayload),
    Slice(VideoSlicePayload),
    /// Reassembled bytes that failed to parse: occupies its slot in the order, then breaks the chain.
    Corrupt,
}

struct RxUnit {
    frame_id: u32,
    flags: PacketFlags,
    recovered_via_fec: bool,
    body: RxBody,
}

impl RxUnit {
    fn from_reassembled(rf: ReassembledFrame) -> Self {
        let body = if rf.flags.has(PacketFlags::SLICE_MODE) {
            VideoSlicePayload::decode(rf.data)
                .map(RxBody::Slice)
                .unwrap_or(RxBody::Corrupt)
        } else {
            VideoFramePayload::decode(rf.data)
                .map(RxBody::Frame)
                .unwrap_or(RxBody::Corrupt)
        };
        Self {
            frame_id: rf.frame_id,
            flags: rf.flags,
            recovered_via_fec: rf.recovered_via_fec,
            body,
        }
    }

    /// A unit the decoder can start from without any earlier frame.
    fn is_resync_point(&self) -> bool {
        self.flags.is_keyframe()
            && match &self.body {
                RxBody::Frame(_) => true,
                RxBody::Slice(s) => s.slice_idx == 0,
                RxBody::Corrupt => false,
            }
    }
}

struct SliceAssembly {
    first_frame_id: u32,
    picture_id: u32,
    slice_count: u8,
    parts: Vec<Bytes>,
    meta: VideoFramePayload,
    flags: PacketFlags,
    recovered_via_fec: bool,
}

/// Counters exposed through `SessionStats`.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct VideoRxCounters {
    /// Frames declared lost (timed out or never arrived) while the chain was intact.
    pub frames_lost: u64,
    /// Complete frames discarded because a frame they depend on was lost.
    pub frames_discarded: u64,
}

pub(crate) struct VideoReceiver {
    reassembler: FrameReassembler,
    /// Next transport frame ID to deliver; `None` while waiting for a keyframe to resync on.
    next: Option<u32>,
    /// Lowest frame ID still of interest; everything below was delivered or abandoned.
    floor: u32,
    /// Complete units waiting for an earlier frame (or, while resyncing, for a keyframe).
    ready: BTreeMap<u32, RxUnit>,
    max_seen: Option<u32>,
    /// `(frame_id, since_ms)`: `next` has never been seen although later frames have.
    gap: Option<(u32, u64)>,
    slice: Option<SliceAssembly>,
    /// When the receiver started waiting for a keyframe (`None` when in sync or before any video).
    awaiting_since: Option<u64>,
    /// Set when an in-sync chain breaks; the session sends a keyframe request and clears it.
    loss_pending: bool,
    pub counters: VideoRxCounters,
}

impl VideoReceiver {
    /// Complete units buffered at most while waiting for a keyframe.
    const MAX_BUFFERED_UNITS: usize = 256;
    /// Whole-frame NACKs emitted per tick for frames never seen at all.
    const MAX_WHOLE_FRAME_NACKS: usize = 16;
    /// A partially received frame is NACKed once no newer packet of it arrived for this long
    /// (or as soon as a newer frame shows up), so shards still in flight are not re-requested.
    const NACK_SETTLE_MS: u64 = 10;

    pub fn new(max_wait_ms: u64) -> Self {
        Self {
            reassembler: FrameReassembler::new(max_wait_ms),
            next: None,
            floor: 0,
            ready: BTreeMap::new(),
            max_seen: None,
            gap: None,
            slice: None,
            awaiting_since: None,
            loss_pending: false,
            counters: VideoRxCounters::default(),
        }
    }

    pub fn set_max_wait_ms(&mut self, max_wait_ms: u64) {
        self.reassembler.set_max_wait_ms(max_wait_ms);
    }

    /// `Some(since_ms)` while waiting for a keyframe after video started (or after a loss).
    pub fn awaiting_keyframe_since(&self) -> Option<u64> {
        self.awaiting_since
    }

    /// Returns true once if the decode chain broke since the last call.
    pub fn take_loss_pending(&mut self) -> bool {
        std::mem::take(&mut self.loss_pending)
    }

    /// Drop everything until the next keyframe (e.g. the decoder reported an error).
    pub fn force_resync(&mut self, now_ms: u64) {
        self.enter_resync(now_ms);
        self.discard_non_resync_ready();
    }

    /// Feeds one decrypted `VideoData` / `VideoFec` packet; returns frames now decodable, in order.
    pub fn on_packet(&mut self, pkt: &WirePacket, now_ms: u64) -> Result<Vec<DeliveredFrame>> {
        let id = pkt.header.frame_id;
        if id < self.floor {
            return Ok(Vec::new());
        }
        if self.max_seen.is_none_or(|m| id > m) {
            self.max_seen = Some(id);
        }
        if self.next.is_none() && self.awaiting_since.is_none() {
            // First video ever: the decoder needs a keyframe to start.
            self.awaiting_since = Some(now_ms);
        }

        let mut out = Vec::new();
        if let Some(rf) = self.reassembler.push(pkt, now_ms)? {
            let unit = RxUnit::from_reassembled(rf);
            if unit.frame_id >= self.floor {
                self.ready.insert(unit.frame_id, unit);
                self.trim_ready();
                self.drain(now_ms, &mut out);
            }
        }
        Ok(out)
    }

    /// Timer work: expires frames that missed the deadline. Returns frames that became
    /// decodable as a consequence (e.g. a keyframe behind the lost frame).
    pub fn poll(&mut self, now_ms: u64) -> Vec<DeliveredFrame> {
        let expired = self.reassembler.expire_stale(now_ms);
        let mut lost = false;
        if self.next.is_some() {
            if !expired.is_empty() {
                self.counters.frames_lost += expired.len() as u64;
                lost = true;
            }
        } else {
            self.counters.frames_discarded += expired.len() as u64;
        }

        // A frame we never received a single packet of, while newer frames did arrive.
        if !lost {
            if let Some(n) = self.next {
                let blocked = self.max_seen.is_some_and(|m| m > n)
                    && !self.ready.contains_key(&n)
                    && !self.reassembler.contains(n);
                if blocked {
                    match self.gap {
                        Some((gid, since)) if gid == n => {
                            if now_ms.saturating_sub(since) >= self.reassembler.max_wait_ms() {
                                self.counters.frames_lost += 1;
                                lost = true;
                            }
                        }
                        _ => self.gap = Some((n, now_ms)),
                    }
                } else {
                    self.gap = None;
                }
            }
        }

        let mut out = Vec::new();
        if lost {
            self.enter_resync(now_ms);
            self.drain(now_ms, &mut out);
        }
        out
    }

    /// `(frame_id, missing data shard indices)` worth NACKing now. An empty index list asks the
    /// sender for the whole frame (none of its packets arrived).
    pub fn nack_candidates(&self, now_ms: u64) -> Vec<(u32, Vec<u16>)> {
        let resyncing = self.next.is_none();
        let mut out = Vec::new();
        for id in self.reassembler.in_flight_frame_ids() {
            // While resyncing only a keyframe can help; earlier P-frames are already useless.
            if resyncing
                && !self
                    .reassembler
                    .frame_flags(id)
                    .is_some_and(|f| f.is_keyframe())
            {
                continue;
            }
            let newer_seen = self.max_seen.is_some_and(|m| m > id);
            let settled = self
                .reassembler
                .last_packet_ms(id)
                .is_some_and(|t| now_ms.saturating_sub(t) >= Self::NACK_SETTLE_MS);
            if !newer_seen && !settled {
                continue;
            }
            let missing = self.reassembler.missing_shards(id);
            if !missing.is_empty() {
                out.push((id, missing));
            }
        }
        if let (Some(n), Some(m)) = (self.next, self.max_seen) {
            let mut whole = 0usize;
            let mut id = n;
            while id < m && whole < Self::MAX_WHOLE_FRAME_NACKS {
                if !self.reassembler.contains(id) && !self.ready.contains_key(&id) {
                    out.push((id, Vec::new()));
                    whole += 1;
                }
                id += 1;
            }
        }
        out
    }

    fn enter_resync(&mut self, now_ms: u64) {
        if self.next.is_some() {
            self.loss_pending = true;
            self.next = None;
        }
        if self.awaiting_since.is_none() {
            self.awaiting_since = Some(now_ms);
        }
        self.gap = None;
        self.slice = None;
    }

    fn discard_non_resync_ready(&mut self) {
        let before = self.ready.len();
        self.ready.retain(|_, u| u.is_resync_point());
        self.counters.frames_discarded += (before - self.ready.len()) as u64;
    }

    fn trim_ready(&mut self) {
        while self.ready.len() > Self::MAX_BUFFERED_UNITS {
            if self.ready.pop_first().is_some() {
                self.counters.frames_discarded += 1;
            }
        }
    }

    fn set_floor(&mut self, floor: u32) {
        if floor > self.floor {
            self.floor = floor;
            self.reassembler.set_floor(floor);
        }
    }

    fn drain(&mut self, now_ms: u64, out: &mut Vec<DeliveredFrame>) {
        loop {
            match self.next {
                None => {
                    let Some(r) = self
                        .ready
                        .iter()
                        .find(|(_, u)| u.is_resync_point())
                        .map(|(&id, _)| id)
                    else {
                        break;
                    };
                    let stale: Vec<u32> = self.ready.range(..r).map(|(&id, _)| id).collect();
                    for id in stale {
                        self.ready.remove(&id);
                        self.counters.frames_discarded += 1;
                    }
                    self.next = Some(r);
                    self.awaiting_since = None;
                    self.set_floor(r);
                }
                Some(n) => {
                    if let Some(unit) = self.ready.remove(&n) {
                        let next = n.wrapping_add(1).max(1);
                        self.next = Some(next);
                        self.gap = None;
                        self.set_floor(next);
                        self.consume(unit, now_ms, out);
                        continue;
                    }
                    // A keyframe completed while an older frame is still missing: the keyframe
                    // supersedes it, so jump ahead instead of waiting for the gap.
                    let jump = self
                        .ready
                        .iter()
                        .next()
                        .filter(|(&id, u)| id > n && u.is_resync_point())
                        .map(|(&id, _)| id);
                    match jump {
                        Some(k) => {
                            self.counters.frames_discarded +=
                                self.reassembler_tracked_between(n, k);
                            self.next = Some(k);
                            self.gap = None;
                            self.slice = None;
                            self.set_floor(k);
                        }
                        None => break,
                    }
                }
            }
        }
    }

    fn reassembler_tracked_between(&self, from: u32, to: u32) -> u64 {
        (from..to)
            .filter(|&id| self.reassembler.contains(id))
            .count() as u64
    }

    /// Passes one in-order unit through slice assembly. A broken sequence enters resync.
    fn consume(&mut self, unit: RxUnit, now_ms: u64, out: &mut Vec<DeliveredFrame>) {
        let is_kf = unit.flags.is_keyframe();
        match unit.body {
            RxBody::Corrupt => self.break_chain(now_ms),
            RxBody::Frame(frame) => {
                if self.slice.take().is_some() && !is_kf {
                    // The previous multi-slice picture never got its remaining slices.
                    self.break_chain(now_ms);
                    return;
                }
                out.push(DeliveredFrame {
                    frame_id: unit.frame_id,
                    flags: unit.flags,
                    recovered_via_fec: unit.recovered_via_fec,
                    slice_count: 1,
                    frame,
                });
            }
            RxBody::Slice(s) => {
                if s.slice_idx == 0 {
                    if self.slice.is_some() && !is_kf {
                        self.slice = None;
                        self.break_chain(now_ms);
                        return;
                    }
                    let mut meta = s.frame;
                    let first = std::mem::take(&mut meta.bitstream);
                    self.slice = Some(SliceAssembly {
                        first_frame_id: unit.frame_id,
                        picture_id: s.picture_id,
                        slice_count: s.slice_count,
                        parts: vec![first],
                        meta,
                        flags: unit.flags,
                        recovered_via_fec: unit.recovered_via_fec,
                    });
                } else {
                    let fits = self.slice.as_ref().is_some_and(|a| {
                        a.picture_id == s.picture_id
                            && a.slice_count == s.slice_count
                            && a.parts.len() == s.slice_idx as usize
                    });
                    if !fits {
                        self.slice = None;
                        self.break_chain(now_ms);
                        return;
                    }
                    if let Some(a) = self.slice.as_mut() {
                        a.parts.push(s.frame.bitstream);
                        a.recovered_via_fec |= unit.recovered_via_fec;
                    }
                }

                if self
                    .slice
                    .as_ref()
                    .is_some_and(|a| a.parts.len() == a.slice_count as usize)
                {
                    if let Some(a) = self.slice.take() {
                        let total: usize = a.parts.iter().map(Bytes::len).sum();
                        let mut joined = BytesMut::with_capacity(total);
                        for p in &a.parts {
                            joined.extend_from_slice(p);
                        }
                        let mut frame = a.meta;
                        frame.bitstream = joined.freeze();
                        out.push(DeliveredFrame {
                            frame_id: a.first_frame_id,
                            flags: a.flags,
                            recovered_via_fec: a.recovered_via_fec,
                            slice_count: a.parts.len(),
                            frame,
                        });
                    }
                }
            }
        }
    }

    fn break_chain(&mut self, now_ms: u64) {
        self.counters.frames_lost += 1;
        self.enter_resync(now_ms);
    }
}
