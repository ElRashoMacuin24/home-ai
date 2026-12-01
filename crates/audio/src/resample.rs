use rubato::{
    Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType, WindowFunction,
};

use crate::AudioError;

/// Low-delay mono sample-rate conversion. Input can arrive in arbitrary chunks.
/// All resampling buffers are allocated at construction time.
pub struct StreamingResampler {
    sinc: Option<SincState>,
}

struct SincState {
    engine: SincFixedIn<f32>,
    input: Vec<f32>,
    output: Vec<f32>,
    fill: usize,
    source_hz: u32,
    target_hz: u32,
    received: u64,
    emitted: u64,
    skip: usize,
}

impl StreamingResampler {
    pub fn new(source_hz: u32, target_hz: u32) -> Result<Self, AudioError> {
        if !(8_000..=384_000).contains(&source_hz) || !(8_000..=384_000).contains(&target_hz) {
            return Err(AudioError::InvalidSampleRates(source_hz, target_hz));
        }
        let sinc = if source_hz == target_hz {
            None
        } else {
            // Five milliseconds at the source rate. Using a sinc filter avoids
            // folding out-of-band speaker and capture noise into the speech band.
            let chunk = (source_hz as usize).div_ceil(200);
            let engine = SincFixedIn::new(
                f64::from(target_hz) / f64::from(source_hz),
                1.0,
                SincInterpolationParameters {
                    sinc_len: 64,
                    f_cutoff: 0.9,
                    oversampling_factor: 128,
                    interpolation: SincInterpolationType::Linear,
                    window: WindowFunction::BlackmanHarris2,
                },
                chunk,
                1,
            )?;
            let output = vec![0.0; engine.output_frames_max()];
            let skip = engine.output_delay();
            Some(SincState {
                engine,
                input: vec![0.0; chunk],
                output,
                fill: 0,
                source_hz,
                target_hz,
                received: 0,
                emitted: 0,
                skip,
            })
        };
        Ok(Self { sinc })
    }

    pub fn push(
        &mut self,
        mut samples: &[f32],
        mut output: impl FnMut(&[f32]),
    ) -> Result<(), AudioError> {
        let Some(state) = &mut self.sinc else {
            if !samples.is_empty() {
                output(samples);
            }
            return Ok(());
        };
        state.received += samples.len() as u64;
        while !samples.is_empty() {
            let count = samples.len().min(state.input.len() - state.fill);
            state.input[state.fill..state.fill + count].copy_from_slice(&samples[..count]);
            state.fill += count;
            samples = &samples[count..];
            if state.fill == state.input.len() {
                state.convert(u64::MAX, &mut output)?;
            }
        }
        Ok(())
    }

    /// Emit the filter tail for a finite clip and clear state for the next clip.
    pub fn finish(&mut self, mut output: impl FnMut(&[f32])) -> Result<(), AudioError> {
        let Some(state) = &mut self.sinc else {
            return Ok(());
        };
        let from = u64::from(state.source_hz);
        let total = (state.received * u64::from(state.target_hz) + from / 2) / from;
        while state.emitted < total {
            state.input[state.fill..].fill(0.0);
            state.convert(total - state.emitted, &mut output)?;
        }
        self.reset();
        Ok(())
    }

    pub fn reset(&mut self) {
        if let Some(state) = &mut self.sinc {
            state.engine.reset();
            state.fill = 0;
            state.received = 0;
            state.emitted = 0;
            state.skip = state.engine.output_delay();
        }
    }
}

impl SincState {
    fn convert(&mut self, limit: u64, output: &mut impl FnMut(&[f32])) -> Result<(), AudioError> {
        let (_, count) = self.engine.process_into_buffer(
            &[self.input.as_slice()],
            &mut [self.output.as_mut_slice()],
            None,
        )?;
        self.fill = 0;
        let skip = self.skip.min(count);
        self.skip -= skip;
        let emit = (count - skip).min(usize::try_from(limit).unwrap_or(usize::MAX));
        if emit != 0 {
            output(&self.output[skip..skip + emit]);
            self.emitted += emit as u64;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_boundaries_preserve_length_and_pcm() {
        let input: Vec<_> = (0..1234).map(|i| (i as f32 * 0.123).sin()).collect();
        let mut resampler = StreamingResampler::new(44_100, 16_000).unwrap();
        let mut whole = Vec::new();
        resampler
            .push(&input, |s| whole.extend_from_slice(s))
            .unwrap();
        resampler.finish(|s| whole.extend_from_slice(s)).unwrap();

        let mut parts = Vec::new();
        for chunk in input.chunks(71) {
            resampler
                .push(chunk, |s| parts.extend_from_slice(s))
                .unwrap();
        }
        resampler.finish(|s| parts.extend_from_slice(s)).unwrap();
        assert_eq!(whole.len(), 448);
        assert_eq!(whole, parts);
    }

    #[test]
    fn downsampling_rejects_out_of_band_energy() {
        let rms = |frequency: f32| {
            let input: Vec<_> = (0..4800)
                .map(|i| (std::f32::consts::TAU * frequency * i as f32 / 48_000.0).sin())
                .collect();
            let mut resampler = StreamingResampler::new(48_000, 16_000).unwrap();
            let mut output = Vec::new();
            resampler
                .push(&input, |s| output.extend_from_slice(s))
                .unwrap();
            resampler.finish(|s| output.extend_from_slice(s)).unwrap();
            let center = &output[100..1500];
            (center.iter().map(|s| s * s).sum::<f32>() / center.len() as f32).sqrt()
        };
        assert!(rms(1_000.0) > 0.65);
        assert!(rms(12_000.0) < 0.025);
    }
}
