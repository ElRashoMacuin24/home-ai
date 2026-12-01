use std::collections::VecDeque;

use serde::Serialize;

#[derive(Debug, Default, Serialize)]
pub struct TimingStats {
    pub samples: usize,
    pub p50: Option<f64>,
    pub p95: Option<f64>,
    pub max: Option<f64>,
}

#[derive(Debug, Default, Serialize)]
pub struct RenderReport {
    pub adapter: String,
    pub backend: String,
    pub present_mode: String,
    pub monitor_refresh_hz: Option<f64>,
    pub width: u32,
    pub height: u32,
    pub windows: usize,
    pub handoffs: u64,
    pub presented_frames: u64,
    pub secondary_frames: u64,
    pub skipped_frames: u64,
    pub cpu_render_ms: TimingStats,
    pub gpu_render_ms: TimingStats,
    pub surface_acquire_ms: TimingStats,
    pub present_interval_ms: TimingStats,
    pub state_to_present_ms: TimingStats,
    pub wake_to_present_ms: TimingStats,
    pub speech_to_present_ms: TimingStats,
}

#[derive(Default)]
pub(crate) struct Samples(VecDeque<f64>);

impl Samples {
    pub(crate) fn push(&mut self, sample: f64) {
        const LIMIT: usize = 4096;
        if self.0.len() == LIMIT {
            self.0.pop_front();
        }
        self.0.push_back(sample);
    }

    pub(crate) fn stats(&self) -> TimingStats {
        let mut sorted: Vec<f64> = self.0.iter().copied().collect();
        sorted.sort_unstable_by(f64::total_cmp);
        let rank = |fraction: f64| {
            sorted
                .get(((sorted.len() as f64 * fraction).ceil() as usize).saturating_sub(1))
                .copied()
        };
        TimingStats {
            samples: sorted.len(),
            p50: rank(0.50),
            p95: rank(0.95),
            max: sorted.last().copied(),
        }
    }
}

#[derive(Default)]
pub(crate) struct Measures {
    pub(crate) cpu: Samples,
    pub(crate) gpu: Samples,
    pub(crate) acquire: Samples,
    pub(crate) interval: Samples,
    pub(crate) state: Samples,
    pub(crate) wake: Samples,
    pub(crate) speech: Samples,
}
