use super::{custom_wake::CustomWake, TurnError};
use std::path::Path;

pub const DEFAULT_WAKE_PHRASE: &str = "Hello Home";

#[derive(Debug, Clone, PartialEq)]
pub struct WakeMatch {
    pub phrase: String,
    /// The keyword spotter reports a discrete hit (1.0).
    pub score: f32,
    /// End of the inference block, on the 16 kHz sample clock since reset.
    pub processed_samples: u64,
}

/// Streams 16 kHz audio to a local English keyword spotter.
pub struct WakeWord {
    detector: CustomWake,
}

impl WakeWord {
    pub fn open(model_dir: &Path, phrase: &str) -> Result<Self, TurnError> {
        let detector = CustomWake::open(model_dir, normalize_phrase(phrase)?)?;
        Ok(Self { detector })
    }

    pub fn reset(&mut self) {
        self.detector.reset();
    }

    pub fn processed_samples(&self) -> u64 {
        self.detector.processed_samples()
    }

    /// Returns the first wake event in this input block. Call on the audio worker.
    pub fn push(&mut self, pcm_16khz: &[f32]) -> Result<Option<WakeMatch>, TurnError> {
        Ok(self.detector.push(pcm_16khz))
    }
}

/// Check phrase syntax and local model assets without opening an inference session.
pub fn validate_wake_phrase(model_dir: &Path, phrase: &str) -> Result<(), TurnError> {
    CustomWake::validate(model_dir, &normalize_phrase(phrase)?)
}

fn normalize_phrase(phrase: &str) -> Result<String, TurnError> {
    let phrase = phrase.trim_matches(' ');
    let words = phrase.split(' ').filter(|word| !word.is_empty());
    if !(3..=80).contains(&phrase.len())
        || !phrase
            .bytes()
            .all(|byte| byte.is_ascii_alphabetic() || byte == b' ')
        || !(1..=6).contains(&words.clone().count())
        || phrase.bytes().filter(u8::is_ascii_alphabetic).count() < 3
    {
        return Err(TurnError::WakePhrase(phrase.chars().take(80).collect()));
    }
    Ok(words.collect::<Vec<_>>().join(" ").to_ascii_lowercase())
}
