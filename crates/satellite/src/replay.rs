use anyhow::{ensure, Context, Result};
use clap::Args;
use home_audio::StreamingResampler;
use home_cues::CueConfig;
use home_rooms::FRAME_SAMPLES;
use serde::Deserialize;
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::time::{interval, MissedTickBehavior};

use crate::{
    audio::{duration, Frame, Monitor, Signal, BLOCK_TIME, RATE},
    client::{Client, Event, EventKind, Reply},
    ConnectArgs, FrontEndArgs, PERIOD,
};

#[derive(Args)]
pub struct ReplayArgs {
    #[command(flatten)]
    connect: ConnectArgs,
    #[command(flatten)]
    frontend: FrontEndArgs,
    #[arg(long)]
    output_id: Option<String>,
    #[arg(long, default_value_t = 0.12)]
    gain: f32,
    /// JSON timeline of WAV inputs for this room.
    #[arg(long)]
    scenario: PathBuf,
    /// Shared future epoch in milliseconds for simultaneous room processes.
    #[arg(long)]
    start_unix_ms: Option<u64>,
    #[arg(long)]
    report: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scenario {
    duration_ms: u64,
    clips: Vec<Clip>,
    /// Override the replay client's initial presence for empty-room tests.
    occupied: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Clip {
    wav: PathBuf,
    at_ms: Option<u64>,
    after_audio_ms: Option<u64>,
    /// A test driver may create this file to coordinate replays in different rooms.
    after_marker: Option<PathBuf>,
    #[serde(default = "unity")]
    gain: f32,
}

fn unity() -> f32 {
    1.0
}

struct Wave {
    pcm: Vec<f32>,
    first: usize,
    end: usize,
}

impl Wave {
    fn read(path: &Path, gain: f32) -> Result<Self> {
        let mut wave =
            hound::WavReader::open(path).with_context(|| format!("read {}", path.display()))?;
        let spec = wave.spec();
        ensure!(
            spec.channels == 1
                && (8_000..=384_000).contains(&spec.sample_rate)
                && (1..=32).contains(&spec.bits_per_sample)
                && wave.duration() <= spec.sample_rate * 24,
            "expected a mono WAV up to 24 seconds"
        );
        let samples = match spec.sample_format {
            hound::SampleFormat::Float => wave.samples::<f32>().collect::<Result<Vec<_>, _>>()?,
            hound::SampleFormat::Int => {
                let scale = (1_u64 << (spec.bits_per_sample - 1)) as f32;
                wave.samples::<i32>()
                    .map(|sample| sample.map(|value| value as f32 / scale))
                    .collect::<Result<Vec<_>, _>>()?
            }
        };
        let mut pcm = Vec::with_capacity(samples.len());
        let mut resample = StreamingResampler::new(spec.sample_rate, RATE)?;
        resample.push(&samples, |chunk| {
            pcm.extend(chunk.iter().map(|sample| (sample * gain).clamp(-1.0, 1.0)))
        })?;
        resample.finish(|chunk| {
            pcm.extend(chunk.iter().map(|sample| (sample * gain).clamp(-1.0, 1.0)))
        })?;
        ensure!(
            pcm.iter().all(|sample| sample.is_finite()),
            "non-finite replay WAV samples"
        );
        let first = pcm
            .iter()
            .position(|sample| sample.abs() >= 0.004)
            .context("replay WAV is silent")?;
        let end = pcm
            .iter()
            .rposition(|sample| sample.abs() >= 0.004)
            .context("replay WAV is silent")?
            + 1;
        let from = first.saturating_sub(800);
        let through = (end + 320).min(pcm.len());
        Ok(Self {
            pcm: pcm[from..through].to_vec(),
            first: first - from,
            end: end - from,
        })
    }
}

struct Input {
    clip: Clip,
    wave: Wave,
    start: Option<Instant>,
    cursor: usize,
}

impl Input {
    fn first(&self) -> Option<Instant> {
        Some(self.start? + duration(self.wave.first as u64, RATE))
    }

    fn end(&self) -> Option<Instant> {
        Some(self.start? + duration(self.wave.end as u64, RATE))
    }
}

struct Heard {
    reply: Reply,
    signal: Signal,
}

struct Timeline {
    inputs: Vec<Input>,
    outputs: Vec<Heard>,
    last_reply: Option<Reply>,
    current: usize,
    origin: Instant,
    next_at: Instant,
}

impl Timeline {
    fn open(scenario: Scenario, origin: Instant) -> Result<Self> {
        ensure!(
            (1_000..=240_000).contains(&scenario.duration_ms),
            "replay duration must be 1–240 seconds"
        );
        ensure!(
            scenario.clips.len() <= 24,
            "replay scenario allows up to 24 clips"
        );
        let mut inputs = Vec::with_capacity(scenario.clips.len());
        for (index, clip) in scenario.clips.into_iter().enumerate() {
            let triggers = [
                clip.at_ms.is_some(),
                clip.after_audio_ms.is_some(),
                clip.after_marker.is_some(),
            ];
            ensure!(
                triggers.into_iter().filter(|selected| *selected).count() == 1,
                "each clip needs exactly one trigger"
            );
            ensure!(
                clip.after_audio_ms.is_none() || index > 0,
                "first clip cannot wait for audio from a prior clip"
            );
            ensure!(
                clip.at_ms
                    .or(clip.after_audio_ms)
                    .is_none_or(|offset| offset < scenario.duration_ms),
                "clip starts outside scenario"
            );
            ensure!(
                (0.05..=2.0).contains(&clip.gain),
                "clip gain must be between 0.05 and 2.0"
            );
            let wave = Wave::read(&clip.wav, clip.gain)?;
            inputs.push(Input {
                clip,
                wave,
                start: None,
                cursor: 0,
            });
        }
        Ok(Self {
            inputs,
            outputs: Vec::new(),
            last_reply: None,
            current: 0,
            origin,
            next_at: origin - Duration::from_millis(280),
        })
    }

    fn read_output(&mut self, monitor: &mut Monitor, reply: Option<&Reply>) -> Result<()> {
        if let Some(reply) = reply {
            if self.last_reply.as_ref() != Some(reply) {
                self.last_reply = Some(reply.clone());
            }
        }
        monitor.poll(|signal| {
            if let Some(reply) = &self.last_reply {
                if let Some(row) = self.outputs.last_mut().filter(|row| &row.reply == reply) {
                    row.signal.last_end = row.signal.last_end.max(signal.last_end);
                } else {
                    self.outputs.push(Heard {
                        reply: reply.clone(),
                        signal,
                    });
                }
            }
        })
    }

    fn input_frame(&mut self, now: Instant) -> Option<Frame> {
        if now < self.next_at + BLOCK_TIME {
            return None;
        }
        let at = self.next_at;
        self.next_at += BLOCK_TIME;
        let mut pcm = [0.0; FRAME_SAMPLES];
        let previous = self
            .current
            .checked_sub(1)
            .and_then(|index| self.inputs.get(index));
        let prev_reply = previous.and_then(Input::end).and_then(|end| {
            self.outputs
                .iter()
                .find(|output| output.signal.first >= end)
        });
        if let Some(input) = self.inputs.get_mut(self.current) {
            let ready = || {
                if let Some(marker) = &input.clip.after_marker {
                    return at >= self.origin && marker.is_file();
                }
                let due = input.clip.at_ms.map_or_else(
                    || {
                        Some(
                            prev_reply?.signal.first
                                + Duration::from_millis(input.clip.after_audio_ms?),
                        )
                    },
                    |ms| Some(self.origin + Duration::from_millis(ms)),
                );
                due.is_some_and(|due| at >= due)
            };
            if input.start.is_some() || ready() {
                input.start.get_or_insert(at);
                let end = (input.cursor + FRAME_SAMPLES).min(input.wave.pcm.len());
                pcm[..end - input.cursor].copy_from_slice(&input.wave.pcm[input.cursor..end]);
                input.cursor = end;
                if end == input.wave.pcm.len() {
                    self.current += 1;
                }
            }
        }
        Some(Frame { at, pcm })
    }

    fn report(&self, room: &str, unix_ms: u64, events: &[Event]) -> serde_json::Value {
        let at = |instant| signed_ms(self.origin, instant);
        let event_rows = events
            .iter()
            .map(|event| {
                serde_json::json!({
                    "kind": event.kind, "at_ms": at(event.at), "session_id": event.session,
                    "turn_id": event.turn, "destination": event.destination,
                })
            })
            .collect::<Vec<_>>();
        let outputs = self
            .outputs
            .iter()
            .map(|output| {
                serde_json::json!({
                    "session_id": output.reply.session, "turn_id": output.reply.turn,
                    "first_ms": at(output.signal.first), "last_end_ms": at(output.signal.last_end),
                })
            })
            .collect::<Vec<_>>();
        let clips = self.inputs.iter().enumerate().map(|(index, input)| {
            let first = input.first().map(at);
            let end = input.end().map(at);
            let before_next = self.inputs.get(index + 1).and_then(Input::first);
            let first_reply = self.outputs.iter().find(|output| {
                input.end().is_some_and(|end| output.signal.first >= end)
                    && before_next.is_none_or(|next| output.signal.first < next)
            });
            let barge = events.iter().find(|event| {
                let onset = at(event.at);
                event.kind == EventKind::BargeIn
                    && first.is_some_and(|first| onset >= first - 60.0)
                    && end.is_some_and(|end| onset <= end)
            }).and_then(|event| {
                let before = self.outputs.iter().find(|output| Some(&output.reply.turn) == event.turn.as_ref())?;
                let ms = at(before.signal.last_end) - first?;
                (ms >= 0.0).then_some(ms)
            });
            serde_json::json!({
                "wav": input.clip.wav, "first_ms": first, "end_ms": end,
                "ttfa_ms": first_reply.zip(end).map(|(reply, end)| at(reply.signal.first) - end),
                "barge_in_ms": barge,
            })
        }).collect::<Vec<_>>();
        serde_json::json!({
            "room_id": room, "start_unix_ms": unix_ms,
            "measurement": "paced WAV samples at the satellite front end to independent WASAPI output loopback above 0.001 full scale",
            "events": event_rows, "outputs": outputs, "clips": clips,
        })
    }
}

pub async fn run(args: ReplayArgs) -> Result<()> {
    let scenario: Scenario = serde_json::from_slice(&fs::read(&args.scenario)?)
        .with_context(|| format!("parse {}", args.scenario.display()))?;
    let duration_ms = scenario.duration_ms;
    let cues = CueConfig {
        volume: 0.0,
        ..Default::default()
    };
    let mut client = Client::connect(
        &args.connect,
        &args.frontend,
        args.output_id.as_deref(),
        args.gain,
        &cues,
        None,
        true,
    )
    .await?;
    let mut monitor = Monitor::open(args.output_id.as_deref())?;
    client.presence(scenario.occupied.unwrap_or(true), 255)?;
    let wall_ms: u64 = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_millis()
        .try_into()?;
    let unix_ms = args.start_unix_ms.unwrap_or(wall_ms + 500);
    ensure!(
        unix_ms >= wall_ms + 300 && unix_ms < wall_ms + 120_000,
        "replay start must be 0.3–120 seconds in the future"
    );
    let origin = Instant::now() + Duration::from_millis(unix_ms - wall_ms);
    let mut timeline = Timeline::open(scenario, origin)?;
    client.start_playback()?;
    monitor.start()?;
    eprintln!("Room {} replay ready", args.connect.room);
    let deadline = origin + Duration::from_millis(duration_ms);
    let result = drive(&mut client, &mut monitor, &mut timeline, deadline).await;
    if let Some(parent) = args
        .report
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    let report = timeline.report(&args.connect.room, unix_ms, client.events());
    fs::write(&args.report, serde_json::to_vec_pretty(&report)?)?;
    result?;
    ensure!(
        timeline.current == timeline.inputs.len(),
        "not all replay clips reached their trigger"
    );
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

async fn drive(
    client: &mut Client,
    monitor: &mut Monitor,
    timeline: &mut Timeline,
    deadline: Instant,
) -> Result<()> {
    let mut timer = interval(PERIOD);
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        let now = Instant::now();
        client.tick()?;
        timeline.read_output(monitor, client.reply())?;
        for _ in 0..16 {
            let Some(frame) = timeline.input_frame(now) else {
                break;
            };
            client.feed(frame)?;
        }
        if now >= deadline {
            return Ok(());
        }
    }
}

fn signed_ms(origin: Instant, at: Instant) -> f64 {
    at.checked_duration_since(origin).map_or_else(
        || -origin.saturating_duration_since(at).as_secs_f64() * 1000.0,
        |elapsed| elapsed.as_secs_f64() * 1000.0,
    )
}
