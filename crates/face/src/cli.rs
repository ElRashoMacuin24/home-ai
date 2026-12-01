use std::{
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

use anyhow::Result;
use clap::{Parser, ValueEnum};

use crate::{
    run, scene::STATES, Card, DisplayHandle, DisplayOptions, FaceState, LatencyRow, ThemePreset,
};

#[derive(Debug, Parser)]
#[command(about = "Native Home Signal voice display and CRT preview")]
struct Args {
    #[arg(long, value_enum, default_value_t = Preset::Amber)]
    theme: Preset,
    /// Load and hot-reload a shared display and sound theme.
    #[arg(long)]
    theme_file: Option<PathBuf>,
    #[arg(long, default_value_t = 1280)]
    width: u32,
    #[arg(long, default_value_t = 800)]
    height: u32,
    /// Show a second room. Press H to transfer the face between windows.
    #[arg(long)]
    handoff: bool,
    /// Automatically transfer to room B this many milliseconds after startup.
    #[arg(long, requires = "handoff")]
    handoff_at_ms: Option<u64>,
    /// Present without v-sync when the surface supports it.
    #[arg(long)]
    uncapped: bool,
    /// Exit after this many frames on the primary display.
    #[arg(long)]
    frames: Option<u64>,
    /// Exit after this many milliseconds once the display opens.
    #[arg(long)]
    duration_ms: Option<u64>,
    /// Save the final scene as a PNG after the window closes.
    #[arg(long)]
    screenshot: Option<PathBuf>,
    /// Save CPU, GPU, presentation and wake timings as JSON.
    #[arg(long)]
    report: Option<PathBuf>,
    /// Initial face state, using the same order as the gallery keys.
    #[arg(long, value_enum, default_value_t = State::Idle)]
    state: State,
    /// Show labeled example telemetry and a timer card for visual inspection.
    #[arg(long)]
    demo: bool,
    /// Drive this many test wake events after the first present.
    #[arg(long)]
    wake_samples: Option<u64>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Preset {
    Amber,
    Green,
    Cyan,
    Clean,
    LowPower,
}

impl From<Preset> for ThemePreset {
    fn from(preset: Preset) -> Self {
        match preset {
            Preset::Amber => Self::Amber,
            Preset::Green => Self::Green,
            Preset::Cyan => Self::Cyan,
            Preset::Clean => Self::Clean,
            Preset::LowPower => Self::LowPower,
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum State {
    Idle,
    Attentive,
    Listening,
    Thinking,
    Speaking,
    Alert,
    Sleeping,
}

pub fn run_cli(gallery: bool) -> Result<()> {
    let args = Args::parse();
    let handle = DisplayHandle::new();
    let state = STATES[args.state as usize];
    handle.set_state(state);
    if args.demo {
        handle.set_amplitude(0.44);
        handle.update(|snapshot| {
            snapshot.room = "DEMO / KITCHEN".into();
            snapshot.transcript = "How much time is left on the kitchen timer?".into();
            snapshot.response =
                "The kitchen timer has three minutes and forty-two seconds left.".into();
            snapshot.latencies = [
                ("TTFA", 396_240, 391_100, 434_000),
                ("BARGE-IN", 42_180, 39_200, 45_900),
                ("WAKE DISPLAY", 9_510, 8_220, 15_700),
                ("VAD", 12_000, 11_000, 14_000),
            ]
            .into_iter()
            .map(|(label, last, p50, p95)| LatencyRow {
                label: label.into(),
                last_us: Some(last),
                p50_us: Some(p50),
                p95_us: Some(p95),
            })
            .collect();
            snapshot.card = Some(Card {
                label: "KITCHEN TIMER".into(),
                value: "03:42".into(),
                detail: "Timer running".into(),
                due_unix_ms: None,
            });
        });
    }
    let emitter = args.wake_samples.map(|count| {
        let handle = handle.clone();
        thread::spawn(move || {
            while !handle.is_ready() && !handle.is_finished() {
                thread::sleep(Duration::from_millis(5));
            }
            for index in 0..count {
                // Vary the delay so the events do not land at a fixed v-sync phase.
                let delay = Duration::from_millis(52 + (index * 7) % 31);
                thread::sleep(delay);
                if handle.is_finished() {
                    break;
                }
                let now = Instant::now();
                handle.mark_wake(now);
                handle.set_state_at(FaceState::Attentive, now);
                handle.set_state(FaceState::Listening);
            }
        })
    });
    let result = run(
        handle,
        DisplayOptions {
            width: args.width,
            height: args.height,
            fullscreen: false,
            preset: args.theme.into(),
            theme_path: args.theme_file,
            screenshot_path: args.screenshot,
            report_path: args.report,
            frames: args.frames,
            exit_after: args.duration_ms.map(Duration::from_millis),
            handoff: args.handoff,
            handoff_demo_at: args.handoff_at_ms.map(Duration::from_millis),
            gallery,
            uncapped: args.uncapped,
            settings: None,
            swarm: None,
            permissions: None,
            agents: None,
        },
    );
    if let Some(emitter) = emitter {
        let _ = emitter.join();
    }
    println!("{}", serde_json::to_string_pretty(&result?)?);
    Ok(())
}
