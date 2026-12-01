//! Native terminal face driven by local voice telemetry.

mod agents;
mod app;
mod cli;
mod clipboard;
mod folder;
mod gpu;
mod metrics;
mod permissions;
mod scene;
mod settings;
mod swarm;

pub use agents::{AgentMenu, AgentProfile};
pub use app::run;
pub use cli::run_cli;
pub use home_proto::FaceState;
pub use home_ui::ThemePreset;
pub use metrics::{RenderReport, TimingStats};
pub use permissions::{ApprovalView, PermissionAction, PermissionsMenu, PermissionsView};
pub use settings::{AssistantSettings, ModelChoice, SettingsMenu};
pub use swarm::{SwarmMenu, SwarmProject, SwarmRequest, SwarmRoster};

use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

#[derive(Clone, Debug)]
pub struct LatencyRow {
    pub label: String,
    pub last_us: Option<u64>,
    pub p50_us: Option<u64>,
    pub p95_us: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct Card {
    pub label: String,
    pub value: String,
    pub detail: String,
    pub due_unix_ms: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct DisplaySnapshot {
    pub assistant: Option<String>,
    pub room: String,
    pub transcript: String,
    pub response: String,
    pub activity: Vec<String>,
    pub latencies: Vec<LatencyRow>,
    pub card: Option<Card>,
}

impl Default for DisplaySnapshot {
    fn default() -> Self {
        Self {
            assistant: None,
            room: "LOCAL".into(),
            transcript: String::new(),
            response: String::new(),
            activity: Vec::new(),
            latencies: Vec::new(),
            card: None,
        }
    }
}

struct Shared {
    origin: Instant,
    state: AtomicU64,
    amplitude: AtomicU32,
    wake: AtomicU64,
    speech: AtomicU64,
    handoff: AtomicU64,
    ready: AtomicBool,
    finished: AtomicBool,
    permissions_command: AtomicU64,
    snapshot: Mutex<DisplaySnapshot>,
    revision: AtomicU64,
    sound: Mutex<(String, f32)>,
}

/// Shares only the latest display state with the render thread.
#[derive(Clone)]
pub struct DisplayHandle(Arc<Shared>);

impl DisplayHandle {
    pub fn new() -> Self {
        Self(Arc::new(Shared {
            origin: Instant::now(),
            state: AtomicU64::new(state_index(FaceState::Idle)),
            amplitude: AtomicU32::new(0),
            wake: AtomicU64::new(0),
            speech: AtomicU64::new(0),
            handoff: AtomicU64::new(0),
            ready: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            permissions_command: AtomicU64::new(0),
            snapshot: Mutex::new(DisplaySnapshot::default()),
            revision: AtomicU64::new(0),
            sound: Mutex::new(("amber".into(), 0.12)),
        }))
    }

    pub fn set_state(&self, state: FaceState) {
        self.set_state_at(state, Instant::now());
    }

    /// Publishes a state transition from a worker or callback without a lock.
    pub fn set_state_at(&self, state: FaceState, at: Instant) {
        let index = state_index(state);
        let stamp = self.stamp(at).min(u64::MAX >> 3);
        let _ = self
            .0
            .state
            .try_update(Ordering::Release, Ordering::Relaxed, |old| {
                (old & 7 != index && old >> 3 <= stamp).then_some((stamp << 3) | index)
            });
    }

    /// Publishes the most recent PCM amplitude without a lock or allocation.
    pub fn set_amplitude(&self, amplitude: f32) {
        let amplitude = if amplitude.is_finite() {
            amplitude.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.0
            .amplitude
            .store(amplitude.to_bits(), Ordering::Relaxed);
    }

    /// Wakes the visual indicator even if a subsequent state is already published.
    pub fn mark_wake(&self, detected_at: Instant) {
        self.0
            .wake
            .fetch_max(self.stamp(detected_at), Ordering::Release);
    }

    /// Records the estimated start of speech for the next Listening presentation.
    pub fn mark_speech(&self, onset: Instant) {
        self.0
            .speech
            .fetch_max(self.stamp(onset), Ordering::Release);
    }

    /// Starts the local CRT transition when the network route changes rooms.
    pub fn mark_handoff(&self, incoming: bool, at: Instant) {
        let stamp = self.stamp(at).min(u64::MAX >> 1);
        self.0
            .handoff
            .fetch_max((stamp << 1) | u64::from(incoming), Ordering::Release);
    }

    fn remote_handoff(&self, now: Instant) -> (f32, f32) {
        let encoded = self.0.handoff.load(Ordering::Acquire);
        if encoded == 0 {
            return (0.0, 0.0);
        }
        let age = self.elapsed_from(encoded >> 1, now) as f32 / 1000.0;
        let travel = (age / 0.3).clamp(0.0, 1.0);
        let gaze = if encoded & 1 == 1 {
            -300.0 * (1.0 - travel).powi(2)
        } else if travel < 1.0 {
            300.0 * travel.powi(2)
        } else {
            0.0
        };
        (gaze, (1.0 - age / 0.19).max(0.0))
    }

    pub fn sound_theme(&self) -> (String, f32) {
        self.0
            .sound
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    fn set_sound_theme(&self, palette: &str, gain: f32) {
        let mut sound = self.0.sound.lock().unwrap_or_else(|err| err.into_inner());
        palette.clone_into(&mut sound.0);
        sound.1 = gain;
    }

    /// Updates text and telemetry from an application worker.
    pub fn update(&self, apply: impl FnOnce(&mut DisplaySnapshot)) {
        let mut snapshot = self
            .0
            .snapshot
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        apply(&mut snapshot);
        self.0.revision.fetch_add(1, Ordering::Release);
    }

    pub fn finish(&self) {
        self.0.finished.store(true, Ordering::Release);
    }

    pub fn is_finished(&self) -> bool {
        self.0.finished.load(Ordering::Acquire)
    }

    pub fn is_ready(&self) -> bool {
        self.0.ready.load(Ordering::Acquire)
    }

    /// Opens or closes the native permissions panel from a voice worker.
    pub fn set_permissions_open(&self, open: bool) {
        let _ =
            self.0
                .permissions_command
                .try_update(Ordering::Release, Ordering::Relaxed, |old| {
                    Some((old & !1).wrapping_add(2) | u64::from(open))
                });
    }

    fn permissions_command(&self) -> u64 {
        self.0.permissions_command.load(Ordering::Acquire)
    }

    fn stamp(&self, at: Instant) -> u64 {
        (at.saturating_duration_since(self.0.origin).as_micros() as u64).saturating_add(1)
    }

    fn elapsed_from(&self, stamp: u64, now: Instant) -> f64 {
        self.stamp(now).saturating_sub(stamp) as f64 / 1000.0
    }

    fn state(&self) -> (FaceState, u64) {
        let encoded = self.0.state.load(Ordering::Acquire);
        (index_state(encoded & 7), encoded >> 3)
    }

    fn wake(&self) -> u64 {
        self.0.wake.load(Ordering::Acquire)
    }

    fn speech(&self) -> u64 {
        self.0.speech.load(Ordering::Acquire)
    }

    fn amplitude(&self) -> f32 {
        f32::from_bits(self.0.amplitude.load(Ordering::Relaxed))
    }

    fn read_snapshot(&self, revision: &mut u64, destination: &mut DisplaySnapshot) {
        if *revision != self.0.revision.load(Ordering::Acquire) {
            if let Ok(snapshot) = self.0.snapshot.try_lock() {
                destination.clone_from(&snapshot);
                *revision = self.0.revision.load(Ordering::Relaxed);
            }
        }
    }
}

impl Default for DisplayHandle {
    fn default() -> Self {
        Self::new()
    }
}

fn state_index(state: FaceState) -> u64 {
    match state {
        FaceState::Idle => 0,
        FaceState::Attentive => 1,
        FaceState::Listening => 2,
        FaceState::Thinking => 3,
        FaceState::Speaking => 4,
        FaceState::Alert => 5,
        FaceState::Sleeping => 6,
    }
}

fn index_state(index: u64) -> FaceState {
    match index {
        1 => FaceState::Attentive,
        2 => FaceState::Listening,
        3 => FaceState::Thinking,
        4 => FaceState::Speaking,
        5 => FaceState::Alert,
        6 => FaceState::Sleeping,
        _ => FaceState::Idle,
    }
}

#[derive(Clone, Debug)]
pub struct DisplayOptions {
    pub width: u32,
    pub height: u32,
    pub fullscreen: bool,
    pub preset: ThemePreset,
    pub theme_path: Option<PathBuf>,
    pub screenshot_path: Option<PathBuf>,
    pub report_path: Option<PathBuf>,
    pub frames: Option<u64>,
    pub exit_after: Option<Duration>,
    pub handoff: bool,
    pub handoff_demo_at: Option<Duration>,
    pub gallery: bool,
    pub uncapped: bool,
    pub settings: Option<SettingsMenu>,
    pub swarm: Option<SwarmMenu>,
    pub permissions: Option<PermissionsMenu>,
    pub agents: Option<AgentMenu>,
}

impl Default for DisplayOptions {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 800,
            fullscreen: false,
            preset: ThemePreset::Amber,
            theme_path: None,
            screenshot_path: None,
            report_path: None,
            frames: None,
            exit_after: None,
            handoff: false,
            handoff_demo_at: None,
            gallery: false,
            uncapped: false,
            settings: None,
            swarm: None,
            permissions: None,
            agents: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_mark_survives_later_voice_state() {
        let link = DisplayHandle::new();
        link.mark_wake(Instant::now());
        link.set_state(FaceState::Attentive);
        link.set_state(FaceState::Listening);
        assert_eq!(link.state().0, FaceState::Listening);
        assert_ne!(link.wake(), 0);
        link.set_amplitude(f32::NAN);
        assert_eq!(link.amplitude(), 0.0);
    }
}
