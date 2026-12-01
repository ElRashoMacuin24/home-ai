use std::f32::consts::TAU;
use std::time::Duration;

use serde::Serialize;
use tokio::time::{sleep_until, Instant};

use crate::{AudioError, CaptureStream, DeviceFormat, PlaybackStream, StreamStats};

const QUEUE_DURATION: Duration = Duration::from_millis(250);
const TONE_DURATION_MS: usize = 80;
const POLL_PERIOD: Duration = Duration::from_millis(5);

#[derive(Debug, Serialize)]
pub struct AudioDiagnostics {
    pub elapsed_ms: u64,
    pub input: DeviceFormat,
    pub output: DeviceFormat,
    pub capture: StreamStats,
    pub playback: StreamStats,
    pub mic_frames_read: u64,
    pub mic_peak: f32,
    pub mic_rms: f64,
    pub tone_frames_enqueued: usize,
}

/// Open the local microphone and play a short quiet tone. Microphone frames are
/// reduced to peak and RMS levels in memory, with no loopback or file recording.
pub async fn diagnose(duration: Duration) -> Result<AudioDiagnostics, AudioError> {
    diagnose_on(duration, None, None).await
}

/// Run the local audio diagnostic on the selected endpoints. `None` uses the
/// system default for that side. Explicit IDs come from `probe_devices`.
pub async fn diagnose_on(
    duration: Duration,
    input_id: Option<&str>,
    output_id: Option<&str>,
) -> Result<AudioDiagnostics, AudioError> {
    if !(Duration::from_millis(250)..=Duration::from_secs(30)).contains(&duration) {
        return Err(AudioError::InvalidDiagnosticDuration);
    }
    let input_id = input_id.map(str::to_owned);
    let output_id = output_id.map(str::to_owned);
    let (mut capture, mut playback) = tokio::task::spawn_blocking(move || {
        let capture = match input_id.as_deref() {
            Some(id) => CaptureStream::open_device(id, QUEUE_DURATION),
            None => CaptureStream::open_default(QUEUE_DURATION),
        }?;
        let playback = match output_id.as_deref() {
            Some(id) => PlaybackStream::open_device(id, QUEUE_DURATION),
            None => PlaybackStream::open_default(QUEUE_DURATION),
        }?;
        Ok::<_, AudioError>((capture, playback))
    })
    .await??;
    let input = capture.format().clone();
    let output = playback.format().clone();
    let tone = diagnostic_tone(output.sample_rate_hz);
    let tone_frames_enqueued = playback.write(&tone);
    let buffer_frames =
        (input.sample_rate_hz as usize * QUEUE_DURATION.as_millis() as usize).div_ceil(1000);
    let mut buffer = vec![0.0; buffer_frames];
    let mut level = Level::default();

    let started = Instant::now();
    let deadline = started + duration;
    capture.start()?;
    playback.start()?;
    loop {
        capture.check_backend_error()?;
        playback.check_backend_error()?;
        let read = capture.read(&mut buffer);
        level.observe(&buffer[..read]);
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        sleep_until((now + POLL_PERIOD).min(deadline)).await;
    }

    capture.check_backend_error()?;
    playback.check_backend_error()?;
    let capture = capture.stats();
    let playback = playback.stats();
    for (side, stats) in [("input", &capture), ("output", &playback)] {
        if stats.transferred_frames == 0 {
            return Err(AudioError::NoFrames(side));
        }
    }
    if level.frames == 0 {
        return Err(AudioError::NoFrames("input reader"));
    }
    if playback.transferred_frames < tone_frames_enqueued as u64 {
        return Err(AudioError::IncompleteTone {
            submitted: playback.transferred_frames,
            queued: tone_frames_enqueued,
        });
    }
    Ok(AudioDiagnostics {
        elapsed_ms: started.elapsed().as_millis() as u64,
        input,
        output,
        capture,
        playback,
        mic_frames_read: level.frames,
        mic_peak: level.peak,
        mic_rms: level.rms(),
        tone_frames_enqueued,
    })
}

#[derive(Default)]
struct Level {
    frames: u64,
    peak: f32,
    sum_squares: f64,
}

impl Level {
    fn observe(&mut self, samples: &[f32]) {
        self.frames += samples.len() as u64;
        for &sample in samples {
            self.peak = self.peak.max(sample.abs());
            self.sum_squares += f64::from(sample).powi(2);
        }
    }

    fn rms(&self) -> f64 {
        (self.sum_squares / self.frames.max(1) as f64).sqrt()
    }
}

fn diagnostic_tone(sample_rate_hz: u32) -> Vec<f32> {
    let sample_rate = sample_rate_hz as f32;
    let frames = (sample_rate_hz as usize * TONE_DURATION_MS / 1000).max(1);
    let ramp_frames = (sample_rate * 0.005).max(1.0);
    (0..frames)
        .map(|frame| {
            let fade = (frame.min(frames - frame - 1) as f32 / ramp_frames).min(1.0);
            let phase = TAU * 523.25 * frame as f32 / sample_rate;
            0.035 * phase.sin() * fade
        })
        .collect()
}
