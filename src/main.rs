mod agent_plan;
mod agent_profiles;
mod bench;
mod cargo_repair;
mod config;
mod desktop_control;
mod diagnostics;
mod internet;
mod messaging;
mod model_catalog;
mod model_runtime;
mod permission_commands;
mod project_files;
mod project_git;
mod project_permissions;
mod project_pull_request;
mod project_test_runner;
mod swarm;
mod swarm_edits;
mod turns;
mod voice;
mod voice_profiles;
mod web_research;
mod window;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use config::Config;
use home_ai_llm::{hardware::probe_gpus, LlamaCppBackend};
use home_telemetry::{InteractionLog, LatencyHud, Metric};
use serde::Serialize;
use std::{
    io::{self, Write},
    path::PathBuf,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(version, about = "Local home voice assistant development tools")]
struct Cli {
    #[arg(long, global = true, default_value = "config/default.json")]
    config: PathBuf,
    /// Select an assistant personality and its voice.
    #[arg(long, global = true)]
    profile: Option<String>,
    /// Select the model for deep assistant replies.
    #[arg(long, global = true)]
    model: Option<String>,
    #[command(flatten)]
    voice_selection: voice_profiles::VoiceSelection,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List GPU, VRAM, and audio endpoints without opening the microphone.
    Probe,
    /// Sample a microphone and play a quiet test tone. PCM is discarded.
    AudioCheck {
        #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u16).range(1..=30))]
        seconds: u16,
        /// Input device ID from `probe`. Defaults to the Windows default input.
        #[arg(long)]
        input_id: Option<String>,
        /// Output device ID from `probe`. Defaults to the Windows default output.
        #[arg(long)]
        output_id: Option<String>,
    },
    /// Run an explicit Windows app or media control command.
    Computer { command: String },
    /// List local models and the selected deep reply model.
    Models,
    /// Send a text project to a manager and concurrent text specialists.
    Swarm(swarm::SwarmArgs),
    /// Reply to authorized requests from Discord or Telegram.
    Messages {
        /// Bot settings with authorized user and chat IDs.
        #[arg(long)]
        settings: PathBuf,
    },
    /// Stream a typed turn from the local model and log the interaction.
    Text {
        transcript: String,
        #[arg(long, default_value_t = 96, value_parser = clap::value_parser!(u32).range(1..=1024))]
        max_tokens: u32,
    },
    /// Compare cached and uncached streaming completions using synthetic turns.
    BenchLlm {
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u16).range(1..=200))]
        runs: u16,
        #[arg(long, default_value_t = 96, value_parser = clap::value_parser!(u32).range(1..=1024))]
        max_tokens: u32,
        #[arg(long)]
        report: Option<PathBuf>,
        #[arg(long)]
        max_p95_ttft_ms: Option<f64>,
    },
    /// Run the local streaming microphone-to-speaker assistant.
    Voice {
        #[arg(long)]
        input_id: Option<String>,
        #[arg(long)]
        output_id: Option<String>,
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..=3600))]
        seconds: Option<u64>,
        /// Keep listening without a wake phrase.
        #[arg(long)]
        always_listen: bool,
        /// Run without the native display.
        #[arg(long)]
        headless: bool,
        #[arg(long, hide = true, value_parser = clap::value_parser!(u64).range(5..=300))]
        manage_deep_model: Option<u64>,
        #[command(flatten)]
        display_options: window::DisplayArgs,
    },
    /// List personalities, record or enroll a local voice, and preview speech.
    Voices {
        #[command(subcommand)]
        command: voice_profiles::VoiceProfileCommand,
    },
    /// Measure voice replay and barge-in against the WASAPI output signal.
    VoiceBench(voice::BenchOptions),
    /// Replay local WAVs through the voice loop with isolated memory and reminders.
    VoiceReplay(voice::ReplayOptions),
    /// Measure wake feedback against the WASAPI output signal and native display.
    WakeBench(voice::WakeBenchOptions),
    /// Run the two-user core for authenticated network satellites.
    NetworkCore(voice::CoreOptions),
    /// Create the core certificate and one authentication token per room.
    ProvisionRooms {
        #[arg(long)]
        directory: PathBuf,
        #[arg(required = true, num_args = 1..=8)]
        rooms: Vec<String>,
    },
    /// Read and validate locally logged turns and print them as JSONL.
    Replay,
    /// Summarize measured stages over the latest 100 turns.
    Hud,
    /// Build datasets and run local model quality and latency checks.
    #[command(disable_help_flag = true)]
    Evals {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        arguments: Vec<std::ffi::OsString>,
    },
    /// Manage trained candidates, deployment, and rollback.
    #[command(disable_help_flag = true)]
    Training {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        arguments: Vec<std::ffi::OsString>,
    },
    /// Control machines with the native planner and workers.
    #[command(disable_help_flag = true)]
    Agent {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        arguments: Vec<std::ffi::OsString>,
    },
    /// Execute commands and edit files on a configured machine.
    #[command(disable_help_flag = true)]
    Machine {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        arguments: Vec<std::ffi::OsString>,
    },
    /// Manage an optional Kali execution environment.
    #[command(disable_help_flag = true)]
    Lab {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        arguments: Vec<std::ffi::OsString>,
    },
    /// Run standalone browser, local HTTP, or desktop diagnostics.
    Diagnostics {
        #[command(subcommand)]
        command: diagnostics::DiagnosticCommand,
    },
    /// Learn from recorded evidence or run an explicit machine command.
    #[command(disable_help_flag = true)]
    Security {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        arguments: Vec<std::ffi::OsString>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE)
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    match cli.command {
        Command::Evals { arguments } => companion("home-evals", arguments),
        Command::Training { arguments } => companion("home-trainer", arguments),
        Command::Security { arguments } => companion("home-security", arguments),
        Command::Agent { arguments } => machine_companion("agent", arguments),
        Command::Machine { arguments } => machine_companion("machine", arguments),
        Command::Lab { arguments } => machine_companion("lab", arguments),
        Command::Diagnostics { command } => diagnostics::run(command).await,
        Command::Computer { command } => {
            let config = Config::load_with_profile(&cli.config, cli.profile.as_deref())?;
            internet::set(config.internet_access);
            desktop_control::run_manual(command).await
        }
        Command::Voices { command } => {
            voice_profiles::run(
                &cli.config,
                cli.profile.as_deref(),
                cli.voice_selection,
                command,
            )
            .await
        }
        Command::Probe => print_json(&serde_json::json!({
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "logical_processors": std::thread::available_parallelism().ok().map(|n| n.get()),
            "gpu": probe_result(probe_gpus()),
            "audio": probe_result(home_audio::probe_devices()),
        })),
        Command::ProvisionRooms { directory, rooms } => {
            let rooms = rooms
                .into_iter()
                .map(home_proto::RoomId::new)
                .collect::<Result<Vec<_>, _>>()?;
            home_rooms::provision(&directory, &rooms)
        }
        Command::AudioCheck {
            seconds,
            input_id,
            output_id,
        } => print_json(
            &home_audio::diagnose_on(
                Duration::from_secs(seconds.into()),
                input_id.as_deref(),
                output_id.as_deref(),
            )
            .await?,
        ),
        command => {
            let mut config = Config::load_with_profile(&cli.config, cli.profile.as_deref())?;
            if let Some(model) = &cli.model {
                config.choose_model(model)?;
            }
            if matches!(
                command,
                Command::Voice { .. }
                    | Command::VoiceBench(_)
                    | Command::VoiceReplay(_)
                    | Command::WakeBench(_)
                    | Command::NetworkCore(_)
            ) {
                cli.voice_selection.apply(&mut config)?;
            }
            Box::pin(run_configured(config, command)).await
        }
    }
}

async fn run_configured(config: Config, command: Command) -> Result<()> {
    internet::set(config.internet_access);
    if matches!(command, Command::Models) {
        return print_json(
            &serde_json::json!({"models":config.models(),"selected":config.active_model()}),
        );
    }
    config.verify_deployment().await?;
    match command {
        Command::Swarm(args) => Box::pin(swarm::run(&config, args)).await,
        Command::Messages { settings } => {
            let _permit = internet::permit()?;
            Box::pin(messaging::run(&config.llm, &settings)).await
        }
        Command::NetworkCore(options) => Box::pin(voice::run_core(&config, options)).await,
        Command::Text {
            transcript,
            max_tokens,
        } => {
            if permission_commands::reserved(&transcript)
                || permission_commands::contains_confirmation(&transcript)
            {
                println!("Manage project permissions in the local Windows assistant.");
                return Ok(());
            }
            let backend = LlamaCppBackend::new(&config.llm.endpoint)?;
            let mut log = InteractionLog::open(&config.interaction_log)?;
            let result = turns::run(
                &backend,
                &config.llm,
                &mut log,
                turns::TurnInput {
                    transcript: &transcript,
                    max_tokens,
                    cache_prompt: true,
                    kind: "text",
                },
                |chunk| {
                    let mut out = io::stdout().lock();
                    out.write_all(chunk.as_bytes())?;
                    out.flush()
                },
            )
            .await?;
            println!();
            if let Some(sample) = result {
                eprintln!(
                    "TTFT {:.2} ms | {:.2} tok/s | {} generated tokens",
                    sample.ttft_ms,
                    sample.stats.generation_tokens_per_second,
                    sample.stats.generated_tokens
                );
            }
            Ok(())
        }
        Command::BenchLlm {
            runs,
            max_tokens,
            report,
            max_p95_ttft_ms,
        } => {
            bench::run(
                &config,
                runs,
                max_tokens,
                report.as_deref(),
                max_p95_ttft_ms,
            )
            .await
        }
        Command::Voice {
            input_id,
            output_id,
            seconds,
            always_listen,
            headless,
            manage_deep_model,
            display_options,
        } => {
            let model_gate = voice::ModelGate::default();
            let swarm = voice::SwarmJobs::default();
            let (apply, settings) = voice::settings_channel();
            let profiles = config.agent_profiles()?;
            let permissions =
                project_permissions::Permissions::start(&config.project_permissions_dir, headless)?;
            let display_options = display_options
                .with_agents(profiles.clone(), config.models())
                .with_settings(config.settings_menu(
                    Some(apply),
                    std::sync::Arc::new(|allowed| {
                        internet::set(allowed);
                        Ok(())
                    }),
                ))
                .with_swarm(
                    &config,
                    model_gate.clone(),
                    swarm.clone(),
                    Some(permissions.clone()),
                )
                .with_permissions(permissions.menu());
            let speak = move |display, stop| async move {
                voice::live(
                    &config,
                    voice::LiveOptions {
                        input_id: input_id.as_deref(),
                        output_id: output_id.as_deref(),
                        seconds,
                        always_listen,
                        display,
                        shutdown: stop,
                        settings: (!headless).then_some(settings),
                        model_gate,
                        swarm,
                        permissions,
                        profiles,
                        manage_deep_model,
                    },
                )
                .await
            };
            if headless {
                window::run_headless(move || speak(None, CancellationToken::new()))
            } else {
                window::run(display_options, false, move |handle, stop| {
                    speak(Some(handle), stop)
                })
            }
        }
        Command::VoiceBench(mut options) => {
            if options.display {
                window::run(
                    std::mem::take(&mut options.window),
                    true,
                    move |handle, stop| async move {
                        stop.run_until_cancelled(voice::benchmark(&config, options, Some(handle)))
                            .await
                            .context("display closed before the voice benchmark finished")?
                    },
                )
            } else {
                voice::benchmark(&config, options, None).await
            }
        }
        Command::VoiceReplay(mut options) => {
            let swarm = voice::SwarmJobs::default();
            if options.display {
                let display = std::mem::take(&mut options.window).with_swarm(
                    &config,
                    voice::ModelGate::default(),
                    swarm.clone(),
                    None,
                );
                window::run(display, true, move |handle, stop| async move {
                    stop.run_until_cancelled(voice::replay(&config, options, Some(handle), swarm))
                        .await
                        .context("display closed before replay finished")?
                })
            } else {
                voice::replay(&config, options, None, swarm).await
            }
        }
        Command::WakeBench(mut options) => {
            if options.display {
                window::run(
                    std::mem::take(&mut options.window),
                    true,
                    move |handle, stop| async move {
                        stop.run_until_cancelled(voice::wake_benchmark(
                            &config,
                            options,
                            Some(handle),
                        ))
                        .await
                        .context("display closed before the wake benchmark finished")?
                    },
                )
            } else {
                voice::wake_benchmark(&config, options, None).await
            }
        }
        Command::Replay => {
            let mut out = io::BufWriter::new(io::stdout().lock());
            for entry in InteractionLog::replay(&config.interaction_log)? {
                serde_json::to_writer(&mut out, &entry?)?;
                writeln!(out)?;
            }
            out.flush().context("write replay")
        }
        Command::Hud => {
            let mut hud = LatencyHud::default();
            for entry in InteractionLog::replay(&config.interaction_log)? {
                hud.record(entry?.timings);
            }
            let metrics = Metric::ALL;
            let summaries: std::collections::BTreeMap<_, _> = metrics
                .into_iter()
                .map(|metric| (metric, hud.summary(metric)))
                .collect();
            let histograms: std::collections::BTreeMap<_, _> = metrics
                .into_iter()
                .filter_map(|metric| Some((metric, hud.histogram(metric)?)))
                .collect();
            print_json(&serde_json::json!({
                "last_turn": hud.latest(),
                "last_100_turns": summaries,
                "histograms": histograms,
            }))
        }
        Command::Probe
        | Command::AudioCheck { .. }
        | Command::ProvisionRooms { .. }
        | Command::Evals { .. }
        | Command::Training { .. }
        | Command::Security { .. }
        | Command::Agent { .. }
        | Command::Machine { .. }
        | Command::Voices { .. }
        | Command::Diagnostics { .. }
        | Command::Computer { .. }
        | Command::Models
        | Command::Lab { .. } => {
            unreachable!("no config required")
        }
    }
}

fn probe_result<T: Serialize>(result: Result<T, impl std::fmt::Display>) -> serde_json::Value {
    match result {
        Ok(devices) => serde_json::json!({"devices": devices}),
        Err(error) => serde_json::json!({"error": error.to_string()}),
    }
}

fn machine_companion(command: &str, mut arguments: Vec<std::ffi::OsString>) -> Result<()> {
    arguments.insert(0, command.into());
    companion("home-security", arguments)
}

fn companion(name: &str, arguments: Vec<std::ffi::OsString>) -> Result<()> {
    let executable =
        std::env::current_exe()?.with_file_name(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    let status = std::process::Command::new(&executable)
        .args(arguments)
        .status()
        .with_context(|| format!("launch {}", executable.display()))?;
    anyhow::ensure!(status.success(), "{name} exited with {status}");
    Ok(())
}

fn print_json(value: &impl Serialize) -> Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer_pretty(&mut out, value)?;
    writeln!(out).context("write JSON")
}
