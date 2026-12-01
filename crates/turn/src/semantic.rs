use super::{load, probability, TurnError, SAMPLE_RATE_HZ};
use ort::{session::Session, value::Tensor};
use realfft::{num_complex::Complex, RealFftPlanner, RealToComplex};
use std::{f32::consts::TAU, path::Path, sync::Arc};

const WINDOW_SAMPLES: usize = 8 * SAMPLE_RATE_HZ;
const FFT_SIZE: usize = 400;
const SPECTRUM_BINS: usize = FFT_SIZE / 2 + 1;
const HOP: usize = 160;
const FRAMES: usize = WINDOW_SAMPLES / HOP;
const MEL_BANDS: usize = 80;

/// Pipecat Smart Turn v3.2 CPU classifier. Give it the last part of an
/// utterance, including any trailing pause already observed by the VAD.
pub struct SmartTurn {
    session: Session,
    input: Tensor<f32>,
    mel: MelFeatures,
}

impl SmartTurn {
    pub const COMPLETE_THRESHOLD: f32 = 0.5;
    pub const MAX_SAMPLES: usize = WINDOW_SAMPLES;

    pub fn open(model: &Path) -> Result<Self, TurnError> {
        let session = load(model)?;
        let input =
            Tensor::from_array(([1, MEL_BANDS, FRAMES], vec![0.0_f32; MEL_BANDS * FRAMES]))?;
        let mut classifier = Self {
            session,
            input,
            mel: MelFeatures::new(),
        };
        classifier.predict(&[])?;
        Ok(classifier)
    }

    /// Returns the model's probability that the speaker finished the turn.
    /// Call on a worker because feature extraction and inference are synchronous.
    pub fn predict(&mut self, pcm_16khz: &[f32]) -> Result<f32, TurnError> {
        self.mel
            .compute(pcm_16khz, self.input.extract_tensor_mut().1)?;
        let result = self.session.run(ort::inputs![&self.input])?;
        if result.len() != 1 {
            return Err(TurnError::ModelOutput("Smart Turn v3.2"));
        }
        probability(result[0].try_extract_tensor::<f32>()?.1, "Smart Turn v3.2")
    }
}

struct Filter {
    start: usize,
    weights: Vec<f32>,
}

/// Whisper-compatible log-mel preprocessing for this checkpoint. The window
/// and Slaney filter definitions match Pipecat's `_whisper_features.py`.
struct MelFeatures {
    fft: Arc<dyn RealToComplex<f32>>,
    waveform: Vec<f32>,
    hann: [f32; FFT_SIZE],
    bins: [f32; SPECTRUM_BINS],
    filters: Vec<Filter>,
    fft_input: Vec<f32>,
    fft_output: Vec<Complex<f32>>,
    fft_scratch: Vec<Complex<f32>>,
}

impl MelFeatures {
    fn new() -> Self {
        let fft = RealFftPlanner::new().plan_fft_forward(FFT_SIZE);
        Self {
            waveform: vec![0.0; WINDOW_SAMPLES],
            hann: std::array::from_fn(|i| 0.5 - 0.5 * (TAU * i as f32 / FFT_SIZE as f32).cos()),
            bins: [0.0; SPECTRUM_BINS],
            filters: mel_filters(),
            fft_input: fft.make_input_vec(),
            fft_output: fft.make_output_vec(),
            fft_scratch: fft.make_scratch_vec(),
            fft,
        }
    }

    fn compute(&mut self, samples: &[f32], dest: &mut [f32]) -> Result<(), TurnError> {
        let samples = &samples[samples.len().saturating_sub(WINDOW_SAMPLES)..];
        let pad = WINDOW_SAMPLES - samples.len();
        self.waveform[..pad].fill(0.0);
        for (out, sample) in self.waveform[pad..].iter_mut().zip(samples) {
            *out = if sample.is_finite() {
                sample.clamp(-1.0, 1.0)
            } else {
                0.0
            };
        }
        let mean = self.waveform.iter().sum::<f32>() / WINDOW_SAMPLES as f32;
        let variance = self
            .waveform
            .iter()
            .map(|x| (x - mean).powi(2))
            .sum::<f32>()
            / WINDOW_SAMPLES as f32;
        let inverse_stddev = (variance + 1e-7).sqrt().recip();
        self.waveform
            .iter_mut()
            .for_each(|x| *x = (*x - mean) * inverse_stddev);

        let mut highest = f32::NEG_INFINITY;
        for frame in 0..FRAMES {
            let center = (frame * HOP) as isize;
            // All windows entirely within the left padding share frame zero's FFT.
            if frame == 0 || frame * HOP + FFT_SIZE / 2 > pad {
                for (i, out) in self.fft_input.iter_mut().enumerate() {
                    let at = reflected(center + i as isize - FFT_SIZE as isize / 2);
                    *out = self.waveform[at] * self.hann[i];
                }
                self.fft.process_with_scratch(
                    &mut self.fft_input,
                    &mut self.fft_output,
                    &mut self.fft_scratch,
                )?;
                for (power, fft) in self.bins.iter_mut().zip(&self.fft_output) {
                    *power = fft.norm_sqr();
                }
            }
            for (band, filter) in self.filters.iter().enumerate() {
                let energy = self.bins[filter.start..]
                    .iter()
                    .zip(&filter.weights)
                    .map(|(power, gain)| power * gain)
                    .sum::<f32>();
                let log_energy = energy.max(1e-10).log10();
                dest[band * FRAMES + frame] = log_energy;
                highest = highest.max(log_energy);
            }
        }
        for value in dest {
            *value = (value.max(highest - 8.0) + 4.0) / 4.0;
        }
        Ok(())
    }
}

fn reflected(at: isize) -> usize {
    let end = WINDOW_SAMPLES as isize - 1;
    if at < 0 {
        (-at) as usize
    } else if at > end {
        (2 * end - at) as usize
    } else {
        at as usize
    }
}

fn mel_filters() -> Vec<Filter> {
    let step = 6.4_f64.ln() / 27.0;
    let max_mel = 15.0 + (SAMPLE_RATE_HZ as f64 / 2.0 / 1000.0).ln() / step;
    let hz = |mel: f64| {
        if mel < 15.0 {
            mel * 200.0 / 3.0
        } else {
            1000.0 * ((mel - 15.0) * step).exp()
        }
    };
    (0..MEL_BANDS)
        .map(|i| {
            let [lower, center, upper] =
                [i, i + 1, i + 2].map(|j| hz(j as f64 * max_mel / (MEL_BANDS + 1) as f64));
            let bin_hz = SAMPLE_RATE_HZ as f64 / FFT_SIZE as f64;
            let start = (lower / bin_hz).floor() as usize + 1;
            let end = (upper / bin_hz).ceil() as usize;
            let weights = (start..end)
                .map(|bin| {
                    let freq = bin as f64 * bin_hz;
                    let triangle =
                        ((freq - lower) / (center - lower)).min((upper - freq) / (upper - center));
                    (triangle * 2.0 / (upper - lower)) as f32
                })
                .collect();
            Filter { start, weights }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_has_the_expected_whisper_floor() {
        let mut features = MelFeatures::new();
        let mut dest = vec![0.0; MEL_BANDS * FRAMES];
        features.compute(&[], &mut dest).unwrap();
        assert!(dest.iter().all(|value| *value == -1.5));
    }

    #[test]
    fn long_inputs_use_the_final_eight_seconds() {
        let mut features = MelFeatures::new();
        let mut input = vec![0.5; WINDOW_SAMPLES + 1500];
        input[1500..].fill(0.0);
        let mut dest = vec![0.0; MEL_BANDS * FRAMES];
        features.compute(&input, &mut dest).unwrap();
        assert!(dest.iter().all(|value| *value == -1.5));
    }
}
