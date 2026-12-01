//! Streaming PCM from a persistent local speech synthesis process.

mod client;
mod phonemizer;
mod reference;
mod wire;
mod worker;

use serde::{Deserialize, Serialize};
use std::{io, path::PathBuf};
use thiserror::Error;

pub use client::{PcmStream, TtsClient};
pub use reference::{inspect_reference_audio, ReferenceAudioInfo};
pub use worker::run_worker;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TtsFamily {
    Kitten,
    Kokoro,
    #[default]
    Piper,
    Pocket,
    Supertonic,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TtsConfig {
    pub model_dir: PathBuf,
    #[serde(default)]
    pub model_file: Option<String>,
    #[serde(default)]
    pub family: TtsFamily,
    #[serde(default)]
    pub speaker_id: i32,
    /// Local mono WAV used by Pocket to condition the speaking voice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_audio: Option<PathBuf>,
    #[serde(default = "default_threads")]
    pub threads: i32,
    #[serde(default = "default_speed")]
    pub speed: f32,
    #[serde(default = "default_steps")]
    pub steps: i32,
    #[serde(default = "default_phonemizer_dir")]
    pub phonemizer_dir: PathBuf,
    #[serde(default = "default_trim")]
    pub trim_leading_silence: bool,
}

fn default_threads() -> i32 {
    2
}

fn default_speed() -> f32 {
    1.0
}

fn default_steps() -> i32 {
    5
}

fn default_phonemizer_dir() -> PathBuf {
    PathBuf::from(".local/piper-phonemize")
}

fn default_trim() -> bool {
    true
}

#[derive(Debug, Error)]
pub enum TtsError {
    #[error("local TTS process I/O: {0}")]
    Io(#[from] io::Error),
    #[error("could not start TTS worker at {path}: {source}")]
    Spawn {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("TTS worker did not become ready in time")]
    StartupTimeout,
    #[error("TTS worker stopped before completing the request")]
    WorkerExited,
    #[error("TTS worker: {0}")]
    Worker(String),
    #[error("TTS pipe protocol: {0}")]
    Protocol(&'static str),
    #[error("TTS config: {0}")]
    Config(#[from] serde_json::Error),
    #[error("TTS requires nonempty text of at most 4096 bytes without a NUL character")]
    InvalidText,
    #[error("TTS request queue is full")]
    QueueFull,
}
