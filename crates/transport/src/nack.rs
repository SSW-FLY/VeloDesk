use std::collections::{HashMap, VecDeque};

use velodesk_protocol::{NackPacket, WirePacket};

/// Sender-side cache of plaintext `VideoData` shards per frame (zero-copy `Bytes` slices of the
/// encoded frame). Retransmissions are re-sealed with a fresh transport sequence, so the receiver
/// can tell them apart from the lost originals when it measures loss.
///
/// Only data shards are cached: receivers NACK data shard indices, never FEC parity (whose
/// encoded `frag_idx` space overlaps data indices and previously overwrote cached data shards).
pub struct RetransmitCache {
    ttl_ms: u64,
    frames: HashMap<u32, CachedFrame>,
    expiry_order: VecDeque<(u64, u32)>,
}

struct CachedFrame {
    data: Vec<Option<WirePacket>>,
}

impl RetransmitCache {
    /// Upper bound of data shards re-sent for a whole-frame NACK (a frame the receiver never saw).
    /// Larger frames are left to keyframe recovery instead of flooding the P0 queue.
    pub const MAX_WHOLE_FRAME_SHARDS: usize = 64;

    pub fn new(ttl_ms: u64) -> Self {
        Self {
            ttl_ms,
            frames: HashMap::with_capacity(256),
            expiry_order: VecDeque::with_capacity(256),
        }
    }

    /// Caches one `VideoData` shard `frag_idx` of a frame made of `data_shards` shards.
    pub fn insert_data_shard(
        &mut self,
        frame_id: u32,
        frag_idx: u16,
        data_shards: u16,
        packet: WirePacket,
        now_ms: u64,
    ) {
        self.evict_expired(now_ms);
        let entry = self.frames.entry(frame_id).or_insert_with(|| {
            self.expiry_order.push_back((now_ms, frame_id));
            CachedFrame {
                data: vec![None; data_shards as usize],
            }
        });
        if let Some(slot) = entry.data.get_mut(frag_idx as usize) {
            *slot = Some(packet);
        }
    }

    /// Looks up all still-cached plaintext `VideoData` shards requested by a receiver NACK.
    /// An empty `missing_indices` list asks for the whole frame (the receiver saw none of it).
    pub fn lookup_nack(&mut self, nack: &NackPacket, now_ms: u64) -> Vec<WirePacket> {
        self.evict_expired(now_ms);
        let Some(frame) = self.frames.get(&nack.frame_id) else {
            return Vec::new();
        };
        if nack.missing_indices.is_empty() {
            if frame.data.len() > Self::MAX_WHOLE_FRAME_SHARDS {
                return Vec::new();
            }
            return frame.data.iter().flatten().cloned().collect();
        }
        let mut found = Vec::with_capacity(nack.missing_indices.len());
        for &idx in &nack.missing_indices {
            if let Some(Some(pkt)) = frame.data.get(idx as usize) {
                found.push(pkt.clone());
            }
        }
        found
    }

    pub fn evict_expired(&mut self, now_ms: u64) {
        while let Some(&(ts, frame_id)) = self.expiry_order.front() {
            if now_ms.saturating_sub(ts) > self.ttl_ms {
                self.expiry_order.pop_front();
                self.frames.remove(&frame_id);
            } else {
                break;
            }
        }
    }

    /// Number of cached frames.
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }
}

/// Receiver-side packet loss, delay gradient, NACK pacing, RTT and LTR acknowledgement tracker.
///
/// Loss is measured from the transport sequence numbers of every received datagram: it counts
/// packets that FEC later repaired and never double-counts NACK rounds.
pub struct LossTracker {
    /// Sliding window samples: (recv_ms, bytes_received)
    recv_samples: VecDeque<(u64, usize)>,
    /// Highest transport sequence received.
    seq_highest: Option<u64>,
    /// Lowest transport sequence expected in the current open loss interval (inclusive).
    seq_next_expected: u64,
    /// Datagrams received since the last interval was closed.
    interval_received: u64,
    /// Closed intervals: (closed_at_ms, expected, received).
    loss_intervals: VecDeque<(u64, u64, u64)>,
    /// Last (sender_time_delta_ms, local_recv_ms) of the first shard of a frame
    /// to compute true inter-frame one-way delay gradient without intra-frame shard noise.
    prev_timing: Option<(u16, u64)>,
    last_packet_ms: u64,
    smoothed_gradient_ms: f32,
    /// Per-frame last NACK send timestamp to avoid flooding duplicate NACKs within 1 RTT.
    last_nack_sent: HashMap<u32, u64>,
    /// Latest intact Long-Term Reference frame ID held by the decoder.
    pub confirmed_ltr_id: u16,
    /// Latest fully reconstructed video frame ID.
    pub last_acked_frame_id: u32,
    /// Smoothed RTT in ms (feedback timestamp echoes every 50ms, plus keepalive pongs).
    pub rtt_ms: u16,
    has_rtt_sample: bool,
}

impl Default for LossTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl LossTracker {
    const WINDOW_MS: u64 = 500;

    pub fn new() -> Self {
        Self {
            recv_samples: VecDeque::with_capacity(256),
            seq_highest: None,
            seq_next_expected: 0,
            interval_received: 0,
            loss_intervals: VecDeque::with_capacity(16),
            prev_timing: None,
            last_packet_ms: 0,
            smoothed_gradient_ms: 0.0,
            last_nack_sent: HashMap::new(),
            confirmed_ltr_id: 0,
            last_acked_frame_id: 0,
            rtt_ms: 20,
            has_rtt_sample: false,
        }
    }

    /// Records the transport sequence of every authenticated datagram (any message type).
    pub fn record_seq(&mut self, seq: u64) {
        match self.seq_highest {
            None => {
                self.seq_highest = Some(seq);
                self.seq_next_expected = seq;
            }
            Some(h) if seq > h => self.seq_highest = Some(seq),
            _ => {}
        }
        self.interval_received += 1;
    }

    pub fn record_received_packet(&mut self, bytes: usize, sender_delta_ms: u16, now_ms: u64) {
        self.recv_samples.push_back((now_ms, bytes));
        self.last_packet_ms = now_ms;

        // Compute inter-frame one-way delay gradient ONLY when sender_delta_ms advances.
        // Multiple shards of the same frame share `sender_delta_ms` (`tx_diff == 0`), so comparing
        // intra-frame shards previously caused false positive queueing signals on Relay links!
        match self.prev_timing {
            Some((prev_tx, prev_rx)) if sender_delta_ms != prev_tx => {
                let tx_diff = sender_delta_ms.wrapping_sub(prev_tx) as i16 as i64;
                if tx_diff > 0 {
                    let rx_diff = now_ms.saturating_sub(prev_rx) as i64;
                    if tx_diff < 1000 && rx_diff < 1000 {
                        let instant_grad = (rx_diff - tx_diff).clamp(-100, 100) as f32;
                        self.smoothed_gradient_ms =
                            self.smoothed_gradient_ms * 0.85 + instant_grad * 0.15;
                    }
                    // Only advance timing anchor on forward send timestamps so late/reordered
                    // shards do not pull `prev_timing` backward and inject false negative gradient.
                    self.prev_timing = Some((sender_delta_ms, now_ms));
                }
            }
            None => {
                self.prev_timing = Some((sender_delta_ms, now_ms));
            }
            Some(_) => {}
        }
        self.prune(now_ms);
    }

    /// Smoothly decays delay gradient back toward 0 during static/idle periods.
    pub fn decay_idle(&mut self, now_ms: u64) {
        if now_ms.saturating_sub(self.last_packet_ms) >= 120 {
            self.smoothed_gradient_ms *= 0.6;
            if self.smoothed_gradient_ms.abs() < 0.5 {
                self.smoothed_gradient_ms = 0.0;
            }
        }
    }

    pub fn update_rtt(&mut self, sample_rtt_ms: u16) {
        if !self.has_rtt_sample {
            self.has_rtt_sample = true;
            self.rtt_ms = sample_rtt_ms.max(1);
            return;
        }
        let prev = self.rtt_ms as f32;
        self.rtt_ms = (prev * 0.875 + sample_rtt_ms as f32 * 0.125).round().max(1.0) as u16;
    }

    /// Returns true if a NACK for `frame_id` is allowed to be sent now (respects RTT pacing).
    pub fn should_send_nack(&mut self, frame_id: u32, now_ms: u64) -> bool {
        let cooldown = (self.rtt_ms as u64).max(15);
        if let Some(&last_ts) = self.last_nack_sent.get(&frame_id) {
            if now_ms.saturating_sub(last_ts) < cooldown {
                return false;
            }
        }
        self.last_nack_sent.insert(frame_id, now_ms);
        // Keep map bounded.
        if self.last_nack_sent.len() > 256 {
            self.last_nack_sent
                .retain(|_, ts| now_ms.saturating_sub(*ts) < 500);
        }
        true
    }

    /// Packet loss over the last ~500ms in permille: 1 - received / expected, where expected is
    /// the span of transport sequence numbers. Late (reordered) packets count when they arrive.
    pub fn loss_permille(&mut self, now_ms: u64) -> u16 {
        if let Some(h) = self.seq_highest {
            let next = h.saturating_add(1);
            let expected = next.saturating_sub(self.seq_next_expected);
            self.loss_intervals
                .push_back((now_ms, expected, self.interval_received));
            self.seq_next_expected = next;
            self.interval_received = 0;
        }
        self.prune(now_ms);
        let (expected, received) = self
            .loss_intervals
            .iter()
            .fold((0u64, 0u64), |(e, r), &(_, ie, ir)| (e + ie, r + ir));
        if expected == 0 {
            return 0;
        }
        ((expected.saturating_sub(received) * 1000) / expected).min(1000) as u16
    }

    pub fn delay_gradient_ms(&self) -> i16 {
        self.smoothed_gradient_ms.round().clamp(-500.0, 500.0) as i16
    }

    pub fn recv_bps(&mut self, now_ms: u64) -> u32 {
        self.prune(now_ms);
        let total_bytes: usize = self.recv_samples.iter().map(|(_, b)| *b).sum();
        let bps = (total_bytes as u64) * 8 * 1000 / Self::WINDOW_MS;
        bps.min(u32::MAX as u64) as u32
    }

    fn prune(&mut self, now_ms: u64) {
        while let Some(&(ts, _)) = self.recv_samples.front() {
            if now_ms.saturating_sub(ts) > Self::WINDOW_MS {
                self.recv_samples.pop_front();
            } else {
                break;
            }
        }
        while let Some(&(ts, _, _)) = self.loss_intervals.front() {
            if now_ms.saturating_sub(ts) > Self::WINDOW_MS {
                self.loss_intervals.pop_front();
            } else {
                break;
            }
        }
    }
}
