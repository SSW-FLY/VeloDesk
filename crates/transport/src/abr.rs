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
    /// Screen has been idle for >= 180-200ms: emit ONE high-clarity static refinement frame, then go idle.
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
            min_bps: 1_200_000,        // 1.2 Mbps floor
            max_bps: 100_000_000,      // 100 Mbps ceiling for native 4K@60~120fps LAN/P2P
            initial_bps: 10_000_000,   // 10 Mbps crisp start, ramps smoothly to 100+ Mbps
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

/// Closed-loop BPP-aware AIMD congestion controller + zero-waste dynamic FEC + static refinement + DRS.
pub struct AbrController {
    cfg: AbrConfig,
    fec_policy: AdaptiveFecPolicy,
    video_width: u16,
    video_height: u16,
    current_bps: u32,
    current_fec_ratio: f32,
    current_fps: u8,
    current_drs_scale: f32,
    idle_phase: IdlePhase,
    last_feedback_ms: u64,
    last_decrease_ms: u64,
    last_confirmed_ltr_id: u16,
}

impl AbrController {
    pub fn new(cfg: AbrConfig) -> Self {
        Self {
            current_bps: cfg.initial_bps.clamp(cfg.min_bps, cfg.max_bps),
            current_fec_ratio: 0.0,
            current_fps: cfg.max_fps,
            current_drs_scale: 1.0,
            video_width: 1920,
            video_height: 1080,
            idle_phase: IdlePhase::Active,
            last_feedback_ms: 0,
            last_decrease_ms: 0,
            last_confirmed_ltr_id: 0,
            fec_policy: AdaptiveFecPolicy::default(),
            cfg,
        }
    }

    /// Updates active desktop resolution so FPS stepping and DRS scale accurately with pixel count (1080p/2K/4K/5K).
    pub fn set_video_geometry(&mut self, width: u16, height: u16) {
        if width > 0 && height > 0 {
            self.video_width = width;
            self.video_height = height;
            self.recompute_fps_and_drs();
        }
    }

    /// Updates negotiated max FPS ceiling (e.g., 60 vs 120fps after capability exchange).
    pub fn set_max_fps(&mut self, max_fps: u8) {
        self.cfg.max_fps = max_fps.clamp(15, 144);
        self.recompute_fps_and_drs();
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

    /// Recommended Dynamic Resolution Scaling factor (1.0 = native, 0.667 = 2K from 4K, 0.5 = 1080p from 4K).
    pub fn recommended_drs_scale(&self) -> f32 {
        self.current_drs_scale
    }

    pub fn last_confirmed_ltr_id(&self) -> u16 {
        self.last_confirmed_ltr_id
    }

    /// Equivalent 1080p bitrate normalized by pixel complexity (`(pixels / 1080p)^0.75`).
    /// Empirical 0.75 exponent matches HEVC/AV1 rate-distortion scaling across 1080p -> 2K -> 4K.
    fn equivalent_1080p_bps(&self) -> f64 {
        let pixels = (self.video_width as f64) * (self.video_height as f64);
        let ratio = (pixels / 2_073_600.0).max(0.5);
        (self.current_bps as f64) / ratio.powf(0.75)
    }

    fn recompute_fps_and_drs(&mut self) {
        let eq = self.equivalent_1080p_bps();

        // Scale FPS smoothly by bits-per-pixel budget so 4K never starves into macroblocks.
        self.current_fps = if eq <= 2_000_000.0 {
            self.cfg.max_fps.min(20)
        } else if eq <= 3_500_000.0 {
            self.cfg.max_fps.min(25)
        } else if eq <= 6_500_000.0 {
            self.cfg.max_fps.min(30)
        } else if eq <= 10_000_000.0 {
            self.cfg.max_fps.min(45)
        } else if eq <= 16_000_000.0 {
            self.cfg.max_fps.min(60)
        } else if eq <= 24_000_000.0 {
            self.cfg.max_fps.min(90)
        } else {
            self.cfg.max_fps
        };

        // Hysteresis-guarded DRS recommendation for >1080p displays when link bandwidth collapses.
        if self.video_width >= 3200 {
            self.current_drs_scale = if self.current_drs_scale >= 0.95 {
                if eq < 2_400_000.0 {
                    0.667
                } else {
                    1.0
                }
            } else if self.current_drs_scale >= 0.6 {
                if eq >= 3_600_000.0 {
                    1.0
                } else if eq < 1_300_000.0 {
                    0.5
                } else {
                    0.667
                }
            } else if eq >= 2_200_000.0 {
                0.667
            } else {
                0.5
            };
        } else {
            self.current_drs_scale = 1.0;
        }
    }

    /// Processes periodic receiver feedback (every 50ms) using GCC-inspired AIMD control.
    pub fn on_feedback(&mut self, fb: &FeedbackPacket, now_ms: u64) {
        self.last_feedback_ms = now_ms;
        if fb.acked_ltr_id != 0 {
            self.last_confirmed_ltr_id = fb.acked_ltr_id;
        }

        // 1. Adapt Striped FEC ratio directly to measured loss (0% loss -> 0% overhead!).
        self.current_fec_ratio = self.fec_policy.ratio_for_loss_permille(fb.loss_permille);

        // 2. AIMD bitrate control with 300ms decrease cooldown.
        //    Distinguish true queueing congestion (delay gradient rising or severe loss) from
        //    non-congestive Wi-Fi/WAN random loss (zero queueing gradient -> let adaptive FEC
        //    repair loss while holding bitrate steady instead of crushing 4K clarity).
        let severe_congestion = fb.delay_gradient_ms >= 15
            || fb.loss_permille >= 80
            || (fb.loss_permille >= 30 && fb.delay_gradient_ms >= 6);
        let mild_signal = fb.delay_gradient_ms >= 6 || fb.loss_permille >= 10;

        if severe_congestion {
            if self.last_decrease_ms == 0 || now_ms.saturating_sub(self.last_decrease_ms) >= 300 {
                self.last_decrease_ms = now_ms;
                let reduced = ((self.current_bps as f64) * 0.80) as u32;
                self.current_bps = reduced.max(self.cfg.min_bps);
            }
        } else if !mild_signal {
            // Application-limited climb guard: never inflate target_bps to 100+ Mbps on a static
            // or lightly-loaded desktop (recv_bps << current_bps), otherwise the first sudden scroll
            // would emit a massive burst that overflows the link queue.
            let recv_bps = fb.recv_bps as u64;
            let cur_bps = self.current_bps as u64;
            let app_limited = recv_bps.saturating_mul(100) < cur_bps.saturating_mul(55);
            if !app_limited {
                let rate = if self.current_bps >= 8_000_000 { 0.10 } else { 0.06 };
                let bump = ((self.current_bps as f64) * rate) as u32;
                let throughput_cap = recv_bps
                    .saturating_mul(3)
                    .saturating_div(2)
                    .max(self.cfg.initial_bps as u64)
                    .min(self.cfg.max_bps as u64) as u32;
                let next = self.current_bps.saturating_add(bump.max(350_000));
                self.current_bps = next.min(throughput_cap).min(self.cfg.max_bps);
            }
        }

        self.recompute_fps_and_drs();
    }

    /// Evaluates what the screen capturer/encoder should do on the current tick.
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
            // Dynamic VFR: small cursor/typing updates save bits at <=30fps; scrolling/video snaps to max_fps!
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
                    // Give the static refinement P-frame generous bitrate headroom for razor-sharp 4K text.
                    let min_refine = if self.video_width >= 3200 {
                        16_000_000.0
                    } else {
                        6_000_000.0
                    };
                    let refinement_bps = ((self.current_bps as f64) * 1.8).max(min_refine) as u32;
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
