use super::{
    bench::{Emitter, Monitor, Wave, RENDER_THRESHOLD},
    timer, Engine, Mic, Mode, CAPTURE_QUEUE,
};
use crate::{config::Config, print_json};
use anyhow::{ensure, Context, Result};
use clap::Args;
use home_audio::PlaybackStream;
use home_face::DisplayHandle;
use home_telemetry::Metric;
use serde::Serialize;
use std::{
    fs,
    path::PathBuf,
    time::{Duration, Instant},
};

const SETTLE: Duration = Duration::from_millis(280);
const QUIET: Duration = Duration::from_millis(100);
const TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Args)]
pub struct WakeBenchOptions {
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u16).range(1..=50))]
    runs: u16,
    #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u64).range(1..=60000))]
    max_wake_ms: u64,
    /// Mono WAV containing just the configured wake phrase.
    #[arg(long, default_value = ".local/turn-fixtures/wake-1.wav")]
    utterance: PathBuf,
    #[arg(long, default_value = ".local/wake-bench.json")]
    report: PathBuf,
    /// Render endpoint that routes the WAV into the selected recording endpoint.
    #[arg(long)]
    feed_id: String,
    #[arg(long)]
    input_id: String,
    #[arg(long)]
    output_id: Option<String>,
    #[arg(long)]
    pub display: bool,
    #[command(flatten)]
    pub window: crate::window::DisplayArgs,
}

#[derive(Serialize)]
struct Sample {
    wake_to_audio_ms: f64,
    input_end_to_detection_ms: f64,
    input_end_to_audio_ms: f64,
    audible_span_ms: f64,
    estimated_playback_ms: f64,
}

#[derive(Serialize)]
struct Timing {
    p50_ms: f64,
    p95_ms: f64,
    max_ms: f64,
}

impl Timing {
    fn new(samples: &[Sample], metric: impl Fn(&Sample) -> f64) -> Self {
        let mut values: Vec<_> = samples.iter().map(metric).collect();
        values.sort_unstable_by(f64::total_cmp);
        let rank = |p: usize| values[(values.len() * p).div_ceil(100) - 1];
        Self {
            p50_ms: rank(50),
            p95_ms: rank(95),
            max_ms: rank(100),
        }
    }
}

pub async fn wake_benchmark(
    config: &Config,
    options: WakeBenchOptions,
    display: Option<DisplayHandle>,
) -> Result<()> {
    let phase2 = config
        .phase2
        .as_ref()
        .context("wake benchmark requires Phase 2 configuration")?;
    let devices = home_audio::probe_devices()?;
    let output = match options.output_id.as_deref() {
        Some(id) => devices
            .outputs
            .iter()
            .find(|device| device.id.as_deref() == Some(id)),
        None => devices.outputs.iter().find(|device| device.is_default),
    }
    .context("benchmark output device is unavailable")?;
    let output_id = output
        .id
        .as_deref()
        .context("benchmark output has no stable endpoint ID")?;
    ensure!(
        options.feed_id != output_id,
        "use separate audio feed and cue output endpoints"
    );
    let mut feed = PlaybackStream::open_device(&options.feed_id, CAPTURE_QUEUE)?;
    let mic = Mic::open(Some(&options.input_id))?;
    let display_enabled = display.is_some();
    let mut engine = Engine::open(
        config,
        Mode {
            live: false,
            wake: true,
            proactive: false,
            display,
            daytime_cues: true,
        },
        Some(mic),
        Some(output_id),
        None,
    )
    .await?;
    let rate = feed.format().sample_rate_hz;
    let wave = Wave::load(&engine.tts, Some(&options.utterance), "", rate).await?;
    let mut monitor = Monitor::open(Some(output_id))?;
    engine.start_devices()?;
    monitor.stream.start()?;
    feed.start()?;

    let mut ticker = timer();
    let mut iterations = Vec::with_capacity(usize::from(options.runs));
    for run in 1..=options.runs {
        engine.input.sleep();
        engine.wake_at = None;
        engine.finished.clear();
        engine.mic.as_mut().expect("benchmark microphone").signal = None;
        monitor.signal = None;
        let start = Instant::now() + SETTLE;
        let mut emitter = Emitter {
            wave: &wave,
            cursor: 0,
            start,
        };
        let sample: Result<Sample> = async {
            loop {
                ticker.tick().await;
                let now = Instant::now();
                ensure!(
                    now < start + TIMEOUT,
                    "timed out awaiting {}",
                    if engine.wake_at.is_some() {
                        "an audible wake cue and idle engine"
                    } else {
                        "wake detection on the recording endpoint"
                    }
                );
                emitter.pump(&mut engine, Some(&mut feed), now)?;
                engine.tick().await?;
                monitor.poll()?;
                if let Some(audio) = monitor.signal {
                    let wake = engine
                        .wake_at
                        .context("output signal preceded wake detection; mute other audio")?;
                    let latency = audio
                        .first
                        .checked_duration_since(wake)
                        .context("output timestamp preceded wake detection; mute other audio")?;
                    if now >= audio.last_end + QUIET
                        && emitter.cursor == wave.pcm.len()
                        && feed.pending_frames() == 0
                        && engine.idle()
                    {
                        let mic = engine.mic.as_ref().expect("benchmark microphone");
                        let input = mic
                            .signal
                            .context("the recording endpoint did not receive the wake clip")?;
                        ensure!(
                            input.first >= start && input.first < wake,
                            "unexpected input signal; mute other microphone sources"
                        );
                        if now < input.last_end + QUIET {
                            continue;
                        }
                        ensure!(
                            mic.stream.stats().unfilled_frames == 0,
                            "WASAPI input capture dropped samples"
                        );
                        ensure!(
                            monitor.stream.stats().unfilled_frames == 0,
                            "WASAPI output capture dropped samples"
                        );
                        let audible_span = audio.last_end.duration_since(audio.first);
                        ensure!(
                            (Duration::from_millis(8)..=Duration::from_millis(55))
                                .contains(&audible_span),
                            "loopback captured {:.1} ms of sound; expected one short wake cue",
                            ms(audible_span)
                        );
                        let estimate = engine
                            .finished
                            .iter()
                            .find(|record| {
                                record.context["kind"] == "wake"
                                    && record.context["acknowledgement"] == "audio_estimate"
                            })
                            .and_then(|record| {
                                record.timings.latency_us(Metric::WakeToAcknowledgement)
                            })
                            .context(
                                "wake cue did not finish through the production playback path",
                            )?;
                        return Ok(Sample {
                            wake_to_audio_ms: ms(latency),
                            input_end_to_detection_ms: signed_ms(input.last_end, wake),
                            input_end_to_audio_ms: signed_ms(input.last_end, audio.first),
                            audible_span_ms: ms(audible_span),
                            estimated_playback_ms: estimate as f64 / 1000.0,
                        });
                    }
                }
            }
        }
        .await;
        let sample = sample.with_context(|| format!("wake iteration {run}"))?;
        eprintln!(
            "{run}/{} wake to audio {:.2} ms",
            options.runs, sample.wake_to_audio_ms
        );
        iterations.push(sample);
    }
    engine.stop().await?;

    let wake_to_audio = Timing::new(&iterations, |sample| sample.wake_to_audio_ms);
    let max = wake_to_audio.max_ms;
    let report = serde_json::json!({
        "measurement": "wake detector timestamp to first audible sample in independent WASAPI render loopback",
        "wake_phrase": phase2.wake_phrase,
        "utterance": options.utterance,
        "feed_id": options.feed_id,
        "input_id": options.input_id,
        "output_id": output_id,
        "output_device": output.name,
        "output_threshold": RENDER_THRESHOLD,
        "quiet_hours_bypassed_for_benchmark": true,
        "display": display_enabled,
        "max_target_ms": options.max_wake_ms,
        "wake_to_audio": wake_to_audio,
        "input_end_measurement": "last raw microphone sample at or above 0.004 full scale; negative values occurred before the clip ended",
        "input_end_to_detection": Timing::new(&iterations, |sample| sample.input_end_to_detection_ms),
        "input_end_to_audio": Timing::new(&iterations, |sample| sample.input_end_to_audio_ms),
        "iterations": iterations,
    });
    if let Some(parent) = options
        .report
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(&options.report, serde_json::to_vec_pretty(&report)?)
        .with_context(|| format!("write wake report {}", options.report.display()))?;
    print_json(&report)?;
    ensure!(
        max <= options.max_wake_ms as f64,
        "wake audio maximum {max:.2} ms exceeds {} ms",
        options.max_wake_ms
    );
    Ok(())
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn signed_ms(start: Instant, end: Instant) -> f64 {
    if let Some(elapsed) = end.checked_duration_since(start) {
        ms(elapsed)
    } else {
        -ms(start.duration_since(end))
    }
}
