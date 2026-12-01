use anyhow::Result;
use home_audio::SpeechFrontEnd;
use home_rooms::WIRE_SAMPLES;
use home_turn::WakeWord;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use crate::{
    audio::{Frame, Pcm, BLOCK_TIME},
    FrontEndArgs,
};

const WAKE_PRE_ROLL: usize = 115;
const FOLLOWUP_PRE_ROLL: usize = 35;
const QUIET_TAIL: Duration = Duration::from_millis(500);
const MAX_SEGMENT: Duration = Duration::from_secs(24);

fn wake_speech_sample(capture_sample: u64, oldest_buffered: u64, vad_onset: Option<u64>) -> u64 {
    let earliest = oldest_buffered
        .max(capture_sample.saturating_sub(WAKE_PRE_ROLL as u64 * u64::from(WIRE_SAMPLES)));
    vad_onset
        .filter(|onset| (earliest..=capture_sample).contains(onset))
        .unwrap_or(earliest)
}

pub struct Buffered {
    pub pcm: Pcm,
    pub first: u64,
    pub level: f32,
}

pub enum Start {
    Wake {
        sample: u64,
        speech_sample: Option<u64>,
        level: u8,
    },
    Speech {
        sample: u64,
    },
}

pub struct Capture {
    pub start: Option<Start>,
    pub end_previous: Option<u64>,
    pub end: Option<u64>,
    pub pcm: Option<Buffered>,
    pub started: Option<(Instant, u64)>,
    pub hold: Hold,
    pub mic_level: f32,
}

pub struct Gate {
    pub frontend: SpeechFrontEnd,
    wake: WakeWord,
    previous: VecDeque<Buffered>,
    segment: Option<Segment>,
    sample: u64,
    speech_sample: Option<u64>,
    barge: BargeGate,
}

struct Segment {
    start: Instant,
    last_voice: Instant,
    speech_end: u64,
    spoke: bool,
    ended: bool,
}

impl Gate {
    pub fn open(args: &FrontEndArgs, wake_phrase: &str) -> Result<Self> {
        Ok(Self {
            frontend: SpeechFrontEnd::new(&args.vad, 0.5, 128)?,
            wake: WakeWord::open(&args.wake_dir, wake_phrase)?,
            previous: VecDeque::with_capacity(WAKE_PRE_ROLL),
            segment: None,
            sample: 0,
            speech_sample: None,
            barge: BargeGate::default(),
        })
    }

    pub fn capture(
        &mut self,
        frame: Frame,
        awake: bool,
        waiting: bool,
        playing: bool,
    ) -> Result<Capture> {
        let mut clean = [0.0; home_rooms::FRAME_SAMPLES];
        let activity = self.frontend.process(&frame.pcm, &mut clean)?;
        let end_at = frame.at + BLOCK_TIME;
        let first = self.sample;
        self.sample += u64::from(WIRE_SAMPLES);
        // BargeGate only examines unfiltered microphone energy during playback.
        let mic_level = if playing { rms(&frame.pcm) } else { 0.0 };
        let level = rms(&clean);
        let waking = !awake && !waiting && self.wake.push(&clean)?.is_some();
        let started = activity.started.then(|| {
            let backtrack =
                crate::audio::duration(activity.start_backtrack_samples, crate::audio::RATE);
            (
                end_at
                    .checked_sub(backtrack)
                    .unwrap_or(frame.at)
                    .min(frame.at),
                self.sample
                    .saturating_sub(activity.start_backtrack_samples * 3),
            )
        });
        if let Some((_, sample)) = started {
            self.speech_sample = Some(sample);
        }
        let hold = self.barge.update(
            frame.at,
            level,
            mic_level,
            playing,
            activity.speaking,
            started.is_some(),
        );
        // Use the raw onset if AEC observed a quiet output route and suppressed part
        // of a genuine interruption. Keep the echo-cancelled signal on noisy routes.
        let pcm = if self.barge.use_raw(playing) {
            frame.pcm
        } else {
            clean
        };
        let mut output = Capture {
            start: None,
            end_previous: None,
            end: None,
            pcm: None,
            started,
            hold,
            mic_level: level,
        };
        if waking {
            // A wake match can arrive before VAD supplies a fresh onset. Keep
            // the bounded pre-roll so the core can still verify the speaker.
            let onset = wake_speech_sample(
                self.sample,
                self.previous.front().map_or(first, |block| block.first),
                self.speech_sample,
            );
            self.previous
                .retain(|block| block.first >= onset.saturating_sub(1_440));
            let peak = self
                .previous
                .iter()
                .rev()
                .take(60)
                .map(|block| block.level)
                .fold(level, f32::max);
            output.start = Some(Start::Wake {
                sample: self.sample,
                speech_sample: Some(onset),
                level: (peak.sqrt() * 255.0).round().clamp(0.0, 255.0) as u8,
            });
        } else if let Some((_, sample)) = started.filter(|_| awake) {
            if self.segment.as_ref().is_none_or(|segment| segment.ended) {
                output.end_previous = self.segment.as_ref().map(|segment| segment.speech_end);
                if let Some(end) = output.end_previous {
                    self.previous.retain(|block| block.first >= end);
                }
                output.start = Some(Start::Speech { sample });
            }
        }
        if output.start.is_some() {
            self.segment = Some(Segment {
                start: frame.at,
                last_voice: end_at,
                speech_end: self.sample,
                spoke: activity.speaking,
                ended: false,
            });
        }
        let block = Buffered { pcm, first, level };
        if let Some(segment) = &mut self.segment {
            if activity.speaking {
                segment.spoke = true;
                segment.ended = false;
                segment.last_voice = end_at;
                segment.speech_end = self.sample;
            }
            if activity.ended && segment.spoke {
                segment.ended = true;
                segment.speech_end = self
                    .sample
                    .saturating_sub(activity.trailing_silence_samples * 3);
            }
            if end_at.saturating_duration_since(segment.last_voice) >= QUIET_TAIL
                || end_at.saturating_duration_since(segment.start) >= MAX_SEGMENT
            {
                output.end = Some(segment.speech_end);
                self.segment = None;
                self.frontend.finish_segment();
            }
            output.pcm = Some(block);
        } else {
            self.keep(block, awake);
        }
        Ok(output)
    }

    pub fn pre_roll(&mut self) -> impl Iterator<Item = Buffered> + '_ {
        self.previous.drain(..)
    }

    pub fn remember_streamed(&mut self, block: Buffered, awake: bool) {
        self.keep(block, awake);
    }

    fn keep(&mut self, block: Buffered, awake: bool) {
        let limit = if awake {
            FOLLOWUP_PRE_ROLL
        } else {
            WAKE_PRE_ROLL
        };
        while self.previous.len() >= limit {
            self.previous.pop_front();
        }
        self.previous.push_back(block);
    }

    pub fn sleep(&mut self) {
        self.segment = None;
        self.previous.clear();
        self.frontend.finish_segment();
        self.wake.reset();
        self.speech_sample = None;
    }

    pub fn streaming(&self) -> bool {
        self.segment.is_some()
    }
}

fn rms(pcm: &Pcm) -> f32 {
    (pcm.iter().map(|sample| sample * sample).sum::<f32>() / pcm.len() as f32).sqrt()
}

pub enum Hold {
    None,
    Pause,
    Resume,
}

struct BargeGate {
    noise: f32,
    playback: Option<Instant>,
    echo_peak: f32,
    above: Option<Instant>,
    held: Option<Instant>,
    needs_quiet: bool,
    raw_until: Option<Instant>,
    last: Option<Instant>,
}

impl Default for BargeGate {
    fn default() -> Self {
        Self {
            noise: 0.0015,
            playback: None,
            echo_peak: 0.0,
            above: None,
            held: None,
            needs_quiet: false,
            raw_until: None,
            last: None,
        }
    }
}

impl BargeGate {
    fn update(
        &mut self,
        now: Instant,
        clean: f32,
        mic: f32,
        playing: bool,
        speech: bool,
        started: bool,
    ) -> Hold {
        self.last = Some(now);
        if !playing {
            if !speech && clean < 0.04 {
                self.noise = self.noise * 0.995 + clean * 0.005;
            }
            self.playback = None;
            self.echo_peak = 0.0;
            self.above = None;
            self.needs_quiet = false;
            return if self.held.take().is_some() {
                Hold::Resume
            } else {
                Hold::None
            };
        }
        let start = *self.playback.get_or_insert(now);
        let calibrated = now.saturating_duration_since(start) >= Duration::from_millis(80);
        if !calibrated && !started {
            self.echo_peak = self.echo_peak.max(mic);
        }
        let quiet_playback = calibrated && self.echo_peak <= 0.002;
        if started && quiet_playback {
            self.raw_until = Some(now + Duration::from_millis(400));
        }
        let threshold = (self.noise * 4.0 + 0.002).max(0.005);
        let raw_threshold = (self.echo_peak * 3.0 + threshold).max(0.008);
        let energy = clean >= threshold || quiet_playback && mic >= raw_threshold;
        if let Some(held) = self.held {
            let elapsed = now.saturating_duration_since(held);
            if elapsed >= Duration::from_millis(170)
                && (!energy || elapsed >= Duration::from_millis(330))
            {
                self.held = None;
                self.above = None;
                self.needs_quiet = true;
                return Hold::Resume;
            }
        } else if !energy {
            self.above = None;
            self.needs_quiet = false;
        } else if !self.needs_quiet {
            let since = *self.above.get_or_insert(now);
            if now.saturating_duration_since(since) >= BLOCK_TIME
                || quiet_playback && mic >= raw_threshold * 1.4
            {
                self.held = Some(now);
                return Hold::Pause;
            }
        }
        Hold::None
    }

    fn use_raw(&self, playing: bool) -> bool {
        self.last.is_some_and(|now| {
            self.raw_until.is_some_and(|until| now < until)
                || playing
                    && self.echo_peak <= 0.002
                    && self.playback.is_some_and(|start| {
                        now.saturating_duration_since(start) >= Duration::from_millis(80)
                    })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_uses_retained_audio_when_the_vad_onset_is_missing_or_stale() {
        let capture = 96_000;
        let oldest = 40_320;
        assert_eq!(wake_speech_sample(capture, oldest, Some(66_000)), 66_000);
        assert_eq!(wake_speech_sample(capture, oldest, None), 40_800);
        assert_eq!(wake_speech_sample(capture, oldest, Some(17_600)), 40_800);
        assert_eq!(wake_speech_sample(capture, 50_400, None), 50_400);
    }
}
