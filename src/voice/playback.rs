use anyhow::Result;
use home_audio::{PlaybackRead, PlaybackStream, PlaybackTap};
use home_proto::{
    Address, AudioStream, AudioTiming, Control, FaceState, Message, Metadata, RoomId, SessionId,
    StateUpdate, TurnId,
};
use home_rooms::{FRAME_SAMPLES, WIRE_SAMPLES};
use std::{collections::VecDeque, time::Instant};
use tokio::sync::mpsc;

use super::input::RATE;

// Credits return after audio reaches the device clock. Cover two hardware periods
// plus the acknowledgement round trip without growing the device's own buffer.
const IN_FLIGHT: usize = 12;
const QUEUE: usize = FRAME_SAMPLES * 7;

pub(super) struct Outbound {
    pub metadata: Metadata,
    pub pcm: Option<[f32; FRAME_SAMPLES]>,
}

#[derive(Clone)]
pub(super) struct Route {
    pub room: RoomId,
    pub session: SessionId,
    pub sender: mpsc::Sender<Outbound>,
}

impl Route {
    pub fn send(
        &self,
        message: Message,
        turn_id: Option<TurnId>,
        pcm: Option<[f32; FRAME_SAMPLES]>,
    ) -> bool {
        self.sender
            .try_send(self.packet(message, turn_id, pcm))
            .is_ok()
    }

    /// Queue the arrival and session binding together or leave the room untouched.
    pub fn arrive(&self, turn: Option<TurnId>) -> bool {
        let Ok(mut permits) = self.sender.try_reserve_many(2) else {
            return false;
        };
        let arrival = self.packet(
            Message::Control(Control::Handoff {
                destination: self.room.clone(),
            }),
            turn,
            None,
        );
        let accept = self.packet(Message::Control(Control::WakeAccepted), None, None);
        permits.next().expect("reserved arrival").send(arrival);
        permits.next().expect("reserved acceptance").send(accept);
        true
    }

    fn packet(
        &self,
        message: Message,
        turn_id: Option<TurnId>,
        pcm: Option<[f32; FRAME_SAMPLES]>,
    ) -> Outbound {
        Outbound {
            metadata: Metadata {
                address: Address {
                    room_id: self.room.clone(),
                    session_id: Some(self.session.clone()),
                    turn_id,
                },
                message,
            },
            pcm,
        }
    }
}

struct Block {
    pcm: [f32; FRAME_SAMPLES],
    len: usize,
    first: u64,
    sequence: u64,
    sent: bool,
}

#[derive(Default)]
pub(super) struct NetworkPlayback {
    route: Option<Route>,
    turn: Option<TurnId>,
    queue: VecDeque<f32>,
    flight: VecDeque<Block>,
    played: VecDeque<(Block, Instant)>,
    written: u64,
    framed: u64,
    sequence: u64,
    held: bool,
    face: Option<FaceState>,
    eos_requested: bool,
    eos_sent: bool,
}

impl NetworkPlayback {
    pub fn connected(&self) -> bool {
        self.route.is_some()
    }
    pub fn attach(&mut self, route: Route) {
        self.route = Some(route);
        self.face = None;
        self.eos_sent = false;
        for block in &mut self.flight {
            block.sent = false;
        }
        if self.turn.is_some() {
            self.control(Control::PlaybackStarted);
        }
    }

    /// In-flight blocks stay eligible to resume after the source acknowledges its cutoff.
    pub fn suspend(&mut self) {
        self.route = None;
    }

    pub fn begin(&mut self, turn: TurnId) {
        self.turn = Some(turn);
        self.written = 0;
        self.framed = 0;
        self.sequence = 0;
        self.held = false;
        self.eos_requested = false;
        self.eos_sent = false;
        self.control(Control::PlaybackStarted);
    }

    pub fn end(&mut self) {
        if !self.eos_sent {
            self.control(Control::PlaybackEnded);
        }
        self.turn = None;
    }

    pub fn finish_queue(&mut self) {
        self.eos_requested = true;
    }

    pub fn face(&mut self, face: FaceState) {
        if self.face != Some(face) {
            if let Some(route) = &self.route {
                if route.send(
                    Message::State(StateUpdate {
                        face,
                        speech_level: 0,
                    }),
                    self.turn.clone(),
                    None,
                ) {
                    self.face = Some(face);
                }
            }
        }
    }

    fn control(&self, control: Control) {
        if let Some(route) = &self.route {
            route.send(Message::Control(control), self.turn.clone(), None);
        }
    }

    pub fn acknowledge(&mut self, turn: &TurnId, played_samples: u64, now: Instant) {
        if self.turn.as_ref() != Some(turn)
            || played_samples > self.sequence * u64::from(WIRE_SAMPLES)
        {
            return;
        }
        while self.flight.front().is_some_and(|block| {
            block.sent && (block.sequence + 1) * u64::from(WIRE_SAMPLES) <= played_samples
        }) {
            let block = self.flight.pop_front().expect("acknowledged block");
            let remaining = played_samples / u64::from(WIRE_SAMPLES) - block.sequence;
            let at = now
                .checked_sub(std::time::Duration::from_millis(remaining * 10))
                .unwrap_or(now);
            self.played.push_back((block, at));
        }
    }

    fn read(&mut self, pcm: &mut [f32]) -> Option<PlaybackRead> {
        let (block, at) = self.played.pop_front()?;
        pcm[..block.len].copy_from_slice(&block.pcm[..block.len]);
        Some(PlaybackRead {
            frames: block.len,
            first_frame: Some(block.first),
            estimated_playback_at: at,
        })
    }

    pub fn dispatch(&mut self) {
        let (Some(route), Some(turn)) = (&self.route, &self.turn) else {
            return;
        };
        if self.held {
            return;
        }
        while self.flight.len() < IN_FLIGHT && !self.queue.is_empty() {
            let len = self.queue.len().min(FRAME_SAMPLES);
            let mut pcm = [0.0; FRAME_SAMPLES];
            for (sample, queued) in pcm.iter_mut().zip(self.queue.drain(..len)) {
                *sample = queued;
            }
            self.flight.push_back(Block {
                pcm,
                len,
                first: self.framed,
                sequence: self.sequence,
                sent: false,
            });
            self.framed += len as u64;
            self.sequence += 1;
        }
        for block in self.flight.iter_mut().filter(|block| !block.sent) {
            let audio = Message::Audio(AudioTiming {
                stream: AudioStream::Playback,
                sequence: block.sequence,
                first_sample: block.sequence * u64::from(WIRE_SAMPLES),
                sample_count: WIRE_SAMPLES,
            });
            if !route.send(audio, Some(turn.clone()), Some(block.pcm)) {
                break;
            }
            block.sent = true;
        }
        if self.eos_requested
            && !self.eos_sent
            && self.queue.is_empty()
            && self.flight.iter().all(|block| block.sent)
        {
            self.eos_sent = route.send(
                Message::Control(Control::PlaybackEnded),
                Some(turn.clone()),
                None,
            );
        }
    }
}

pub(super) enum Playback {
    Device(PlaybackStream, PlaybackTap),
    Network(NetworkPlayback),
}

impl Playback {
    pub fn network(&mut self) -> Option<&mut NetworkPlayback> {
        match self {
            Self::Network(playback) => Some(playback),
            Self::Device(..) => None,
        }
    }

    pub fn rate(&self) -> u32 {
        match self {
            Self::Device(stream, _) => stream.format().sample_rate_hz,
            Self::Network(_) => RATE,
        }
    }

    pub fn start(&self) -> Result<()> {
        if let Self::Device(stream, _) = self {
            stream.start()?;
        }
        Ok(())
    }

    pub fn check_backend_error(&self) -> Result<()> {
        if let Self::Device(stream, _) = self {
            stream.check_backend_error()?;
        }
        Ok(())
    }

    pub fn read(&mut self, pcm: &mut [f32]) -> Option<PlaybackRead> {
        match self {
            Self::Device(_, tap) => tap.read(pcm),
            Self::Network(playback) => playback.read(pcm),
        }
    }

    pub fn write(&mut self, pcm: &[f32]) -> usize {
        match self {
            Self::Device(stream, _) => stream.write(pcm),
            Self::Network(playback) => {
                let count = pcm.len().min(QUEUE - playback.queue.len());
                playback.queue.extend(&pcm[..count]);
                playback.written += count as u64;
                count
            }
        }
    }

    pub fn queued_frames(&self) -> u64 {
        match self {
            Self::Device(stream, _) => stream.queued_frames(),
            Self::Network(playback) => playback.written,
        }
    }

    pub fn pending_frames(&self) -> usize {
        match self {
            Self::Device(stream, _) => stream.pending_frames(),
            Self::Network(playback) => {
                playback.queue.len() + playback.flight.len() + playback.played.len()
            }
        }
    }

    pub fn discard_pending(&mut self) {
        match self {
            Self::Device(stream, _) => stream.discard_pending(),
            Self::Network(playback) => {
                playback.queue.clear();
                playback.flight.clear();
                playback.control(Control::StopPlayback);
            }
        }
    }

    pub fn hold(&mut self, paused: bool) {
        match self {
            Self::Device(stream, _) => stream.hold(paused),
            Self::Network(playback) => playback.held = paused,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(room: &str, sender: mpsc::Sender<Outbound>) -> Route {
        Route {
            room: RoomId::new(room).unwrap(),
            session: SessionId::new("session").unwrap(),
            sender,
        }
    }

    #[test]
    fn screen_arrival_enqueues_both_messages_or_none() {
        let (sender, mut receiver) = mpsc::channel(2);
        let route = route("bedroom", sender);
        let turn = TurnId::new("move-command").unwrap();
        assert!(route.send(Message::Control(Control::Sleep), None, None));
        assert!(!route.arrive(Some(turn.clone())));
        assert!(matches!(
            receiver.try_recv().unwrap().metadata.message,
            Message::Control(Control::Sleep)
        ));
        assert!(receiver.try_recv().is_err());
        assert!(route.arrive(Some(turn.clone())));
        let arrival = receiver.try_recv().unwrap().metadata;
        let accepted = receiver.try_recv().unwrap().metadata;
        assert!(
            matches!(arrival.message, Message::Control(Control::Handoff { destination }) if destination == route.room)
        );
        assert_eq!(arrival.address.turn_id, Some(turn));
        assert_eq!(arrival.address.session_id, Some(route.session.clone()));
        assert!(matches!(
            accepted.message,
            Message::Control(Control::WakeAccepted)
        ));
        assert_eq!(accepted.address.session_id, Some(route.session));
    }

    #[test]
    fn room_playback_can_fill_two_hardware_periods_before_acknowledgement() {
        let mut output = Playback::Network(NetworkPlayback::default());
        let (sender, mut receiver) = mpsc::channel(24);
        let network = output.network().unwrap();
        network.attach(route("garage", sender));
        network.begin(TurnId::new("report").unwrap());
        assert!(matches!(
            receiver.try_recv().unwrap().metadata.message,
            Message::Control(Control::PlaybackStarted)
        ));

        // A device with two 2,048-frame periods at 48 kHz holds over 80 ms.
        // No frames have settled yet when the client fills that buffer.
        for _ in 0..2 {
            let pcm = [0.1; FRAME_SAMPLES * 6];
            assert_eq!(output.write(&pcm), pcm.len());
            output.network().unwrap().dispatch();
        }
        let blocks = std::iter::from_fn(|| receiver.try_recv().ok());
        let samples = blocks
            .map(|block| match block.metadata.message {
                Message::Audio(timing) => u32::from(timing.sample_count),
                _ => panic!("expected audio with no playback acknowledgement"),
            })
            .sum::<u32>();
        assert!(samples >= 2 * 2048);
    }

    #[test]
    fn handoff_resends_only_unheard_blocks_and_ignores_unsent_acknowledgement() {
        let mut output = Playback::Network(NetworkPlayback::default());
        let turn = TurnId::new("reply").unwrap();
        let (source, mut before) = mpsc::channel(8);
        let (destination, mut after) = mpsc::channel(8);
        let network = output.network().unwrap();
        network.attach(route("source", source));
        network.begin(turn.clone());
        assert_eq!(output.write(&[0.1; FRAME_SAMPLES * 3]), FRAME_SAMPLES * 3);
        let network = output.network().unwrap();
        network.dispatch();
        assert!(matches!(
            before.try_recv().unwrap().metadata.message,
            Message::Control(Control::PlaybackStarted)
        ));
        assert_eq!((0..3).filter(|_| before.try_recv().is_ok()).count(), 3);
        network.suspend();
        network.acknowledge(&turn, u64::from(WIRE_SAMPLES), Instant::now());
        network.attach(route("destination", destination));
        network.acknowledge(&turn, u64::from(WIRE_SAMPLES) * 3, Instant::now());
        network.finish_queue();
        network.dispatch();
        assert!(matches!(
            after.try_recv().unwrap().metadata.message,
            Message::Control(Control::PlaybackStarted)
        ));
        for expected in 1..3 {
            let Message::Audio(timing) = after.try_recv().unwrap().metadata.message else {
                panic!("expected remaining audio");
            };
            assert_eq!(timing.sequence, expected);
        }
        assert!(matches!(
            after.try_recv().unwrap().metadata.message,
            Message::Control(Control::PlaybackEnded)
        ));
    }
}
