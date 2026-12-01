use super::{
    input::Frame,
    playback::{NetworkPlayback, Outbound, Playback, Route},
    timer, Config, Engine, LogWorker, Mode, ModelSlots, Resources, Services,
};
use anyhow::{ensure, Context, Result};
use clap::Args;
use home_ai_llm::LlamaCppBackend;
use home_proto::{
    Address, AudioStream, Control, Message, Metadata, RoomId, SessionId, TurnId, AUDIO_CLOCK_HZ,
};
use home_rooms::{
    Arbiter, Assignment, Decoder, Encoder, Packet, RoomLink, ServerSecurity, WakeCandidate,
    WakeDecision, FRAME_SAMPLES, MAX_PACKET_BYTES, WIRE_SAMPLES,
};
use home_speaker::{Identification, Identifier};
use home_telemetry::{InteractionLog, InteractionRecord, TurnStatus, TurnTrace};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    net::TcpListener,
    sync::{mpsc, Semaphore},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const HANDOFF_TIMEOUT: Duration = Duration::from_millis(250);
const VERIFY_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_BUFFERED_FRAMES: usize = 360;
const VERIFY_SPANS: [usize; 3] = [80, 120, 170];
const SPEAKER_ONSET_MARGIN: u64 = 960;
const ASR_ONSET_MARGIN: u64 = 5_760;

pub(super) struct HandoffRequest {
    pub destination: String,
    pub record: InteractionRecord,
    pub trace: Arc<TurnTrace>,
}

pub(super) fn recognize_handoff(transcript: &str) -> Option<String> {
    let text = transcript
        .trim()
        .trim_end_matches(['.', '!', '?'])
        .to_ascii_lowercase();
    let text = text.strip_prefix("please ").unwrap_or(&text);
    let text = text.strip_prefix("can you ").unwrap_or(text);
    let text = text.strip_suffix(" please").unwrap_or(text);
    let room = ["move to ", "switch to ", "follow me to ", "continue on "]
        .into_iter()
        .find_map(|prefix| text.strip_prefix(prefix))?;
    let room = room.strip_prefix("the ").unwrap_or(room);
    let label = [" screen", " display"]
        .into_iter()
        .find_map(|suffix| room.strip_suffix(suffix))
        .or_else(|| room.ends_with(" room").then_some(room))?;
    let label = room_label(label);
    RoomId::new(label.replace(' ', "-")).ok()?;
    Some(label)
}

fn room_label(room: &str) -> String {
    room.split(|ch: char| ch.is_ascii_whitespace() || ch == '-' || ch == '_')
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

#[derive(Args)]
pub struct CoreOptions {
    #[arg(long, default_value = "127.0.0.1:8765")]
    listen: SocketAddr,
    #[arg(long)]
    credentials: PathBuf,
    #[arg(long, default_value = home_speaker::DEFAULT_MODEL)]
    speaker_model: PathBuf,
    #[arg(long, default_value = home_speaker::DEFAULT_PROFILES)]
    speaker_profiles: PathBuf,
    /// Keep authenticated room links available before a household has enrolled.
    #[arg(long)]
    allow_unenrolled: bool,
    /// Authenticate room connections without loading voice or model services.
    #[arg(long)]
    room_links_only: bool,
    #[arg(long, default_value_t = home_speaker::DEFAULT_THRESHOLD)]
    speaker_threshold: f32,
    #[arg(long, default_value_t = home_speaker::DEFAULT_MIN_MARGIN)]
    speaker_margin: f32,
    #[arg(long, default_value_t = 45, value_parser = clap::value_parser!(u64).range(10..=250))]
    arbitration_ms: u64,
    /// Provisioned room IDs allowed to connect.
    #[arg(required = true, num_args = 1..=8)]
    rooms: Vec<String>,
}

pub async fn run_core(config: &Config, options: CoreOptions) -> Result<()> {
    let rooms = options
        .rooms
        .into_iter()
        .map(RoomId::new)
        .collect::<Result<Vec<_>, _>>()?;
    let security = ServerSecurity::load(
        &options.credentials.join("server-cert.der"),
        &options.credentials.join("server-key.der"),
        rooms.into_iter().map(|room| {
            let token = options.credentials.join(format!("{room}.token"));
            (room, token)
        }),
    )?;
    let identifier = if options.room_links_only {
        eprintln!("Room links only. Voice access is closed.");
        None
    } else if options.allow_unenrolled && !options.speaker_profiles.try_exists()? {
        eprintln!("No household speakers enrolled. Room connections are available and voice access is closed.");
        None
    } else {
        Some(Arc::new(Identifier::open(
            &options.speaker_model,
            &options.speaker_profiles,
            options.speaker_threshold,
            options.speaker_margin,
        )?))
    };
    let mut users: Vec<_> = identifier
        .iter()
        .flat_map(|identifier| identifier.users())
        .map(str::to_owned)
        .collect();
    users.sort();
    ensure!(
        users.len() <= 2,
        "network core supports up to two enrolled users"
    );
    let (sender, mut events) = mpsc::channel(512);
    let mut core = Core {
        identifier,
        events: sender.clone(),
        users: BTreeMap::new(),
        rooms: HashMap::new(),
        arbiter: Arbiter::new(Duration::from_millis(options.arbitration_ms)),
        transfers: HashMap::new(),
    };
    let log = if users.is_empty() {
        None
    } else {
        config.verify_deployment().await?;
        let phase2 = config
            .phase2
            .as_ref()
            .context("network core needs the Phase 2 voice models")?;
        let backend = LlamaCppBackend::new(&config.llm.endpoint)?;
        backend
            .health()
            .await
            .context("start the fast local model with eight slots")?;
        let services = Services::open(phase2, &config.llm, &backend, true).await?;
        let profiles = config.agent_profiles()?;
        let log = LogWorker::start(
            InteractionLog::open(&config.interaction_log)?,
            config.exploration_store.as_deref(),
        );
        for (index, user) in users.into_iter().enumerate() {
            let slots = ModelSlots {
                fast: index as u32 * 4,
                deep: index as u32,
            };
            let mode = Mode {
                live: false,
                wake: false,
                proactive: true,
                display: None,
                daytime_cues: false,
            };
            let resources = Resources {
                backend: backend.clone(),
                services: Some(services.for_user(user.clone(), slots.fast)),
                slots,
                records: log.records.clone(),
            };
            let mut engine = Engine::build(
                config,
                mode,
                None,
                Playback::Network(NetworkPlayback::default()),
                None,
                resources,
            )
            .await?;
            engine.enable_custom_agents(config, profiles.clone())?;
            core.users.insert(user, engine);
        }
        Some(log)
    };
    let listener = TcpListener::bind(options.listen).await?;
    eprintln!("Network voice ready on {}", listener.local_addr()?);
    let stop = CancellationToken::new();
    let capacity = Arc::new(Semaphore::new(16));
    let mut ticker = timer();
    let signal = tokio::signal::ctrl_c();
    tokio::pin!(signal);
    let outcome: Result<()> = async {
        loop {
            tokio::select! {
                signal = &mut signal => { signal?; break; }
                socket = listener.accept() => {
                    let (socket, _) = socket?;
                    if let Ok(permit) = capacity.clone().try_acquire_owned() {
                        let security = security.clone();
                        let sender = sender.clone();
                        let cancel = stop.child_token();
                        tokio::spawn(async move {
                            let _permit = permit;
                            let Some(link) = cancel.run_until_cancelled(security.accept(socket)).await else { return; };
                            let result = match link { Ok(link) => serve(link, sender, cancel).await, Err(error) => Err(error) };
                            if let Err(error) = result {
                                tracing::debug!(%error, "satellite connection closed");
                            }
                        });
                    }
                }
                Some(event) = events.recv() => core.event(event)?,
                _ = ticker.tick() => core.tick().await?,
            }
        }
        Ok(())
    }.await;
    stop.cancel();
    for engine in core.users.values_mut() {
        if let Some(output) = engine.playback.network() {
            output.suspend();
        }
        if let Err(error) = engine.stop().await {
            tracing::warn!(%error, "network session shutdown");
        }
    }
    drop(core);
    if let Some(log) = log {
        log.finish().await?;
    }
    outcome
}

enum Event {
    Connected {
        room: RoomId,
        id: Uuid,
        sender: mpsc::Sender<Outbound>,
        cancel: CancellationToken,
    },
    Disconnected(RoomId, Uuid),
    Packet(RoomId, Uuid, Instant, Packet),
    Identified {
        room: RoomId,
        id: Uuid,
        capture: Uuid,
        result: Result<Identification>,
    },
}

async fn serve(
    link: RoomLink,
    events: mpsc::Sender<Event>,
    cancel: CancellationToken,
) -> Result<()> {
    let RoomLink {
        room,
        mut reader,
        mut writer,
    } = link;
    let id = Uuid::new_v4();
    let (sender, mut outbox) = mpsc::channel::<Outbound>(24);
    events
        .send(Event::Connected {
            room: room.clone(),
            id,
            sender,
            cancel: cancel.clone(),
        })
        .await?;
    let input = async {
        while let Some(packet) = reader.read().await? {
            events
                .send(Event::Packet(room.clone(), id, Instant::now(), packet))
                .await?;
        }
        Ok(())
    };
    let output = async {
        let mut encoder = Encoder::new()?;
        let mut opus = [0; MAX_PACKET_BYTES];
        while let Some(outgoing) = outbox.recv().await {
            let len = outgoing
                .pcm
                .as_ref()
                .map(|pcm| encoder.encode(pcm, &mut opus))
                .transpose()?
                .unwrap_or_default();
            writer.write(&outgoing.metadata, &opus[..len]).await?;
        }
        Ok(())
    };
    let result = tokio::select! {
        input = input => input,
        output = output => output,
        _ = cancel.cancelled() => Ok(()),
    };
    let _ = events.send(Event::Disconnected(room, id)).await;
    result
}

struct Room {
    id: Uuid,
    sender: mpsc::Sender<Outbound>,
    cancel: CancellationToken,
    decoder: Decoder,
    owner: Option<String>,
    capture: Option<Capture>,
    last_start: Option<Instant>,
}

enum CaptureKind {
    Wake(u8),
    FollowUp(SessionId),
}

struct Capture {
    id: Uuid,
    kind: CaptureKind,
    interrupted_turn: Option<TurnId>,
    anchor: Instant,
    clock: u64,
    voice_onset: u64,
    next_sample: Option<u64>,
    frames: VecDeque<Frame>,
    forwarding: Option<String>,
    elected: Option<String>,
    ended: Option<u64>,
    identifying: bool,
    attempts: usize,
    sampled: usize,
}

impl Capture {
    fn new(kind: CaptureKind, anchor: Instant, clock: u64, voice_onset: u64) -> Self {
        Self {
            id: Uuid::new_v4(),
            kind,
            interrupted_turn: None,
            anchor,
            clock,
            voice_onset,
            next_sample: None,
            frames: VecDeque::new(),
            forwarding: None,
            elected: None,
            ended: None,
            identifying: false,
            attempts: 0,
            sampled: 0,
        }
    }

    fn time(&self, sample: u64) -> Instant {
        let delta =
            Duration::from_secs_f64(sample.abs_diff(self.clock) as f64 / f64::from(AUDIO_CLOCK_HZ));
        if sample < self.clock {
            self.anchor.checked_sub(delta).unwrap_or(self.anchor)
        } else {
            self.anchor.checked_add(delta).unwrap_or(self.anchor)
        }
    }

    fn candidate(&mut self) -> Option<Vec<f32>> {
        if self.identifying || self.elected.is_some() || self.forwarding.is_some() {
            return None;
        }
        let onset = self.time(self.voice_onset.saturating_sub(SPEAKER_ONSET_MARGIN));
        let voice = self.frames.iter().position(|frame| {
            frame.at >= onset
                && frame.pcm.iter().map(|sample| sample * sample).sum::<f32>()
                    > 0.005 * 0.005 * FRAME_SAMPLES as f32
        })?;
        let count = self.frames.len() - voice;
        let goal = *VERIFY_SPANS.get(self.attempts)?;
        if count < goal && (self.ended.is_none() || count < 50 || count <= self.sampled + 8) {
            return None;
        }
        self.attempts += 1;
        self.sampled = count;
        self.identifying = true;
        Some(
            self.frames
                .iter()
                .skip(voice)
                .flat_map(|frame| frame.pcm)
                .collect(),
        )
    }
}

struct Transfer {
    source: RoomId,
    target: Assignment,
    at: Instant,
    turn: Option<TurnId>,
    cause: TransferCause,
}

enum TransferCause {
    Wake,
    Spoken(Box<HandoffRequest>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MoveFailure {
    Current,
    Offline,
    Occupied,
    Ambiguous,
    Busy,
    SourceLost,
}

impl MoveFailure {
    fn speech(self, destination: &str) -> String {
        match self {
            Self::Current => format!("We're already on the {destination} screen."),
            Self::Offline => format!("The {destination} screen isn't connected."),
            Self::Occupied => format!("The {destination} screen is in use."),
            Self::Ambiguous => format!("More than one screen is named {destination}."),
            Self::Busy => "A room switch is already in progress.".into(),
            Self::SourceLost => "I couldn't confirm the current screen had stopped. Wake me in the other room to continue.".into(),
        }
    }
}

struct Core<'a> {
    identifier: Option<Arc<Identifier>>,
    events: mpsc::Sender<Event>,
    users: BTreeMap<String, Engine<'a>>,
    rooms: HashMap<RoomId, Room>,
    arbiter: Arbiter,
    transfers: HashMap<String, Transfer>,
}

impl Core<'_> {
    fn event(&mut self, event: Event) -> Result<()> {
        match event {
            Event::Connected {
                room,
                id,
                sender,
                cancel,
            } => {
                if !self.arbiter.connect(room.clone()) {
                    cancel.cancel();
                    return Ok(());
                }
                self.rooms.insert(
                    room.clone(),
                    Room {
                        id,
                        sender,
                        cancel,
                        decoder: Decoder::new()?,
                        owner: None,
                        capture: None,
                        last_start: None,
                    },
                );
                eprintln!("Satellite connected {room}");
            }
            Event::Disconnected(room, id) if self.current(&room, id) => self.disconnect(&room)?,
            Event::Packet(room, id, at, packet) if self.current(&room, id) => {
                if let Err(error) = self.packet(&room, at, packet) {
                    tracing::warn!(%room, %error, "satellite packet rejected");
                    self.disconnect(&room)?;
                }
            }
            Event::Identified {
                room,
                id,
                capture,
                result,
            } if self.current(&room, id) => {
                if let Err(error) = self.identified(&room, capture, result) {
                    tracing::warn!(%room, %error, "verified capture could not reach the voice session");
                    self.disconnect(&room)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn current(&self, room: &RoomId, id: Uuid) -> bool {
        self.rooms.get(room).is_some_and(|peer| peer.id == id)
    }

    fn route(&self, room: &RoomId, session: &SessionId) -> Option<Route> {
        Some(Route {
            room: room.clone(),
            session: session.clone(),
            sender: self.rooms.get(room)?.sender.clone(),
        })
    }

    fn user(&self, room: &RoomId, session: Option<&SessionId>) -> Option<String> {
        let user = self.rooms.get(room)?.owner.as_ref()?;
        (session == Some(&self.users.get(user)?.session)).then(|| user.clone())
    }

    fn packet(&mut self, room: &RoomId, at: Instant, packet: Packet) -> Result<()> {
        let address = packet.metadata.address;
        let session = address.session_id.as_ref();
        match packet.metadata.message {
            Message::Control(Control::WakeDetected {
                capture_sample,
                level,
                speech_sample,
            }) if session.is_none() => {
                // A spoken move holds this destination until its source reports silence.
                if self.identifier.is_none()
                    || self.transfers.values().any(|transfer| {
                        &transfer.target.room == room
                            && matches!(transfer.cause, TransferCause::Spoken(_))
                    })
                {
                    self.reject(room);
                    return Ok(());
                }
                if let Some(onset) = speech_sample
                    .filter(|onset| *onset <= capture_sample && capture_sample - onset <= 55_200)
                {
                    self.start_capture(
                        room,
                        Capture::new(CaptureKind::Wake(level), at, capture_sample, onset),
                    );
                } else {
                    self.reject(room);
                }
            }
            Message::Control(Control::SpeechStarted { capture_sample })
                if self.user(room, session).is_some() =>
            {
                let mut capture = Capture::new(
                    CaptureKind::FollowUp(session.expect("checked session").clone()),
                    at,
                    capture_sample,
                    capture_sample,
                );
                capture.interrupted_turn = address.turn_id;
                self.start_capture(room, capture);
            }
            Message::Control(Control::SpeechEnded { capture_sample }) => {
                let capture = self
                    .rooms
                    .get_mut(room)
                    .and_then(|peer| peer.capture.as_mut());
                if let Some(capture) = capture.filter(|capture| capture.ended.is_none() && !matches!(&capture.kind, CaptureKind::FollowUp(expected) if session != Some(expected))) {
                    ensure!(capture_sample.abs_diff(capture.clock) <= u64::from(AUDIO_CLOCK_HZ) * 32, "speech end clock outside segment");
                    capture.ended = Some(capture_sample);
                    if let Some(user) = &capture.forwarding {
                        self.users.get_mut(user).expect("verified user").input.finish_network_segment(capture.time(capture_sample))?;
                    } else { self.probe(room); }
                }
            }
            Message::Audio(timing) if timing.stream == AudioStream::Capture => {
                ensure!(
                    timing.sample_count == WIRE_SAMPLES,
                    "expected 10 ms capture packets"
                );
                self.capture(room, session, timing.first_sample, &packet.opus)?;
            }
            Message::Control(Control::PlaybackProgress { played_samples }) => {
                if let (Some(user), Some(turn)) = (self.user(room, session), address.turn_id) {
                    if let Some(output) = self
                        .users
                        .get_mut(&user)
                        .and_then(|engine| engine.playback.network())
                    {
                        output.acknowledge(&turn, played_samples, at);
                    }
                }
            }
            Message::Control(Control::BargeIn { .. }) => {
                // Older satellites commit their own local interruption immediately.
                let user = self
                    .user(room, session)
                    .filter(|user| !self.transfers.contains_key(user));
                if let (Some(user), Some(turn)) = (user, address.turn_id) {
                    let engine = self.users.get_mut(&user).expect("verified user");
                    interrupt_turn(engine, &turn, at, at);
                }
            }
            Message::Control(Control::Presence {
                occupied,
                confidence,
            }) => {
                self.arbiter.presence(room, occupied, confidence);
            }
            Message::Control(Control::HandoffReady) => {
                if let Some(user) = self.user(room, session).filter(|user| {
                    self.transfers.get(user).is_some_and(|handoff| {
                        &handoff.source == room && handoff.turn == address.turn_id
                    })
                }) {
                    self.finish_transfer(&user, true)?;
                }
            }
            Message::Control(Control::Sleep) => {
                if let Some(user) = self
                    .user(room, session)
                    .filter(|user| !self.transfers.contains_key(user))
                {
                    self.release(room, &user)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn start_capture(&mut self, room: &RoomId, capture: Capture) {
        let peer = self.rooms.get_mut(room).expect("connected room");
        if peer.last_start.is_some_and(|last| {
            capture.anchor.saturating_duration_since(last) < Duration::from_millis(200)
        }) {
            return;
        }
        if peer
            .capture
            .as_ref()
            .is_some_and(|capture| capture.elected.is_some() && capture.forwarding.is_none())
        {
            return;
        }
        peer.last_start = Some(capture.anchor);
        peer.capture = Some(capture);
    }

    fn capture(
        &mut self,
        room: &RoomId,
        session: Option<&SessionId>,
        sample: u64,
        opus: &[u8],
    ) -> Result<()> {
        let peer = self.rooms.get_mut(room).expect("connected room");
        let mut pcm = [0.0; FRAME_SAMPLES];
        // Predictive Opus state advances even when an old capture lost the wake election.
        peer.decoder.decode(opus, &mut pcm)?;
        let Some(capture) = &mut peer.capture else {
            return Ok(());
        };
        if capture.ended.is_some() {
            return Ok(());
        }
        if matches!(&capture.kind, CaptureKind::FollowUp(expected) if session != Some(expected)) {
            return Ok(());
        }
        ensure!(
            capture.next_sample.is_none_or(|next| sample == next),
            "non-contiguous capture stream"
        );
        ensure!(
            sample.abs_diff(capture.clock) <= u64::from(AUDIO_CLOCK_HZ) * 32,
            "capture clock outside segment"
        );
        capture.next_sample = sample.checked_add(u64::from(WIRE_SAMPLES));
        let margin = if matches!(capture.kind, CaptureKind::Wake(_)) {
            SPEAKER_ONSET_MARGIN
        } else {
            ASR_ONSET_MARGIN
        };
        if sample + u64::from(WIRE_SAMPLES) <= capture.voice_onset.saturating_sub(margin) {
            return Ok(());
        }
        let frame = Frame {
            pcm,
            at: capture.time(sample),
        };
        if let Some(user) = &capture.forwarding {
            self.users
                .get_mut(user)
                .expect("verified user")
                .feed(frame)?;
        } else if capture.frames.len() < MAX_BUFFERED_FRAMES {
            capture.frames.push_back(frame);
            self.probe(room);
        }
        Ok(())
    }

    fn probe(&mut self, room: &RoomId) {
        let Some(identifier) = self.identifier.clone() else {
            self.reject(room);
            return;
        };
        let Some(peer) = self.rooms.get_mut(room) else {
            return;
        };
        let Some(capture) = peer.capture.as_mut() else {
            return;
        };
        let Some(pcm) = capture.candidate() else {
            if capture.ended.is_some()
                && !capture.identifying
                && capture.elected.is_none()
                && capture.forwarding.is_none()
            {
                self.reject(room);
            }
            return;
        };
        let id = peer.id;
        let capture = capture.id;
        let room = room.clone();
        let events = self.events.clone();
        tokio::task::spawn_blocking(move || {
            let result = identifier.identify(&pcm);
            let _ = events.blocking_send(Event::Identified {
                room,
                id,
                capture,
                result,
            });
        });
    }

    fn identified(
        &mut self,
        room: &RoomId,
        id: Uuid,
        result: Result<Identification>,
    ) -> Result<()> {
        let Some(peer) = self.rooms.get_mut(room) else {
            return Ok(());
        };
        let Some(capture) = peer.capture.as_mut().filter(|capture| capture.id == id) else {
            return Ok(());
        };
        capture.identifying = false;
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                tracing::warn!(%error, "speaker identification failed");
                self.reject(room);
                return Ok(());
            }
        };
        eprintln!(
            "Speaker check {room} score {:.3} margin {:.3} user {:?}",
            result.score, result.margin, result.user
        );
        let Some(user) = result.user else {
            if capture.attempts >= VERIFY_SPANS.len() {
                self.reject(room);
            } else {
                self.probe(room);
            }
            return Ok(());
        };
        match &capture.kind {
            CaptureKind::Wake(level) => {
                let candidate = WakeCandidate {
                    room: room.clone(),
                    level: *level,
                    received_at: capture.anchor,
                };
                if !self.transfers.contains_key(&user)
                    && peer.owner.as_ref().is_none_or(|owner| owner == &user)
                    && self.arbiter.wake(&user, candidate, Instant::now())
                {
                    capture.elected = Some(user);
                } else {
                    self.reject(room);
                }
            }
            CaptureKind::FollowUp(session) => {
                let session = session.clone();
                if self.user(room, Some(&session)).as_deref() == Some(&user)
                    && !self.transfers.contains_key(&user)
                {
                    self.forward(room, &user)?;
                } else {
                    self.reject(room);
                }
            }
        }
        Ok(())
    }

    fn reject(&mut self, room: &RoomId) {
        if let Some(peer) = self.rooms.get_mut(room) {
            let (session_id, turn_id) = match peer.capture.take() {
                Some(Capture {
                    kind: CaptureKind::FollowUp(session),
                    interrupted_turn,
                    ..
                }) => (Some(session), interrupted_turn),
                _ => (None, None),
            };
            let _ = peer.sender.try_send(Outbound {
                metadata: Metadata {
                    address: Address {
                        room_id: room.clone(),
                        session_id,
                        turn_id,
                    },
                    message: Message::Control(Control::WakeRejected),
                },
                pcm: None,
            });
        }
    }

    fn forward(&mut self, room: &RoomId, user: &str) -> Result<()> {
        let Some(capture) = self
            .rooms
            .get_mut(room)
            .and_then(|peer| peer.capture.as_mut())
        else {
            return Ok(());
        };
        capture.forwarding = Some(user.to_owned());
        let engine = self.users.get_mut(user).expect("verified user");
        let onset = capture.time(capture.voice_onset);
        if let Some(turn) = &capture.interrupted_turn {
            interrupt_turn(engine, turn, onset, Instant::now());
        }
        engine.input.finish_network_segment(onset)?;
        engine
            .input
            .start_network_segment(matches!(capture.kind, CaptureKind::Wake(_)));
        eprintln!(
            "Verified capture {room} for {user} buffered {} frames",
            capture.frames.len()
        );
        let end = capture.ended.map(|end| capture.time(end));
        for frame in capture.frames.drain(..) {
            engine.feed(frame)?;
        }
        if let Some(end) = end {
            engine.input.finish_network_segment(end)?;
        }
        Ok(())
    }

    fn decision(&mut self, decision: WakeDecision, now: Instant) -> Result<()> {
        if let Some(assignment) = &decision.assignment {
            let rejected = decision
                .rejected
                .iter()
                .map(RoomId::as_str)
                .collect::<Vec<_>>()
                .join(",");
            eprintln!(
                "Wake election {} winner {} rejected {rejected}",
                decision.user, assignment.room
            );
        }
        for room in decision.rejected {
            self.reject(&room);
        }
        let Some(target) = decision.assignment else {
            return Ok(());
        };
        let user = decision.user;
        if let Some(source) = decision.previous.filter(|source| source != &target.room) {
            if let Some(route) = self.route(&source, &target.session) {
                return self.begin_cutover(
                    &user,
                    route,
                    Transfer {
                        source,
                        target,
                        at: now,
                        turn: None,
                        cause: TransferCause::Wake,
                    },
                );
            }
        }
        self.activate(&user, target, false)
    }

    fn begin_cutover(&mut self, user: &str, route: Route, mut transfer: Transfer) -> Result<()> {
        let engine = self.users.get_mut(user).expect("verified user");
        engine.input.reset_network_capture()?;
        engine
            .playback
            .network()
            .expect("network playback")
            .suspend();
        transfer.turn = engine
            .answer
            .as_ref()
            .map(|answer| answer.record.turn_id.clone())
            .or_else(|| match &transfer.cause {
                TransferCause::Wake => None,
                // Match the quiet acknowledgement to this command, even if the
                // satellite still remembers a completed reply from the source.
                TransferCause::Spoken(request) => Some(request.record.turn_id.clone()),
            });
        if let Some(peer) = self.rooms.get_mut(&transfer.source) {
            peer.capture = None;
        }
        let sent = route.send(
            Message::Control(Control::Handoff {
                destination: transfer.target.room.clone(),
            }),
            transfer.turn.clone(),
            None,
        );
        self.transfers.insert(user.to_owned(), transfer);
        if !sent {
            self.finish_transfer(user, false)?;
        }
        Ok(())
    }

    fn available_destination(&self, room: &RoomId) -> std::result::Result<(), MoveFailure> {
        let peer = self
            .rooms
            .get(room)
            .filter(|peer| !peer.cancel.is_cancelled() && !peer.sender.is_closed())
            .ok_or(MoveFailure::Offline)?;
        if peer.owner.is_some()
            || peer.capture.is_some()
            || self
                .arbiter
                .room_presence(room)
                .is_some_and(|presence| presence.occupied)
            || self
                .transfers
                .values()
                .any(|transfer| &transfer.target.room == room)
        {
            return Err(MoveFailure::Occupied);
        }
        Ok(())
    }

    fn prepare_spoken_move(
        &self,
        user: &str,
        request: &HandoffRequest,
    ) -> std::result::Result<(Route, Assignment), MoveFailure> {
        if self.transfers.contains_key(user) || self.arbiter.wake_pending(user) {
            return Err(MoveFailure::Busy);
        }
        let source = self
            .arbiter
            .assignment(user)
            .filter(|assignment| {
                request.record.room_id.as_ref() == Some(&assignment.room)
                    && request.record.session_id.as_ref() == Some(&assignment.session)
                    && self
                        .user(&assignment.room, Some(&assignment.session))
                        .as_deref()
                        == Some(user)
            })
            .ok_or(MoveFailure::SourceLost)?;
        let route = self
            .route(&source.room, &source.session)
            .ok_or(MoveFailure::SourceLost)?;
        let destination = find_room(self.rooms.keys(), &request.destination)?;
        if &source.room == destination {
            return Err(MoveFailure::Current);
        }
        self.available_destination(destination)?;
        Ok((
            route,
            Assignment {
                room: destination.clone(),
                session: source.session.clone(),
            },
        ))
    }

    fn request_spoken_move(
        &mut self,
        user: &str,
        request: HandoffRequest,
        now: Instant,
    ) -> Result<()> {
        let (route, target) = match self.prepare_spoken_move(user, &request) {
            Ok(prepared) => prepared,
            Err(failure) => return self.finish_spoken_reply(user, request, Err(failure)),
        };
        let source = route.room.clone();
        self.begin_cutover(
            user,
            route,
            Transfer {
                source,
                target,
                at: now,
                turn: None,
                cause: TransferCause::Spoken(Box::new(request)),
            },
        )
    }

    fn finish_spoken_reply(
        &mut self,
        user: &str,
        mut request: HandoffRequest,
        result: std::result::Result<(), MoveFailure>,
    ) -> Result<()> {
        let engine = self.users.get_mut(user).expect("verified user");
        let text = match result {
            Ok(()) => format!("I've moved to the {} screen.", request.destination),
            Err(failure) => failure.speech(&request.destination),
        };
        request.record.context["user"] = serde_json::json!(user);
        request.record.context["handoff_destination"] = serde_json::json!(request.destination);
        request.record.context["handoff_moved"] = serde_json::json!(result.is_ok());
        if engine
            .playback
            .network()
            .is_some_and(|output| output.connected())
        {
            engine.start_spoken(request.record, request.trace, text);
            Ok(())
        } else {
            request.record.status = TurnStatus::Interrupted;
            request.record.error = Some(text);
            request.record.timings = request.trace.snapshot();
            engine.record(request.record)
        }
    }

    fn finish_spoken_move(
        &mut self,
        user: &str,
        source: RoomId,
        target: Assignment,
        mut request: HandoffRequest,
        quiet: bool,
        at: Instant,
    ) -> Result<()> {
        request.record.context["source_cutoff_confirmed"] = serde_json::json!(quiet);
        request.record.context["handoff_control_ms"] =
            serde_json::json!(at.elapsed().as_secs_f64() * 1000.0);
        if !quiet {
            // Do not send private audio to either room without the source draining.
            if let Some(peer) = self.rooms.get(&source) {
                peer.cancel.cancel();
            }
            self.release(&source, user)?;
            return self.finish_spoken_reply(user, request, Err(MoveFailure::SourceLost));
        }

        let mut moved = self.available_destination(&target.room);
        if moved.is_ok() {
            moved = match self.arbiter.handoff(user, &target.room) {
                Ok(_) => {
                    let route = self
                        .route(&target.room, &target.session)
                        .expect("checked destination");
                    if route.arrive(Some(request.record.turn_id.clone())) {
                        if let Some(peer) = self.rooms.get_mut(&source) {
                            peer.owner = None;
                        }
                        self.rooms
                            .get_mut(&target.room)
                            .expect("checked destination")
                            .owner = Some(user.to_owned());
                        self.bind_route(user, route);
                        Ok(())
                    } else {
                        self.arbiter.handoff(user, &source)?;
                        Err(MoveFailure::Offline)
                    }
                }
                Err(_) => Err(MoveFailure::Occupied),
            };
        }
        if moved.is_err() {
            if let Some(route) = self
                .route(&source, &target.session)
                .filter(|route| route.arrive(Some(request.record.turn_id.clone())))
            {
                self.bind_route(user, route);
            } else {
                self.release(&source, user)?;
            }
        }
        self.finish_spoken_reply(user, request, moved)
    }

    fn bind_route(&mut self, user: &str, route: Route) {
        let engine = self.users.get_mut(user).expect("verified user");
        engine.room = route.room.clone();
        engine.session = route.session.clone();
        engine
            .playback
            .network()
            .expect("network playback")
            .attach(route);
    }

    fn activate(&mut self, user: &str, target: Assignment, handoff: bool) -> Result<()> {
        let route = self.route(&target.room, &target.session).filter(|_| {
            self.rooms
                .get(&target.room)
                .and_then(|peer| peer.capture.as_ref())
                .and_then(|capture| capture.elected.as_deref())
                == Some(user)
        });
        let Some(route) = route else {
            self.arbiter.release(user);
            if handoff {
                interrupt(self.users.get_mut(user).expect("verified user"));
            }
            return Ok(());
        };
        let peer = self
            .rooms
            .get_mut(&target.room)
            .expect("connected destination");
        peer.owner = Some(user.to_owned());
        if handoff {
            let turn = self.users.get(user).and_then(|engine| {
                engine
                    .answer
                    .as_ref()
                    .map(|answer| answer.record.turn_id.clone())
            });
            route.send(
                Message::Control(Control::Handoff {
                    destination: target.room.clone(),
                }),
                turn,
                None,
            );
        }
        if !route.send(Message::Control(Control::WakeAccepted), None, None) {
            return self.disconnect(&target.room);
        }
        self.bind_route(user, route);
        eprintln!(
            "Wake accepted {user} in {} session {}",
            target.room, target.session
        );
        self.forward(&target.room, user)
    }

    fn finish_transfer(&mut self, user: &str, quiet: bool) -> Result<()> {
        let Some(transfer) = self.transfers.remove(user) else {
            return Ok(());
        };
        if let TransferCause::Spoken(request) = transfer.cause {
            return self.finish_spoken_move(
                user,
                transfer.source,
                transfer.target,
                *request,
                quiet,
                transfer.at,
            );
        }
        if let Some(peer) = self.rooms.get_mut(&transfer.source) {
            if peer.owner.as_deref() == Some(user) {
                peer.owner = None;
            }
            if !quiet {
                peer.cancel.cancel();
            }
        }
        let engine = self.users.get_mut(user).expect("verified user");
        if !quiet {
            interrupt(engine);
        }
        let mut record = InteractionRecord::new(TurnId::new(Uuid::new_v4().to_string())?, "");
        record.room_id = Some(transfer.target.room.clone());
        record.session_id = Some(transfer.target.session.clone());
        record.status = if quiet {
            TurnStatus::Completed
        } else {
            TurnStatus::Interrupted
        };
        record.context = serde_json::json!({ "kind": "handoff", "user": user, "source": transfer.source,
            "destination": transfer.target.room, "source_cutoff_confirmed": quiet, "turn": transfer.turn,
            "control_ms": transfer.at.elapsed().as_secs_f64() * 1000.0 });
        engine.record(record)?;
        self.activate(user, transfer.target, true)
    }

    fn release(&mut self, room: &RoomId, user: &str) -> Result<()> {
        if let Some(peer) = self.rooms.get_mut(room) {
            peer.owner = None;
            peer.capture = None;
        }
        self.arbiter.release(user);
        let engine = self.users.get_mut(user).expect("verified user");
        engine
            .playback
            .network()
            .expect("network playback")
            .suspend();
        engine.input.reset_network_capture()?;
        engine.draft = None;
        interrupt(engine);
        Ok(())
    }

    fn disconnect(&mut self, room: &RoomId) -> Result<()> {
        let Some(peer) = self.rooms.remove(room) else {
            return Ok(());
        };
        peer.cancel.cancel();
        self.arbiter.disconnect(room);
        if let Some(user) = peer.owner {
            if self
                .transfers
                .get(&user)
                .is_some_and(|handoff| &handoff.source == room)
            {
                self.finish_transfer(&user, false)?;
            } else {
                self.release(room, &user)?;
            }
        }
        Ok(())
    }

    async fn tick(&mut self) -> Result<()> {
        let now = Instant::now();
        for decision in self.arbiter.resolve(now) {
            self.decision(decision, now)?;
        }
        let expired: Vec<_> = self
            .transfers
            .iter()
            .filter(|(_, handoff)| now.saturating_duration_since(handoff.at) >= HANDOFF_TIMEOUT)
            .map(|(user, _)| user.clone())
            .collect();
        for user in expired {
            self.finish_transfer(&user, false)?;
        }
        let expired: Vec<_> = self
            .rooms
            .iter()
            .filter(|(_, peer)| {
                peer.capture.as_ref().is_some_and(|capture| {
                    capture.forwarding.is_none()
                        && now.saturating_duration_since(capture.anchor) >= VERIFY_TIMEOUT
                })
            })
            .map(|(room, _)| room.clone())
            .collect();
        for room in expired {
            self.reject(&room);
        }
        let mut requested_moves = Vec::new();
        for (user, engine) in &mut self.users {
            // The room has detected speech even though the engine has yet to receive it.
            let verifying_speech = self.rooms.get(&engine.room).is_some_and(|peer| {
                peer.owner.as_ref() == Some(user)
                    && peer.capture.as_ref().is_some_and(|capture| {
                        capture.forwarding.is_none()
                            && matches!(&capture.kind, CaptureKind::FollowUp(session) if session == &engine.session)
                    })
            });
            engine
                .tick_with_background_speech(!verifying_speech)
                .await?;
            if let Some(request) = engine.network_handoff.take() {
                requested_moves.push((user.clone(), request));
            }
        }
        for (user, request) in requested_moves {
            self.request_spoken_move(&user, request, now)?;
        }
        Ok(())
    }
}

fn find_room<'a>(
    rooms: impl Iterator<Item = &'a RoomId>,
    label: &str,
) -> std::result::Result<&'a RoomId, MoveFailure> {
    let mut exact = None;
    let mut fallback = None;
    let mut ambiguous_fallback = false;
    for room in rooms {
        let name = room_label(room.as_str());
        if name == label {
            if exact.replace(room).is_some() {
                return Err(MoveFailure::Ambiguous);
            }
        } else if label.strip_suffix(" room") == Some(name.as_str())
            && fallback.replace(room).is_some()
        {
            ambiguous_fallback = true;
        }
    }
    match exact.or(fallback.filter(|_| !ambiguous_fallback)) {
        Some(room) => Ok(room),
        None if ambiguous_fallback => Err(MoveFailure::Ambiguous),
        None => Err(MoveFailure::Offline),
    }
}

fn interrupt(engine: &mut Engine<'_>) {
    if let Some(answer) = &mut engine.answer {
        answer
            .work
            .interrupt(&mut engine.playback, None, Instant::now());
    }
}

fn interrupt_turn(engine: &mut Engine<'_>, turn: &TurnId, onset: Instant, now: Instant) {
    if let Some(answer) = engine
        .answer
        .as_mut()
        .filter(|answer| &answer.record.turn_id == turn)
    {
        answer
            .work
            .interrupt(&mut engine.playback, Some(onset), now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spoken_move_resolves_only_a_unique_connected_room() -> Result<()> {
        let kitchen = RoomId::new("Kitchen")?;
        let living = RoomId::new("living-room")?;
        let other_living = RoomId::new("living_room")?;
        let nearby = RoomId::new("living")?;
        let kitchen_label = recognize_handoff("Please move to the kitchen screen!").unwrap();
        let living_label = recognize_handoff("Switch to the living room.").unwrap();
        assert_eq!(
            find_room([&living, &kitchen].into_iter(), &kitchen_label),
            Ok(&kitchen)
        );
        assert_eq!(
            find_room([&living, &nearby].into_iter(), &living_label),
            Ok(&living)
        );
        assert_eq!(
            find_room([&living].into_iter(), &kitchen_label),
            Err(MoveFailure::Offline)
        );
        assert_eq!(
            find_room([&living, &other_living].into_iter(), &living_label),
            Err(MoveFailure::Ambiguous)
        );
        assert!(recognize_handoff("move to the next question").is_none());
        assert!(recognize_handoff("switch to the example.com screen").is_none());
        Ok(())
    }
}
