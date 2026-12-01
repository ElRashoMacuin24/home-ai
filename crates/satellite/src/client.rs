use anyhow::{ensure, Context, Result};
use home_cues::{Cue, CueConfig};
use home_proto::{Address, AudioStream, Control, FaceState, Message, RoomId, SessionId, TurnId};
use home_rooms::{Decoder, FRAME_SAMPLES, WIRE_SAMPLES};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio::time::{interval, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use crate::{
    audio::{Frame, Mic, Output, StoppedPlayback},
    display::DisplayHandle,
    gate::{Gate, Hold, Start},
    timing::{capture_sample_time, Report},
    wire::Wire,
    ConnectArgs, FrontEndArgs, LiveArgs, PERIOD,
};

const AWAKE: Duration = Duration::from_secs(30);
const WAKE_TIMEOUT: Duration = Duration::from_secs(5);
const BARGE_VERIFY_TIMEOUT: Duration = Duration::from_millis(2_200);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub session: SessionId,
    pub turn: TurnId,
}

impl Reply {
    fn from_address(address: &Address) -> Result<Self> {
        Ok(Self {
            session: address
                .session_id
                .clone()
                .context("playback missing session")?,
            turn: address.turn_id.clone().context("playback missing turn")?,
        })
    }

    fn matches_address(&self, address: &Address) -> bool {
        address.session_id.as_ref() == Some(&self.session)
            && address.turn_id.as_ref() == Some(&self.turn)
    }
}

#[derive(Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    WakeDetected,
    WakeAccepted,
    WakeRejected,
    SpeechStarted,
    SpeechEnded,
    PlaybackStarted,
    PlaybackEnded,
    StopPlayback,
    BargeIn,
    Handoff,
    HandoffReady,
}

pub struct Event {
    pub at: Instant,
    pub kind: EventKind,
    pub session: Option<SessionId>,
    pub turn: Option<TurnId>,
    pub destination: Option<RoomId>,
}

struct PendingHandoff {
    address: Address,
    audio: StoppedPlayback,
    minimum_wait: Instant,
}

struct PendingBarge {
    reply: Reply,
    onset: Instant,
    held_at: Instant,
}

pub struct Client {
    wire: Wire,
    gate: Gate,
    output: Output,
    display: Option<DisplayHandle>,
    decoder: Decoder,
    wake_phrase: String,
    session: Option<SessionId>,
    reply: Option<Reply>,
    suppressed: VecDeque<TurnId>,
    awaiting_wake: Option<Instant>,
    arriving_session: Option<(SessionId, Instant)>,
    last_active: Instant,
    handoff: Option<PendingHandoff>,
    barge: Option<PendingBarge>,
    events: Option<Vec<Event>>,
    timing: Option<Report>,
}

impl Client {
    pub async fn connect(
        args: &ConnectArgs,
        frontend: &FrontEndArgs,
        output: Option<&str>,
        gain: f32,
        cues: &CueConfig,
        display: Option<DisplayHandle>,
        record: bool,
    ) -> Result<Self> {
        let wake_phrase = frontend.resolve_settings()?;
        let gate = Gate::open(frontend, &wake_phrase)?;
        let output = Output::open(output, gain, cues)?;
        let wire = Wire::connect(args).await?;
        Ok(Self {
            wire,
            gate,
            output,
            display,
            decoder: Decoder::new()?,
            wake_phrase,
            session: None,
            reply: None,
            suppressed: VecDeque::with_capacity(16),
            awaiting_wake: None,
            arriving_session: None,
            last_active: Instant::now(),
            handoff: None,
            barge: None,
            events: record.then(Vec::new),
            timing: None,
        })
    }

    pub fn start_playback(&self) -> Result<()> {
        self.output.start()
    }

    pub fn reply(&self) -> Option<&Reply> {
        self.reply.as_ref()
    }

    pub fn events(&self) -> &[Event] {
        self.events.as_deref().unwrap_or_default()
    }

    pub fn presence(&self, occupied: bool, confidence: u8) -> Result<()> {
        self.wire.control(
            Control::Presence {
                occupied,
                confidence,
            },
            None,
            None,
        )
    }

    fn event(
        &mut self,
        kind: EventKind,
        at: Instant,
        session: Option<SessionId>,
        turn: Option<TurnId>,
    ) {
        if let Some(events) = &mut self.events {
            events.push(Event {
                at,
                kind,
                session,
                turn,
                destination: None,
            });
        }
    }

    pub fn feed(&mut self, frame: Frame) -> Result<()> {
        let awake = self.session.is_some();
        let capture = self.gate.capture(
            frame,
            awake,
            self.awaiting_wake.is_some(),
            self.output.playing(),
        )?;
        match capture.hold {
            Hold::Pause => self.output.hold(true),
            Hold::Resume => self.output.hold(self.barge.is_some()),
            Hold::None => {}
        }
        if let Some((onset, _)) = capture.started.filter(|_| awake) {
            if let Some(display) = &self.display {
                display.mark_speech(onset);
                display.set_state(FaceState::Listening);
            }
        }
        if let Some(display) = &self.display {
            if !self.output.playing() {
                display.set_amplitude(capture.mic_level * 3.0);
            }
        }
        let frame_sample = capture.pcm.as_ref().map(|block| block.first);
        if let Some(end) = capture.end_previous {
            self.capture_end(end, frame.at, frame_sample)?;
        }
        if let Some(start) = capture.start {
            let now = Instant::now();
            match start {
                Start::Wake {
                    sample,
                    speech_sample,
                    level,
                } => {
                    self.awaiting_wake = Some(now);
                    self.last_active = now;
                    eprintln!(
                        "Wake detected in {}. Checking the speaker.",
                        self.wire.room()
                    );
                    if let Some(timing) = &mut self.timing {
                        timing.wake_detected(now);
                    }
                    if let Some(display) = &self.display {
                        display.mark_wake(now);
                        display.set_state_at(FaceState::Attentive, now);
                    }
                    self.output.cue(Cue::Wake, self.timing.is_some());
                    self.wire.control(
                        Control::WakeDetected {
                            capture_sample: sample,
                            speech_sample,
                            level,
                        },
                        None,
                        None,
                    )?;
                    self.event(EventKind::WakeDetected, now, None, None);
                }
                Start::Speech { sample } => {
                    if let Some(timing) = &mut self.timing {
                        timing.start_capture();
                    }
                    // Silence the local device quickly, but let the core verify
                    // the speaker before permanently canceling the addressed turn.
                    let barge_turn = capture
                        .started
                        .and_then(|(onset, _)| self.hold_for_barge(onset, now));
                    self.wire.control(
                        Control::SpeechStarted {
                            capture_sample: sample,
                        },
                        self.session.as_ref(),
                        barge_turn.as_ref(),
                    )?;
                    self.event(EventKind::SpeechStarted, now, self.session.clone(), None);
                }
            }
            for block in self.gate.pre_roll() {
                self.wire
                    .capture(&block.pcm, block.first, self.session.as_ref())?;
            }
        }
        if let Some(block) = capture.pcm {
            self.wire
                .capture(&block.pcm, block.first, self.session.as_ref())?;
            self.gate.remember_streamed(block, awake);
            self.last_active = Instant::now();
        }
        if let Some(end) = capture.end {
            self.capture_end(end, frame.at, frame_sample)?;
        }
        Ok(())
    }

    fn capture_end(&mut self, sample: u64, at: Instant, frame_sample: Option<u64>) -> Result<()> {
        self.wire.control(
            Control::SpeechEnded {
                capture_sample: sample,
            },
            self.session.as_ref(),
            None,
        )?;
        self.event(EventKind::SpeechEnded, at, self.session.clone(), None);
        if let Some(timing) = &mut self.timing {
            if let Some(at) = frame_sample.and_then(|first| capture_sample_time(at, first, sample))
            {
                timing.speech_ended(at, self.session.as_ref());
            }
        }
        Ok(())
    }

    fn hold_for_barge(&mut self, onset: Instant, held_at: Instant) -> Option<TurnId> {
        let reply = self.reply.clone()?;
        self.output.hold(true);
        let turn = reply.turn.clone();
        self.barge = Some(PendingBarge {
            reply,
            onset,
            held_at,
        });
        Some(turn)
    }

    fn release_barge(&mut self) {
        if self.barge.take().is_some() {
            self.output.hold(false);
        }
    }

    fn confirm_barge(&mut self, address: &Address) {
        let Some(PendingBarge {
            reply,
            onset,
            held_at,
        }) = self
            .barge
            .take_if(|pending| pending.reply.matches_address(address))
        else {
            return;
        };
        if let Some(timing) = &mut self.timing {
            timing.barge_stop_requested(held_at, onset, &reply.session, &reply.turn);
        }
        self.event(
            EventKind::BargeIn,
            onset,
            Some(reply.session),
            Some(reply.turn),
        );
    }

    fn suppress(&mut self, turn: &TurnId) {
        if self.suppressed.len() == 16 {
            self.suppressed.pop_front();
        }
        self.suppressed.push_back(turn.clone());
    }

    fn progress(&self, reply: &Reply, played: u64) -> Result<()> {
        self.wire.control(
            Control::PlaybackProgress {
                played_samples: played,
            },
            Some(&reply.session),
            Some(&reply.turn),
        )
    }

    pub fn tick(&mut self) -> Result<()> {
        let observation = self.output.poll(
            &mut self.gate.frontend,
            self.handoff.as_mut().map(|handoff| &mut handoff.audio),
            self.display.is_some(),
            self.timing.is_some(),
        )?;
        if let (Some(display), Some(peak)) = (&self.display, observation.peak) {
            display.set_amplitude(peak * 3.0);
        }
        if let Some(timing) = &mut self.timing {
            if let Some(at) = observation.cue_first_audio {
                timing.cue_first_audio(at);
            }
            if let (Some(at), Some(reply)) = (observation.reply_first_audio, &self.reply) {
                if timing.reply_first_audio(at, &reply.session, &reply.turn) {
                    eprintln!("handoff_destination_first_audio turn={}", reply.turn);
                }
            }
        }
        let now = Instant::now();
        self.advance_handoff(now)?;
        if let Some(reply) = &self.reply {
            let drained = self.output.drained(now);
            if let Some(played) = self.output.progress(now, drained) {
                self.progress(reply, played)?;
            }
            if drained {
                if let Some(timing) = &mut self.timing {
                    if self.output.observed_audio() {
                        timing.reply_audio_drained(now, &reply.session, &reply.turn);
                        eprintln!("reply_audio_drained turn={}", reply.turn);
                    }
                }
                self.output.stop();
                self.reply = None;
                self.barge = None;
                self.last_active = now;
                if let Some(display) = &self.display {
                    display.set_amplitude(0.0);
                    display.set_state(FaceState::Idle);
                }
            }
        }
        for _ in 0..96 {
            let Some(packet) = self.wire.next()? else {
                break;
            };
            let address = packet.metadata.address;
            match packet.metadata.message {
                Message::Control(control) => self.control(control, address, now)?,
                Message::State(state) if self.current(&address) => {
                    if let Some(display) = &self.display {
                        display.set_state(state.face);
                        if !self.output.playing() {
                            display.set_amplitude(f32::from(state.speech_level) / 255.0);
                        }
                    }
                }
                Message::Audio(timing) => {
                    ensure!(
                        timing.stream == AudioStream::Playback
                            && timing.sample_count == WIRE_SAMPLES,
                        "invalid core playback frame"
                    );
                    let mut pcm = [0.0; FRAME_SAMPLES];
                    // Keep the per-link Opus predictor synchronized for audio already
                    // in flight when a local barge-in discards its turn.
                    self.decoder.decode(&packet.opus, &mut pcm)?;
                    if self.current(&address) {
                        ensure!(
                            self.reply
                                .as_ref()
                                .is_some_and(|reply| reply.matches_address(&address)),
                            "playback audio preceded its start marker"
                        );
                        self.output.push(&pcm, timing.first_sample, now)?;
                        if let Some(display) = &self.display {
                            display.set_state(FaceState::Speaking);
                        }
                    }
                }
                Message::State(_) => {}
            }
        }
        if self.barge.as_ref().is_some_and(|pending| {
            now.saturating_duration_since(pending.held_at) >= BARGE_VERIFY_TIMEOUT
        }) {
            self.release_barge();
        }
        if self
            .awaiting_wake
            .is_some_and(|at| now.saturating_duration_since(at) >= WAKE_TIMEOUT)
        {
            self.sleep();
        } else if self.session.is_some()
            && self.reply.is_none()
            && !self.gate.streaming()
            && now.saturating_duration_since(self.last_active) >= AWAKE
        {
            self.wire
                .control(Control::Sleep, self.session.as_ref(), None)?;
            self.sleep();
        }
        Ok(())
    }

    fn current(&self, address: &Address) -> bool {
        self.session.is_some()
            && self.session == address.session_id
            && address
                .turn_id
                .as_ref()
                .is_none_or(|turn| !self.suppressed.contains(turn))
    }

    fn control(&mut self, control: Control, address: Address, at: Instant) -> Result<()> {
        let Address {
            session_id,
            turn_id,
            ..
        } = &address;
        match control {
            Control::WakeAccepted => {
                let session = session_id
                    .clone()
                    .context("wake acceptance missing session")?;
                let wake_is_current = self
                    .awaiting_wake
                    .is_some_and(|detected| at.saturating_duration_since(detected) < WAKE_TIMEOUT);
                let arrival_is_current =
                    self.arriving_session
                        .take()
                        .is_some_and(|(arriving, notified)| {
                            arriving == session
                                && at.saturating_duration_since(notified) < WAKE_TIMEOUT
                        });
                if !wake_is_current
                    && !arrival_is_current
                    && self.session.as_ref() != Some(&session)
                {
                    self.wire.control(Control::Sleep, Some(&session), None)?;
                    return Ok(());
                }
                if self
                    .session
                    .as_ref()
                    .is_some_and(|current| current != &session)
                {
                    self.output.stop();
                    self.barge = None;
                    if let Some(old) = self.reply.take() {
                        self.suppress(&old.turn);
                    }
                }
                if wake_is_current {
                    if let Some(timing) = &mut self.timing {
                        timing.wake_accepted(at, &session);
                    }
                }
                self.session = Some(session);
                self.awaiting_wake = None;
                self.last_active = at;
                self.event(EventKind::WakeAccepted, at, session_id.clone(), None);
                if let Some(display) = &self.display {
                    display.set_state(if self.gate.streaming() {
                        FaceState::Listening
                    } else {
                        FaceState::Idle
                    });
                }
            }
            Control::WakeRejected => {
                if session_id
                    .as_ref()
                    .is_some_and(|session| self.session.as_ref() != Some(session))
                    || turn_id.is_some()
                        && !self
                            .barge
                            .as_ref()
                            .is_some_and(|pending| pending.reply.matches_address(&address))
                {
                    return Ok(());
                }
                self.release_barge();
                if let Some(timing) = &mut self.timing {
                    timing.clear_capture();
                }
                if self.awaiting_wake.is_some() {
                    eprintln!("Wake rejected in {}.", self.wire.room());
                    self.event(EventKind::WakeRejected, at, session_id.clone(), None);
                    self.sleep();
                }
            }
            Control::PlaybackStarted if self.current(&address) => {
                let next = Reply::from_address(&address)?;
                if self.reply.as_ref() != Some(&next) {
                    self.output.stop();
                    self.barge = None;
                    if let Some(old) = self.reply.replace(next) {
                        self.suppress(&old.turn);
                    }
                    self.event(
                        EventKind::PlaybackStarted,
                        at,
                        session_id.clone(),
                        turn_id.clone(),
                    );
                }
            }
            Control::PlaybackEnded
                if self.current(&address)
                    && self
                        .reply
                        .as_ref()
                        .is_some_and(|reply| Some(&reply.turn) == turn_id.as_ref()) =>
            {
                self.output.finish()?;
                self.event(
                    EventKind::PlaybackEnded,
                    at,
                    session_id.clone(),
                    turn_id.clone(),
                );
            }
            Control::StopPlayback => {
                self.confirm_barge(&address);
                if let Some(turn) = turn_id {
                    self.suppress(turn);
                }
                if self.reply.as_ref().is_some_and(|reply| {
                    Some(&reply.turn) == turn_id.as_ref()
                        && Some(&reply.session) == session_id.as_ref()
                }) {
                    self.output.stop();
                    self.reply = None;
                }
                self.event(
                    EventKind::StopPlayback,
                    at,
                    session_id.clone(),
                    turn_id.clone(),
                );
            }
            Control::Handoff { destination } => self.handoff(address, destination, at),
            Control::Sleep if self.current(&address) => self.sleep(),
            _ => {}
        }
        Ok(())
    }

    fn handoff(&mut self, mut address: Address, destination: RoomId, at: Instant) {
        let incoming = &destination == self.wire.room();
        if incoming {
            // The authenticated core sends this immediately before WakeAccepted.
            // A spoken handoff destination may never have heard the wake word.
            self.arriving_session = address.session_id.clone().map(|session| (session, at));
            if let Some(turn) = &address.turn_id {
                self.suppressed.retain(|old| old != turn);
            }
        } else if address.turn_id.is_none() {
            address.turn_id = self
                .reply
                .as_ref()
                .filter(|reply| Some(&reply.session) == address.session_id.as_ref())
                .map(|reply| reply.turn.clone());
        }
        if let Some(timing) = &mut self.timing {
            timing.handoff(
                incoming,
                at,
                address.session_id.as_ref(),
                address.turn_id.as_ref(),
            );
        }
        if let Some(events) = &mut self.events {
            events.push(Event {
                at,
                kind: EventKind::Handoff,
                session: address.session_id.clone(),
                turn: address.turn_id.clone(),
                destination: Some(destination),
            });
        }
        if let Some(display) = &self.display {
            display.mark_handoff(incoming, at);
        }
        if incoming {
            if let Some(display) = &self.display {
                display.set_state(FaceState::Attentive);
            }
        } else {
            let audio = self.output.stop();
            if let Some(old) = self.reply.take() {
                self.suppress(&old.turn);
            }
            self.sleep();
            self.handoff = Some(PendingHandoff {
                address,
                audio,
                minimum_wait: at + Duration::from_millis(12),
            });
        }
    }

    fn advance_handoff(&mut self, now: Instant) -> Result<()> {
        let Some(handoff) = &mut self.handoff else {
            return Ok(());
        };
        let session = handoff.address.session_id.clone();
        let turn = handoff.address.turn_id.clone();
        if let Some(played) = handoff.audio.progress(now) {
            if let (Some(session), Some(turn)) = (&session, &turn) {
                self.wire.control(
                    Control::PlaybackProgress {
                        played_samples: played,
                    },
                    Some(session),
                    Some(turn),
                )?;
            }
        }
        if now >= handoff.minimum_wait && handoff.audio.drained(now) {
            self.wire
                .control(Control::HandoffReady, session.as_ref(), turn.as_ref())?;
            if let Some(timing) = &mut self.timing {
                timing.handoff_source_ready(now, session.as_ref(), turn.as_ref());
            }
            self.event(EventKind::HandoffReady, now, session, turn);
            self.handoff = None;
        }
        Ok(())
    }

    fn sleep(&mut self) {
        self.session = None;
        self.awaiting_wake = None;
        self.arriving_session = None;
        self.gate.sleep();
        if let Some(timing) = &mut self.timing {
            timing.sleep();
        }
        self.output.stop();
        self.reply = None;
        self.barge = None;
        if let Some(display) = &self.display {
            display.set_state(FaceState::Sleeping);
            display.set_amplitude(0.0);
        }
    }
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Presence {
    occupied: bool,
    confidence: u8,
}

struct Sensor {
    path: PathBuf,
    last: Option<Presence>,
    next_poll: Instant,
}

impl Sensor {
    fn poll(&mut self, now: Instant) -> Result<Option<Presence>> {
        if now < self.next_poll {
            return Ok(None);
        }
        self.next_poll = now + Duration::from_millis(250);
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("read room presence observation"),
        };
        ensure!(bytes.len() <= 256, "presence observation exceeds 256 bytes");
        let state: Presence =
            serde_json::from_slice(&bytes).context("parse room presence observation")?;
        let changed = self.last.replace(state) != Some(state);
        Ok(changed.then_some(state))
    }
}

pub async fn live(
    args: LiveArgs,
    display: Option<DisplayHandle>,
    stop: CancellationToken,
) -> Result<()> {
    let cues = args
        .cues
        .as_ref()
        .map(|path| -> Result<CueConfig> { Ok(serde_json::from_slice(&std::fs::read(path)?)?) })
        .transpose()?
        .unwrap_or_default();
    let opening = Client::connect(
        &args.connect,
        &args.frontend,
        args.output_id.as_deref(),
        0.55,
        &cues,
        display,
        false,
    );
    let Some(client) = stop.run_until_cancelled(opening).await else {
        return Ok(());
    };
    let mut client = client?;
    if args.timing_report.is_some() {
        client.timing = Some(Report::new(client.wire.room().clone(), Instant::now()));
    }
    let mut mic = Mic::open(args.input_id.as_deref())?;
    let mut sensor = args.presence_file.map(|path| Sensor {
        path,
        last: None,
        next_poll: Instant::now(),
    });
    // The playback tap queues even silence. Start audio only once the room
    // handshake and device setup are done and the loop can drain it.
    client.start_playback()?;
    mic.start()?;
    eprintln!(
        "Room {} ready. Say ‘{}’.",
        args.connect.room, client.wake_phrase
    );
    let deadline = args
        .seconds
        .map(|seconds| Instant::now() + Duration::from_secs(seconds));
    let mut timer = interval(PERIOD);
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    let outcome = async {
        loop {
            tokio::select! {
                _ = stop.cancelled() => return Ok(()),
                signal = &mut ctrl_c => { signal?; return Ok(()) }
                _ = timer.tick() => {
                    let now = Instant::now();
                    if deadline.is_some_and(|at| now >= at) {
                        return Ok(());
                    }
                    client.tick()?;
                    mic.poll()?;
                    while let Some(frame) = mic.next() {
                        client.feed(frame)?;
                    }
                    if let Some(sensor) = &mut sensor {
                        if let Some(observation) = sensor.poll(now)? {
                            client.presence(observation.occupied, observation.confidence)?;
                        }
                    }
                }
            }
        }
    }
    .await;
    let report = (|| {
        if let Some((path, timing)) = args.timing_report.zip(client.timing) {
            std::fs::write(&path, serde_json::to_vec_pretty(&timing)?)
                .with_context(|| format!("write timing report {}", path.display()))?;
        }
        Ok(())
    })();
    outcome.and(report)
}
