use anyhow::{ensure, Result};
use home_audio::{
    CaptureStream, PlaybackRead, PlaybackStream, PlaybackTap, SpeechFrontEnd, StreamingResampler,
};
use home_cues::{Cue, CueBank, CueConfig};
use home_rooms::{FRAME_SAMPLES, WIRE_SAMPLES};
use std::{
    collections::VecDeque,
    ops::Range,
    time::{Duration, Instant},
};

pub const RATE: u32 = 16_000;
pub const BLOCK_TIME: Duration = Duration::from_millis(10);
const CAPTURE_QUEUE: Duration = Duration::from_millis(150);
const PLAYBACK_QUEUE: Duration = Duration::from_millis(65);
pub const AUDIBLE: f32 = 0.001;

pub type Pcm = [f32; FRAME_SAMPLES];

#[derive(Clone, Copy)]
pub struct Frame {
    pub pcm: Pcm,
    pub at: Instant,
}

struct Frames {
    blocks: VecDeque<Frame>,
    partial: Pcm,
    used: usize,
    next_at: Option<Instant>,
}

impl Default for Frames {
    fn default() -> Self {
        Self {
            blocks: VecDeque::with_capacity(20),
            partial: [0.0; FRAME_SAMPLES],
            used: 0,
            next_at: None,
        }
    }
}

impl Frames {
    fn push(&mut self, mut pcm: &[f32], at: Instant) {
        let mut next = self.next_at.unwrap_or(at);
        while !pcm.is_empty() {
            let count = (FRAME_SAMPLES - self.used).min(pcm.len());
            self.partial[self.used..self.used + count].copy_from_slice(&pcm[..count]);
            self.used += count;
            pcm = &pcm[count..];
            if self.used == FRAME_SAMPLES {
                self.blocks.push_back(Frame {
                    pcm: self.partial,
                    at: next,
                });
                next += BLOCK_TIME;
                self.used = 0;
            }
        }
        self.next_at = Some(next);
    }

    fn reset(&mut self) {
        self.blocks.clear();
        self.used = 0;
        self.next_at = None;
    }
}

pub struct Mic {
    stream: CaptureStream,
    resample: StreamingResampler,
    frames: Frames,
    cursor: Option<u64>,
    raw: Vec<f32>,
}

impl Mic {
    pub fn open(id: Option<&str>) -> Result<Self> {
        let stream = match id {
            Some(id) => CaptureStream::open_device(id, CAPTURE_QUEUE)?,
            None => CaptureStream::open_default(CAPTURE_QUEUE)?,
        };
        let resample = StreamingResampler::new(stream.format().sample_rate_hz, RATE)?;
        Ok(Self {
            stream,
            resample,
            frames: Frames::default(),
            cursor: None,
            raw: vec![0.0; 8192],
        })
    }

    pub fn start(&self) -> Result<()> {
        Ok(self.stream.start()?)
    }

    pub fn poll(&mut self) -> Result<()> {
        self.stream.check_backend_error()?;
        for _ in 0..32 {
            let Some(read) = self.stream.read_timed(&mut self.raw) else {
                break;
            };
            if self.cursor.is_some_and(|next| next != read.first_frame) {
                self.resample.reset();
                self.frames.reset();
            }
            self.cursor = Some(read.first_frame + read.frames as u64);
            self.resample.push(&self.raw[..read.frames], |samples| {
                self.frames.push(samples, read.estimated_capture_at)
            })?;
        }
        Ok(())
    }

    pub fn next(&mut self) -> Option<Frame> {
        self.frames.blocks.pop_front()
    }
}

#[derive(Clone, Copy)]
struct Submitted {
    end: u64,
    at: Instant,
}

struct PlaybackClock {
    start_queue: u64,
    submitted_queue: u64,
    wire_start: u64,
    wire_end: u64,
    submitted: VecDeque<Submitted>,
    played: u64,
    reported: u64,
    next_report: Instant,
    first_audio_observed: bool,
}

impl PlaybackClock {
    fn progress(&mut self, now: Instant, force: bool) -> Option<u64> {
        while self.submitted.front().is_some_and(|chunk| chunk.at <= now) {
            self.played = self.played.max(
                self.submitted
                    .pop_front()
                    .expect("submitted chunk exists")
                    .end,
            );
        }
        if self.played == self.reported || !force && self.next_report > now {
            return None;
        }
        self.reported = self.played;
        self.next_report = now + Duration::from_millis(8);
        Some(self.played)
    }
}

pub struct StoppedPlayback {
    clock: Option<PlaybackClock>,
}

impl StoppedPlayback {
    pub fn progress(&mut self, now: Instant) -> Option<u64> {
        self.clock.as_mut()?.progress(now, true)
    }

    pub fn drained(&self, now: Instant) -> bool {
        self.clock
            .as_ref()
            .and_then(|clock| clock.submitted.back())
            .is_none_or(|last| last.at <= now)
    }
}

pub struct Output {
    device: PlaybackStream,
    tap: PlaybackTap,
    rate: u32,
    gain: f32,
    to_device: StreamingResampler,
    to_aec: StreamingResampler,
    render_frames: Frames,
    raw: Vec<f32>,
    pending: VecDeque<f32>,
    clock: Option<PlaybackClock>,
    ended: bool,
    cues: CueBank,
    pending_cue: Option<Range<u64>>,
}

#[derive(Default)]
pub struct OutputObservation {
    pub(crate) peak: Option<f32>,
    pub(crate) cue_first_audio: Option<Instant>,
    pub(crate) reply_first_audio: Option<Instant>,
}

fn first_audible(
    read: &PlaybackRead,
    pcm: &[f32],
    queued: &Range<u64>,
    rate: u32,
) -> Option<Instant> {
    let first = read.first_frame?;
    let start = queued.start.saturating_sub(first).min(pcm.len() as u64) as usize;
    let end = queued.end.saturating_sub(first).min(pcm.len() as u64) as usize;
    let sample = pcm[start..end]
        .iter()
        .position(|sample| sample.abs() >= AUDIBLE)?;
    Some(read.estimated_playback_at + duration((start + sample) as u64, rate))
}

impl Output {
    pub fn open(id: Option<&str>, gain: f32, cues: &CueConfig) -> Result<Self> {
        ensure!(
            (0.02..=1.0).contains(&gain),
            "output gain must be between 0.02 and 1.0"
        );
        let (device, tap) = PlaybackStream::open_with_tap(id, PLAYBACK_QUEUE)?;
        let rate = device.format().sample_rate_hz;
        let to_device = StreamingResampler::new(RATE, rate)?;
        let to_aec = StreamingResampler::new(rate, RATE)?;
        let cues = CueBank::new(rate, cues)?;
        Ok(Self {
            device,
            tap,
            rate,
            gain,
            to_device,
            to_aec,
            cues,
            pending_cue: None,
            render_frames: Frames::default(),
            raw: vec![0.0; 8192],
            pending: VecDeque::with_capacity(rate as usize / 8),
            clock: None,
            ended: false,
        })
    }

    pub fn start(&self) -> Result<()> {
        Ok(self.device.start()?)
    }

    pub fn cue(&mut self, cue: Cue, measure_timing: bool) {
        let busy = self.clock.is_some() || self.device.pending_frames() != 0;
        if let Some(pcm) = self.cues.samples(cue, home_cues::local_minute(), busy) {
            let start = self.device.queued_frames();
            let frames = self.device.write(pcm) as u64;
            if measure_timing && frames != 0 {
                self.pending_cue = Some(start..start + frames);
            }
        }
    }

    pub fn push(&mut self, pcm: &Pcm, first_sample: u64, at: Instant) -> Result<()> {
        ensure!(!self.ended, "audio arrived after playback ended");
        let clock = self.clock.get_or_insert_with(|| PlaybackClock {
            start_queue: self.device.queued_frames() + self.pending.len() as u64,
            submitted_queue: 0,
            wire_start: first_sample,
            wire_end: first_sample,
            submitted: VecDeque::with_capacity(12),
            played: first_sample,
            reported: first_sample,
            next_report: at,
            first_audio_observed: false,
        });
        ensure!(
            clock.wire_end == first_sample,
            "noncontiguous playback audio clock"
        );
        ensure!(
            self.pending.len() <= self.rate as usize / 4,
            "room playback queue exceeded 250 ms"
        );
        clock.wire_end += u64::from(WIRE_SAMPLES);
        self.to_device.push(pcm, |chunk| {
            self.pending
                .extend(chunk.iter().map(|&sample| sample * self.gain))
        })?;
        self.submit();
        Ok(())
    }

    pub fn finish(&mut self) -> Result<()> {
        self.to_device.finish(|chunk| {
            self.pending
                .extend(chunk.iter().map(|&sample| sample * self.gain))
        })?;
        self.ended = true;
        self.submit();
        Ok(())
    }

    fn submit(&mut self) {
        let (first, second) = self.pending.as_slices();
        let n = self.device.write(first);
        let wrote = if n == first.len() {
            n + self.device.write(second)
        } else {
            n
        };
        self.pending.drain(..wrote);
    }

    /// Inspect the callback's scheduled output without changing the playback clock.
    pub fn poll(
        &mut self,
        frontend: &mut SpeechFrontEnd,
        mut stopped: Option<&mut StoppedPlayback>,
        measure_peak: bool,
        measure_timing: bool,
    ) -> Result<OutputObservation> {
        self.device.check_backend_error()?;
        ensure!(self.tap.dropped_frames() == 0, "output tap overflow");
        let mut observation = OutputObservation::default();
        for _ in 0..32 {
            let Some(read) = self.tap.read(&mut self.raw) else {
                break;
            };
            let pcm = &self.raw[..read.frames];
            self.to_aec.push(pcm, |chunk| {
                self.render_frames.push(chunk, read.estimated_playback_at)
            })?;
            if measure_timing {
                if let Some(cue) = &self.pending_cue {
                    let first = first_audible(&read, pcm, cue, self.rate);
                    observation.cue_first_audio = observation.cue_first_audio.or(first);
                    if first.is_some()
                        || read
                            .first_frame
                            .is_some_and(|first| first + read.frames as u64 >= cue.end)
                    {
                        self.pending_cue = None;
                    }
                }
                if let Some(clock) = self
                    .clock
                    .as_mut()
                    .filter(|clock| !clock.first_audio_observed)
                {
                    observation.reply_first_audio =
                        first_audible(&read, pcm, &(clock.start_queue..u64::MAX), self.rate);
                    clock.first_audio_observed = observation.reply_first_audio.is_some();
                }
            }
            let clock = self.clock.as_mut().or_else(|| {
                stopped
                    .as_deref_mut()
                    .and_then(|stopped| stopped.clock.as_mut())
            });
            let (Some(first), Some(clock)) = (read.first_frame, clock) else {
                continue;
            };
            let end = first + read.frames as u64;
            if end > clock.start_queue {
                clock.submitted_queue = clock.submitted_queue.max(end);
                let sample =
                    clock.wire_start + (end - clock.start_queue) * 48_000 / u64::from(self.rate);
                let elapsed = duration(read.frames as u64, self.rate);
                clock.submitted.push_back(Submitted {
                    end: sample.min(clock.wire_end),
                    at: read.estimated_playback_at + elapsed,
                });
                if measure_peak {
                    let peak_pcm = pcm
                        .iter()
                        .fold(0.0_f32, |peak, sample| peak.max(sample.abs()));
                    observation.peak = Some(observation.peak.unwrap_or(0.0).max(peak_pcm));
                }
            }
        }
        while let Some(frame) = self.render_frames.blocks.pop_front() {
            frontend.render(&frame.pcm)?;
        }
        self.submit();
        Ok(observation)
    }

    pub fn progress(&mut self, now: Instant, force: bool) -> Option<u64> {
        let complete = force && self.drained(now);
        let clock = self.clock.as_mut()?;
        if complete {
            // The device resampler can round the final length by one hardware
            // sample. After that tail is played the entire Opus frame is settled.
            clock.played = clock.wire_end;
        }
        clock.progress(now, force)
    }

    pub fn playing(&self) -> bool {
        self.clock.is_some()
    }

    pub fn observed_audio(&self) -> bool {
        self.clock
            .as_ref()
            .is_some_and(|clock| clock.first_audio_observed)
    }

    pub fn drained(&self, now: Instant) -> bool {
        self.ended
            && self.pending.is_empty()
            && self.device.pending_frames() == 0
            && self.clock.as_ref().is_none_or(|clock| {
                clock.submitted_queue >= self.device.queued_frames()
                    && clock.submitted.back().is_none_or(|last| last.at <= now)
            })
    }

    pub fn hold(&mut self, hold: bool) {
        self.device.hold(hold);
    }

    pub fn stop(&mut self) -> StoppedPlayback {
        self.device.discard_pending();
        self.device.hold(false);
        self.pending.clear();
        self.to_device.reset();
        self.ended = false;
        self.pending_cue = None;
        StoppedPlayback {
            clock: self.clock.take(),
        }
    }
}

pub fn duration(samples: u64, rate: u32) -> Duration {
    Duration::from_nanos(samples.saturating_mul(1_000_000_000) / u64::from(rate))
}

#[derive(Clone, Copy)]
pub struct Signal {
    pub first: Instant,
    pub last_end: Instant,
}

pub struct Monitor {
    stream: CaptureStream,
    raw: Vec<f32>,
}

impl Monitor {
    pub fn open(id: Option<&str>) -> Result<Self> {
        let stream = CaptureStream::open_loopback(id, CAPTURE_QUEUE)?;
        Ok(Self {
            stream,
            raw: vec![0.0; 8192],
        })
    }

    pub fn start(&self) -> Result<()> {
        Ok(self.stream.start()?)
    }

    pub fn poll(&mut self, mut audible: impl FnMut(Signal)) -> Result<()> {
        self.stream.check_backend_error()?;
        ensure!(
            self.stream.stats().unfilled_frames == 0,
            "independent output monitor dropped PCM"
        );
        let rate = self.stream.format().sample_rate_hz;
        for _ in 0..32 {
            let Some(read) = self.stream.read_timed(&mut self.raw) else {
                break;
            };
            let pcm = &self.raw[..read.frames];
            if let Some(first) = pcm.iter().position(|sample| sample.abs() >= AUDIBLE) {
                let last = pcm
                    .iter()
                    .rposition(|sample| sample.abs() >= AUDIBLE)
                    .unwrap_or(first);
                audible(Signal {
                    first: read.estimated_capture_at + duration(first as u64, rate),
                    last_end: read.estimated_capture_at + duration(last as u64 + 1, rate),
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audible_pcm_timestamp_uses_the_selected_output_queue_span() {
        let at = Instant::now();
        let mut read = PlaybackRead {
            frames: 8,
            first_frame: Some(100),
            estimated_playback_at: at,
        };
        let samples = [0.0, 0.000_1, 0.25, 0.2, 0.0, -0.2, -0.1, 0.0];
        let time = |sample| Some(at + duration(sample, 1_000));
        assert_eq!(first_audible(&read, &samples, &(99..104), 1_000), time(2));
        assert_eq!(first_audible(&read, &samples, &(104..108), 1_000), time(5));
        assert_eq!(first_audible(&read, &samples, &(100..102), 1_000), None);
        assert_eq!(first_audible(&read, &samples, &(108..110), 1_000), None);
        read.first_frame = None;
        assert_eq!(first_audible(&read, &samples, &(99..104), 1_000), None);
    }

    #[test]
    fn playback_progress_waits_for_the_device_clock_and_keeps_handoff_offset() {
        let origin = Instant::now();
        let submitted = origin + Duration::from_millis(20);
        let mut clock = PlaybackClock {
            start_queue: 12_000,
            submitted_queue: 12_480,
            wire_start: 4_800,
            wire_end: 5_280,
            submitted: VecDeque::from([Submitted {
                end: 5_280,
                at: submitted,
            }]),
            played: 4_800,
            reported: 4_800,
            next_report: origin,
            first_audio_observed: false,
        };
        assert_eq!(clock.progress(origin, true), None);
        assert_eq!(clock.progress(submitted, true), Some(5_280));
        assert_eq!(clock.progress(submitted, true), None);
    }
}
