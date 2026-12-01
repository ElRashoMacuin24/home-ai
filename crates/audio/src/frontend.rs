use std::path::Path;

use sonora::{config::EchoCanceller, AudioProcessing, Config, StreamConfig};

use crate::silero::{Silero, VAD_WINDOW_SAMPLES};
use crate::AudioError;

pub const SPEECH_SAMPLE_RATE: u32 = 16_000;
pub const SPEECH_FRAME_SAMPLES: usize = 160;

#[derive(Debug, Clone, Copy, Default)]
pub struct SpeechActivity {
    pub speaking: bool,
    pub started: bool,
    pub ended: bool,
    /// Estimated onset backtrack from the current frame end, in 10 ms blocks.
    pub start_backtrack_frames: usize,
    /// Unrounded backtrack to the beginning of the first positive window.
    pub start_backtrack_samples: u64,
    /// Backtrack from the current frame end to the VAD segment end, rounded to 10 ms blocks.
    pub trailing_silence_frames: usize,
    /// Unrounded backtrack at 16 kHz.
    pub trailing_silence_samples: u64,
    /// Consecutive low-probability samples in a speech segment that is still open.
    pub pause_samples: u64,
}

/// AEC3 consumes microphone frames and the actual loudspeaker PCM as separate
/// streams. Both use 10 ms mono frames on the 16 kHz speech clock.
pub struct EchoCancellation {
    engine: AudioProcessing,
    render_scratch: [f32; SPEECH_FRAME_SAMPLES],
}

impl EchoCancellation {
    pub fn new() -> Self {
        let stream = StreamConfig::new(SPEECH_SAMPLE_RATE, 1);
        let config = Config {
            echo_canceller: Some(EchoCanceller::default()),
            ..Config::default()
        };
        let engine = AudioProcessing::builder()
            .config(config)
            .capture_config(stream)
            .render_config(stream)
            .build();
        Self {
            engine,
            render_scratch: [0.0; SPEECH_FRAME_SAMPLES],
        }
    }

    pub fn render(&mut self, samples: &[f32; SPEECH_FRAME_SAMPLES]) -> Result<(), AudioError> {
        self.engine
            .process_render_f32(&[samples], &mut [&mut self.render_scratch])?;
        Ok(())
    }

    pub fn process(
        &mut self,
        samples: &[f32; SPEECH_FRAME_SAMPLES],
        cleaned: &mut [f32; SPEECH_FRAME_SAMPLES],
    ) -> Result<(), AudioError> {
        self.engine
            .process_capture_f32(&[samples], &mut [cleaned])?;
        Ok(())
    }
}

impl Default for EchoCancellation {
    fn default() -> Self {
        Self::new()
    }
}

/// Worker-owned front end. Device callbacks exchange only PCM and timestamps.
pub struct SpeechFrontEnd {
    echo: EchoCancellation,
    vad: Silero,
    window: [f32; VAD_WINDOW_SAMPLES],
    fill: usize,
    threshold: f32,
    silence_samples: usize,
    low_samples: usize,
    speaking: bool,
}

impl SpeechFrontEnd {
    pub fn new(model_path: &Path, threshold: f32, silence_ms: u32) -> Result<Self, AudioError> {
        if !threshold.is_finite()
            || !(0.05..=0.99).contains(&threshold)
            || !(32..=1500).contains(&silence_ms)
        {
            return Err(AudioError::InvalidVadConfig);
        }
        Ok(Self {
            echo: EchoCancellation::new(),
            vad: Silero::open(model_path)?,
            window: [0.0; VAD_WINDOW_SAMPLES],
            fill: 0,
            threshold,
            silence_samples: (silence_ms * (SPEECH_SAMPLE_RATE / 1000)) as usize,
            low_samples: 0,
            speaking: false,
        })
    }

    pub fn render(&mut self, samples: &[f32; SPEECH_FRAME_SAMPLES]) -> Result<(), AudioError> {
        self.echo.render(samples)
    }

    /// Close a segment after an endpoint decision while keeping the VAD and echo state.
    pub fn finish_segment(&mut self) {
        self.speaking = false;
        self.low_samples = 0;
    }

    pub fn process(
        &mut self,
        samples: &[f32; SPEECH_FRAME_SAMPLES],
        cleaned: &mut [f32; SPEECH_FRAME_SAMPLES],
    ) -> Result<SpeechActivity, AudioError> {
        self.echo.process(samples, cleaned)?;
        self.process_clean(cleaned)
    }

    /// Run VAD on PCM that has already passed through a satellite's echo canceller.
    pub fn process_clean(
        &mut self,
        cleaned: &[f32; SPEECH_FRAME_SAMPLES],
    ) -> Result<SpeechActivity, AudioError> {
        let mut activity = SpeechActivity {
            speaking: self.speaking,
            ..SpeechActivity::default()
        };
        let count = cleaned.len().min(VAD_WINDOW_SAMPLES - self.fill);
        self.window[self.fill..self.fill + count].copy_from_slice(&cleaned[..count]);
        self.fill += count;
        if self.fill == VAD_WINDOW_SAMPLES {
            let probability = self.vad.probability(&self.window)?;
            let remaining = &cleaned[count..];
            self.window[..remaining.len()].copy_from_slice(remaining);
            self.fill = remaining.len();
            if self.speaking {
                let release_threshold = (self.threshold - 0.15).max(0.01);
                if probability >= release_threshold {
                    self.low_samples = 0;
                } else {
                    self.low_samples += VAD_WINDOW_SAMPLES;
                    if self.low_samples >= self.silence_samples {
                        let trailing = self.low_samples + self.fill;
                        activity.ended = true;
                        activity.trailing_silence_samples = trailing as u64;
                        activity.trailing_silence_frames = trailing.div_ceil(SPEECH_FRAME_SAMPLES);
                        self.speaking = false;
                        self.low_samples = 0;
                    }
                }
            } else if probability >= self.threshold {
                let backtrack = VAD_WINDOW_SAMPLES + self.fill;
                activity.started = true;
                activity.start_backtrack_samples = backtrack as u64;
                activity.start_backtrack_frames = backtrack.div_ceil(SPEECH_FRAME_SAMPLES);
                self.speaking = true;
            }
            activity.speaking = self.speaking;
        }
        if self.speaking && self.low_samples != 0 {
            activity.pause_samples = (self.low_samples + self.fill) as u64;
        }
        Ok(activity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aec3_reduces_delayed_echo() {
        let mut echo = EchoCancellation::new();
        let mut seed = 17u32;
        let mut low = 0.0;
        let render: Vec<_> = (0..160_000)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let raw = (seed >> 8) as f32 / 8_388_608.0 - 1.0;
                low = 0.75 * low + 0.25 * raw;
                low * 0.6
            })
            .collect();
        let mut cleaned = [0.0; SPEECH_FRAME_SAMPLES];
        let mut before = 0.0;
        let mut after = 0.0;
        for (index, block) in render
            .as_chunks::<SPEECH_FRAME_SAMPLES>()
            .0
            .iter()
            .enumerate()
        {
            let mut mic = [0.0; SPEECH_FRAME_SAMPLES];
            for (offset, sample) in mic.iter_mut().enumerate() {
                let position = index * SPEECH_FRAME_SAMPLES + offset;
                if position >= 421 {
                    *sample = 0.45 * render[position - 400] + 0.12 * render[position - 421];
                }
            }
            echo.render(block).unwrap();
            echo.process(&mic, &mut cleaned).unwrap();
            if index >= 700 {
                before += mic.iter().map(|s| s * s).sum::<f32>();
                after += cleaned.iter().map(|s| s * s).sum::<f32>();
            }
        }
        let reduction = 10.0 * (before / after).log10();
        eprintln!("AEC3 synthetic echo reduction after convergence: {reduction:.2} dB");
        assert!(reduction > 10.0);
    }
}
