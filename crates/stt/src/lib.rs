//! Online Zipformer decoding with turn boundaries supplied by the voice loop.

use sherpa_onnx::{
    OnlineModelConfig, OnlineRecognizer, OnlineRecognizerConfig, OnlineStream,
    OnlineTransducerModelConfig,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use thiserror::Error;

pub const SAMPLE_RATE_HZ: u32 = 16_000;
pub const DEFAULT_MODEL_DIR: &str = ".local/models/stt-zipformer-en-general";

// The encoder needs right context beyond the last speech sample. Feed zeros
// immediately at the turn boundary, without waiting for more capture callbacks.
static TAIL: [f32; 4_800] = [0.0; 4_800];

#[derive(Debug, Error)]
pub enum SttError {
    #[error("speech recognition threads must be between 1 and 32")]
    ThreadCount,
    #[error("missing model file {0}; run crates/stt/scripts/Setup-Stt.ps1")]
    MissingModel(PathBuf),
    #[error("unsupported model path {0}")]
    InvalidModelPath(PathBuf),
    #[error("could not open Zipformer model in {0}")]
    OpenModel(PathBuf),
    #[error("recognizer could not return a transcript")]
    Transcript,
    #[error("stream belongs to a different recognizer")]
    StreamOwner,
}

/// Resident streaming transducer sessions. Call from a speech worker.
pub struct Recognizer(Arc<OnlineRecognizer>);

/// One utterance of 16 kHz mono float PCM.
pub struct Stream {
    native: OnlineStream,
    owner: Arc<OnlineRecognizer>,
    previous: String,
}

impl Recognizer {
    pub fn open(model_dir: &Path, threads: usize) -> Result<Self, SttError> {
        if !(1..=32).contains(&threads) {
            return Err(SttError::ThreadCount);
        }
        let path = |name| model_file(model_dir.join(name));
        let config = OnlineRecognizerConfig {
            model_config: OnlineModelConfig {
                transducer: OnlineTransducerModelConfig {
                    encoder: Some(path("encoder-epoch-99-avg-1.int8.onnx")?),
                    decoder: Some(path("decoder-epoch-99-avg-1.onnx")?),
                    joiner: Some(path("joiner-epoch-99-avg-1.int8.onnx")?),
                },
                tokens: Some(path("tokens.txt")?),
                num_threads: threads as i32,
                provider: Some("cpu".into()),
                ..Default::default()
            },
            // The VAD/voice loop owns endpointing so the same boundary also
            // triggers barge-in and provides a shared latency timestamp.
            enable_endpoint: false,
            decoding_method: Some("greedy_search".into()),
            ..Default::default()
        };
        OnlineRecognizer::create(&config)
            .map(|native| Self(Arc::new(native)))
            .ok_or_else(|| SttError::OpenModel(model_dir.into()))
    }

    pub fn stream(&self) -> Stream {
        Stream {
            native: self.0.create_stream(),
            owner: Arc::clone(&self.0),
            previous: String::new(),
        }
    }

    /// Decode available steps and return a changed hypothesis, if any.
    pub fn push(&self, stream: &mut Stream, samples: &[f32]) -> Result<Option<String>, SttError> {
        self.check_owner(stream)?;
        if samples.is_empty() {
            return Ok(None);
        }
        stream
            .native
            .accept_waveform(SAMPLE_RATE_HZ as i32, samples);
        if !self.decode(&stream.native) {
            return Ok(None);
        }
        let transcript = self.transcript(&stream.native)?;
        if transcript == stream.previous {
            return Ok(None);
        }
        stream.previous.clone_from(&transcript);
        Ok(Some(transcript))
    }

    /// Finalize at an external endpoint. No new wall-clock audio is required.
    pub fn finish(&self, stream: Stream) -> Result<String, SttError> {
        self.check_owner(&stream)?;
        stream.native.accept_waveform(SAMPLE_RATE_HZ as i32, &TAIL);
        stream.native.input_finished();
        self.decode(&stream.native);
        self.transcript(&stream.native)
    }

    fn check_owner(&self, stream: &Stream) -> Result<(), SttError> {
        if Arc::ptr_eq(&self.0, &stream.owner) {
            Ok(())
        } else {
            Err(SttError::StreamOwner)
        }
    }

    fn decode(&self, native: &OnlineStream) -> bool {
        let mut decoded = false;
        while self.0.is_ready(native) {
            self.0.decode(native);
            decoded = true;
        }
        decoded
    }

    fn transcript(&self, native: &OnlineStream) -> Result<String, SttError> {
        let mut text = self.0.get_result(native).ok_or(SttError::Transcript)?.text;
        let trimmed = text.trim();
        let leading = text.len() - text.trim_start().len();
        text.truncate(leading + trimmed.len());
        if leading > 0 {
            text.drain(..leading);
        }
        Ok(text)
    }
}

fn model_file(path: PathBuf) -> Result<String, SttError> {
    if !path.is_file() {
        return Err(SttError::MissingModel(path));
    }
    match path.to_str() {
        Some(value) if !value.contains('\0') => Ok(value.to_owned()),
        _ => Err(SttError::InvalidModelPath(path)),
    }
}
