mod audio;
mod client;
mod display;
mod gate;
mod replay;
mod timing;
mod wire;

use anyhow::{Context, Result};
#[cfg(feature = "display")]
use clap::ValueEnum;
use clap::{Args, Parser, Subcommand};
#[cfg(feature = "display")]
use home_face::{DisplayHandle, DisplayOptions, ThemePreset};
use home_turn::DEFAULT_WAKE_PHRASE;
use std::{fs::File, io::Read, net::SocketAddr, path::PathBuf, time::Duration};
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(version, about = "Native network room satellite for Home AI")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List audio endpoint IDs for this machine.
    Probe,
    /// Connect a room microphone, speakers, and display to the core.
    Live(LiveArgs),
    /// Feed timed local WAVs through a room connection and measure its output.
    Replay(replay::ReplayArgs),
}

#[derive(Args, Clone)]
struct ConnectArgs {
    #[arg(long, default_value = "127.0.0.1:8765")]
    core: SocketAddr,
    #[arg(long)]
    room: String,
    /// DER certificate copied from the trusted core.
    #[arg(long)]
    cert: PathBuf,
    /// Private authentication token provisioned for this room.
    #[arg(long)]
    token: PathBuf,
}

#[derive(Args, Clone)]
struct FrontEndArgs {
    #[arg(long, default_value = ".local/models/silero-vad.onnx")]
    vad: PathBuf,
    #[arg(long, default_value = ".local/models/turn")]
    wake_dir: PathBuf,
    /// Set the detector phrase explicitly (default: Hello Home).
    #[arg(long)]
    wake_phrase: Option<String>,
    /// Read the wake phrase from a copy of the core's assistant settings JSON.
    #[arg(long)]
    assistant_settings: Option<PathBuf>,
}

impl FrontEndArgs {
    fn resolve_settings(&self) -> Result<String> {
        if let Some(phrase) = &self.wake_phrase {
            return Ok(phrase.clone());
        }
        let Some(path) = &self.assistant_settings else {
            return Ok(DEFAULT_WAKE_PHRASE.into());
        };
        #[derive(serde::Deserialize)]
        struct SavedSettings {
            wake_phrase: Option<String>,
        }
        let mut bytes = Vec::new();
        File::open(path)
            .with_context(|| format!("open assistant settings {}", path.display()))?
            .take(65_537)
            .read_to_end(&mut bytes)?;
        anyhow::ensure!(bytes.len() <= 65_536, "assistant settings exceed 64 KiB");
        let saved: SavedSettings = serde_json::from_slice(&bytes)
            .with_context(|| format!("read assistant settings {}", path.display()))?;
        Ok(saved
            .wake_phrase
            .unwrap_or_else(|| DEFAULT_WAKE_PHRASE.into()))
    }
}

#[derive(Args)]
struct LiveArgs {
    #[command(flatten)]
    connect: ConnectArgs,
    #[command(flatten)]
    frontend: FrontEndArgs,
    #[arg(long)]
    input_id: Option<String>,
    #[arg(long)]
    output_id: Option<String>,
    /// Optional sensor output file containing occupied and confidence.
    #[arg(long)]
    presence_file: Option<PathBuf>,
    /// Run audio and network without a window (always on for audio-only builds).
    #[arg(long)]
    headless: bool,
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=3600))]
    seconds: Option<u64>,
    /// Write estimates from this room's microphone and speaker clocks when the session ends.
    #[arg(long)]
    timing_report: Option<PathBuf>,
    #[cfg(feature = "display")]
    #[arg(long, value_enum, default_value_t)]
    preset: Preset,
    #[cfg(feature = "display")]
    #[arg(long)]
    theme: Option<PathBuf>,
    /// Fill the connected screen without a window frame.
    #[cfg(feature = "display")]
    #[arg(long, conflicts_with = "headless")]
    fullscreen: bool,
    /// JSON file overriding the wake cue volume, palette, or quiet hours.
    #[arg(long)]
    cues: Option<PathBuf>,
}

#[cfg(feature = "display")]
#[derive(Clone, Copy, Default, ValueEnum)]
enum Preset {
    #[default]
    Amber,
    Green,
    Cyan,
    Clean,
    LowPower,
}

#[cfg(feature = "display")]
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

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Probe => {
            println!(
                "{}",
                serde_json::to_string_pretty(&home_audio::probe_devices()?)?
            );
            Ok(())
        }
        #[cfg(feature = "display")]
        Command::Live(args) if !args.headless => {
            let display = DisplayHandle::new();
            display.set_state(home_face::FaceState::Sleeping);
            display.update(|snapshot| args.connect.room.clone_into(&mut snapshot.room));
            let stop = CancellationToken::new();
            let worker_stop = stop.clone();
            let worker_display = display.clone();
            let options = DisplayOptions {
                preset: args.preset.into(),
                theme_path: args.theme.clone(),
                fullscreen: args.fullscreen,
                ..Default::default()
            };
            let worker = std::thread::Builder::new()
                .name("room-audio".into())
                .spawn(move || {
                    let _finish = FinishDisplay(worker_display.clone());
                    runtime()?.block_on(client::live(args, Some(worker_display), worker_stop))
                })?;
            let render = home_face::run(display, options);
            stop.cancel();
            let voice = worker
                .join()
                .map_err(|_| anyhow::anyhow!("room audio worker panicked"))?;
            render?;
            voice
        }
        Command::Live(args) => {
            runtime()?.block_on(client::live(args, None, CancellationToken::new()))
        }
        Command::Replay(args) => runtime()?.block_on(replay::run(args)),
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("start room runtime")
}

#[cfg(feature = "display")]
struct FinishDisplay(DisplayHandle);

#[cfg(feature = "display")]
impl Drop for FinishDisplay {
    fn drop(&mut self) {
        self.0.finish();
    }
}

const PERIOD: Duration = Duration::from_millis(3);
