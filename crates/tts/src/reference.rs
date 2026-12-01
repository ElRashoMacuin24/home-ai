use crate::TtsError;
use hound::{SampleFormat, WavReader};
use serde::Serialize;
use std::{
    fs::File,
    io::{BufReader, Read},
    path::Path,
};

const MAX_WAV_BYTES: u64 = 4 * 1024 * 1024;
pub(crate) const MAX_REFERENCE_SECONDS: u32 = 15;

#[derive(Clone, Copy, Debug, Serialize)]
pub struct ReferenceAudioInfo {
    pub sample_rate_hz: u32,
    pub samples: usize,
    pub duration_ms: f64,
    pub peak: f32,
}

pub(crate) struct ReferenceAudio {
    pub info: ReferenceAudioInfo,
    pub samples: Vec<f32>,
}

/// Check a locally recorded mono WAV without loading a synthesis model.
pub fn inspect_reference_audio(path: &Path) -> Result<ReferenceAudioInfo, TtsError> {
    Ok(load(path)?.info)
}

pub(crate) fn load(path: &Path) -> Result<ReferenceAudio, TtsError> {
    let fail = |error| TtsError::Worker(format!("reference WAV {}: {error}", path.display()));
    let file = File::open(path).map_err(|error| fail(error.to_string()))?;
    let metadata = file.metadata().map_err(|error| fail(error.to_string()))?;
    if !metadata.is_file() || metadata.len() > MAX_WAV_BYTES {
        return Err(fail("use a regular WAV file of at most 4 MiB".into()));
    }
    decode(BufReader::new(file)).map_err(fail)
}

fn decode(source: impl Read) -> Result<ReferenceAudio, String> {
    let mut wav = WavReader::new(source).map_err(|error| error.to_string())?;
    let spec = wav.spec();
    if spec.channels != 1 || !(8_000..=48_000).contains(&spec.sample_rate) {
        return Err("use mono audio sampled between 8 and 48 kHz".into());
    }
    let duration = wav.duration();
    if !(spec.sample_rate..=spec.sample_rate * MAX_REFERENCE_SECONDS).contains(&duration) {
        return Err(format!(
            "use 1 to {MAX_REFERENCE_SECONDS} seconds of reference speech"
        ));
    }
    let samples: Result<Vec<f32>, hound::Error> = match (spec.sample_format, spec.bits_per_sample) {
        (SampleFormat::Int, bits @ (8 | 16 | 24 | 32)) => {
            let scale = (1_u32 << (bits - 1)) as f32;
            wav.samples::<i32>()
                .map(|sample| sample.map(|value| value as f32 / scale))
                .collect()
        }
        (SampleFormat::Float, 32) => wav.samples::<f32>().collect(),
        _ => return Err("use PCM integer or 32-bit float WAV encoding".into()),
    };
    let samples = samples.map_err(|error| error.to_string())?;
    if samples.len() != duration as usize
        || samples
            .iter()
            .any(|sample| !sample.is_finite() || sample.abs() > 1.0)
    {
        return Err("reference contains invalid or out-of-range samples".into());
    }
    let peak = samples
        .iter()
        .map(|sample| sample.abs())
        .fold(0.0, f32::max);
    let rms = (samples
        .iter()
        .map(|sample| f64::from(*sample).powi(2))
        .sum::<f64>()
        / samples.len() as f64)
        .sqrt();
    if rms < 0.001 {
        return Err("reference is silent or too quiet; record clear speech".into());
    }
    Ok(ReferenceAudio {
        info: ReferenceAudioInfo {
            sample_rate_hz: spec.sample_rate,
            samples: samples.len(),
            duration_ms: f64::from(duration) * 1000.0 / f64::from(spec.sample_rate),
            peak,
        },
        samples,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn wav(channels: u16, frames: usize, sample: i16) -> Cursor<Vec<u8>> {
        let mut bytes = Cursor::new(Vec::new());
        let spec = hound::WavSpec {
            channels,
            sample_rate: 8_000,
            bits_per_sample: 16,
            sample_format: SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::new(&mut bytes, spec).unwrap();
        for frame in 0..frames {
            for _ in 0..channels {
                writer
                    .write_sample(if frame % 2 == 0 { sample } else { -sample })
                    .unwrap();
            }
        }
        writer.finalize().unwrap();
        bytes.set_position(0);
        bytes
    }

    #[test]
    fn reads_valid_pcm_and_rejects_bad_reference_clips() {
        let clip = decode(wav(1, 8_000, 8192)).unwrap();
        assert_eq!(clip.info.sample_rate_hz, 8_000);
        assert_eq!(clip.info.samples, 8_000);
        assert_eq!(clip.info.duration_ms, 1000.0);
        assert_eq!(clip.samples[0], 0.25);
        assert!(decode(wav(2, 8_000, 8192)).is_err());
        assert!(decode(wav(1, 7_999, 8192)).is_err());
        assert!(decode(wav(1, 120_001, 8192)).is_err());
        assert!(decode(wav(1, 8_000, 0)).is_err());
        assert!(decode(Cursor::new(b"not WAV")).is_err());
    }
}
