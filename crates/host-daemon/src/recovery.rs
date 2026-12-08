//! Host-side loss recovery: LTR refresh vs IDR, and when to run the encoder loss-resilient.
//!
//! A viewer that lost a frame asks for a resync point. If it still holds a confirmed Long Term
//! Reference frame (`preferred_ltr_id != 0`) and the encoder runs with LTRs, the host answers with
//! an LTR refresh: a small P-frame predicted from that LTR, instead of a large IDR that would
//! burst the link and often cause the next loss.
//!
//! LTR support on VideoToolbox needs low-latency rate control, which roughly doubles encode time,
//! so the encoder only runs loss-resilient on relayed paths or after repeated losses, and drops
//! back to the fast mode once the path has been clean for a while.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// What the encoder should emit in answer to a viewer resync request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecoveryAction {
    /// Request throttled (an answer to a recent request is already on its way).
    None,
    Idr,
    /// LTR refresh from the viewer-confirmed LTR with this protocol ID.
    LtrRefresh(u16),
}

pub(crate) struct RecoveryPolicy {
    /// Whether this host's encoder platform supports LTR loss-resilient mode.
    ltr_capable: bool,
    /// Relayed paths are lossy and high-RTT: always loss-resilient when supported.
    forced: bool,
    loss_resilient: bool,
    recent_requests: VecDeque<Instant>,
    last_request: Option<Instant>,
    last_idr: Option<Instant>,
    last_ltr: Option<Instant>,
}

impl RecoveryPolicy {
    /// Requests within this window count towards switching to loss-resilient mode.
    const LOSS_WINDOW: Duration = Duration::from_secs(10);
    const LOSSES_TO_ENABLE: usize = 2;
    /// Clean time after which a loss-triggered resilient mode returns to the fast encoder.
    const CLEAN_TO_DISABLE: Duration = Duration::from_secs(60);
    const IDR_THROTTLE: Duration = Duration::from_millis(350);
    const LTR_THROTTLE: Duration = Duration::from_millis(150);

    pub fn new(is_relay: bool, ltr_capable: bool) -> Self {
        let forced = is_relay && ltr_capable;
        Self {
            ltr_capable,
            forced,
            loss_resilient: forced,
            recent_requests: VecDeque::new(),
            last_request: None,
            last_idr: None,
            last_ltr: None,
        }
    }

    /// Disables loss-resilient mode switching when the hardware encoder reports no LTR support
    /// (e.g. legacy Intel Macs without low-latency rate control), avoiding useless recreations.
    pub fn disable_ltr(&mut self) {
        self.ltr_capable = false;
        self.forced = false;
        self.loss_resilient = false;
    }

    #[cfg(test)]
    pub fn loss_resilient(&self) -> bool {
        self.loss_resilient
    }

    /// Handles a viewer resync request. `encoder_ltr` tells whether the running encoder emits
    /// LTRs (an LTR refresh is impossible otherwise).
    pub fn on_resync_request(
        &mut self,
        preferred_ltr_id: u16,
        encoder_ltr: bool,
        now: Instant,
    ) -> RecoveryAction {
        if preferred_ltr_id != 0 && encoder_ltr {
            let throttled = self
                .last_ltr
                .is_some_and(|t| now.duration_since(t) < Self::LTR_THROTTLE)
                || self
                    .last_idr
                    .is_some_and(|t| now.duration_since(t) < Self::LTR_THROTTLE);
            if throttled {
                return RecoveryAction::None;
            }
            self.record_accepted_request(now);
            self.last_ltr = Some(now);
            return RecoveryAction::LtrRefresh(preferred_ltr_id);
        }
        if self
            .last_idr
            .is_some_and(|t| now.duration_since(t) < Self::IDR_THROTTLE)
        {
            return RecoveryAction::None;
        }
        self.record_accepted_request(now);
        self.last_idr = Some(now);
        RecoveryAction::Idr
    }

    fn record_accepted_request(&mut self, now: Instant) {
        self.last_request = Some(now);
        self.recent_requests.push_back(now);
        self.prune(now);
        if self.ltr_capable
            && !self.loss_resilient
            && self.recent_requests.len() >= Self::LOSSES_TO_ENABLE
        {
            self.loss_resilient = true;
        }
    }

    /// Re-evaluates the encoder mode; returns the mode to run with.
    pub fn poll(&mut self, now: Instant) -> bool {
        self.prune(now);
        if self.loss_resilient
            && !self.forced
            && self
                .last_request
                .is_none_or(|t| now.duration_since(t) >= Self::CLEAN_TO_DISABLE)
        {
            self.loss_resilient = false;
        }
        self.loss_resilient
    }

    fn prune(&mut self, now: Instant) {
        while self
            .recent_requests
            .front()
            .is_some_and(|&t| now.duration_since(t) > Self::LOSS_WINDOW)
        {
            self.recent_requests.pop_front();
        }
    }
}

/// Maps encoder LTR tokens to the 16-bit LTR IDs carried in `VideoFramePayload::ltr_mark_id`.
pub(crate) struct LtrBook {
    next_id: u16,
    entries: VecDeque<(u16, u64)>,
}

impl LtrBook {
    const CAPACITY: usize = 512;

    pub fn new() -> Self {
        Self {
            next_id: 1,
            entries: VecDeque::new(),
        }
    }

    /// Records a new LTR frame and returns the ID to send with it.
    pub fn assign(&mut self, token: u64) -> u16 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.entries.retain(|&(e, _)| e != id);
        self.entries.push_back((id, token));
        while self.entries.len() > Self::CAPACITY {
            self.entries.pop_front();
        }
        id
    }

    pub fn token(&self, id: u16) -> Option<u64> {
        self.entries
            .iter()
            .rev()
            .find(|&&(e, _)| e == id)
            .map(|&(_, t)| t)
    }

    /// An IDR or a new encoder invalidates every earlier LTR.
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ltr_refresh_when_viewer_holds_an_ltr_and_encoder_supports_it() {
        let t0 = Instant::now();
        let mut p = RecoveryPolicy::new(true, true);
        assert!(p.loss_resilient());
        assert_eq!(
            p.on_resync_request(7, true, t0),
            RecoveryAction::LtrRefresh(7)
        );
        // Throttled while the refresh is in flight.
        assert_eq!(
            p.on_resync_request(7, true, t0 + Duration::from_millis(50)),
            RecoveryAction::None
        );
        assert_eq!(
            p.on_resync_request(7, true, t0 + Duration::from_millis(200)),
            RecoveryAction::LtrRefresh(7)
        );
        // Decoder reset on the viewer (no LTR) or no LTR support -> IDR.
        assert_eq!(
            p.on_resync_request(0, true, t0 + Duration::from_millis(300)),
            RecoveryAction::Idr
        );
        // Right after an IDR, an in-flight LTR request is throttled instead of piling on.
        assert_eq!(
            p.on_resync_request(7, true, t0 + Duration::from_millis(350)),
            RecoveryAction::None
        );
        assert_eq!(
            p.on_resync_request(7, false, t0 + Duration::from_millis(700)),
            RecoveryAction::Idr
        );
    }

    #[test]
    fn repeated_losses_enable_resilient_mode_and_clean_path_disables_it() {
        let t0 = Instant::now();
        let mut p = RecoveryPolicy::new(false, true);
        assert!(!p.poll(t0));
        assert_eq!(p.on_resync_request(0, false, t0), RecoveryAction::Idr);
        // A throttled duplicate from the same loss event must not flip resilient mode on.
        assert_eq!(
            p.on_resync_request(0, false, t0 + Duration::from_millis(100)),
            RecoveryAction::None
        );
        assert!(!p.poll(t0 + Duration::from_millis(100)), "throttled duplicate does not switch modes");
        p.on_resync_request(0, false, t0 + Duration::from_secs(3));
        assert!(p.poll(t0 + Duration::from_secs(3)));
        assert!(
            p.poll(t0 + Duration::from_secs(40)),
            "hysteresis keeps the mode"
        );
        assert!(!p.poll(t0 + Duration::from_secs(64)));

        // Losses far apart never switch modes.
        let mut q = RecoveryPolicy::new(false, true);
        q.on_resync_request(0, false, t0);
        q.on_resync_request(0, false, t0 + Duration::from_secs(30));
        assert!(!q.poll(t0 + Duration::from_secs(30)));

        // Relayed paths stay resilient when LTR is supported.
        let mut r = RecoveryPolicy::new(true, true);
        assert!(r.poll(t0 + Duration::from_secs(3600)));

        // Non-LTR platforms (Windows, legacy Intel Macs) never enable resilient mode.
        let mut w = RecoveryPolicy::new(true, false);
        assert!(!w.loss_resilient());
        assert_eq!(w.on_resync_request(0, false, t0), RecoveryAction::Idr);
        assert_eq!(
            w.on_resync_request(0, false, t0 + Duration::from_secs(1)),
            RecoveryAction::Idr
        );
        assert!(!w.poll(t0 + Duration::from_secs(1)));
    }

    #[test]
    fn ltr_book_maps_ids_to_tokens_and_clears_on_idr() {
        let mut b = LtrBook::new();
        let a = b.assign(100);
        let c = b.assign(200);
        assert_ne!(a, 0);
        assert_eq!(b.token(a), Some(100));
        assert_eq!(b.token(c), Some(200));
        b.clear();
        assert_eq!(b.token(a), None);
        for i in 0..2000u64 {
            let id = b.assign(i);
            assert_ne!(id, 0, "0 means 'no LTR' on the wire");
            assert_eq!(b.token(id), Some(i));
        }
    }
}
