//! Local ONNX inference for 16 kHz microphone audio.

mod custom_wake;
mod semantic;
mod wake;

use ort::{environment::Environment, session::Session};
use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
};

// The ORT bindings resolve against the same static library as ASR and TTS.
extern crate sherpa_onnx as _;

pub use semantic::SmartTurn;
pub use wake::{validate_wake_phrase, WakeMatch, WakeWord, DEFAULT_WAKE_PHRASE};

pub const SAMPLE_RATE_HZ: usize = 16_000;

#[derive(Debug, thiserror::Error)]
pub enum TurnError {
    #[error("missing local model {0}")]
    MissingModel(PathBuf),
    #[error("invalid wake phrase {0:?}; use one to six English words with letters and spaces")]
    WakePhrase(String),
    #[error("custom wake word: {0}")]
    CustomWake(String),
    #[error("model {0} returned unexpected output dimensions or values")]
    ModelOutput(&'static str),
    #[error("local turn inference failed: {0}")]
    Inference(#[from] ort::Error),
    #[error("speech feature extraction failed: {0}")]
    Features(#[from] realfft::FftError),
}

fn load(path: &Path) -> Result<Session, TurnError> {
    if !path.is_file() {
        return Err(TurnError::MissingModel(path.to_owned()));
    }
    Ok(load_ort(path)?)
}

fn load_ort(path: &Path) -> ort::Result<Session> {
    Session::builder(ort_environment()?)?
        .with_intra_threads(1)?
        .with_inter_threads(1)?
        .commit_from_file(path)
}

/// One shared ORT environment for the Rust speech-model sessions in this process.
pub fn ort_environment() -> ort::Result<&'static Environment> {
    static ENV: OnceLock<Result<Environment, String>> = OnceLock::new();
    ENV.get_or_init(|| {
        ort::init()
            .with_telemetry(false)
            .build()
            .map_err(|error| error.to_string())
    })
    .as_ref()
    .map_err(ort::Error::new)
}

fn probability(values: &[f32], model: &'static str) -> Result<f32, TurnError> {
    match values {
        [value] if (0.0..=1.0).contains(value) => Ok(*value),
        _ => Err(TurnError::ModelOutput(model)),
    }
}
