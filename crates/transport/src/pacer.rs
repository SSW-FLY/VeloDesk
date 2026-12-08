//! Leaky-bucket send pacer for media datagrams.
//!
//! Sending a whole encoded frame back-to-back makes a line-rate burst that overflows shallow
//! router / Wi-Fi queues and turns into packet loss. The pacer releases media at a bounded rate
//! instead: `PACING_FACTOR` x the target bitrate, raised when needed so the queued frame still
//! drains within one frame interval. Control packets (input, NACK, feedback) are never held, but
//! they consume budget so media yields to them.

use std::time::Duration;

#[derive(Debug, Clone)]
pub struct Pacer {
    rate_bps: u64,
    /// Drain rate planned when the backlog last grew; held until the queue empties so the
    /// backlog finishes on schedule instead of slowing down as it shrinks.
    drain_bps: u64,
    last_queued: usize,
    /// Available send budget in bytes (may go negative after a P0 packet).
    budget: f64,
    max_burst: f64,
    last_us: Option<u64>,
}

impl Pacer {
    /// WebRTC-style headroom over the encoder target bitrate.
    pub const PACING_FACTOR: f64 = 2.5;
    pub const MIN_RATE_BPS: u64 = 8_000_000;
    /// Burst allowance: at least this long at the pacing rate (timer granularity is ~1ms).
    const BURST_US: u64 = 1_500;
    const MIN_BURST_BYTES: f64 = 4.0 * 1500.0;

    pub fn new(rate_bps: u64) -> Self {
        let mut p = Self {
            rate_bps: 0,
            drain_bps: 0,
            last_queued: 0,
            budget: 0.0,
            max_burst: Self::MIN_BURST_BYTES,
            last_us: None,
        };
        p.set_rate(rate_bps);
        p.budget = p.max_burst;
        p
    }

    /// Pacing rate for `target_bps`, raised so `queued_bytes` drain within `frame_interval`,
    /// bounded relative to the link's target bitrate so a giant IDR on a constrained WAN/relay
    /// link spreads smoothly instead of blasting 250+ Mbps into a shallow router queue.
    pub fn rate_for(target_bps: u32, queued_bytes: usize, frame_interval: Duration) -> u64 {
        let base = (target_bps as f64 * Self::PACING_FACTOR) as u64;
        let max_drain = (target_bps as u64).saturating_mul(4).max(40_000_000);
        let drain = if frame_interval.is_zero() {
            0
        } else {
            (((queued_bytes as f64 * 8.0) / frame_interval.as_secs_f64()) as u64).min(max_drain)
        };
        base.max(drain).max(Self::MIN_RATE_BPS)
    }

    /// Re-plans the rate for the current backlog: raises `drain_bps` whenever the backlog grows
    /// (a new frame was queued), otherwise keeps the previous plan until the queue drains.
    pub fn update(&mut self, target_bps: u32, queued_bytes: usize, frame_interval: Duration) {
        if queued_bytes == 0 {
            self.drain_bps = 0;
        } else if queued_bytes > self.last_queued {
            self.drain_bps = self
                .drain_bps
                .max(Self::rate_for(target_bps, queued_bytes, frame_interval));
        }
        self.last_queued = queued_bytes;
        let rate = Self::rate_for(target_bps, 0, frame_interval).max(self.drain_bps);
        self.set_rate(rate);
    }

    /// Records the media bytes remaining after a drain pass so the next `update` accurately
    /// detects both an emptied queue (clearing any elevated IDR drain rate) and newly queued frames.
    pub fn on_drained(&mut self, remaining_bytes: usize) {
        if remaining_bytes == 0 {
            self.drain_bps = 0;
        }
        self.last_queued = remaining_bytes;
    }

    pub fn set_rate(&mut self, rate_bps: u64) {
        self.rate_bps = rate_bps.max(1);
        self.max_burst =
            ((self.rate_bps as f64 / 8.0) * Self::BURST_US as f64 / 1e6).max(Self::MIN_BURST_BYTES);
        self.budget = self.budget.min(self.max_burst);
    }

    pub fn rate_bps(&self) -> u64 {
        self.rate_bps
    }

    /// Accrues budget for the time elapsed since the last call.
    pub fn refill(&mut self, now_us: u64) {
        if let Some(last) = self.last_us {
            let dt = now_us.saturating_sub(last) as f64 / 1e6;
            self.budget = (self.budget + dt * self.rate_bps as f64 / 8.0).min(self.max_burst);
        }
        self.last_us = Some(now_us);
    }

    /// True if a media packet may be sent now.
    pub fn can_send(&self) -> bool {
        self.budget > 0.0
    }

    pub fn consume(&mut self, bytes: usize) {
        self.budget -= bytes as f64;
    }

    /// Time until the budget turns positive again (zero if it already is).
    pub fn time_until_ready(&self) -> Duration {
        if self.budget > 0.0 {
            return Duration::ZERO;
        }
        let secs = (-self.budget + 1.0) * 8.0 / self.rate_bps as f64;
        Duration::from_secs_f64(secs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_media_at_the_pacing_rate_with_bounded_bursts() {
        let rate = 100_000_000u64; // 100 Mbps = 12.5 KB/ms
        let mut p = Pacer::new(rate);
        p.refill(0);
        // Initial burst is bounded (~1.5ms worth), not the whole frame.
        let mut sent = 0usize;
        while p.can_send() {
            p.consume(1200);
            sent += 1200;
        }
        assert!(sent <= 20_000, "burst of {sent}B");

        // Over 10ms of 1ms ticks, ~125KB leave: the rate holds.
        let mut total = 0usize;
        for ms in 1..=10u64 {
            p.refill(ms * 1000);
            while p.can_send() {
                p.consume(1200);
                total += 1200;
            }
        }
        assert!(
            (115_000..=140_000).contains(&total),
            "sent {total}B in 10ms"
        );
        assert!(p.time_until_ready() > Duration::ZERO);
        assert!(p.time_until_ready() < Duration::from_millis(1));
    }

    #[test]
    fn backlog_rate_is_held_until_the_queue_drains() {
        let frame = Duration::from_micros(16_667);
        let mut p = Pacer::new(1);
        p.update(80_000_000, 600_000, frame);
        let planned = p.rate_bps();
        assert!(planned > 250_000_000);
        // Half drained: the plan holds (no slowdown as the backlog shrinks).
        p.update(80_000_000, 300_000, frame);
        assert_eq!(p.rate_bps(), planned);
        // Queue empty: back to the base rate (2.5x target).
        p.update(80_000_000, 0, frame);
        assert_eq!(p.rate_bps(), 200_000_000);
    }

    #[test]
    fn rate_rises_so_a_large_frame_drains_within_one_frame_interval() {
        let frame = Duration::from_micros(16_667);
        // 20 Mbps target: P-frames go at 50 Mbps.
        assert_eq!(Pacer::rate_for(20_000_000, 40_000, frame), 50_000_000);
        // High-bandwidth LAN (100 Mbps): a 600 KB IDR drains within one frame interval (~288 Mbps).
        let idr_lan = Pacer::rate_for(100_000_000, 600_000, frame);
        assert!((280_000_000..=300_000_000).contains(&idr_lan), "{idr_lan}");
        // Constrained link (10 Mbps): giant 600 KB IDR is capped at 4x target (40 Mbps floor)
        // instead of bursting 288 Mbps and overflowing router queues.
        let idr_wan = Pacer::rate_for(10_000_000, 600_000, frame);
        assert_eq!(idr_wan, 40_000_000);
        assert_eq!(Pacer::rate_for(100_000, 0, frame), Pacer::MIN_RATE_BPS);
    }

    #[test]
    fn on_drained_clears_stale_idr_rate_and_detects_mid_drain_backlog_growth() {
        let frame = Duration::from_micros(16_667);
        let mut p = Pacer::new(Pacer::MIN_RATE_BPS);
        // 1. A 600 KB IDR elevates drain_bps to the 40 Mbps cap, drains down to 30 KB, then empties.
        p.update(10_000_000, 600_000, frame);
        assert_eq!(p.rate_bps(), 40_000_000);
        p.update(10_000_000, 30_000, frame);
        p.on_drained(0);
        // Next small P-frame arrives immediately before an idle tick: must use base 25 Mbps, not 40 Mbps.
        p.update(10_000_000, 20_000, frame);
        assert_eq!(p.rate_bps(), 25_000_000);

        // 2. Partial drain followed by a new frame: total bytes (150 KB) < prior start (600 KB),
        //    yet grew from post-drain remainder (10 KB -> 150 KB) so drain_bps must rise.
        p.on_drained(0);
        p.update(10_000_000, 60_000, frame);
        let first_rate = p.rate_bps();
        p.on_drained(10_000);
        p.update(10_000_000, 150_000, frame);
        assert!(p.rate_bps() > first_rate);
    }
}
