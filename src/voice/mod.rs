mod agents;
mod barge;
mod bench;
mod chunks;
mod display;
mod wake_bench;
pub use wake_bench::{wake_benchmark, WakeBenchOptions};
mod draft;
mod endpoint;
mod history;
mod input;
mod live_settings;
mod network;
mod phase2;
mod playback;
mod reply;
mod swarm_jobs;
mod swarm_voices;

pub use bench::{benchmark, replay, BenchOptions, ReplayOptions};
pub(crate) use live_settings::{channel as settings_channel, ModelGate, SettingsReceiver};
pub use network::{run_core, CoreOptions};
pub(crate) use swarm_jobs::Jobs as SwarmJobs;

use crate::agent_profiles::{self, VoiceCommand};
use crate::config::{Config, LlmConfig, ModelFormat, ModelPreset, SharedRoster, SwarmRoster};
use crate::desktop_control;
use crate::model_runtime::DeepHost;
use crate::permission_commands;
use crate::project_permissions::Permissions;
use anyhow::{ensure, Context, Result};
use barge::{Action, BargeGate};
use display::VoiceDisplay;
use draft::Draft;
use history::History;
use home_ai_llm::{CompletionRequest, LlamaCppBackend};
use home_audio::{CaptureStream, PlaybackStream, SpeechFrontEnd, StreamingResampler};
use home_cues::{Cue, CueBank, CueConfig};
use home_face::{DisplayHandle, FaceState};
use home_proactive::{Reminder, Target};
use home_proto::{RoomId, SessionId, TurnId};
use home_telemetry::{
    InteractionLog, InteractionRecord, LatencyHud, Metric, Stage, TurnStatus, TurnTrace,
};
use home_tts::TtsClient;
use home_turn::WakeMatch;
use input::{Event, Frame, Framer, Input, Transcript, RATE};
use phase2::{augment_prompt, strip_local_wake, strip_wake, Intent, Services};
use playback::Playback;
use reply::{sample_duration, ModelPlan, Orchestration, Plan, Work};
use std::{
    borrow::Cow,
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};
use swarm_voices::{SwarmVoices, VoiceState};
use tokio::time::{interval, MissedTickBehavior};
use tokio::{sync::mpsc, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const CAPTURE_QUEUE: Duration = Duration::from_millis(150);
const PLAYBACK_QUEUE: Duration = Duration::from_millis(70);
const PERIOD: Duration = Duration::from_millis(3);
const SWARM_SPEECH_GAP: Duration = Duration::from_millis(300);

#[derive(Clone, Copy)]
struct Signal {
    first: Instant,
    last_end: Instant,
}

impl Signal {
    fn observe(signal: &mut Option<Self>, pcm: &[f32], at: Instant, rate: u32, threshold: f32) {
        if let Some(first) = pcm.iter().position(|sample| sample.abs() >= threshold) {
            let last = pcm
                .iter()
                .rposition(|sample| sample.abs() >= threshold)
                .unwrap_or(first);
            let first_at = at + sample_duration(first, rate);
            let end = at + sample_duration(last + 1, rate);
            let entry = signal.get_or_insert(Self {
                first: first_at,
                last_end: end,
            });
            entry.last_end = entry.last_end.max(end);
        }
    }
}

struct Mic {
    stream: CaptureStream,
    resampler: StreamingResampler,
    frames: Framer,
    cursor: Option<u64>,
    signal: Option<Signal>,
}

impl Mic {
    fn open(id: Option<&str>) -> Result<Self> {
        let stream = match id {
            Some(id) => CaptureStream::open_device(id, CAPTURE_QUEUE)?,
            None => CaptureStream::open_default(CAPTURE_QUEUE)?,
        };
        let resampler = StreamingResampler::new(stream.format().sample_rate_hz, RATE)?;
        Ok(Self {
            stream,
            resampler,
            frames: Framer::default(),
            cursor: None,
            signal: None,
        })
    }

    fn read(&mut self, raw: &mut [f32], observe_signal: bool) -> Result<()> {
        self.stream.check_backend_error()?;
        let rate = self.stream.format().sample_rate_hz;
        for _ in 0..32 {
            let Some(report) = self.stream.read_timed(raw) else {
                break;
            };
            if self
                .cursor
                .is_some_and(|expected| expected != report.first_frame)
            {
                self.resampler.reset();
                self.frames.reset();
            }
            self.cursor = Some(report.first_frame + report.frames as u64);
            let pcm = &raw[..report.frames];
            if observe_signal {
                Signal::observe(
                    &mut self.signal,
                    pcm,
                    report.estimated_capture_at,
                    rate,
                    0.004,
                );
            }
            self.resampler.push(pcm, |chunk| {
                self.frames.push(chunk, report.estimated_capture_at)
            })?;
        }
        Ok(())
    }
}

struct Answer {
    work: Work,
    record: InteractionRecord,
    reminder: Option<String>,
}

struct Mode {
    live: bool,
    wake: bool,
    proactive: bool,
    display: Option<DisplayHandle>,
    daytime_cues: bool,
}

struct WakeCue {
    trace: TurnTrace,
    record: InteractionRecord,
    frame: u64,
}

struct WakeSound {
    base: CueConfig,
    active: CueConfig,
    bank: CueBank,
}

impl WakeSound {
    fn new(rate: u32, base: CueConfig) -> Result<Self> {
        Ok(Self {
            base,
            active: base,
            bank: CueBank::new(rate, &base)?,
        })
    }

    fn use_theme(&mut self, rate: u32, palette: &str, gain: f32) -> Result<()> {
        let mut config = self.base;
        config.palette = palette.parse().unwrap_or(config.palette);
        config.volume = config.volume.min(gain);
        if config.palette != self.active.palette || config.volume != self.active.volume {
            self.bank = CueBank::new(rate, &config)?;
            self.active = config;
        }
        Ok(())
    }
}

struct Proactive {
    next_poll: Instant,
    lookup: Option<JoinHandle<Result<Vec<Reminder>>>>,
    settlement: Option<JoinHandle<Result<bool>>>,
}

impl Default for Proactive {
    fn default() -> Self {
        Self {
            next_poll: Instant::now(),
            lookup: None,
            settlement: None,
        }
    }
}

struct LogWorker {
    records: mpsc::Sender<InteractionRecord>,
    task: JoinHandle<Result<()>>,
}

impl LogWorker {
    fn start(mut log: InteractionLog, exploration: Option<&std::path::Path>) -> Self {
        let (records, mut pending) = mpsc::channel(64);
        let exploration = exploration.map(std::path::Path::to_path_buf);
        let task = tokio::task::spawn_blocking(move || {
            while let Some(record) = pending.blocking_recv() {
                log.append(&record)?;
                if let Some(path) = &exploration {
                    let imported = home_exploration::Store::open(path)
                        .and_then(|store| store.record_turn(&record));
                    if let Err(error) = imported {
                        tracing::warn!(%error, "evidence graph import deferred; replay the saved interaction log");
                    }
                }
            }
            log.sync_data()?;
            Ok(())
        });
        Self { records, task }
    }

    async fn finish(self) -> Result<()> {
        drop(self.records);
        self.task.await.context("turn log worker stopped")?
    }
}

#[derive(Clone, Copy, Default)]
struct ModelSlots {
    fast: u32,
    deep: u32,
}

struct Resources {
    backend: LlamaCppBackend,
    services: Option<Arc<Services>>,
    slots: ModelSlots,
    records: mpsc::Sender<InteractionRecord>,
}

struct Engine<'a> {
    config: Cow<'a, LlmConfig>,
    backend: LlamaCppBackend,
    tts: Arc<TtsClient>,
    input: Input,
    mic: Option<Mic>,
    playback: Playback,
    render_resampler: StreamingResampler,
    render_frames: Framer,
    raw: Vec<f32>,
    log: Option<LogWorker>,
    records: Option<mpsc::Sender<InteractionRecord>>,
    slots: ModelSlots,
    hud: LatencyHud,
    room: RoomId,
    session: SessionId,
    history: History,
    history_agent: Option<String>,
    answer: Option<Answer>,
    queued: VecDeque<Transcript>,
    finished: VecDeque<InteractionRecord>,
    max_tokens: u32,
    gain: f32,
    shutting_down: bool,
    latest_onset: Option<Instant>,
    barge: BargeGate,
    services: Option<Arc<Services>>,
    proactive: Option<Proactive>,
    cue: Option<WakeCue>,
    draft: Option<Draft>,
    partial: Option<(TurnId, String)>,
    pause_samples: u64,
    speculate_after: u64,
    last_render_audio: Option<Instant>,
    display: Option<VoiceDisplay>,
    sound: WakeSound,
    wake_at: Option<Instant>,
    models: Vec<ModelPreset>,
    active_model: Option<String>,
    swarm_roster: SharedRoster,
    swarm: swarm_jobs::Jobs,
    swarm_voices: Option<SwarmVoices>,
    next_swarm_speech: Instant,
    permissions: Option<Permissions>,
    agents: Option<agents::AgentSession>,
    network_handoff: Option<network::HandoffRequest>,
    deep_switching: bool,
}

impl<'a> Engine<'a> {
    async fn open(
        config: &'a Config,
        mode: Mode,
        mic: Option<Mic>,
        output_id: Option<&str>,
        gain: Option<f32>,
    ) -> Result<Self> {
        config.verify_deployment().await?;
        let backend = LlamaCppBackend::new(&config.llm.endpoint)?;
        backend
            .health()
            .await
            .context("start the local model server first")?;
        let services = if let Some(phase2) = &config.phase2 {
            Some(Services::open(phase2, &config.llm, &backend, mode.live).await?)
        } else {
            None
        };
        let (stream, tap) = PlaybackStream::open_with_tap(output_id, PLAYBACK_QUEUE)?;
        let log = LogWorker::start(
            InteractionLog::open(&config.interaction_log)?,
            config.exploration_store.as_deref(),
        );
        let resources = Resources {
            backend,
            services,
            slots: ModelSlots::default(),
            records: log.records.clone(),
        };
        let mut engine = Self::build(
            config,
            mode,
            mic,
            Playback::Device(stream, tap),
            gain,
            resources,
        )
        .await?;
        engine.log = Some(log);
        Ok(engine)
    }

    async fn build(
        config: &'a Config,
        mode: Mode,
        mic: Option<Mic>,
        playback: Playback,
        gain: Option<f32>,
        resources: Resources,
    ) -> Result<Self> {
        let voice = config.voice()?;
        let worker = crate::voice_profiles::worker_path(voice)?;
        let tts = Arc::new(
            TtsClient::spawn(&worker, &voice.tts)
                .await
                .with_context(|| format!("start the local TTS worker {}", worker.display()))?,
        );
        let pause_max = config
            .phase2
            .as_ref()
            .map_or(voice.end_silence_ms, |phase2| phase2.pause_max_ms);
        let frontend = SpeechFrontEnd::new(&voice.vad_model, voice.vad_threshold, pause_max)?;
        let input = Input::open(
            frontend,
            voice.stt_dir.clone(),
            voice.stt_threads,
            mode.live,
            config.phase2.as_ref(),
            mode.wake,
        )
        .await?;
        let render_resampler = StreamingResampler::new(playback.rate(), RATE)?;
        let mut cue_config = voice.cues;
        if mode.daytime_cues {
            cue_config.quiet_hours = None;
        }
        let sound = WakeSound::new(playback.rate(), cue_config)?;
        let room = RoomId::new("local")?;
        let display = mode.display.map(|handle| {
            if let Some(profile) = config.active_profile() {
                handle.update(|snapshot| snapshot.assistant = Some(profile.name.to_uppercase()));
            }
            VoiceDisplay::new(handle, room.as_str(), mode.wake && config.phase2.is_some())
        });
        Ok(Self {
            config: Cow::Borrowed(&config.llm),
            backend: resources.backend,
            tts,
            input,
            mic,
            playback,
            render_resampler,
            render_frames: Framer::default(),
            raw: vec![0.0; 8192],
            log: None,
            records: Some(resources.records),
            slots: resources.slots,
            hud: LatencyHud::default(),
            room,
            session: SessionId::new(Uuid::new_v4().to_string())?,
            history: History::default(),
            history_agent: None,
            answer: None,
            queued: VecDeque::with_capacity(2),
            finished: VecDeque::with_capacity(2),
            max_tokens: voice.max_reply_tokens,
            gain: gain.unwrap_or(voice.output_gain),
            shutting_down: false,
            latest_onset: None,
            barge: BargeGate::default(),
            services: resources.services,
            proactive: mode.proactive.then(Proactive::default),
            cue: None,
            draft: None,
            partial: None,
            pause_samples: 0,
            speculate_after: config
                .phase2
                .as_ref()
                .filter(|phase2| phase2.speculation)
                .map_or(u64::MAX, |phase2| u64::from(phase2.pause_min_ms) * 16),
            last_render_audio: None,
            models: config.models().to_vec(),
            active_model: config.active_model().map(|model| model.id.clone()),
            swarm_roster: config.swarm_roster(),
            swarm: swarm_jobs::Jobs::default(),
            swarm_voices: None,
            next_swarm_speech: Instant::now(),
            permissions: None,
            agents: None,
            network_handoff: None,
            deep_switching: false,
            display,
            sound,
            wake_at: None,
        })
    }

    fn enable_custom_agents(
        &mut self,
        config: &Config,
        profiles: agent_profiles::Profiles,
    ) -> Result<()> {
        let voice = config.voice()?;
        let name = config
            .active_profile()
            .map_or("Voice", |profile| &profile.name)
            .to_owned();
        self.agents = Some(agents::AgentSession::new(
            profiles,
            name,
            voice,
            config.assistant_base_prefix(),
        )?);
        self.swarm_voices = Some(SwarmVoices::new(voice)?);
        Ok(())
    }

    fn start_devices(&self) -> Result<()> {
        self.playback.start()?;
        if let Some(mic) = &self.mic {
            mic.stream.start()?;
        }
        Ok(())
    }

    fn reset_history(&mut self) -> Result<()> {
        ensure!(self.idle(), "cannot change session during a turn");
        self.history = History::default();
        self.latest_onset = None;
        self.partial = None;
        self.draft = None;
        self.session = SessionId::new(Uuid::new_v4().to_string())?;
        Ok(())
    }

    fn feed(&mut self, frame: Frame) -> Result<()> {
        let now = Instant::now();
        let playing = self
            .answer
            .as_ref()
            .is_some_and(|answer| answer.work.is_playing());
        let quiet_playback_mic = playing && self.barge.quiet_playback_mic(now);
        if self.answer.is_some() {
            self.input.keep_awake(frame.at);
        }
        let output_silent = self.last_render_audio.is_none_or(|end| {
            frame.at.saturating_duration_since(end) >= Duration::from_millis(200)
        });
        let network = matches!(self.playback, Playback::Network(_));
        let mut detected = if network {
            self.input.process_clean(frame)?
        } else {
            self.input
                .process(frame, quiet_playback_mic, output_silent)?
        };
        if let Some(wake) = detected.wake.take() {
            self.acknowledge_wake(wake)?;
        }
        self.pause_samples = detected.pause_samples;
        if let Some(onset) = detected.started {
            self.latest_onset = Some(onset);
            self.partial = None;
            self.draft = None;
            if let Some(display) = &mut self.display {
                display.speech_started(onset);
            }
        }
        if !playing {
            if let Some(display) = &self.display {
                display.amplitude(detected.rms);
            }
        }
        if detected.pause_samples == 0 && self.input.candidate().is_some() {
            self.draft = None;
        }
        // The satellite silences its callback and reports a confirmed barge-in.
        // A buffered wake from another room must not interrupt a moving reply.
        if network {
            return Ok(());
        }
        match self
            .barge
            .update(detected, self.answer.is_some(), playing, now)
        {
            Action::Hold => {
                self.playback.hold(true);
                if let Some(answer) = &self.answer {
                    answer.work.trace.mark(Stage::PlaybackHeld);
                }
            }
            Action::Resume => self.playback.hold(false),
            Action::Interrupt(onset) => {
                if let Some(answer) = &mut self.answer {
                    answer.work.interrupt(&mut self.playback, Some(onset), now);
                }
            }
            Action::Continue => {}
        }
        Ok(())
    }

    async fn tick(&mut self) -> Result<()> {
        self.tick_with_background_speech(true).await
    }

    async fn tick_with_background_speech(&mut self, allow_background_speech: bool) -> Result<()> {
        self.playback.check_backend_error()?;
        if let Some(answer) = &mut self.answer {
            if answer.record.context["kind"] == "swarm_progress"
                && answer.record.context["swarm_project_id"]
                    .as_u64()
                    .is_some_and(|id| !self.swarm.is_current_project(id))
            {
                answer
                    .work
                    .interrupt(&mut self.playback, None, Instant::now());
            }
        }
        let rate = self.playback.rate();
        for _ in 0..32 {
            let Some(report) = self.playback.read(&mut self.raw) else {
                break;
            };
            let pcm = &self.raw[..report.frames];
            if report.first_frame.is_some() {
                if let Some(last) = pcm
                    .iter()
                    .rposition(|sample| sample.abs() >= reply::AUDIBLE_LEVEL)
                {
                    let end = report.estimated_playback_at + sample_duration(last + 1, rate);
                    self.last_render_audio =
                        Some(self.last_render_audio.map_or(end, |old| old.max(end)));
                }
            }
            if let Some(answer) = &mut self.answer {
                let was_playing = answer.work.is_playing();
                answer.work.observe(pcm, &report, rate);
                if !was_playing && answer.work.is_playing() {
                    if let Some(speaker) = answer.record.context["swarm_speaker"].as_str() {
                        tracing::info!(
                            project_id = answer.record.context["swarm_project_id"]
                                .as_u64()
                                .unwrap_or_default(),
                            speaker,
                            announcement = answer.record.context["swarm_announcement"]
                                .as_str()
                                .unwrap_or_default(),
                            voice = answer.record.context["swarm_voice"]
                                .as_str()
                                .unwrap_or_default(),
                            "Swarm announcement audio started"
                        );
                    }
                }
                if let Some(display) = &self.display {
                    let peak = pcm
                        .iter()
                        .fold(0.0_f32, |peak, sample| peak.max(sample.abs()));
                    display.amplitude(peak);
                }
            }
            if !matches!(self.playback, Playback::Network(_)) {
                self.render_resampler.push(pcm, |chunk| {
                    self.render_frames.push(chunk, report.estimated_playback_at)
                })?;
                while let Some(frame) = self.render_frames.next() {
                    self.input.frontend.render(&frame.pcm)?;
                }
            }
            if let Some(first) = report.first_frame {
                if self
                    .cue
                    .as_ref()
                    .is_some_and(|cue| (first..first + report.frames as u64).contains(&cue.frame))
                {
                    let cue = self.cue.take().expect("wake cue exists");
                    cue.trace.mark_at(
                        Stage::WakeAcknowledged,
                        report.estimated_playback_at
                            + sample_duration((cue.frame - first) as usize, rate),
                    );
                    let mut record = cue.record;
                    record.timings = cue.trace.snapshot();
                    self.record(record)?;
                }
            }
        }
        if !self.shutting_down {
            if let Some(mic) = &mut self.mic {
                mic.read(&mut self.raw, !self.input.live)?;
            }
            while let Some(frame) = self.mic.as_mut().and_then(|mic| mic.frames.next()) {
                self.feed(frame)?;
            }
        }
        while let Ok(event) = self.input.events.try_recv() {
            match event {
                Event::Partial { turn, text } => {
                    let visible = if permission_commands::contains_confirmation(&text) {
                        "Permission confirmation"
                    } else {
                        &text
                    };
                    if self.input.live {
                        eprintln!("  {visible}");
                    }
                    if let Some(display) = &self.display {
                        display.partial(visible);
                    }
                    if self
                        .partial
                        .as_ref()
                        .is_some_and(|(old_turn, old)| old_turn == &turn && old != &text)
                    {
                        self.draft = None;
                    }
                    self.partial = Some((turn, text));
                }
                Event::Final(transcript) => {
                    self.input.completed();
                    self.queued.push_back(transcript);
                }
            }
        }
        if let Some(answer) = &mut self.answer {
            let finished = answer.work.pump(&mut self.playback, Instant::now())?;
            if answer.work.audio_complete() {
                if let Some(output) = self.playback.network() {
                    output.finish_queue();
                }
            }
            if finished {
                let Answer {
                    work,
                    mut record,
                    reminder,
                } = self.answer.take().expect("active reply");
                self.next_swarm_speech = Instant::now() + SWARM_SPEECH_GAP;
                if let Some(output) = self.playback.network() {
                    output.end();
                    record.context["playback_room"] = serde_json::json!(self.room);
                }
                record.timings = work.trace.snapshot();
                let (result, spoken, interrupted) = work.finish().await;
                record.status = if interrupted {
                    TurnStatus::Interrupted
                } else if result.error.is_some() {
                    TurnStatus::Failed
                } else {
                    TurnStatus::Completed
                };
                record.response = result.text;
                record.error = result.error;
                record.tool_calls = result.tools;
                if let Some(prompt) = result.prompt {
                    record.context["prompt"] = serde_json::Value::String(prompt);
                }
                if !result.specialists.is_null() {
                    record.context["subagents"] = result.specialists;
                }
                record.spoken_response = Some(spoken.clone());
                if let Some(stats) = result.stats {
                    record.context["generation"] = serde_json::json!({
                        "tokens": stats.generated_tokens,
                        "prompt_tokens_cached": stats.prompt_tokens_cached,
                        "prompt_tokens_processed": stats.prompt_tokens_processed,
                        "tokens_per_second": stats.generation_tokens_per_second,
                        "context_truncated": stats.context_truncated,
                        "stop_reason": stats.stop_reason,
                        "max_tokens": self.max_tokens,
                    });
                }
                if record.context["route"] == "permissions" {
                    record.response.clear();
                    record.spoken_response = None;
                } else if let Some(id) = reminder {
                    self.settle_reminder(id, record.status == TurnStatus::Completed);
                } else if record.status != TurnStatus::Failed && !record.transcript.is_empty() {
                    self.history.push(record.transcript.clone(), spoken);
                }
                self.record(record)?;
            }
        }
        if self.answer.is_none() {
            if let Some(transcript) = self.queued.pop_front() {
                self.begin(transcript)?;
            }
        }
        if self.network_handoff.is_some() {
            return Ok(());
        }
        self.maybe_speculate();
        if allow_background_speech {
            self.poll_reminders().await?;
            self.poll_swarm()?;
        }
        self.refresh_display();
        if let Some(output) = self.playback.network() {
            output.dispatch();
        }
        Ok(())
    }

    fn refresh_display(&mut self) {
        let now = Instant::now();
        let (state, trace, route) = if let Some(answer) = &self.answer {
            let state = if answer.reminder.is_some() {
                FaceState::Alert
            } else if answer.work.is_playing() {
                FaceState::Speaking
            } else if self.input.pending() {
                FaceState::Listening
            } else {
                FaceState::Thinking
            };
            (
                state,
                Some(answer.work.trace.as_ref()),
                answer
                    .record
                    .context
                    .get("route")
                    .and_then(serde_json::Value::as_str),
            )
        } else if self.input.pending() {
            (FaceState::Listening, None, None)
        } else {
            (
                self.display.as_ref().map_or(FaceState::Idle, |display| {
                    display.idle_state(self.input.sleeping(now), now)
                }),
                None,
                None,
            )
        };
        if let Some(display) = &mut self.display {
            display.state(state, now);
            let speaker = self
                .answer
                .as_ref()
                .and_then(|answer| answer.record.context["swarm_speaker"].as_str());
            display.refresh(now, &self.hud, trace, route, speaker);
        }
        if let Some(output) = self.playback.network() {
            output.face(state);
        }
    }

    fn begin(&mut self, transcript: Transcript) -> Result<()> {
        let Transcript {
            utterance,
            text,
            semantic_score,
        } = transcript;
        let mut record = InteractionRecord::new(utterance.id, "");
        record.room_id = Some(self.room.clone());
        record.session_id = Some(self.session.clone());
        let kind = if matches!(self.playback, Playback::Network(_)) {
            "network_voice"
        } else if self.input.live {
            "voice"
        } else {
            "voice_bench"
        };
        record.context = serde_json::json!({"kind": kind, "model": self.config.model_label });
        if let Some(score) = semantic_score {
            record.context["semantic_score"] = serde_json::json!(score);
        }
        let text = text.map(|text| {
            if utterance.woke {
                if let Some(services) = &self.services {
                    let network = matches!(self.playback, Playback::Network(_));
                    let command = if network {
                        strip_wake(&text, &services.wake_phrase)
                    } else {
                        strip_local_wake(&text, &services.wake_phrase)
                    };
                    if network && command.len() == text.len() {
                        return String::new();
                    }
                    return command.to_owned();
                }
            }
            text
        });
        match text {
            Ok(text) if !text.trim().is_empty() => record.transcript = text,
            Ok(_) if utterance.woke => {
                self.draft = None;
                return Ok(());
            }
            Ok(_) => record.error = Some("no speech recognized".into()),
            Err(error) => record.error = Some(format!("{error:#}")),
        }
        let superseded = utterance.capture_epoch != self.input.capture_epoch
            || self
                .latest_onset
                .is_some_and(|onset| onset > utterance.onset);
        if self.shutting_down || superseded || record.error.is_some() {
            if permission_commands::contains_confirmation(&record.transcript) {
                record.transcript = "Permission confirmation".into();
            }
            self.draft = None;
            record.status = if self.shutting_down || superseded {
                TurnStatus::Interrupted
            } else {
                TurnStatus::Failed
            };
            record.timings = utterance.trace.snapshot();
            return self.record(record);
        }
        if let Some(command) = permission_commands::recognize(&record.transcript) {
            let plan = if let Some(permissions) = &self.permissions {
                if command.is_project_work() {
                    let text = if self.deep_switching
                        && matches!(command, permission_commands::Command::EditProject { .. })
                    {
                        "The deep model is changing. Start the edit when it's ready.".into()
                    } else {
                        match self.swarm.start_guarded(
                            command,
                            &self.models,
                            self.swarm_roster(),
                            permissions.clone(),
                            true,
                        ) {
                            Ok(id) => {
                                record.context["swarm_project_id"] = serde_json::json!(id);
                                "I started the project action. Review it in Permissions before approving it.".into()
                            }
                            Err(error) => error.to_string(),
                        }
                    };
                    self.start_permission(record, utterance.trace, Plan::Speech(text));
                    return Ok(());
                }
                if let Some(display) = &self.display {
                    if !matches!(
                        command,
                        permission_commands::Command::Lock | permission_commands::Command::Deny(_)
                    ) {
                        display.handle().set_permissions_open(true);
                    }
                }
                let report = if matches!(command, permission_commands::Command::SaveSwarmReport(_))
                {
                    self.swarm
                        .project()
                        .filter(|project| project.succeeded)
                        .map(|project| project.output.clone())
                } else {
                    None
                };
                match permissions.voice(command, report) {
                    Ok(reply) => Plan::Permission(reply),
                    Err(error) => Plan::Speech(error.to_string()),
                }
            } else {
                Plan::Speech("Manage project permissions in the local Windows assistant.".into())
            };
            self.start_permission(record, utterance.trace, plan);
            return Ok(());
        }
        let incomplete_confirmation =
            permission_commands::contains_confirmation(&record.transcript);
        if permission_commands::reserved(&record.transcript) || incomplete_confirmation {
            let help = if incomplete_confirmation {
                "Say Approve request, then read the four digits on screen."
            } else {
                "Say Show permissions for help with that command."
            };
            self.start_permission(record, utterance.trace, Plan::Speech(help.into()));
            return Ok(());
        }
        if let Some(command) = agent_profiles::parse_voice(&record.transcript) {
            let plan = self.agent_command(command);
            record.context["route"] = serde_json::json!("agents");
            self.start_permission(record, utterance.trace, plan);
            return Ok(());
        }
        if let Some(permissions) = &self.permissions {
            if let Some(action) = self
                .services
                .as_ref()
                .filter(|services| services.desktop_approval_enabled())
                .and_then(|_| desktop_control::parse(&record.transcript))
            {
                if let Some(instruction) = action.approval_instruction() {
                    if let Some(display) = &self.display {
                        display.handle().set_permissions_open(true);
                    }
                    let plan = match permissions.desktop(action, instruction) {
                        Ok(reply) => Plan::Permission(reply),
                        Err(error) => Plan::Speech(error.to_string()),
                    };
                    self.start_permission(record, utterance.trace, plan);
                    return Ok(());
                }
            }
        }
        if matches!(self.playback, Playback::Network(_)) {
            if let Some(destination) = network::recognize_handoff(&record.transcript) {
                self.draft = None;
                utterance.trace.mark(Stage::RouteSelected);
                record.context["route"] = serde_json::json!("room_handoff");
                self.network_handoff = Some(network::HandoffRequest {
                    destination,
                    record,
                    trace: utterance.trace,
                });
                return Ok(());
            }
        }
        if self.services.is_some() {
            if let Some(command) = swarm_jobs::recognize(&record.transcript) {
                self.draft = None;
                utterance.trace.mark(Stage::RouteSelected);
                record.context["route"] = serde_json::json!("swarm");
                let text = self.swarm_command(command);
                if let Some(project) = self.swarm.project() {
                    record.context["swarm_project_id"] = serde_json::json!(project.id);
                }
                if let Some(outcome) = self.swarm.completed_models() {
                    record.context["swarm"] = outcome;
                }
                self.start_spoken(record, utterance.trace, text);
                return Ok(());
            }
        }
        let mut intent = self
            .services
            .as_ref()
            .map(|services| services.intent(&record.transcript));
        if self.deep_switching && matches!(intent, Some(Intent::Research(_))) {
            self.start_permission(
                record,
                utterance.trace,
                Plan::Speech("The research model is changing. Try again when it's ready.".into()),
            );
            return Ok(());
        }
        if self.deep_switching && matches!(intent, Some(Intent::Routed(home_harness::Route::Deep)))
        {
            intent = Some(Intent::Direct);
            record.context["deep_model_loading"] = serde_json::json!(true);
        }
        let direct = intent
            .as_ref()
            .is_none_or(|intent| matches!(intent, Intent::Direct));
        let deep = matches!(
            intent,
            Some(Intent::Routed(home_harness::Route::Deep) | Intent::Research(_))
        );
        let agent = self
            .agents
            .as_ref()
            .and_then(agents::AgentSession::active_reply);
        let agent_id = agent.as_ref().map(|agent| agent.profile.id.as_str());
        if self.history_agent.as_deref() != agent_id {
            self.history = History::default();
            self.history_agent = agent_id.map(str::to_owned);
        }
        if let Some(agent) = &agent {
            record.context["agent"] = serde_json::json!(agent.profile.name);
            record.context["model"] = serde_json::json!(agent.model.label);
            record.context["custom_voice"] = serde_json::json!(agent.tts.is_some());
            if agents::asks_identity(&record.transcript) {
                record.context["route"] = serde_json::json!("agent_identity");
                utterance.trace.mark(Stage::RouteSelected);
                self.start_spoken(
                    record,
                    utterance.trace,
                    format!("I'm {}.", agent.profile.name),
                );
                return Ok(());
            }
        }
        let agent_system = self
            .agents
            .as_ref()
            .zip(agent.as_ref())
            .map(|(session, agent)| session.system(agent));
        let messages = if let Some(agent) = &agent {
            (agent.model.format == ModelFormat::ServerTemplate).then(|| {
                self.history.messages(
                    agent_system
                        .as_deref()
                        .expect("selected agent has a system prompt"),
                    &record.transcript,
                )
            })
        } else {
            self.services
                .as_ref()
                .filter(|_| deep)
                .and_then(|services| services.deep_system.as_deref())
                .map(|system| self.history.messages(system, &record.transcript))
        };
        let prompt = if messages.is_none() {
            let prompt = if let Some(system) = agent_system {
                let mut config = self.config.as_ref().clone();
                config.prefix =
                    format!("<|im_start|>system\n{system}<|im_end|>\n<|im_start|>user\n");
                self.history.prompt(&config, &record.transcript)
            } else {
                self.prompt(&record.transcript, direct)
            };
            record.context["prompt"] = serde_json::Value::String(prompt.clone());
            prompt
        } else {
            String::new()
        };
        let draft = self
            .draft
            .take()
            .filter(|draft| agent.is_none() && direct && draft.matches(&record.turn_id, &prompt));
        if self.input.live {
            eprintln!("You: {}", record.transcript);
        }
        if let Some(display) = &mut self.display {
            display.begin(&record.transcript, FaceState::Thinking);
        }
        let mut request = CompletionRequest {
            prompt,
            max_tokens: self.max_tokens,
            cache_prompt: true,
            slot: Some(self.slots.fast),
            stop: if messages.is_none() {
                self.config.stop.clone()
            } else {
                Vec::new()
            },
        };
        let mut backend = self.backend.clone();
        if let Some(agent) = &agent {
            backend = agent.backend.clone();
            if !live_settings::same_endpoint(&self.config.endpoint, &agent.model.endpoint) {
                request.slot = None;
            }
        }
        let orchestration = self
            .services
            .as_ref()
            .zip(intent)
            .map(|(services, intent)| {
                utterance.trace.mark(Stage::RouteSelected);
                record.context["route"] = serde_json::json!(intent.label());
                record.context["user"] = serde_json::json!(services.user);
                if deep && agent.is_none() {
                    backend = services.deep.clone();
                    if !services.deep_uses_fast_slot {
                        request.slot = matches!(self.playback, Playback::Network(_))
                            .then_some(self.slots.deep);
                    }
                    record.context["model"] = serde_json::json!(services.deep_model_label);
                }
                Orchestration {
                    services: services.clone(),
                    intent,
                    transcript: record.transcript.clone(),
                    target: self.target(services),
                    suffix: self.config.suffix.clone(),
                }
            });
        if let Some(output) = self.playback.network() {
            output.begin(record.turn_id.clone());
        }
        self.answer = Some(Answer {
            work: Work::start(
                Plan::Model(Box::new(ModelPlan {
                    backend,
                    request,
                    messages,
                    draft,
                    orchestration,
                })),
                self.reply_tts(),
                utterance.trace,
                self.playback.rate(),
                self.gain,
                self.display.as_ref().map(VoiceDisplay::handle),
            ),
            record,
            reminder: None,
        });
        Ok(())
    }

    fn prompt(&self, text: &str, direct: bool) -> String {
        let base = self.history.prompt(&self.config, text);
        if direct {
            if let Some(services) = &self.services {
                return augment_prompt(&base, &self.config.suffix, &services.known_context(text));
            }
        }
        base
    }

    fn maybe_speculate(&mut self) {
        if self.draft.is_some()
            || self.answer.is_some()
            || self.shutting_down
            || self.pause_samples < self.speculate_after
            || self
                .agents
                .as_ref()
                .is_some_and(agents::AgentSession::has_reply)
        {
            return;
        }
        let Some((id, trace)) = self.input.candidate() else {
            return;
        };
        let Some((_, partial)) = self.partial.as_ref().filter(|(turn, _)| turn == id) else {
            return;
        };
        let Some(services) = &self.services else {
            return;
        };
        if partial.trim().len() < 4
            || strip_wake(partial, &services.wake_phrase) != partial
            || permission_commands::reserved(partial)
            || permission_commands::contains_confirmation(partial)
            || swarm_jobs::recognize(partial).is_some()
            || agent_profiles::parse_voice(partial).is_some()
            || matches!(self.playback, Playback::Network(_))
                && network::recognize_handoff(partial).is_some()
            || !matches!(services.intent(partial), Intent::Direct)
        {
            return;
        }
        let request = CompletionRequest {
            prompt: self.prompt(partial, true),
            max_tokens: self.max_tokens,
            cache_prompt: true,
            slot: Some(self.slots.fast),
            stop: self.config.stop.clone(),
        };
        self.draft = Some(Draft::launch(
            id.clone(),
            trace,
            self.backend.clone(),
            request,
        ));
    }

    fn acknowledge_wake(&mut self, wake: WakeMatch) -> Result<()> {
        let detected = Instant::now();
        self.wake_at = Some(detected);
        if let Some(display) = &mut self.display {
            display.wake(detected);
        }
        let id = TurnId::new(Uuid::new_v4().to_string())?;
        let trace = TurnTrace::with_origin(id.clone(), detected);
        trace.mark_at(Stage::WakeDetected, detected);
        let mut record = InteractionRecord::new(id, wake.phrase);
        record.room_id = Some(self.room.clone());
        record.session_id = Some(self.session.clone());
        record.context = serde_json::json!({"kind":"wake", "score":wake.score, "processed_samples":wake.processed_samples});
        if self.input.live {
            eprintln!("Awake");
        }
        let rate = self.playback.rate();
        if let Some(display) = &self.display {
            let (palette, gain) = display.handle().sound_theme();
            self.sound.use_theme(rate, &palette, gain)?;
        }
        let cue =
            self.sound
                .bank
                .samples(Cue::Wake, home_cues::local_minute(), self.answer.is_some());
        let Some((cue, audible)) = cue.zip(self.sound.bank.wake_ack_frame()) else {
            record.context["acknowledgement"] = serde_json::json!("silent");
            record.timings = trace.snapshot();
            return self.record(record);
        };
        record.context["acknowledgement"] = serde_json::json!("audio_estimate");
        let frame = self.playback.queued_frames();
        if self.playback.write(cue) == cue.len() {
            self.cue = Some(WakeCue {
                trace,
                record,
                frame: frame + audible as u64,
            });
        } else {
            record.status = TurnStatus::Failed;
            record.error = Some("wake cue could not enter playback".into());
            record.timings = trace.snapshot();
            self.record(record)?;
        }
        Ok(())
    }

    fn target(&self, services: &Services) -> Target {
        Target {
            user: services.user.clone(),
            room: self.room.as_str().to_owned(),
            session: Some(self.session.as_str().to_owned()),
        }
    }

    fn reply_tts(&self) -> Arc<TtsClient> {
        self.agents
            .as_ref()
            .and_then(agents::AgentSession::active_tts)
            .unwrap_or_else(|| self.tts.clone())
    }

    fn swarm_command(&mut self, command: swarm_jobs::Command) -> String {
        if self.deep_switching && matches!(command, swarm_jobs::Command::Start(_)) {
            return "The deep model is changing. Give me the project again when it's ready.".into();
        }
        let command = match command {
            swarm_jobs::Command::ReadAgentReport(ref name) if name.starts_with("number ") => {
                let Some(agents) = &self.agents else {
                    return "There are no saved agents in this session.".into();
                };
                match agents.find(name) {
                    Ok(profile) => swarm_jobs::Command::ReadAgentReport(profile.id),
                    Err(error) => return error.to_string(),
                }
            }
            command => command,
        };
        let roster = self.swarm_roster();
        let agents = if matches!(command, swarm_jobs::Command::Start(_)) {
            match self
                .agents
                .as_ref()
                .map(agents::AgentSession::roster)
                .transpose()
            {
                Ok(agents) => agents.unwrap_or_default(),
                Err(error) => return error.to_string(),
            }
        } else {
            agents::NamedAgents::default()
        };
        self.swarm.handle(
            command,
            &self.models,
            &roster.manager,
            &roster.workers,
            agents,
        )
    }

    fn agent_command(&mut self, command: VoiceCommand<'_>) -> Plan {
        let swarm_roster = self.swarm_roster();
        let Some(agents) = &mut self.agents else {
            return Plan::Speech("Manage custom agents in the desktop assistant.".into());
        };
        let display = self.display.as_ref().map(VoiceDisplay::handle);
        let outcome = match command {
            VoiceCommand::Use(name) => agents
                .select(name, &self.models, display)
                .map(Plan::Permission),
            VoiceCommand::DefaultAssistant => Ok(Plan::Speech(agents.restore(display))),
            VoiceCommand::ManagerChooses(goal) => (|| {
                ensure!(
                    !self.deep_switching,
                    "The deep model is changing. Try again when it's ready."
                );
                let permissions = self
                    .permissions
                    .clone()
                    .context("The desktop Permissions panel is needed for agent roster review.")?;
                let roster = agents.manager_plan(permissions)?;
                if let Some(display) = display {
                    display.set_permissions_open(true);
                }
                Ok(Plan::Speech(self.swarm.handle(
                    swarm_jobs::Command::Start(goal.into()),
                    &self.models,
                    &swarm_roster.manager,
                    &swarm_roster.workers,
                    roster,
                )))
            })(),
            other => agents.assign(other).map(Plan::Speech),
        };
        outcome.unwrap_or_else(|error| Plan::Speech(error.to_string()))
    }

    fn swarm_roster(&self) -> SwarmRoster {
        self.swarm_roster
            .read()
            .expect("swarm roster lock")
            .clone()
            .unwrap_or_else(|| {
                let manager = self.active_model.as_deref().unwrap_or("qwen-fast");
                let mut workers = vec!["qwen-fast".into()];
                if manager != "qwen-fast" {
                    workers.push(manager.to_owned());
                }
                SwarmRoster {
                    manager: manager.to_owned(),
                    workers,
                }
            })
    }

    fn poll_swarm(&mut self) -> Result<()> {
        if let Some(voices) = &mut self.swarm_voices {
            voices.retain_project(self.swarm.announcement_project());
        }
        if self.shutting_down
            || self.input.sleeping(Instant::now())
            || self
                .playback
                .network()
                .is_some_and(|output| !output.connected())
        {
            return Ok(());
        }
        let Some(next) = self.swarm.peek_announcement() else {
            return Ok(());
        };
        let (tts, voice) = match next.agent.as_ref() {
            Some(agent) => match agent.voice_reference.as_deref() {
                Some(reference) => {
                    let voice = self
                        .agents
                        .as_ref()
                        .and_then(|session| session.tts_for_reference(reference))
                        .map(VoiceState::Ready)
                        .or_else(|| {
                            self.swarm_voices
                                .as_mut()
                                .map(|voices| voices.voice(next.project_id, reference))
                        })
                        .unwrap_or(VoiceState::Unavailable);
                    match voice {
                        VoiceState::Ready(tts) => (tts, "custom"),
                        VoiceState::Loading => return Ok(()),
                        VoiceState::Unavailable => (self.tts.clone(), "fallback"),
                    }
                }
                None => (self.tts.clone(), "default"),
            },
            None => (self.reply_tts(), "assistant"),
        };
        if !self.idle() || Instant::now() < self.next_swarm_speech {
            return Ok(());
        }
        let Some(next) = self.swarm.take_if_current(&next) else {
            return Ok(());
        };
        let id = TurnId::new(Uuid::new_v4().to_string())?;
        let trace = Arc::new(TurnTrace::new(id.clone()));
        let mut record = InteractionRecord::new(id, "");
        record.room_id = Some(self.room.clone());
        record.session_id = Some(self.session.clone());
        record.context = serde_json::json!({
            "kind": "swarm_progress", "route": "swarm",
            "swarm_project_id": next.project_id, "swarm_announcement": next.kind.as_str(),
            "swarm_voice": voice,
        });
        let mut text = next.text;
        if let Some(agent) = next.agent {
            record.context["swarm_agent_id"] = serde_json::json!(agent.id);
            record.context["swarm_speaker"] = serde_json::json!(agent.name);
            if voice == "fallback" {
                text = format!(
                    "{}'s custom voice is unavailable. Their update follows. {text}",
                    agent.name
                );
            }
        }
        if let Some(outcome) = self.swarm.completed_models_for(next.project_id) {
            record.context["swarm"] = outcome;
        }
        self.start_plan_with_voice(record, trace, Plan::Speech(text), tts);
        Ok(())
    }

    fn start_spoken(&mut self, record: InteractionRecord, trace: Arc<TurnTrace>, text: String) {
        self.start_plan(record, trace, Plan::Speech(text));
    }

    fn start_permission(
        &mut self,
        mut record: InteractionRecord,
        trace: Arc<TurnTrace>,
        plan: Plan,
    ) {
        self.draft = None;
        trace.mark(Stage::RouteSelected);
        record.context["route"] = serde_json::json!("permissions");
        record.transcript = "Permission command".into();
        self.start_plan(record, trace, plan);
    }

    fn start_plan(&mut self, record: InteractionRecord, trace: Arc<TurnTrace>, plan: Plan) {
        self.start_plan_with_voice(record, trace, plan, self.reply_tts());
    }

    fn start_plan_with_voice(
        &mut self,
        record: InteractionRecord,
        trace: Arc<TurnTrace>,
        plan: Plan,
        tts: Arc<TtsClient>,
    ) {
        if let Some(display) = &mut self.display {
            display.begin(&record.transcript, FaceState::Thinking);
        }
        if let Some(output) = self.playback.network() {
            output.begin(record.turn_id.clone());
        }
        let work = Work::start(
            plan,
            tts,
            trace,
            self.playback.rate(),
            self.gain,
            self.display.as_ref().map(VoiceDisplay::handle),
        );
        self.answer = Some(Answer {
            work,
            record,
            reminder: None,
        });
    }

    async fn poll_reminders(&mut self) -> Result<()> {
        if self.shutting_down
            || !self.idle()
            || self
                .playback
                .network()
                .is_some_and(|output| !output.connected())
        {
            return Ok(());
        }
        let Some(services) = self.services.clone() else {
            return Ok(());
        };
        let target = self.target(&services);
        let Some(proactive) = &mut self.proactive else {
            return Ok(());
        };
        if let Some(task) = &proactive.settlement {
            if !task.is_finished() {
                return Ok(());
            }
            if let Err(error) = proactive
                .settlement
                .take()
                .expect("settlement exists")
                .await?
            {
                tracing::warn!(%error, "could not settle reminder playback");
                proactive.next_poll = Instant::now() + Duration::from_secs(1);
            }
        }
        if let Some(task) = &proactive.lookup {
            if !task.is_finished() {
                return Ok(());
            }
            match proactive.lookup.take().expect("lookup exists").await? {
                Ok(reminders) => {
                    if let Some(reminder) = reminders.into_iter().next() {
                        self.speak_reminder(reminder)?;
                    }
                }
                Err(error) => tracing::warn!(%error, "could not query due reminders"),
            }
        } else if Instant::now() >= proactive.next_poll {
            proactive.next_poll = Instant::now() + Duration::from_millis(100);
            proactive.lookup = Some(tokio::spawn(async move {
                Ok(services.scheduler.due(&target).await?)
            }));
        }
        Ok(())
    }

    fn speak_reminder(&mut self, reminder: Reminder) -> Result<()> {
        let id = TurnId::new(Uuid::new_v4().to_string())?;
        let trace = Arc::new(TurnTrace::new(id.clone()));
        let mut record = InteractionRecord::new(id, "");
        record.room_id = Some(self.room.clone());
        record.session_id = Some(self.session.clone());
        record.context = serde_json::json!({"kind":"proactive", "reminder": reminder});
        self.input.keep_awake(Instant::now());
        if let Some(display) = &mut self.display {
            display.begin("", FaceState::Alert);
            display.reminder(&reminder);
        }
        if let Some(output) = self.playback.network() {
            output.begin(record.turn_id.clone());
        }
        let work = Work::start(
            Plan::Speech(reminder.text),
            self.reply_tts(),
            trace,
            self.playback.rate(),
            self.gain,
            self.display.as_ref().map(VoiceDisplay::handle),
        );
        self.answer = Some(Answer {
            work,
            record,
            reminder: Some(reminder.id),
        });
        Ok(())
    }

    fn settle_reminder(&mut self, id: String, spoken: bool) {
        if let (Some(services), Some(proactive)) = (&self.services, &mut self.proactive) {
            let scheduler = services.scheduler.clone();
            proactive.settlement = Some(tokio::spawn(async move {
                if spoken {
                    Ok(scheduler.acknowledge(&id).await?)
                } else {
                    Ok(scheduler.defer(&id, Duration::from_secs(20)).await?)
                }
            }));
        }
    }

    fn record(&mut self, record: InteractionRecord) -> Result<()> {
        self.hud.record(record.timings.clone());
        if let Some(display) = &mut self.display {
            display.record(&record);
        }
        if self.input.live {
            if let Some(error) = &record.error {
                eprintln!("Voice turn: {error}");
            }
            if let Some(text) = &record.spoken_response {
                eprintln!("Assistant: {text}");
            }
            for (metric, name) in [
                (Metric::EndOfTurn, "End of turn"),
                (Metric::FinalTranscriptDelay, "Final transcript"),
                (Metric::LlmTtft, "LLM TTFT"),
                (Metric::TtsFirstChunk, "TTS first PCM"),
                (Metric::Ttfa, "TTFA"),
                (Metric::BargeInToSilence, "Interrupt to silence"),
            ] {
                if let Some(summary) = self.hud.summary(metric) {
                    eprintln!(
                        "{name} {:.1} ms | p50 {:.1} ms | p95 {:.1} ms | n={}",
                        summary.last_us as f64 / 1000.0,
                        summary.p50_us as f64 / 1000.0,
                        summary.p95_us as f64 / 1000.0,
                        summary.samples
                    );
                }
            }
        } else if !matches!(self.playback, Playback::Network(_)) {
            self.finished.push_back(record.clone());
        }
        self.records
            .as_ref()
            .context("turn log has closed")?
            .try_send(record)
            .context("turn log could not accept an interaction")?;
        Ok(())
    }

    async fn stop(&mut self) -> Result<()> {
        let now = Instant::now();
        self.shutting_down = true;
        if let Some(project) = self.swarm.project() {
            self.swarm.cancel_project(project.id);
        }
        self.draft = None;
        self.input.finish_pending()?;
        if let Some(answer) = &mut self.answer {
            answer.work.interrupt(&mut self.playback, None, now);
        }
        // Keep polling until the final audio callback and any STT finalization arrive.
        let until = now + Duration::from_secs(2);
        let mut timer = timer();
        while !self.idle() && Instant::now() < until {
            timer.tick().await;
            self.tick().await?;
        }
        self.records.take();
        if let Some(log) = self.log.take() {
            log.finish().await?;
        }
        if let Some(task) = self
            .proactive
            .as_mut()
            .and_then(|state| state.settlement.take())
        {
            task.await??;
        }
        ensure!(
            self.idle(),
            "voice shutdown timed out with a turn still in progress"
        );
        Ok(())
    }

    fn idle(&self) -> bool {
        self.answer.is_none()
            && self.queued.is_empty()
            && !self.input.pending()
            && self.cue.is_none()
    }
}

fn timer() -> tokio::time::Interval {
    let mut timer = interval(PERIOD);
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    timer
}

pub(crate) struct LiveOptions<'a> {
    pub input_id: Option<&'a str>,
    pub output_id: Option<&'a str>,
    pub seconds: Option<u64>,
    pub always_listen: bool,
    pub display: Option<DisplayHandle>,
    pub shutdown: CancellationToken,
    pub settings: Option<SettingsReceiver>,
    pub model_gate: ModelGate,
    pub swarm: SwarmJobs,
    pub permissions: Permissions,
    pub profiles: agent_profiles::Profiles,
    pub manage_deep_model: Option<u64>,
}

pub async fn live(config: &Config, options: LiveOptions<'_>) -> Result<()> {
    let LiveOptions {
        input_id,
        output_id,
        seconds,
        always_listen,
        display,
        shutdown,
        settings,
        model_gate,
        swarm,
        permissions,
        profiles,
        manage_deep_model,
    } = options;
    let mut host = DeepHost::new(manage_deep_model);
    if let Some(model) = config.active_model() {
        let Some(result) = shutdown.run_until_cancelled(host.select(model)).await else {
            return Ok(());
        };
        result?;
    }
    let opening = Engine::open(
        config,
        Mode {
            live: true,
            wake: !always_listen,
            proactive: true,
            display,
            daytime_cues: false,
        },
        Some(Mic::open(input_id)?),
        output_id,
        None,
    );
    let Some(opened) = shutdown.run_until_cancelled(opening).await else {
        return Ok(());
    };
    let mut engine = opened?;
    engine.swarm = swarm;
    engine.permissions = Some(permissions);
    engine.enable_custom_agents(config, profiles)?;
    let host = Arc::new(tokio::sync::Mutex::new(host));
    let mut settings = settings
        .zip(config.phase2.as_ref())
        .zip(config.active_model())
        .map(|((receiver, phase2), model)| {
            live_settings::LiveSettings::new(
                receiver,
                host.clone(),
                model_gate,
                phase2.wake_dir.clone(),
                model.clone(),
            )
        });
    engine.start_devices()?;
    let name = config
        .active_profile()
        .map_or("Voice", |profile| &profile.name);
    match config.phase2.as_ref().filter(|_| !always_listen) {
        Some(phase2) => eprintln!(
            "{name} ready. Say “{}”. Press Ctrl+C to stop.",
            phase2.wake_phrase
        ),
        None => eprintln!("{name} ready. Speak naturally. Press Ctrl+C to stop."),
    }
    let end = async move {
        if let Some(seconds) = seconds {
            tokio::time::sleep(Duration::from_secs(seconds)).await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::pin!(end);
    let mut timer = timer();
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);
    loop {
        tokio::select! {
            signal = &mut interrupt => { signal?; break; }
            _ = shutdown.cancelled() => break,
            _ = &mut end => break,
            _ = timer.tick() => {
                engine.tick().await?;
                if let Some(settings) = &mut settings {
                    settings.tick(&mut engine).await?;
                }
            }
        }
    }
    engine.stop().await
}
