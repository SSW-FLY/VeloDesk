use velodesk_protocol::{AdaptiveFecPolicy, FeedbackPacket};

/// Screen motion & zero-idle state machine for dramatic bandwidth savings + sharp static text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameAction {
    /// Skip encoding & sending completely (0 kbps when screen is static).
    Skip,
    /// Encode a regular motion frame at the current adaptive bitrate and VFR target FPS.
    EncodeNormal {
        target_bps: u32,
        target_fps: u8,
        fec_ratio_permille: u16,
    },
    /// Screen has been idle for >= 200ms: emit ONE high-clarity static refinement frame, then go idle.
    EncodeRefinement {
        refinement_bps: u32,
        fec_ratio_permille: u16,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbrConfig {
    pub min_bps: u32,
    pub max_bps: u32,
    pub initial_bps: u32,
    pub max_fps: u8,
    pub idle_refinement_delay_ms: u64,
}

impl Default for AbrConfig {
    fn default() -> Self {
        Self {
            min_bps: 500_000,         // 0.5 Mbps floor (keeps text readable even on terrible links)
            max_bps: 25_000_000,      // 25 Mbps ceiling (2K/4K 60fps crisp quality)
            initial_bps: 5_000_000,   // 5 Mbps fast start
            max_fps: 60,
            idle_refinement_delay_ms: 200,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdlePhase {
    Active,
    WaitingForRefinement { last_dirty_ms: u64 },
    IdleZeroBitrate,
}

/// Closed-loop AIMD congestion controller + zero-waste dynamic FEC + static refinement state machine.
pub struct AbrController {
    cfg: AbrConfig,
    fec_policy: AdaptiveFecPolicy,
    current_bps: u32,
    current_fec_ratio: f32,
    current_fps: u8,
    idle_phase: IdlePhase,
    last_feedback_ms: u64,
    last_confirmed_ltr_id: u16,
}

impl AbrController {
    pub fn new(cfg: AbrConfig) -> Self {
        Self {
            current_bps: cfg.initial_bps.clamp(cfg.min_bps, cfg.max_bps),
            current_fec_ratio: 0.0, // Start with 0% FEC waste on clean links
            current_fps: cfg.max_fps,
            idle_phase: IdlePhase::Active,
            last_feedback_ms: 0,
            last_confirmed_ltr_id: 0,
            fec_policy: AdaptiveFecPolicy::default(),
            cfg,
        }
    }

    pub fn current_bps(&self) -> u32 {
        self.current_bps
    }

    pub fn current_fec_ratio(&self) -> f32 {
        self.current_fec_ratio
    }

    pub fn current_fps(&self) -> u8 {
        self.current_fps
    }

    pub fn last_confirmed_ltr_id(&self) -> u16 {
        self.last_confirmed_ltr_id
    }

    /// Processes periodic receiver feedback (every 50–100ms) using GCC-inspired AIMD control.
    pub fn on_feedback(&mut self, fb: &FeedbackPacket, now_ms: u64) {
        self.last_feedback_ms = now_ms;
        if fb.acked_ltr_id != 0 {
            self.last_confirmed_ltr_id = fb.acked_ltr_id;
        }

        // 1. Adapt FEC ratio directly to measured loss (0% loss -> 0% FEC waste!).
        self.current_fec_ratio = self.fec_policy.ratio_for_loss_permille(fb.loss_permille);

        // 2. AIMD bitrate control: fast drop on queuing delay rise OR loss >= 2%, slow ramp when clean.
        let severe_congestion = fb.delay_gradient_ms >= 8 || fb.loss_permille >= 20;
        let mild_signal = fb.delay_gradient_ms >= 3 || fb.loss_permille > 0;

        if severe_congestion {
            // Fast multiplicative decrease (-25%) to drain router queue immediately.
            let reduced = ((self.current_bps as f64) * 0.75) as u32;
            self.current_bps = reduced.max(self.cfg.min_bps);
            // Smoothly step FPS down under severe congestion to protect frame clarity & latency.
            if self.current_bps <= 1_500_000 {
                self.current_fps = (self.cfg.max_fps / 2).max(20);
            }
        } else if !mild_signal {
            // Slow additive/proportional ramp-up (+8% or +400 kbps, whichever is larger).
            let bump = ((self.current_bps as f64) * 0.08) as u32;
            let next = self.current_bps.saturating_add(bump.max(400_000));
            self.current_bps = next.min(self.cfg.max_bps);
            self.current_fps = self.cfg.max_fps;
        }
    }

    /// Evaluates what the screen capturer/encoder should do on the current tick:
    /// - `screen_dirty`: true if DXGI DirtyRects / ScreenCaptureKit reports pixel changes
    /// - `dirty_area_ratio`: fraction of screen area changed (0.0..=1.0), drives VFR smoothing
    pub fn decide_frame(
        &mut self,
        screen_dirty: bool,
        dirty_area_ratio: f32,
        now_ms: u64,
    ) -> FrameAction {
        let fec_permille = (self.current_fec_ratio * 1000.0).round() as u16;

        if screen_dirty {
            self.idle_phase = IdlePhase::WaitingForRefinement {
                last_dirty_ms: now_ms,
            };
            // Dynamic VFR: small cursor/typing updates use 30fps, scrolling/video snaps to max_fps!
            let target_fps = if dirty_area_ratio < 0.03 {
                self.current_fps.min(30)
            } else {
                self.current_fps
            };
            return FrameAction::EncodeNormal {
                target_bps: self.current_bps,
                target_fps,
                fec_ratio_permille: fec_permille,
            };
        }

        match self.idle_phase {
            IdlePhase::Active => {
                self.idle_phase = IdlePhase::WaitingForRefinement {
                    last_dirty_ms: now_ms,
                };
                FrameAction::Skip
            }
            IdlePhase::WaitingForRefinement { last_dirty_ms } => {
                if now_ms.saturating_sub(last_dirty_ms) >= self.cfg.idle_refinement_delay_ms {
                    self.idle_phase = IdlePhase::IdleZeroBitrate;
                    // Give the single static refinement frame extra bitrate headroom for razor-sharp text.
                    let refinement_bps = ((self.current_bps as f64) * 1.5) as u32;
                    FrameAction::EncodeRefinement {
                        refinement_bps: refinement_bps.min(self.cfg.max_bps),
                        fec_ratio_permille: fec_permille,
                    }
                } else {
                    FrameAction::Skip
                }
            }
            IdlePhase::IdleZeroBitrate => FrameAction::Skip,
        }
    }
}
