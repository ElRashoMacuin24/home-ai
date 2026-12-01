use std::time::{Duration, Instant};

use super::input::Detection;

const PLAYBACK_CALIBRATION: Duration = Duration::from_millis(90);

#[derive(Clone, Copy)]
pub enum Action {
    Continue,
    Hold,
    Resume,
    Interrupt(Instant),
}

/// Briefly suspend submission on sustained post-AEC energy. Silero confirms
/// speech before the turn is cancelled, so a transient does not lose the reply.
pub struct BargeGate {
    noise_rms: f32,
    candidate: Option<Instant>,
    held: Option<Hold>,
    rearm_after_quiet: bool,
    playback_started: Option<Instant>,
    playback_mic_rms: f32,
}

struct Hold {
    started: Instant,
    last_near_end: Instant,
}

impl Default for BargeGate {
    fn default() -> Self {
        Self {
            noise_rms: 0.0015,
            candidate: None,
            held: None,
            rearm_after_quiet: false,
            playback_started: None,
            playback_mic_rms: 0.0,
        }
    }
}

impl BargeGate {
    pub fn quiet_playback_mic(&self, now: Instant) -> bool {
        self.playback_started
            .is_some_and(|start| now.saturating_duration_since(start) >= PLAYBACK_CALIBRATION)
            && self.playback_mic_rms <= 0.002
    }

    pub fn update(
        &mut self,
        detected: Detection,
        has_answer: bool,
        playing: bool,
        now: Instant,
    ) -> Action {
        if let Some(onset) = detected.started {
            let onset = self
                .candidate
                .map_or(onset, |candidate| onset.min(candidate));
            self.clear();
            return if has_answer {
                Action::Interrupt(onset)
            } else {
                Action::Continue
            };
        }
        if !playing {
            if !detected.speaking && detected.rms < 0.04 {
                self.noise_rms = self.noise_rms * 0.995 + detected.rms * 0.005;
            }
            self.playback_started = None;
            self.playback_mic_rms = 0.0;
            return if self.clear() {
                Action::Resume
            } else {
                Action::Continue
            };
        }
        let threshold = (self.noise_rms * 4.0 + 0.002).max(0.005);
        let started = *self.playback_started.get_or_insert(now);
        let settled = now.saturating_duration_since(started) >= PLAYBACK_CALIBRATION;
        if !settled {
            self.playback_mic_rms = self.playback_mic_rms.max(detected.mic_rms);
        }
        // AEC can briefly suppress the start of genuine double-talk. In a quiet
        // route, a microphone level above the observed echo can also hold audio.
        let mic_threshold = (self.playback_mic_rms * 3.0 + threshold).max(0.008);
        let energy = detected.rms >= threshold || settled && detected.mic_rms >= mic_threshold;
        let quiet_playback = self.quiet_playback_mic(now);
        if let Some(held) = &mut self.held {
            if quiet_playback && detected.mic_rms >= mic_threshold {
                held.last_near_end = now;
            }
            let elapsed = now.saturating_duration_since(held.started);
            let near_end_recent = quiet_playback
                && now.saturating_duration_since(held.last_near_end) < Duration::from_millis(80);
            if elapsed >= Duration::from_millis(165)
                && (!near_end_recent || elapsed >= Duration::from_millis(360))
            {
                self.clear();
                self.rearm_after_quiet = true;
                return Action::Resume;
            }
            return Action::Continue;
        }
        let strong_near_end = quiet_playback && detected.mic_rms >= mic_threshold * 1.4;
        if !energy {
            self.candidate = None;
            self.rearm_after_quiet = false;
        } else if !self.rearm_after_quiet {
            let onset = *self.candidate.get_or_insert(detected.at);
            if strong_near_end
                || detected.at.saturating_duration_since(onset) >= Duration::from_millis(10)
            {
                self.held = Some(Hold {
                    started: now,
                    last_near_end: now,
                });
                return Action::Hold;
            }
        }
        Action::Continue
    }

    fn clear(&mut self) -> bool {
        self.candidate = None;
        self.rearm_after_quiet = false;
        self.held.take().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sustained_energy_holds_then_confirmed_speech_interrupts() {
        let mut gate = BargeGate::default();
        let at = Instant::now();
        let block = |ms, started| Detection {
            at: at + Duration::from_millis(ms),
            rms: 0.06,
            mic_rms: 0.06,
            started,
            speaking: started.is_some(),
            pause_samples: 0,
            wake: None,
        };
        assert!(matches!(
            gate.update(block(0, None), true, true, at),
            Action::Continue
        ));
        assert!(matches!(
            gate.update(block(10, None), true, true, at + Duration::from_millis(10)),
            Action::Hold
        ));
        assert!(
            matches!(gate.update(block(40, Some(at + Duration::from_millis(30))), true, true, at + Duration::from_millis(40)), Action::Interrupt(onset) if onset == at)
        );
    }

    #[test]
    fn a_non_speech_transient_resumes_playback_and_rearms_after_quiet() {
        let mut gate = BargeGate::default();
        let origin = Instant::now();
        let mut update = |ms, rms| {
            let at = origin + Duration::from_millis(ms);
            gate.update(
                Detection {
                    at,
                    rms,
                    mic_rms: rms,
                    started: None,
                    speaking: false,
                    pause_samples: 0,
                    wake: None,
                },
                true,
                true,
                at,
            )
        };
        assert!(matches!(update(0, 0.06), Action::Continue));
        assert!(matches!(update(10, 0.06), Action::Hold));
        assert!(matches!(update(175, 0.06), Action::Resume));
        assert!(matches!(update(200, 0.06), Action::Continue));
        assert!(matches!(update(210, 0.0), Action::Continue));
        assert!(matches!(update(220, 0.06), Action::Continue));
        assert!(matches!(update(230, 0.06), Action::Hold));
    }

    #[test]
    fn quiet_playback_reference_allows_an_initially_suppressed_interruption() {
        let mut gate = BargeGate::default();
        let origin = Instant::now();
        let mut update = |ms, mic_rms| {
            let at = origin + Duration::from_millis(ms);
            gate.update(
                Detection {
                    at,
                    rms: 0.0,
                    mic_rms,
                    started: None,
                    speaking: false,
                    pause_samples: 0,
                    wake: None,
                },
                true,
                true,
                at,
            )
        };
        assert!(matches!(update(0, 0.001), Action::Continue));
        assert!(matches!(update(70, 0.001), Action::Continue));
        assert!(matches!(update(120, 0.018), Action::Hold));
        assert!(matches!(update(130, 0.018), Action::Continue));
        assert!(matches!(update(300, 0.018), Action::Continue));
        assert!(matches!(update(390, 0.0), Action::Resume));
    }
}
