//! Offline speaker identification for room session routing.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sherpa_onnx::{SpeakerEmbeddingExtractor, SpeakerEmbeddingExtractorConfig};

pub const SAMPLE_RATE: u32 = 16_000;
pub const MIN_IDENTIFICATION_SAMPLES: usize = 8_000;
pub const DEFAULT_MODEL: &str =
    ".local/models/speaker/3dspeaker_speech_eres2net_sv_en_voxceleb_16k.onnx";
pub const DEFAULT_PROFILES: &str = ".local/speaker-profiles.json";
pub const DEFAULT_THRESHOLD: f32 = 0.48;
pub const DEFAULT_MIN_MARGIN: f32 = 0.15;
const MIN_ENROLLMENT_SAMPLES: usize = 24_000;
const MAX_AUDIO_SAMPLES: usize = SAMPLE_RATE as usize * 15;
const MAX_PROFILES: usize = 8;
const MAX_PROFILE_BYTES: u64 = 512 * 1024;
const PROFILE_VERSION: u8 = 1;
const TRIM_BLOCK: usize = SAMPLE_RATE as usize / 100;

#[derive(Clone, Debug, Serialize)]
pub struct Identification {
    pub user: Option<String>,
    pub score: f32,
    pub margin: f32,
}

impl Identification {
    fn insufficient_audio() -> Self {
        Self {
            user: None,
            score: -1.0,
            margin: 0.0,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Profiles {
    version: u8,
    model_sha256: String,
    users: BTreeMap<String, Vec<f32>>,
}

impl Profiles {
    fn new(model_sha256: String) -> Self {
        Self {
            version: PROFILE_VERSION,
            model_sha256,
            users: BTreeMap::new(),
        }
    }

    fn read(file: File, model: &Model) -> Result<Self> {
        let mut data = Vec::new();
        file.take(MAX_PROFILE_BYTES + 1).read_to_end(&mut data)?;
        ensure!(
            data.len() as u64 <= MAX_PROFILE_BYTES,
            "speaker profile file exceeds its size limit"
        );
        let mut profiles: Self = serde_json::from_slice(&data).context("parse speaker profiles")?;
        ensure!(
            profiles.version == PROFILE_VERSION,
            "unsupported speaker profile version"
        );
        ensure!(
            profiles.model_sha256 == model.sha256,
            "speaker profiles belong to another model; enroll again with the selected model"
        );
        ensure!(
            profiles.users.len() <= MAX_PROFILES,
            "too many speaker profiles"
        );
        for (name, embedding) in &mut profiles.users {
            validate_name(name)?;
            ensure!(
                embedding.len() == model.dimension,
                "speaker profile {name} has the wrong dimension"
            );
            normalize(embedding).with_context(|| format!("invalid speaker profile {name}"))?;
        }
        Ok(profiles)
    }
}

struct Model {
    extractor: Mutex<SpeakerEmbeddingExtractor>,
    dimension: usize,
    sha256: String,
}

impl Model {
    fn open(path: &Path) -> Result<Self> {
        let mut model =
            File::open(path).with_context(|| format!("open speaker model {}", path.display()))?;
        let mut digest = Sha256::new();
        io::copy(&mut model, &mut digest).context("hash speaker model")?;
        let sha256 = format!("{:x}", digest.finalize());
        let model = path
            .to_str()
            .context("speaker model path must be valid UTF-8")?;
        let extractor = SpeakerEmbeddingExtractor::create(&SpeakerEmbeddingExtractorConfig {
            model: Some(model.to_owned()),
            ..Default::default()
        })
        .context("load local sherpa-onnx speaker extractor")?;
        let dimension =
            usize::try_from(extractor.dim()).context("speaker embedding dimension is negative")?;
        ensure!(
            (1..=4096).contains(&dimension),
            "invalid speaker embedding dimension {dimension}"
        );
        Ok(Self {
            extractor: Mutex::new(extractor),
            dimension,
            sha256,
        })
    }

    fn embedding(&self, pcm: &[f32], minimum: usize) -> Result<Option<Vec<f32>>> {
        let Some(pcm) = speech_span(pcm, minimum)? else {
            return Ok(None);
        };
        let extractor = self
            .extractor
            .lock()
            .map_err(|_| anyhow::anyhow!("speaker extractor lock was poisoned"))?;
        let stream = extractor
            .create_stream()
            .context("create speaker audio stream")?;
        stream.accept_waveform(SAMPLE_RATE as i32, pcm);
        stream.input_finished();
        if !extractor.is_ready(&stream) {
            return Ok(None);
        }
        let mut embedding = extractor
            .compute(&stream)
            .context("compute speaker embedding")?;
        normalize(&mut embedding)?;
        Ok(Some(embedding))
    }
}

/// Thread-safe speaker matching. Call inference on a blocking worker.
pub struct Identifier {
    model: Model,
    profiles: Profiles,
    threshold: f32,
    min_margin: f32,
}

impl Identifier {
    pub fn open(model: &Path, profiles: &Path, threshold: f32, min_margin: f32) -> Result<Self> {
        ensure!(
            (0.0..=1.0).contains(&threshold),
            "speaker threshold must be within 0..=1"
        );
        ensure!(
            (0.0..=1.0).contains(&min_margin),
            "speaker margin must be within 0..=1"
        );
        let model = Model::open(model)?;
        let file = File::open(profiles)
            .with_context(|| format!("open speaker profiles {}", profiles.display()))?;
        let profiles = Profiles::read(file, &model)?;
        ensure!(!profiles.users.is_empty(), "no speakers are enrolled");
        Ok(Self {
            model,
            profiles,
            threshold,
            min_margin,
        })
    }

    pub fn users(&self) -> impl Iterator<Item = &str> {
        self.profiles.users.keys().map(String::as_str)
    }

    pub fn identify(&self, pcm_16k: &[f32]) -> Result<Identification> {
        let Some(embedding) = self.model.embedding(pcm_16k, MIN_IDENTIFICATION_SAMPLES)? else {
            return Ok(Identification::insufficient_audio());
        };
        Ok(match_embedding(
            &self.profiles.users,
            &embedding,
            self.threshold,
            self.min_margin,
        ))
    }
}

/// Enroll or replace a household profile from two to eight distinct mono WAVs.
pub fn enroll(model: &Path, profiles: &Path, user: &str, waves: &[PathBuf]) -> Result<()> {
    validate_name(user)?;
    ensure!(
        (2..=8).contains(&waves.len()),
        "enrollment requires two to eight recordings"
    );
    let model = Model::open(model)?;
    let mut centroid = vec![0.0; model.dimension];
    for path in waves {
        let samples = read_wave(path)?;
        let embedding = model
            .embedding(&samples, MIN_ENROLLMENT_SAMPLES)?
            .with_context(|| format!("{} needs at least 1.5 seconds of speech", path.display()))?;
        for (total, value) in centroid.iter_mut().zip(embedding) {
            *total += value;
        }
    }
    normalize(&mut centroid)?;

    let parent = profiles
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent).context("create speaker profiles directory")?;
    let lock_path = profiles.with_extension("profiles.lock");
    let lock = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("open profile lock {}", lock_path.display()))?;
    lock.lock().context("lock speaker profiles for update")?;
    let mut state = match File::open(profiles) {
        Ok(file) => Profiles::read(file, &model)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Profiles::new(model.sha256),
        Err(error) => return Err(error).context("open existing speaker profiles"),
    };
    state.users.insert(user.to_owned(), centroid);
    ensure!(
        state.users.len() <= MAX_PROFILES,
        "speaker profile capacity is {MAX_PROFILES}"
    );
    let mut temporary =
        tempfile::NamedTempFile::new_in(parent).context("create temporary speaker profiles")?;
    serde_json::to_writer(temporary.as_file_mut(), &state)?;
    writeln!(temporary.as_file_mut())?;
    temporary.as_file().sync_all()?;
    temporary
        .persist(profiles)
        .context("replace speaker profiles")?;
    Ok(())
}

/// Read bounded mono 16-bit PCM or 32-bit float WAV at 16 kHz.
pub fn read_wave(path: &Path) -> Result<Vec<f32>> {
    let mut wav =
        hound::WavReader::open(path).with_context(|| format!("read WAV {}", path.display()))?;
    let spec = wav.spec();
    ensure!(
        spec.sample_rate == SAMPLE_RATE && spec.channels == 1,
        "{} must be a mono 16 kHz WAV",
        path.display()
    );
    ensure!(
        wav.duration() as usize <= MAX_AUDIO_SAMPLES,
        "{} exceeds 15 seconds",
        path.display()
    );
    match (spec.sample_format, spec.bits_per_sample) {
        (hound::SampleFormat::Int, 16) => wav
            .samples::<i16>()
            .map(|sample| sample.map(|value| f32::from(value) / 32768.0))
            .collect::<Result<_, _>>()
            .context("read PCM samples"),
        (hound::SampleFormat::Float, 32) => wav
            .samples::<f32>()
            .collect::<Result<_, _>>()
            .context("read float samples"),
        _ => anyhow::bail!(
            "{} must use 16-bit PCM or 32-bit float WAV samples",
            path.display()
        ),
    }
}

fn validate_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "speaker names must use 1 to 64 letters, digits, hyphens or underscores"
    );
    Ok(())
}

fn speech_span(pcm: &[f32], minimum: usize) -> Result<Option<&[f32]>> {
    ensure!(
        pcm.len() <= MAX_AUDIO_SAMPLES,
        "speaker audio exceeds 15 seconds"
    );
    ensure!(
        pcm.iter().all(|sample| sample.is_finite()),
        "speaker audio contains nonfinite samples"
    );
    if pcm.len() < minimum {
        return Ok(None);
    }
    let energy = |chunk: &[f32]| {
        chunk.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / chunk.len() as f64
    };
    let peak = pcm.chunks(TRIM_BLOCK).map(energy).fold(0.0, f64::max);
    let floor = (peak * 0.0036).max(0.002_f64.powi(2));
    let mut start = None;
    let mut end = 0;
    let mut voiced = 0;
    for (index, chunk) in pcm.chunks(TRIM_BLOCK).enumerate() {
        if energy(chunk) >= floor {
            let offset = index * TRIM_BLOCK;
            start.get_or_insert(offset);
            end = offset + chunk.len();
            voiced += chunk.len();
        }
    }
    Ok(start
        .filter(|&start| end - start >= minimum && voiced >= minimum / 2)
        .map(|start| &pcm[start..end]))
}

fn normalize(values: &mut [f32]) -> Result<()> {
    let norm = values
        .iter()
        .map(|&value| f64::from(value).powi(2))
        .sum::<f64>()
        .sqrt();
    ensure!(
        norm.is_finite() && norm > f64::from(f32::EPSILON),
        "speaker embedding has invalid energy"
    );
    for value in values {
        *value = (f64::from(*value) / norm) as f32;
    }
    Ok(())
}

fn match_embedding(
    users: &BTreeMap<String, Vec<f32>>,
    query: &[f32],
    threshold: f32,
    min_margin: f32,
) -> Identification {
    let mut best = (None, -1.0_f32);
    let mut next_score = -1.0_f32;
    for (user, embedding) in users {
        let score = query
            .iter()
            .zip(embedding)
            .map(|(a, b)| a * b)
            .sum::<f32>()
            .clamp(-1.0, 1.0);
        if score > best.1 {
            next_score = best.1;
            best = (Some(user), score);
        } else {
            next_score = next_score.max(score);
        }
    }
    let margin = best.1 - next_score;
    let user = best
        .0
        .filter(|_| best.1 >= threshold && margin > 0.0 && margin >= min_margin)
        .cloned();
    Identification {
        user,
        score: best.1,
        margin,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_a_confident_unambiguous_match() {
        let users = BTreeMap::from([
            (String::from("alice"), vec![1.0, 0.0]),
            (String::from("bob"), vec![0.0, 1.0]),
        ]);
        assert_eq!(
            match_embedding(&users, &[0.9, 0.1], 0.5, 0.15)
                .user
                .as_deref(),
            Some("alice")
        );
        assert_eq!(
            match_embedding(&users, &[0.1, 0.9], 0.5, 0.15)
                .user
                .as_deref(),
            Some("bob")
        );
        assert_eq!(match_embedding(&users, &[0.1, 0.3], 0.5, 0.15).user, None);
        assert_eq!(match_embedding(&users, &[0.69, 0.72], 0.5, 0.15).user, None);
        assert_eq!(match_embedding(&users, &[0.7, 0.7], 0.5, 0.0).user, None);
    }

    #[test]
    fn trims_silence_and_rejects_sparse_or_invalid_audio() {
        let mut samples = vec![0.0; 16_000];
        samples[1_600..11_200].fill(0.1);
        assert_eq!(speech_span(&samples, 8_000).unwrap().unwrap().len(), 9_600);
        assert!(speech_span(&samples, 12_000).unwrap().is_none());
        samples.fill(0.0);
        samples[2_000] = 1.0;
        samples[10_000] = 1.0;
        assert!(speech_span(&samples, 8_000).unwrap().is_none());
        samples[0] = f32::NAN;
        assert!(speech_span(&samples, 8_000).is_err());
    }
}
