use super::{
    input::{Frame, BLOCK, RATE},
    reply::sample_duration,
    timer, Engine, Mic, Signal, CAPTURE_QUEUE,
};
use crate::{config::Config, print_json};
use anyhow::{ensure, Context, Result};
use clap::Args;
use home_audio::{CaptureStream, PlaybackStream, StreamingResampler};
use home_face::DisplayHandle;
use home_telemetry::{InteractionRecord, Metric, TurnStatus};
use home_tts::TtsClient;
use serde::Serialize;
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[derive(Args)]
pub struct ReplayOptions {
    /// One or more local mono WAVs, played into the voice front end in order.
    #[arg(required = true)]
    clips: Vec<PathBuf>,
    /// Start asleep and require the configured wake word.
    #[arg(long)]
    wake: bool,
    #[arg(long)]
    output_id: Option<String>,
    /// Keep the engine running for a due reminder after the final reply.
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u16).range(0..=60))]
    wait_seconds: u16,
    /// Show the native face during replay.
    #[arg(long)]
    pub display: bool,
    #[command(flatten)]
    pub window: crate::window::DisplayArgs,
}

pub async fn replay(
    config: &Config,
    options: ReplayOptions,
    display: Option<DisplayHandle>,
    swarm: super::SwarmJobs,
) -> Result<()> {
    ensure!(
        !options.wake || config.phase2.is_some(),
        "wake replay requires a Phase 2 config"
    );
    let mut engine = Engine::open(
        config,
        super::Mode {
            live: false,
            wake: options.wake,
            proactive: true,
            display,
            daytime_cues: false,
        },
        None,
        options.output_id.as_deref(),
        Some(0.12),
    )
    .await?;
    engine.swarm = swarm;
    engine.start_devices()?;
    let mut ticker = timer();
    let mut records = Vec::new();
    for clip in options.clips {
        let (source, source_rate) = read_wav(&clip)?;
        let mut resampler = StreamingResampler::new(source_rate, RATE)?;
        let mut pcm = Vec::new();
        resampler.push(&source, |samples| pcm.extend_from_slice(samples))?;
        resampler.finish(|samples| pcm.extend_from_slice(samples))?;
        let wave = Wave {
            first: 0,
            end: pcm.len(),
            pcm,
        };
        let start = Instant::now() + Duration::from_millis(80);
        let settled = start + sample_duration(wave.pcm.len(), RATE) + Duration::from_millis(650);
        let deadline = settled + Duration::from_secs(35);
        let mut emitter = Emitter {
            wave: &wave,
            cursor: 0,
            start,
        };
        loop {
            ticker.tick().await;
            let now = Instant::now();
            ensure!(
                now < deadline,
                "voice replay timed out on {}",
                clip.display()
            );
            emitter.pump(&mut engine, None, now)?;
            engine.tick().await?;
            records.extend(engine.finished.drain(..));
            if now >= settled && engine.idle() {
                break;
            }
        }
    }
    let wait = Instant::now() + Duration::from_secs(options.wait_seconds.into());
    while Instant::now() < wait || !engine.idle() {
        ensure!(
            Instant::now() < wait + Duration::from_secs(20),
            "voice replay did not settle"
        );
        ticker.tick().await;
        engine.tick().await?;
        records.extend(engine.finished.drain(..));
    }
    engine.stop().await?;
    print_json(&records)?;
    ensure!(
        !records
            .iter()
            .any(|record| record.status == TurnStatus::Failed),
        "a replayed interaction failed"
    );
    Ok(())
}

const PROMPT: &str = "Describe three ways to save water at home.";
const INTERRUPTION: &str = "Calculate two plus two for me.";
const INTERRUPT_AFTER: Duration = Duration::from_millis(180);
const SILENCE_CONFIRMATION: Duration = Duration::from_millis(100);
pub(super) const RENDER_THRESHOLD: f32 = 0.001;

#[derive(Args)]
pub struct BenchOptions {
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u16).range(1..=50))]
    runs: u16,
    /// Optional 16-bit PCM or float WAV. Defaults to synthesized English test speech.
    #[arg(long)]
    utterance: Option<PathBuf>,
    /// Optional WAV spoken while the first reply plays.
    #[arg(long)]
    interruption: Option<PathBuf>,
    /// Render endpoint that routes the WAV to the selected microphone, for example Sonar Microphone.
    #[arg(long)]
    feed_id: Option<String>,
    #[arg(long, requires = "feed_id")]
    input_id: Option<String>,
    #[arg(long)]
    output_id: Option<String>,
    #[arg(long, default_value_t = 0.12)]
    gain: f32,
    #[arg(long, default_value = ".local/voice-bench.json")]
    report: PathBuf,
    #[arg(long, default_value_t = 700)]
    max_p50_ttfa_ms: u32,
    #[arg(long, default_value_t = 1000)]
    max_p95_ttfa_ms: u32,
    #[arg(long, default_value_t = 100)]
    max_barge_ms: u32,
    /// Show and animate the native face during the timed run.
    #[arg(long)]
    pub display: bool,
    #[command(flatten)]
    pub window: crate::window::DisplayArgs,
}

#[derive(Serialize)]
struct Report<'a> {
    measurement: &'a str,
    input: &'a str,
    output: &'a str,
    reference_prompt: &'a str,
    reference_interruption: &'a str,
    ttfa: Stats,
    interruption_to_silence: Stats,
    estimated_endpoint: Option<Stats>,
    llm_ttft: Option<Stats>,
    tts_first_pcm: Option<Stats>,
    playback_start_delay: Option<Stats>,
    iterations: Vec<Iteration>,
}

#[derive(Serialize)]
struct Stats {
    p50_ms: f64,
    p95_ms: f64,
    max_ms: f64,
}

#[derive(Serialize)]
struct Iteration {
    ttfa_ms: f64,
    follow_up_ttfa_ms: f64,
    interruption_to_silence_ms: f64,
    interrupted: InteractionRecord,
    follow_up: InteractionRecord,
}

pub(super) struct Wave {
    pub(super) pcm: Vec<f32>,
    first: usize,
    end: usize,
}

pub(super) struct Emitter<'a> {
    pub(super) wave: &'a Wave,
    pub(super) cursor: usize,
    pub(super) start: Instant,
}

pub(super) struct Monitor {
    pub(super) stream: CaptureStream,
    raw: Vec<f32>,
    pub(super) signal: Option<Signal>,
}

pub async fn benchmark(
    config: &Config,
    options: BenchOptions,
    display: Option<DisplayHandle>,
) -> Result<()> {
    ensure!(
        (0.02..=1.0).contains(&options.gain),
        "benchmark gain must be between 0.02 and 1.0"
    );
    if let Some(feed_id) = &options.feed_id {
        let default_output;
        let output = if let Some(output) = options.output_id.as_deref() {
            output
        } else {
            default_output = home_audio::probe_devices()?
                .outputs
                .into_iter()
                .find(|device| device.is_default)
                .context("benchmark output device is unavailable")?;
            default_output
                .id
                .as_deref()
                .context("benchmark output has no stable endpoint ID")?
        };
        ensure!(
            feed_id != output,
            "use different endpoints for the input feed and reply output"
        );
    }
    let mut feed = options
        .feed_id
        .as_deref()
        .map(|id| PlaybackStream::open_device(id, CAPTURE_QUEUE))
        .transpose()?;
    let mic = feed
        .as_ref()
        .map(|_| Mic::open(options.input_id.as_deref()))
        .transpose()?;
    let mut engine = Engine::open(
        config,
        super::Mode {
            live: false,
            wake: false,
            proactive: false,
            display,
            daytime_cues: false,
        },
        mic,
        options.output_id.as_deref(),
        Some(options.gain),
    )
    .await?;
    let rate = feed
        .as_ref()
        .map_or(RATE, |stream| stream.format().sample_rate_hz);
    let first = Wave::load(&engine.tts, options.utterance.as_deref(), PROMPT, rate).await?;
    let second = Wave::load(
        &engine.tts,
        options.interruption.as_deref(),
        INTERRUPTION,
        rate,
    )
    .await?;
    ensure!(
        sample_duration(second.end - second.first, rate) >= Duration::from_millis(450),
        "interruption speech needs at least 450 ms of voiced audio"
    );
    let mut monitor = Monitor::open(options.output_id.as_deref())?;
    engine.start_devices()?;
    monitor.stream.start()?;
    if let Some(feed) = &feed {
        feed.start()?;
    }
    let mut ticker = timer();
    let mut iterations = Vec::with_capacity(usize::from(options.runs));
    for i in 0..options.runs {
        engine.reset_history()?;
        monitor.signal = None;
        reset_input_signal(&mut engine);
        let at = Instant::now() + Duration::from_millis(280);
        let iteration = run_iteration(
            &mut engine,
            &mut monitor,
            feed.as_mut(),
            &mut ticker,
            &first,
            &second,
            at,
        )
        .await
        .with_context(|| format!("voice replay iteration {}", i + 1))?;
        eprintln!(
            "{}/{} TTFA {:.1}/{:.1} ms, interruption {:.1} ms",
            i + 1,
            options.runs,
            iteration.ttfa_ms,
            iteration.follow_up_ttfa_ms,
            iteration.interruption_to_silence_ms
        );
        iterations.push(iteration);
    }
    engine.stop().await?;
    let metric = |metric| {
        Stats::new(
            iterations
                .iter()
                .flat_map(|iteration| [&iteration.interrupted, &iteration.follow_up])
                .filter_map(|record| {
                    record
                        .timings
                        .latency_us(metric)
                        .map(|us| us as f64 / 1000.0)
                }),
        )
    };
    let report = Report {
        measurement: "First and last signal samples above threshold at a separate WASAPI output-loopback capture.",
        input: if feed.is_some() { "WASAPI microphone routed from a separate virtual render endpoint" } else { "paced 16 kHz PCM fed into the same speech front end" },
        output: "Windows WASAPI render endpoint and independent loopback recording",
        reference_prompt: options.utterance.as_deref().and_then(Path::to_str).unwrap_or(PROMPT),
        reference_interruption: options.interruption.as_deref().and_then(Path::to_str).unwrap_or(INTERRUPTION),
        ttfa: Stats::new(iterations.iter().flat_map(|row| [row.ttfa_ms, row.follow_up_ttfa_ms])).context("no TTFA measurements")?,
        interruption_to_silence: Stats::new(iterations.iter().map(|row| row.interruption_to_silence_ms)).context("no barge-in measurements")?,
        estimated_endpoint: metric(Metric::EndOfTurn),
        llm_ttft: metric(Metric::LlmTtft),
        tts_first_pcm: metric(Metric::TtsFirstChunk),
        playback_start_delay: metric(Metric::PlaybackStartDelay),
        iterations,
    };
    if let Ok(existing) = fs::canonicalize(&options.report) {
        ensure!(
            existing != fs::canonicalize(&config.interaction_log)?,
            "report and interaction log must use different files"
        );
    }
    if let Some(parent) = options
        .report
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(&options.report, serde_json::to_vec_pretty(&report)?)?;
    print_json(&report)?;
    ensure!(
        report.ttfa.p50_ms <= f64::from(options.max_p50_ttfa_ms)
            && report.ttfa.p95_ms <= f64::from(options.max_p95_ttfa_ms),
        "TTFA p50/p95 {:.1}/{:.1} ms exceeds budget {}/{} ms",
        report.ttfa.p50_ms,
        report.ttfa.p95_ms,
        options.max_p50_ttfa_ms,
        options.max_p95_ttfa_ms
    );
    ensure!(
        report.interruption_to_silence.max_ms <= f64::from(options.max_barge_ms),
        "interruption maximum {:.1} ms exceeds {} ms",
        report.interruption_to_silence.max_ms,
        options.max_barge_ms
    );
    Ok(())
}

async fn run_iteration(
    engine: &mut Engine<'_>,
    monitor: &mut Monitor,
    mut feed: Option<&mut PlaybackStream>,
    ticker: &mut tokio::time::Interval,
    first: &Wave,
    second: &Wave,
    at: Instant,
) -> Result<Iteration> {
    let device_rate = feed
        .as_ref()
        .map_or(RATE, |stream| stream.format().sample_rate_hz);
    let mut emit = Emitter {
        wave: first,
        cursor: 0,
        start: at,
    };
    let mut first_output = None;
    let mut first_end = None;
    let mut first_record = None;
    let mut interrupt_start = None;
    let mut interrupt_output_end: Option<Instant> = None;
    let mut interruption_queued = false;
    let deadline = at + Duration::from_secs(40);
    loop {
        ticker.tick().await;
        let now = Instant::now();
        ensure!(
            now < deadline,
            "timed out (input routed: {}, first reply heard: {}, interruption heard: {})",
            input_signal(engine, &emit, device_rate).is_some(),
            first_output.is_some(),
            interrupt_start.is_some()
        );
        emit.pump(engine, feed.as_deref_mut(), now)?;
        engine.tick().await?;
        monitor.poll()?;

        if let Some(first_audio) = monitor.signal.filter(|_| first_output.is_none()) {
            let input = input_signal(engine, &emit, device_rate)
                .context("output audio arrived before the test microphone received speech")?;
            ensure!(
                first_audio.first >= input.last_end && emit.cursor >= first.end,
                "output arrived before the end of test speech"
            );
            first_output = Some(first_audio.first);
            first_end = Some(input.last_end);
        }
        if let Some(first_audio) = first_output {
            if !interruption_queued && now >= first_audio + INTERRUPT_AFTER {
                reset_input_signal(engine);
                emit = Emitter {
                    wave: second,
                    cursor: 0,
                    start: now,
                };
                interruption_queued = true;
            }
        }
        if interruption_queued && interrupt_start.is_none() {
            interrupt_start = input_signal(engine, &emit, device_rate).map(|sig| sig.first);
        }
        if let Some(record) = engine.finished.pop_front() {
            ensure!(
                record.status != TurnStatus::Failed,
                "voice turn failed: {:?} ({})",
                record.error,
                record.transcript
            );
            if first_record.is_none() {
                ensure!(
                    record.status == TurnStatus::Interrupted,
                    "first reply completed before replay could interrupt it"
                );
                first_record = Some(record);
            } else {
                ensure!(
                    record.status == TurnStatus::Completed,
                    "follow-up did not finish normally"
                );
                let after = monitor
                    .signal
                    .context("follow-up produced no WASAPI loopback audio")?;
                let end = input_signal(engine, &emit, device_rate)
                    .context("follow-up speech end was unavailable")?
                    .last_end;
                let barge = interrupt_start.context("interruption speech onset was unavailable")?;
                let silenced =
                    interrupt_output_end.context("first reply's silence was unavailable")?;
                let initial_ttfa = elapsed_ms(
                    first_end.context("speech end was unavailable")?,
                    first_output.context("first reply was inaudible")?,
                )?;
                ensure!(
                    monitor.stream.stats().unfilled_frames == 0,
                    "WASAPI output capture dropped samples during replay"
                );
                if let Some(mic) = &engine.mic {
                    ensure!(
                        mic.stream.stats().unfilled_frames == 0,
                        "WASAPI input capture dropped samples during replay"
                    );
                }
                return Ok(Iteration {
                    ttfa_ms: initial_ttfa,
                    follow_up_ttfa_ms: elapsed_ms(end, after.first)?,
                    interruption_to_silence_ms: elapsed_ms(barge, silenced)?,
                    interrupted: first_record.take().expect("already recorded"),
                    follow_up: record,
                });
            }
        }
        if first_record.is_some() && interrupt_output_end.is_none() {
            if let (Some(barge), Some(output)) = (interrupt_start, monitor.signal) {
                if now >= barge + SILENCE_CONFIRMATION
                    && now >= output.last_end + SILENCE_CONFIRMATION
                {
                    ensure!(
                        output.last_end >= barge,
                        "interruption started during a natural pause"
                    );
                    interrupt_output_end = Some(output.last_end);
                    monitor.signal = None;
                }
            }
        }
    }
}

fn input_signal(engine: &Engine<'_>, emitter: &Emitter<'_>, rate: u32) -> Option<Signal> {
    if let Some(mic) = &engine.mic {
        return mic.signal;
    }
    (emitter.cursor > emitter.wave.first).then(|| Signal {
        first: emitter.start + sample_duration(emitter.wave.first, rate),
        last_end: emitter.start + sample_duration(emitter.cursor.min(emitter.wave.end), rate),
    })
}

fn reset_input_signal(engine: &mut Engine<'_>) {
    if let Some(mic) = &mut engine.mic {
        mic.signal = None;
    }
}

impl Emitter<'_> {
    pub(super) fn pump(
        &mut self,
        engine: &mut Engine<'_>,
        feed: Option<&mut PlaybackStream>,
        now: Instant,
    ) -> Result<()> {
        if now < self.start {
            return Ok(());
        }
        if let Some(stream) = feed {
            stream.check_backend_error()?;
            self.cursor += stream.write(&self.wave.pcm[self.cursor..]);
        } else {
            // Continue real-time silence after the clip so VAD can commit.
            for _ in 0..8 {
                let at = self.start + sample_duration(self.cursor, RATE);
                if at + Duration::from_millis(10) > now {
                    break;
                }
                let mut pcm = [0.0; BLOCK];
                let end = (self.cursor + BLOCK).min(self.wave.pcm.len());
                if self.cursor < end {
                    pcm[..end - self.cursor].copy_from_slice(&self.wave.pcm[self.cursor..end]);
                }
                engine.feed(Frame { pcm, at })?;
                self.cursor += BLOCK;
            }
        }
        Ok(())
    }
}

impl Monitor {
    pub(super) fn open(output_id: Option<&str>) -> Result<Self> {
        Ok(Self {
            stream: CaptureStream::open_loopback(output_id, CAPTURE_QUEUE)?,
            raw: vec![0.0; 8192],
            signal: None,
        })
    }

    pub(super) fn poll(&mut self) -> Result<()> {
        self.stream.check_backend_error()?;
        let rate = self.stream.format().sample_rate_hz;
        for _ in 0..32 {
            let Some(report) = self.stream.read_timed(&mut self.raw) else {
                break;
            };
            Signal::observe(
                &mut self.signal,
                &self.raw[..report.frames],
                report.estimated_capture_at,
                rate,
                RENDER_THRESHOLD,
            );
        }
        Ok(())
    }
}

impl Wave {
    pub(super) async fn load(
        tts: &TtsClient,
        file: Option<&Path>,
        text: &str,
        rate: u32,
    ) -> Result<Self> {
        let (pcm, source_rate) = if let Some(path) = file {
            read_wav(path)?
        } else {
            let mut pcm = Vec::new();
            let mut audio = tts.synthesize(text)?;
            while let Some(chunk) = audio.next_chunk().await? {
                pcm.extend(chunk);
            }
            (pcm, tts.sample_rate_hz())
        };
        let mut resampler = StreamingResampler::new(source_rate, rate)?;
        let mut pcm_out = Vec::new();
        resampler.push(&pcm, |samples| pcm_out.extend_from_slice(samples))?;
        resampler.finish(|samples| pcm_out.extend_from_slice(samples))?;
        let peak = pcm_out
            .iter()
            .fold(0.0_f32, |peak, sample| peak.max(sample.abs()));
        ensure!(peak >= 0.001, "replay utterance is silent");
        for sample in &mut pcm_out {
            *sample *= 0.45 / peak;
        }
        let first = pcm_out
            .iter()
            .position(|sample| sample.abs() >= 0.004)
            .context("silent waveform")?;
        let end = pcm_out
            .iter()
            .rposition(|sample| sample.abs() >= 0.004)
            .context("silent waveform")?
            + 1;
        let offset = first.saturating_sub(rate as usize / 50);
        let padded_end = (end + rate as usize / 25).min(pcm_out.len());
        Ok(Self {
            pcm: pcm_out[offset..padded_end].to_vec(),
            first: first - offset,
            end: end - offset,
        })
    }
}

fn read_wav(path: &Path) -> Result<(Vec<f32>, u32)> {
    let mut wav =
        hound::WavReader::open(path).with_context(|| format!("read WAV {}", path.display()))?;
    let spec = wav.spec();
    ensure!(
        spec.channels == 1 && (8_000..=384_000).contains(&spec.sample_rate)
            && (1..=32).contains(&spec.bits_per_sample) && wav.duration() <= spec.sample_rate * 25,
        "replay WAV must be mono, use a supported sample rate and bit depth, and be at most 25 seconds"
    );
    let pcm = match spec.sample_format {
        hound::SampleFormat::Float => wav.samples::<f32>().collect::<Result<Vec<_>, _>>()?,
        hound::SampleFormat::Int => {
            let scale = (1_i64 << (spec.bits_per_sample - 1)) as f32;
            wav.samples::<i32>()
                .map(|sample| sample.map(|value| value as f32 / scale))
                .collect::<Result<Vec<_>, _>>()?
        }
    };
    Ok((pcm, spec.sample_rate))
}

impl Stats {
    fn new(values: impl Iterator<Item = f64>) -> Option<Self> {
        let mut values: Vec<_> = values.collect();
        let max = values.len().checked_sub(1)?;
        values.sort_unstable_by(f64::total_cmp);
        let rank = |p: usize| values[(values.len() * p).div_ceil(100) - 1];
        Some(Self {
            p50_ms: rank(50),
            p95_ms: rank(95),
            max_ms: values[max],
        })
    }
}

fn elapsed_ms(start: Instant, end: Instant) -> Result<f64> {
    Ok(end
        .checked_duration_since(start)
        .context("output preceded input timestamp")?
        .as_secs_f64()
        * 1000.0)
}
