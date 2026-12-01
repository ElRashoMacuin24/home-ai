use super::endpoint::Endpoint;
use super::reply::sample_duration;
use crate::config::Phase2Config;
use crate::permission_commands;
use anyhow::{Context, Result};
use home_audio::SpeechFrontEnd;
use home_proto::TurnId;
use home_stt::{Recognizer, Stream};
use home_telemetry::{Stage, TurnTrace};
use home_turn::{WakeMatch, WakeWord};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{mpsc, Arc},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc as async_mpsc, oneshot};
use uuid::Uuid;

pub const RATE: u32 = 16_000;
pub const BLOCK: usize = 160;
const PRE_ROLL: usize = 60;
const WAKE_PRE_ROLL: usize = 115;
const WAKE_COMMAND_PRE_ROLL: usize = 32;
const RAW_ONSET_WINDOW: Duration = Duration::from_millis(450);
const MAX_UTTERANCE: Duration = Duration::from_secs(25);
// Give the streaming decoder more right context for short trailing digit sounds.
// This padding is processed immediately and never extends microphone capture.
static CONFIRMATION_TAIL: [f32; RATE as usize * 350 / 1_000] = [0.0; RATE as usize * 350 / 1_000];

#[derive(Clone, Copy)]
pub struct Frame {
    pub pcm: [f32; BLOCK],
    pub at: Instant,
}

pub struct Detection {
    pub started: Option<Instant>,
    pub speaking: bool,
    pub rms: f32,
    pub mic_rms: f32,
    pub at: Instant,
    pub pause_samples: u64,
    pub wake: Option<WakeMatch>,
}

pub struct Framer {
    pending: VecDeque<Frame>,
    buffered: [f32; BLOCK],
    len: usize,
    clock: Option<Instant>,
    total: usize,
}

impl Default for Framer {
    fn default() -> Self {
        Self {
            pending: VecDeque::with_capacity(24),
            buffered: [0.0; BLOCK],
            len: 0,
            clock: None,
            total: 0,
        }
    }
}

impl Framer {
    pub fn push(&mut self, mut samples: &[f32], origin: Instant) {
        let clock = *self.clock.get_or_insert(origin);
        while !samples.is_empty() {
            let n = (BLOCK - self.len).min(samples.len());
            self.buffered[self.len..self.len + n].copy_from_slice(&samples[..n]);
            self.len += n;
            samples = &samples[n..];
            if self.len == BLOCK {
                self.pending.push_back(Frame {
                    pcm: self.buffered,
                    at: clock + sample_duration(self.total, RATE),
                });
                self.total += BLOCK;
                self.len = 0;
            }
        }
    }

    pub fn next(&mut self) -> Option<Frame> {
        self.pending.pop_front()
    }

    pub fn reset(&mut self) {
        self.pending.clear();
        self.len = 0;
        self.clock = None;
        self.total = 0;
    }
}

pub struct Utterance {
    pub id: TurnId,
    pub trace: Arc<TurnTrace>,
    pub onset: Instant,
    pub woke: bool,
    pub capture_epoch: u64,
}

pub struct Transcript {
    pub utterance: Utterance,
    pub text: Result<String>,
    pub semantic_score: Option<f32>,
}

#[allow(
    clippy::large_enum_variant,
    reason = "PCM blocks stay inline in the bounded channel"
)]
enum Job {
    Start(Utterance),
    Audio([f32; BLOCK]),
    Finish(Option<f32>),
}

pub enum Event {
    Partial { turn: TurnId, text: String },
    Final(Transcript),
}

struct Active {
    id: TurnId,
    trace: Arc<TurnTrace>,
    onset: Instant,
    raw_until: Option<Instant>,
    raw_when_silent: bool,
}

struct WakeGate {
    detector: WakeWord,
    until: Option<Instant>,
    prefix_at: Option<Instant>,
    window: Duration,
}

impl WakeGate {
    fn sleeping(&self, now: Instant) -> bool {
        self.until.is_none_or(|until| now >= until)
    }

    fn arm(&mut self, now: Instant) {
        if self.sleeping(now) {
            self.detector.reset();
        }
        self.until = Some(now + self.window);
    }
}

pub struct Input {
    pub frontend: SpeechFrontEnd,
    jobs: mpsc::SyncSender<Job>,
    pub events: async_mpsc::Receiver<Event>,
    pre_roll: VecDeque<(Frame, [f32; BLOCK], bool)>,
    active: Option<Active>,
    pending: usize,
    endpoint: Option<Endpoint>,
    wake: Option<WakeGate>,
    network_segment: Option<bool>,
    pub capture_epoch: u64,
    pub live: bool,
}

impl Input {
    pub async fn open(
        frontend: SpeechFrontEnd,
        model: PathBuf,
        threads: usize,
        live: bool,
        phase2: Option<&Phase2Config>,
        wake_required: bool,
    ) -> Result<Self> {
        let endpoint = if let Some(config) = phase2 {
            Some(Endpoint::open(config).await?)
        } else {
            None
        };
        let wake = phase2
            .filter(|_| wake_required)
            .map(|config| -> Result<_> {
                Ok(WakeGate {
                    detector: WakeWord::open(&config.wake_dir, &config.wake_phrase)?,
                    until: None,
                    prefix_at: None,
                    window: Duration::from_secs(config.awake_seconds),
                })
            })
            .transpose()?;
        let (jobs, work) = mpsc::sync_channel(256);
        let (send, events) = async_mpsc::channel(16);
        let (ready, loaded) = oneshot::channel();
        std::thread::Builder::new()
            .name("streaming-stt".into())
            .spawn(move || match Recognizer::open(&model, threads) {
                Ok(recognizer) => {
                    if ready.send(Ok(())).is_ok() {
                        recognize(recognizer, work, send);
                    }
                }
                Err(error) => {
                    let _ = ready.send(Err(error));
                }
            })
            .context("start the streaming STT worker")?;
        loaded
            .await
            .context("STT worker stopped during startup")??;
        Ok(Self {
            frontend,
            jobs,
            events,
            pre_roll: VecDeque::with_capacity(if wake.is_some() {
                WAKE_PRE_ROLL
            } else {
                PRE_ROLL
            }),
            active: None,
            pending: 0,
            endpoint,
            wake,
            network_segment: None,
            capture_epoch: 0,
            live,
        })
    }

    pub fn pending(&self) -> bool {
        self.pending != 0
    }

    pub fn completed(&mut self) {
        self.pending -= 1;
    }

    pub fn candidate(&self) -> Option<(&TurnId, Arc<TurnTrace>)> {
        self.active
            .as_ref()
            .map(|turn| (&turn.id, turn.trace.clone()))
    }

    pub fn keep_awake(&mut self, now: Instant) {
        if let Some(wake) = &mut self.wake {
            wake.arm(now);
        }
    }

    pub fn sleeping(&self, now: Instant) -> bool {
        self.wake.as_ref().is_some_and(|wake| wake.sleeping(now))
    }

    pub fn has_wake(&self) -> bool {
        self.wake.is_some()
    }

    pub fn replace_wake(&mut self, detector: WakeWord) {
        if let Some(wake) = &mut self.wake {
            wake.detector = detector;
            self.sleep();
        }
    }

    pub fn sleep(&mut self) {
        if let Some(wake) = &mut self.wake {
            wake.until = None;
            wake.prefix_at = None;
            wake.detector.reset();
        }
        self.pre_roll.clear();
        self.frontend.finish_segment();
    }

    pub fn process(
        &mut self,
        frame: Frame,
        quiet_playback_mic: bool,
        output_silent: bool,
    ) -> Result<Detection> {
        let mut clean = [0.0; BLOCK];
        let activity = self.frontend.process(&frame.pcm, &mut clean)?;
        self.process_activity(
            frame,
            clean,
            activity,
            quiet_playback_mic,
            output_silent,
            false,
        )
    }

    pub fn start_network_segment(&mut self, wake: bool) {
        self.pre_roll.clear();
        self.network_segment = Some(wake);
    }

    pub fn finish_network_segment(&mut self, end: Instant) -> Result<()> {
        self.network_segment = None;
        self.frontend.finish_segment();
        self.finish_at(end)
    }

    pub fn reset_network_capture(&mut self) -> Result<()> {
        self.capture_epoch += 1;
        self.network_segment = None;
        self.sleep();
        self.finish_pending()
    }

    pub fn process_clean(&mut self, frame: Frame) -> Result<Detection> {
        let activity = self.frontend.process_clean(&frame.pcm)?;
        self.process_activity(frame, frame.pcm, activity, false, true, true)
    }

    fn process_activity(
        &mut self,
        frame: Frame,
        clean: [f32; BLOCK],
        activity: home_audio::SpeechActivity,
        quiet_playback_mic: bool,
        output_silent: bool,
        network: bool,
    ) -> Result<Detection> {
        let clean = Frame {
            pcm: clean,
            at: frame.at,
        };
        let mut match_found = None;
        let mut sleeping = false;
        if let Some(wake) = &mut self.wake {
            if wake.sleeping(frame.at) && self.active.is_none() {
                match_found = wake.detector.push(&clean.pcm)?;
                sleeping = match_found.is_none();
                if !sleeping {
                    wake.arm(frame.at);
                    wake.prefix_at = Some(frame.at);
                }
            }
        }
        let mut started = None;
        if !sleeping
            && (!network || self.network_segment.is_some())
            && self.active.is_none()
            && (activity.started || match_found.is_some() && activity.speaking)
        {
            let end = frame.at + Duration::from_millis(10);
            let backtrack = sample_duration(activity.start_backtrack_samples as usize, RATE);
            let onset = end.checked_sub(backtrack).unwrap_or(frame.at).min(frame.at);
            let origin = self
                .pre_roll
                .front()
                .map_or(onset, |(first, _, _)| first.at.min(onset));
            let id = TurnId::new(Uuid::new_v4().to_string())?;
            let trace = Arc::new(TurnTrace::with_origin(id.clone(), origin));
            trace.mark_at(Stage::SpeechStarted, onset);
            if self.live {
                eprintln!("Listening");
                trace.mark(Stage::SpeechAcknowledged);
            }
            let local_wake = self
                .wake
                .as_mut()
                .and_then(|wake| wake.prefix_at.take())
                .is_some_and(|at| {
                    at == frame.at
                        || self
                            .pre_roll
                            .front()
                            .is_some_and(|(first, _, _)| first.at <= at)
                });
            let woke = local_wake || self.network_segment.take().unwrap_or_default();
            self.send(Job::Start(Utterance {
                id: id.clone(),
                trace: trace.clone(),
                onset,
                woke,
                capture_epoch: self.capture_epoch,
            }))?;
            self.pending += 1;
            if let Some(endpoint) = &mut self.endpoint {
                endpoint.reset();
            }
            // Keep the onset intact when the microphone observed negligible
            // playback leakage. Silero still makes its decision on cleaned PCM.
            let raw_when_silent = match_found.is_none();
            for (previous, raw, previously_silent) in &self.pre_roll {
                self.send(Job::Audio(
                    if quiet_playback_mic || raw_when_silent && *previously_silent {
                        *raw
                    } else {
                        previous.pcm
                    },
                ))?;
            }
            if let Some(endpoint) = &mut self.endpoint {
                for (previous, _, _) in &self.pre_roll {
                    endpoint.push(&previous.pcm);
                }
            }
            self.active = Some(Active {
                id,
                trace,
                onset,
                raw_until: quiet_playback_mic.then_some(onset + RAW_ONSET_WINDOW),
                raw_when_silent,
            });
            started = Some(onset);
            self.keep_awake(frame.at);
        }
        if let Some(active) = &self.active {
            let pcm = if active.raw_when_silent && output_silent
                || active.raw_until.is_some_and(|until| frame.at < until)
            {
                frame.pcm
            } else {
                clean.pcm
            };
            self.send(Job::Audio(pcm))?;
            let frame_end = clean.at + Duration::from_millis(10);
            let pause = activity
                .pause_samples
                .max(activity.trailing_silence_samples);
            let early = self.endpoint.as_mut().is_some_and(|endpoint| {
                endpoint.push(&pcm);
                endpoint.evaluate(pause, &active.trace)
            });
            if activity.ended
                || early
                || frame_end.saturating_duration_since(active.onset) >= MAX_UTTERANCE
            {
                let trailing = sample_duration(pause as usize, RATE);
                let end = frame_end
                    .checked_sub(trailing)
                    .unwrap_or(frame_end)
                    .max(active.onset);
                active.trace.mark_at(Stage::SpeechEnded, end);
                active.trace.mark(Stage::TurnCommitted);
                let score = self.endpoint.as_ref().and_then(Endpoint::score);
                self.send(Job::Finish(score))?;
                self.frontend.finish_segment();
                self.active = None;
                self.pre_roll.clear();
                self.keep_awake(frame.at);
            }
        } else {
            let limit = if sleeping { WAKE_PRE_ROLL } else { PRE_ROLL };
            if match_found.is_some() {
                // The first consonant of an immediate command can arrive
                // between the wake word and its detection by the model.
                while self.pre_roll.len() > WAKE_COMMAND_PRE_ROLL {
                    self.pre_roll.pop_front();
                }
            }
            while self.pre_roll.len() >= limit {
                self.pre_roll.pop_front();
            }
            self.pre_roll.push_back((clean, frame.pcm, output_silent));
        }
        let rms = |pcm: &[f32; BLOCK]| {
            (pcm.iter().map(|sample| sample * sample).sum::<f32>() / BLOCK as f32).sqrt()
        };
        Ok(Detection {
            started,
            speaking: activity.speaking,
            rms: rms(&clean.pcm),
            mic_rms: rms(&frame.pcm),
            at: frame.at,
            pause_samples: activity.pause_samples,
            wake: match_found,
        })
    }

    pub fn finish_pending(&mut self) -> Result<()> {
        self.finish_at(Instant::now())
    }

    fn finish_at(&mut self, end: Instant) -> Result<()> {
        if let Some(active) = self.active.take() {
            active
                .trace
                .mark_at(Stage::SpeechEnded, end.max(active.onset));
            active.trace.mark(Stage::TurnCommitted);
            self.send(Job::Finish(None))?;
        }
        Ok(())
    }

    fn send(&self, job: Job) -> Result<()> {
        self.jobs
            .try_send(job)
            .context("streaming STT worker could not keep up")
    }
}

fn recognize(recognizer: Recognizer, work: mpsc::Receiver<Job>, send: async_mpsc::Sender<Event>) {
    let mut turn: Option<(Utterance, Result<Stream>)> = None;
    let mut confirmation = false;
    while let Ok(job) = work.recv() {
        match job {
            Job::Start(utterance) => {
                turn = Some((utterance, Ok(recognizer.stream())));
                confirmation = false;
            }
            Job::Audio(pcm) => {
                if let Some((utterance, state)) = &mut turn {
                    if let Ok(stream) = state {
                        match recognizer.push(stream, &pcm) {
                            Ok(Some(partial)) => {
                                confirmation = confirmation
                                    || permission_commands::contains_confirmation(&partial);
                                utterance.trace.mark(Stage::SttFirstPartial);
                                let _ = send.try_send(Event::Partial {
                                    turn: utterance.id.clone(),
                                    text: partial,
                                });
                            }
                            Ok(None) => {}
                            Err(error) => *state = Err(error.into()),
                        }
                    }
                }
            }
            Job::Finish(semantic_score) => {
                if let Some((utterance, stream)) = turn.take() {
                    let text = stream.and_then(|mut stream| {
                        if confirmation {
                            recognizer.push(&mut stream, &CONFIRMATION_TAIL)?;
                        }
                        Ok(recognizer.finish(stream)?)
                    });
                    utterance.trace.mark(Stage::TranscriptFinal);
                    if send
                        .blocking_send(Event::Final(Transcript {
                            utterance,
                            text,
                            semantic_score,
                        }))
                        .is_err()
                    {
                        return;
                    }
                }
            }
        }
    }
}
