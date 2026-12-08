use std::collections::VecDeque;

use velodesk_protocol::{InputEvent, WirePacket};

/// Strict 3-tier outbound priority levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    /// Interactive control: mouse, keyboard, cursor, NACK, feedback, keepalive, MTU probe.
    P0Control = 0,
    /// Real-time video data, FEC parity, and Opus audio.
    P1Media = 1,
    /// Background bulk: clipboard images, file transfer chunks.
    P2Bulk = 2,
}

/// Logical item waiting in the outbound scheduler. Packets are sealed only when they leave the
/// queue, so each datagram gets its transport sequence (and send timestamp) at send time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboundItem {
    /// Plaintext packet to seal on send (video shard, control message, NACK retransmit).
    Packet(WirePacket),
    /// Unsealed P0 input event (allows coalescing rapid relative mouse moves before sealing).
    Input(InputEvent),
}

struct P1MediaEntry {
    frame_id: u32,
    is_keyframe: bool,
    packet: WirePacket,
}

/// 3-tier frame-boundary-aware priority scheduler with relative mouse-move coalescing.
/// Guarantees:
/// 1. P0 control events always preempt P1 video frames and P2 bulk transfers;
/// 2. When P1 overflows under extreme 4K@120fps bursts, stale unsent P-frames are evicted as
///    WHOLE frames rather than slicing off the head of an in-flight IDR keyframe!
pub struct PriorityScheduler {
    p0_control: VecDeque<OutboundItem>,
    p1_media: VecDeque<P1MediaEntry>,
    p2_bulk: VecDeque<WirePacket>,
    /// Frame ID currently being transmitted (its head shard was already popped).
    active_tx_frame_id: Option<u32>,
    /// Maximum queued P1 media packets before dropping stale whole frames.
    max_p1_queue: usize,
    /// Counter of coalesced relative mouse moves (for telemetry/testing).
    pub coalesced_mouse_moves: u64,
    /// Counter of dropped P1 packets due to local queue overflow.
    pub dropped_p1_overflow: u64,
    /// Counter of whole P1 video frames cleanly evicted to prevent head-truncation.
    pub dropped_p1_frames: u64,
    /// Plaintext payload bytes queued on P1 + P2 (drives the pacing rate).
    media_bytes: usize,
}

impl Default for PriorityScheduler {
    fn default() -> Self {
        Self::new(4096)
    }
}

impl PriorityScheduler {
    pub fn new(max_p1_queue: usize) -> Self {
        Self {
            p0_control: VecDeque::with_capacity(128),
            p1_media: VecDeque::with_capacity(max_p1_queue.min(4096)),
            p2_bulk: VecDeque::with_capacity(128),
            active_tx_frame_id: None,
            max_p1_queue: max_p1_queue.max(64),
            coalesced_mouse_moves: 0,
            dropped_p1_overflow: 0,
            dropped_p1_frames: 0,
            media_bytes: 0,
        }
    }

    /// Enqueues an interactive input event at P0 priority.
    /// Consecutive `MouseMoveRel` events at the back of P0 are merged into one 8-byte delta!
    pub fn push_input(&mut self, event: InputEvent) {
        if let InputEvent::MouseMoveRel { dx, dy } = event {
            if let Some(OutboundItem::Input(InputEvent::MouseMoveRel {
                dx: prev_dx,
                dy: prev_dy,
            })) = self.p0_control.back_mut()
            {
                *prev_dx = prev_dx.saturating_add(dx);
                *prev_dy = prev_dy.saturating_add(dy);
                self.coalesced_mouse_moves += 1;
                return;
            }
        }
        self.p0_control.push_back(OutboundItem::Input(event));
    }

    /// Enqueues a P0 control packet (NACK retransmit, feedback, keepalive, cursor).
    pub fn push_p0(&mut self, packet: WirePacket) {
        self.p0_control.push_back(OutboundItem::Packet(packet));
    }

    /// Enqueues a frame-tagged P1 video/FEC shard with whole-frame overflow protection.
    pub fn push_p1_video(&mut self, frame_id: u32, is_keyframe: bool, packet: WirePacket) {
        if self.p1_media.len() >= self.max_p1_queue {
            self.evict_for_space(frame_id);
        }
        self.media_bytes += packet.payload.len();
        self.p1_media.push_back(P1MediaEntry {
            frame_id,
            is_keyframe,
            packet,
        });
    }

    /// Enqueues a non-framed P1 media packet (e.g., Opus audio).
    pub fn push_p1_media(&mut self, packet: WirePacket) {
        self.push_p1_video(0, false, packet);
    }

    /// Evicts the oldest whole stale frame (preferring unsent non-keyframes) instead of slicing
    /// the head off an in-flight or IDR keyframe.
    fn evict_for_space(&mut self, incoming_frame_id: u32) {
        // 1. Prefer oldest completely unsent non-keyframe (different from active_tx and incoming).
        let victim = self
            .p1_media
            .iter()
            .find(|e| {
                e.frame_id != 0
                    && e.frame_id != incoming_frame_id
                    && Some(e.frame_id) != self.active_tx_frame_id
                    && !e.is_keyframe
            })
            .map(|e| e.frame_id)
            // 2. Otherwise evict oldest unsent frame (even keyframe) older than incoming.
            .or_else(|| {
                self.p1_media
                    .iter()
                    .find(|e| {
                        e.frame_id != 0
                            && e.frame_id != incoming_frame_id
                            && Some(e.frame_id) != self.active_tx_frame_id
                    })
                    .map(|e| e.frame_id)
            });

        if let Some(victim_fid) = victim {
            let before = self.p1_media.len();
            let mut freed = 0usize;
            self.p1_media.retain(|e| {
                let keep = e.frame_id != victim_fid;
                if !keep {
                    freed += e.packet.payload.len();
                }
                keep
            });
            self.media_bytes -= freed;
            let removed = before - self.p1_media.len();
            self.dropped_p1_overflow += removed as u64;
            if removed > 0 {
                self.dropped_p1_frames += 1;
            }
            return;
        }

        // 3. Last resort (single giant frame exceeds entire queue capacity).
        if let Some(e) = self.p1_media.pop_front() {
            self.media_bytes -= e.packet.payload.len();
            self.dropped_p1_overflow += 1;
        }
    }

    /// Enqueues a P2 background bulk packet (clipboard / file chunk).
    pub fn push_p2_bulk(&mut self, packet: WirePacket) {
        self.media_bytes += packet.payload.len();
        self.p2_bulk.push_back(packet);
    }

    /// Priority of the item `pop_next` would return.
    pub fn next_priority(&self) -> Option<Priority> {
        if !self.p0_control.is_empty() {
            Some(Priority::P0Control)
        } else if !self.p1_media.is_empty() {
            Some(Priority::P1Media)
        } else if !self.p2_bulk.is_empty() {
            Some(Priority::P2Bulk)
        } else {
            None
        }
    }

    /// Plaintext bytes waiting on the paced (P1 + P2) queues.
    pub fn queued_media_bytes(&self) -> usize {
        self.media_bytes
    }

    /// Pops the next highest-priority item: strictly P0 -> P1 -> P2.
    pub fn pop_next(&mut self) -> Option<(Priority, OutboundItem)> {
        if let Some(item) = self.p0_control.pop_front() {
            return Some((Priority::P0Control, item));
        }
        if let Some(entry) = self.p1_media.pop_front() {
            self.media_bytes -= entry.packet.payload.len();
            if entry.frame_id != 0 {
                let still_in_queue = self
                    .p1_media
                    .front()
                    .is_some_and(|next| next.frame_id == entry.frame_id);
                self.active_tx_frame_id = if still_in_queue {
                    Some(entry.frame_id)
                } else {
                    None
                };
            }
            return Some((Priority::P1Media, OutboundItem::Packet(entry.packet)));
        }
        if let Some(pkt) = self.p2_bulk.pop_front() {
            self.media_bytes -= pkt.payload.len();
            return Some((Priority::P2Bulk, OutboundItem::Packet(pkt)));
        }
        None
    }

    pub fn p0_len(&self) -> usize {
        self.p0_control.len()
    }

    pub fn p1_len(&self) -> usize {
        self.p1_media.len()
    }

    pub fn p2_len(&self) -> usize {
        self.p2_bulk.len()
    }

    pub fn is_empty(&self) -> bool {
        self.p0_control.is_empty() && self.p1_media.is_empty() && self.p2_bulk.is_empty()
    }
}
