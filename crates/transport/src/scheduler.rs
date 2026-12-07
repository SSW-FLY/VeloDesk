use std::collections::VecDeque;

use bytes::Bytes;
use velodesk_protocol::InputEvent;

/// Strict 3-tier outbound priority levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    /// Interactive control: mouse, keyboard, cursor, NACK, feedback, keepalive.
    P0Control = 0,
    /// Real-time video data, FEC parity, and Opus audio.
    P1Media = 1,
    /// Background bulk: clipboard images, file transfer chunks.
    P2Bulk = 2,
}

/// Logical item waiting in the outbound scheduler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboundItem {
    /// Already-sealed encrypted UDP datagram (e.g. cached NACK retransmit or video shard).
    SealedDatagram(Bytes),
    /// Unsealed P0 input event (allows coalescing rapid relative mouse moves before sealing).
    Input(InputEvent),
}

/// 3-tier priority scheduler with relative mouse-move coalescing.
/// Guarantees P0 control events always preempt P1 video frames and P2 bulk transfers.
pub struct PriorityScheduler {
    p0_control: VecDeque<OutboundItem>,
    p1_media: VecDeque<Bytes>,
    p2_bulk: VecDeque<Bytes>,
    /// Maximum queued P1 media packets before dropping stale head shards to prevent bloat.
    max_p1_queue: usize,
    /// Counter of coalesced relative mouse moves (for telemetry/testing).
    pub coalesced_mouse_moves: u64,
    /// Counter of dropped P1 packets due to local queue overflow.
    pub dropped_p1_overflow: u64,
}

impl Default for PriorityScheduler {
    fn default() -> Self {
        Self::new(512)
    }
}

impl PriorityScheduler {
    pub fn new(max_p1_queue: usize) -> Self {
        Self {
            p0_control: VecDeque::with_capacity(64),
            p1_media: VecDeque::with_capacity(max_p1_queue.min(1024)),
            p2_bulk: VecDeque::with_capacity(64),
            max_p1_queue,
            coalesced_mouse_moves: 0,
            dropped_p1_overflow: 0,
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

    /// Enqueues a pre-sealed P0 control packet (NACK retransmit, feedback, keepalive, cursor).
    pub fn push_p0_sealed(&mut self, datagram: Bytes) {
        self.p0_control.push_back(OutboundItem::SealedDatagram(datagram));
    }

    /// Enqueues a pre-sealed P1 media packet (video shard, FEC parity, audio).
    pub fn push_p1_media(&mut self, datagram: Bytes) {
        if self.p1_media.len() >= self.max_p1_queue {
            self.p1_media.pop_front();
            self.dropped_p1_overflow += 1;
        }
        self.p1_media.push_back(datagram);
    }

    /// Enqueues a pre-sealed P2 background bulk packet (clipboard / file chunk).
    pub fn push_p2_bulk(&mut self, datagram: Bytes) {
        self.p2_bulk.push_back(datagram);
    }

    /// Pops the next highest-priority item: strictly P0 -> P1 -> P2.
    pub fn pop_next(&mut self) -> Option<(Priority, OutboundItem)> {
        if let Some(item) = self.p0_control.pop_front() {
            return Some((Priority::P0Control, item));
        }
        if let Some(pkt) = self.p1_media.pop_front() {
            return Some((Priority::P1Media, OutboundItem::SealedDatagram(pkt)));
        }
        if let Some(pkt) = self.p2_bulk.pop_front() {
            return Some((Priority::P2Bulk, OutboundItem::SealedDatagram(pkt)));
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
