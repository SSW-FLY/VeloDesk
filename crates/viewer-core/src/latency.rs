//! Per-frame pipeline latency: host capture -> viewer decoded, broken down by stage.
//!
//! Stages per frame:
//! - host: capture -> handed to the transport (capture, encode, queueing), measured on the host
//!   and carried in the frame;
//! - network: RTT/2 (one-way estimate; clocks are not synchronised) plus first packet -> frame
//!   complete and decodable (pacing spread, FEC, NACK retransmits, reordering waits);
//! - decode: waiting in the decoder queue plus decoding.
//!
//! Presentation adds at most one display refresh on top.

use std::collections::VecDeque;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LatencySample {
    pub host_ms: f32,
    pub network_ms: f32,
    pub decode_ms: f32,
}

impl LatencySample {
    pub fn total_ms(&self) -> f32 {
        self.host_ms + self.network_ms + self.decode_ms
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LatencySummary {
    pub samples: usize,
    pub total_p50_ms: f32,
    pub total_p99_ms: f32,
    pub host_p50_ms: f32,
    pub network_p50_ms: f32,
    pub decode_p50_ms: f32,
}

pub struct LatencyStats {
    window: VecDeque<LatencySample>,
    capacity: usize,
}

impl LatencyStats {
    pub fn new(capacity: usize) -> Self {
        Self {
            window: VecDeque::with_capacity(capacity),
            capacity: capacity.max(1),
        }
    }

    pub fn push(&mut self, sample: LatencySample) {
        if self.window.len() == self.capacity {
            self.window.pop_front();
        }
        self.window.push_back(sample);
    }

    pub fn summary(&self) -> LatencySummary {
        if self.window.is_empty() {
            return LatencySummary::default();
        }
        let pct = |mut v: Vec<f32>, p: f32| -> f32 {
            v.sort_by(|a, b| a.total_cmp(b));
            // Nearest-rank percentile.
            let rank = (p * v.len() as f32).ceil().max(1.0) as usize;
            v[rank.min(v.len()) - 1]
        };
        let total: Vec<f32> = self.window.iter().map(|s| s.total_ms()).collect();
        LatencySummary {
            samples: self.window.len(),
            total_p50_ms: pct(total.clone(), 0.50),
            total_p99_ms: pct(total, 0.99),
            host_p50_ms: pct(self.window.iter().map(|s| s.host_ms).collect(), 0.50),
            network_p50_ms: pct(self.window.iter().map(|s| s.network_ms).collect(), 0.50),
            decode_p50_ms: pct(self.window.iter().map(|s| s.decode_ms).collect(), 0.50),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_over_a_sliding_window() {
        let mut s = LatencyStats::new(100);
        for i in 0..200 {
            // The first 100 samples (slow) fall out of the window.
            let slow = if i < 100 { 100.0 } else { 0.0 };
            s.push(LatencySample {
                host_ms: 4.0 + slow,
                network_ms: 6.0,
                decode_ms: if i >= 198 { 40.0 } else { 2.0 },
            });
        }
        let sum = s.summary();
        assert_eq!(sum.samples, 100);
        assert_eq!(sum.total_p50_ms, 12.0);
        assert_eq!(sum.host_p50_ms, 4.0);
        assert_eq!(sum.network_p50_ms, 6.0);
        assert_eq!(sum.decode_p50_ms, 2.0);
        assert_eq!(
            sum.total_p99_ms, 50.0,
            "the worst 2% (40ms decode spikes) show in p99"
        );
    }
}
