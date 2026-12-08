use std::collections::{HashMap, VecDeque};

use bytes::Bytes;
use velodesk_protocol::NackPacket;

/// Sender-side ring cache storing **already-sealed** encrypted `VideoData` shards per frame.
/// Retransmitting cached ciphertext costs zero CPU and guarantees zero AEAD nonce reuse.
///
/// Only data shards are cached: receivers NACK data shard indices, never FEC parity (whose
/// encoded `frag_idx` space overlaps data indices and previously overwrote cached data shards).
pub struct RetransmitCache {
    ttl_ms: u64,
    frames: HashMap<u32, CachedFrame>,
    expiry_order: VecDeque<(u64, u32)>,
}

struct CachedFrame {
    data: Vec<Option<Bytes>>,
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

    /// Caches one sealed `VideoData` shard `frag_idx` of a frame made of `data_shards` shards.
    pub fn insert_data_shard(
        &mut self,
        frame_id: u32,
        frag_idx: u16,
        data_shards: u16,
        sealed: Bytes,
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
            *slot = Some(sealed);
        }
    }

    /// Looks up all still-cached encrypted shards requested by a receiver NACK.
    /// An empty `missing_indices` list asks for the whole frame (the receiver saw none of it).
    pub fn lookup_nack(&mut self, nack: &NackPacket, now_ms: u64) -> Vec<Bytes> {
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

/// Receiver-side packet loss, delay gradient, NACK pacing, and LTR acknowledgement tracker.
pub struct LossTracker {
    /// Sliding window samples: (recv_ms, bytes_received, expected_in_window, lost_in_window)
    recv_samples: VecDeque<(u64, usize)>,
    loss_events: VecDeque<(u64, u32, u32)>, // (ts_ms, received_cnt, lost_cnt)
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
    /// Smoothed RTT in ms updated from Keepalive pongs.
    pub rtt_ms: u16,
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
            loss_events: VecDeque::with_capacity(128),
            prev_timing: None,
            last_packet_ms: 0,
            smoothed_gradient_ms: 0.0,
            last_nack_sent: HashMap::new(),
            confirmed_ltr_id: 0,
            last_acked_frame_id: 0,
            rtt_ms: 20,
        }
    }

    pub fn record_received_packet(&mut self, bytes: usize, sender_delta_ms: u16, now_ms: u64) {
        self.recv_samples.push_back((now_ms, bytes));
        self.loss_events.push_back((now_ms, 1, 0));
        self.last_packet_ms = now_ms;

        // Compute inter-frame one-way delay gradient ONLY when sender_delta_ms advances.
        // Multiple shards of the same frame share `sender_delta_ms` (`tx_diff == 0`), so comparing
        // intra-frame shards previously caused false positive queueing signals on Relay links!
        match self.prev_timing {
            Some((prev_tx, prev_rx)) if sender_delta_ms != prev_tx => {
                let tx_diff = sender_delta_ms.wrapping_sub(prev_tx) as i16 as i64;
                let rx_diff = now_ms.saturating_sub(prev_rx) as i64;
                if (1..1000).contains(&tx_diff) && rx_diff < 1000 {
                    let instant_grad = (rx_diff - tx_diff).clamp(-100, 100) as f32;
                    self.smoothed_gradient_ms =
                        self.smoothed_gradient_ms * 0.85 + instant_grad * 0.15;
                }
                self.prev_timing = Some((sender_delta_ms, now_ms));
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

    pub fn record_missing_shards(&mut self, lost_count: u32, now_ms: u64) {
        if lost_count > 0 {
            self.loss_events.push_back((now_ms, 0, lost_count));
            self.prune(now_ms);
        }
    }

    pub fn update_rtt(&mut self, sample_rtt_ms: u16) {
        let prev = self.rtt_ms as f32;
        self.rtt_ms = (prev * 0.75 + sample_rtt_ms as f32 * 0.25).round() as u16;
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

    pub fn loss_permille(&mut self, now_ms: u64) -> u16 {
        self.prune(now_ms);
        let mut rx_total = 0u64;
        let mut lost_total = 0u64;
        for &(_, rx, lost) in &self.loss_events {
            rx_total += rx as u64;
            lost_total += lost as u64;
        }
        let denom = rx_total + lost_total;
        if denom == 0 {
            return 0;
        }
        ((lost_total * 1000) / denom).min(1000) as u16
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
        while let Some(&(ts, _, _)) = self.loss_events.front() {
            if now_ms.saturating_sub(ts) > Self::WINDOW_MS {
                self.loss_events.pop_front();
            } else {
                break;
            }
        }
    }
}
