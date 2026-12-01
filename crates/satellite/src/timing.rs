use crate::audio::duration;
use home_proto::{RoomId, SessionId, TurnId, AUDIO_CLOCK_HZ};
use serde::Serialize;
use std::time::Instant;

const MAX_EVENTS: usize = 8_192;

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Marker {
    WakeDetected,
    WakeCueFirstAudio,
    WakeAccepted,
    SpeechEnded,
    ReplyFirstAudio,
    ReplyAudioDrained,
    HandoffSource,
    HandoffSourceReady,
    HandoffDestination,
    HandoffDestinationFirstAudio,
    BargeStopRequested,
}

#[derive(Serialize)]
struct Event {
    marker: Marker,
    at_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    elapsed_ms: Option<f64>,
    session_id: Option<SessionId>,
    turn_id: Option<TurnId>,
}

#[derive(Default)]
enum Capture {
    #[default]
    Idle,
    Recording {
        early_reply: Option<usize>,
    },
    Ended {
        session: Option<SessionId>,
        at: Instant,
    },
}

#[derive(Serialize)]
pub struct Report {
    room: RoomId,
    events: Vec<Event>,
    dropped_events: usize,
    measurement: &'static str,
    #[serde(skip)]
    origin: Instant,
    #[serde(skip)]
    wake_at: Option<Instant>,
    #[serde(skip)]
    capture: Capture,
    #[serde(skip)]
    arrival: Option<(SessionId, TurnId, Instant)>,
    #[serde(skip)]
    departure_at: Option<Instant>,
}

impl Report {
    pub fn new(room: RoomId, origin: Instant) -> Self {
        Self {
            room,
            origin,
            events: Vec::new(),
            dropped_events: 0,
            measurement: concat!(
                "Local microphone and output callback clock estimates. ",
                "Reply elapsed time pairs the latest speech end and first reply audio on the same session. ",
                "Match the turn to the core interaction log to distinguish replies from unsolicited announcements. ",
                "Handoff source-ready measures local receipt to drained acknowledgement. ",
                "Destination elapsed time measures local arrival notification to first resumed audio. ",
                "Barge-in measures onset to the local hold for a verified interruption.",
            ),
            wake_at: None,
            capture: Capture::Idle,
            arrival: None,
            departure_at: None,
        }
    }

    fn push(
        &mut self,
        marker: Marker,
        at: Instant,
        start: Option<Instant>,
        session: Option<&SessionId>,
        turn: Option<&TurnId>,
    ) {
        if self.events.len() == MAX_EVENTS {
            self.dropped_events += 1;
            return;
        }
        let at_ms = elapsed_ms(self.origin, at)
            .unwrap_or_else(|| -self.origin.saturating_duration_since(at).as_secs_f64() * 1_000.0);
        self.events.push(Event {
            marker,
            at_ms,
            elapsed_ms: start.and_then(|start| elapsed_ms(start, at)),
            session_id: session.cloned(),
            turn_id: turn.cloned(),
        });
    }

    pub fn wake_detected(&mut self, at: Instant) {
        self.wake_at = Some(at);
        self.arrival = None;
        self.start_capture();
        self.push(Marker::WakeDetected, at, None, None, None);
    }

    pub fn cue_first_audio(&mut self, at: Instant) {
        self.push(Marker::WakeCueFirstAudio, at, self.wake_at, None, None);
    }

    pub fn wake_accepted(&mut self, at: Instant, session: &SessionId) {
        if let Capture::Ended {
            session: captured, ..
        } = &mut self.capture
        {
            if captured.is_none() {
                *captured = Some(session.clone());
            }
        }
        self.push(Marker::WakeAccepted, at, self.wake_at, Some(session), None);
    }

    pub fn start_capture(&mut self) {
        self.capture = Capture::Recording { early_reply: None };
    }

    pub fn clear_capture(&mut self) {
        self.capture = Capture::Idle;
    }

    pub fn sleep(&mut self) {
        self.clear_capture();
        self.arrival = None;
    }

    pub fn speech_ended(&mut self, at: Instant, session: Option<&SessionId>) {
        self.push(Marker::SpeechEnded, at, None, session, None);
        let Capture::Recording { early_reply } = std::mem::take(&mut self.capture) else {
            return;
        };
        let end_ms = elapsed_ms(self.origin, at);
        if let Some(event) = early_reply
            .and_then(|index| self.events.get_mut(index))
            .filter(|event| event.session_id.as_ref() == session)
        {
            // Local endpoint detection can provide the backtracked speech end after
            // the core has already started playback during the satellite's quiet tail.
            if let Some(end) = end_ms.filter(|end| *end <= event.at_ms) {
                event.elapsed_ms = Some(event.at_ms - end);
                return;
            }
        }
        self.capture = Capture::Ended {
            session: session.cloned(),
            at,
        };
    }

    pub fn reply_first_audio(&mut self, at: Instant, session: &SessionId, turn: &TurnId) -> bool {
        if self
            .arrival
            .as_ref()
            .is_some_and(|(arriving, resume_turn, _)| arriving == session && resume_turn == turn)
        {
            let (_, _, arrived_at) = self.arrival.take().expect("matched arrival");
            self.push(
                Marker::HandoffDestinationFirstAudio,
                at,
                Some(arrived_at),
                Some(session),
                Some(turn),
            );
            return true;
        }
        let start = match &mut self.capture {
            Capture::Idle => None,
            Capture::Recording { early_reply } => {
                if self.events.len() < MAX_EVENTS {
                    early_reply.get_or_insert(self.events.len());
                }
                None
            }
            Capture::Ended {
                session: captured,
                at,
            } => {
                let start = (captured.as_ref() == Some(session)).then_some(*at);
                self.clear_capture();
                start
            }
        };
        self.push(
            Marker::ReplyFirstAudio,
            at,
            start,
            Some(session),
            Some(turn),
        );
        false
    }

    pub fn reply_audio_drained(&mut self, at: Instant, session: &SessionId, turn: &TurnId) {
        self.push(
            Marker::ReplyAudioDrained,
            at,
            None,
            Some(session),
            Some(turn),
        );
    }

    pub fn handoff(
        &mut self,
        incoming: bool,
        at: Instant,
        session: Option<&SessionId>,
        turn: Option<&TurnId>,
    ) {
        self.clear_capture();
        let marker = if incoming {
            self.arrival = session
                .zip(turn)
                .map(|(session, turn)| (session.clone(), turn.clone(), at));
            Marker::HandoffDestination
        } else {
            self.departure_at = Some(at);
            Marker::HandoffSource
        };
        self.push(marker, at, None, session, turn);
    }

    pub fn handoff_source_ready(
        &mut self,
        at: Instant,
        session: Option<&SessionId>,
        turn: Option<&TurnId>,
    ) {
        let start = self.departure_at.take();
        self.push(Marker::HandoffSourceReady, at, start, session, turn);
    }

    pub fn barge_stop_requested(
        &mut self,
        at: Instant,
        onset: Instant,
        session: &SessionId,
        turn: &TurnId,
    ) {
        self.push(
            Marker::BargeStopRequested,
            at,
            Some(onset),
            Some(session),
            Some(turn),
        );
    }
}

fn elapsed_ms(start: Instant, end: Instant) -> Option<f64> {
    Some(end.checked_duration_since(start)?.as_secs_f64() * 1_000.0)
}

pub fn capture_sample_time(at: Instant, frame_sample: u64, sample: u64) -> Option<Instant> {
    let offset = duration(frame_sample.abs_diff(sample), AUDIO_CLOCK_HZ);
    if sample >= frame_sample {
        at.checked_add(offset)
    } else {
        at.checked_sub(offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn speech_end_uses_the_backtracked_sample_instead_of_notification_time() {
        let frame_at = Instant::now() + Duration::from_secs(1);
        assert_eq!(
            capture_sample_time(frame_at, 48_000, 44_160),
            Some(frame_at - Duration::from_millis(80))
        );
        assert_eq!(
            capture_sample_time(frame_at, 48_000, 48_480),
            Some(frame_at + Duration::from_millis(10))
        );
    }

    #[test]
    fn room_markers_keep_reply_and_handoff_timing_independent() -> anyhow::Result<()> {
        let at = Instant::now();
        let time = |ms| at + Duration::from_millis(ms);
        let session = SessionId::new("speaker-one")?;
        let other = SessionId::new("speaker-two")?;
        let turn = TurnId::new("turn-one")?;
        let mut report = Report::new(RoomId::new("living-room")?, at);
        report.wake_detected(time(20));
        report.cue_first_audio(time(29));
        report.speech_ended(time(50), None);
        report.wake_accepted(time(70), &session);
        report.reply_first_audio(time(120), &session, &turn);
        report.start_capture();
        report.speech_ended(time(130), Some(&other));
        report.handoff(true, time(170), Some(&session), Some(&turn));
        report.reply_first_audio(time(211), &session, &turn);
        report.handoff(false, time(230), Some(&session), Some(&turn));
        report.handoff_source_ready(time(247), Some(&session), Some(&turn));
        report.reply_first_audio(time(280), &session, &turn);
        let events = &serde_json::to_value(report)?["events"];
        assert_eq!(events[1]["elapsed_ms"], 9.0);
        assert_eq!(events[4]["elapsed_ms"], 70.0);
        assert_eq!(events[7]["marker"], "handoff_destination_first_audio");
        assert_eq!(events[7]["elapsed_ms"], 41.0);
        assert_eq!(events[7]["turn_id"], "turn-one");
        assert_eq!(events[9]["elapsed_ms"], 17.0);
        assert!(events[10].get("elapsed_ms").is_none());
        Ok(())
    }

    #[test]
    fn unrelated_audio_does_not_consume_handoff_timing() -> anyhow::Result<()> {
        let origin = Instant::now();
        let time = |ms| origin + Duration::from_millis(ms);
        let session = SessionId::new("speaker-one")?;
        let transferred = TurnId::new("transferred-report")?;
        let other = TurnId::new("unrelated-reply")?;
        let mut report = Report::new(RoomId::new("garage")?, origin);

        report.handoff(true, time(200), Some(&session), Some(&transferred));
        assert!(!report.reply_first_audio(time(210), &session, &other));
        assert!(report.reply_first_audio(time(230), &session, &transferred));
        report.reply_audio_drained(time(550), &session, &transferred);

        let events = &serde_json::to_value(report)?["events"];
        assert_eq!(events[2]["marker"], "handoff_destination_first_audio");
        assert_eq!(events[2]["elapsed_ms"], 30.0);
        assert_eq!(events[3]["marker"], "reply_audio_drained");
        assert_eq!(events[3]["turn_id"], "transferred-report");
        Ok(())
    }

    #[test]
    fn speech_end_can_be_reported_after_reply_audio_and_rejection_clears_it() -> anyhow::Result<()>
    {
        let origin = Instant::now();
        let time = |ms| origin + Duration::from_millis(ms);
        let session = SessionId::new("speaker-one")?;
        let turn = TurnId::new("test-turn")?;
        let mut report = Report::new(RoomId::new("study")?, origin);
        report.start_capture();
        report.reply_first_audio(time(290), &session, &turn);
        report.speech_ended(time(70), Some(&session));
        report.start_capture();
        report.speech_ended(time(330), Some(&session));
        report.clear_capture();
        report.reply_first_audio(time(350), &session, &turn);
        report.start_capture();
        report.clear_capture();
        report.speech_ended(time(420), Some(&session));
        report.reply_first_audio(time(460), &session, &turn);
        let events = &serde_json::to_value(report)?["events"];
        let ttfa = events[0]["elapsed_ms"].as_f64().unwrap();
        assert!((ttfa - 220.0).abs() < 0.001);
        assert!(events[3].get("elapsed_ms").is_none());
        assert!(events[5].get("elapsed_ms").is_none());
        Ok(())
    }
}
