//! A one-thread streaming keyword spotter for custom English phrases.

use crate::{TurnError, WakeMatch, SAMPLE_RATE_HZ};
use sentencepiece_rs::SentencePieceProcessor;
use sherpa_onnx::{KeywordSpotter, KeywordSpotterConfig, OnlineStream};
use std::path::{Path, PathBuf};

const BUNDLE: &str = "sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01";
const ENCODER: &str = "encoder-epoch-12-avg-2-chunk-16-left-64.int8.onnx";
const DECODER: &str = "decoder-epoch-12-avg-2-chunk-16-left-64.int8.onnx";
const JOINER: &str = "joiner-epoch-12-avg-2-chunk-16-left-64.int8.onnx";
const LABEL: &str = "home_ai_wake";
const INPUT_BLOCK: usize = SAMPLE_RATE_HZ / 100;
const QUIET_BLOCKS: u32 = 50;
const QUIET_MEAN_SQUARE: f32 = 0.003 * 0.003;

pub(crate) struct CustomWake {
    stream: OnlineStream,
    spotter: KeywordSpotter,
    phrase: String,
    pending: [f32; INPUT_BLOCK],
    used: usize,
    processed: u64,
    quiet_blocks: u32,
}

impl CustomWake {
    pub(crate) fn validate(model_dir: &Path, phrase: &str) -> Result<(), TurnError> {
        keyword_config(model_dir, phrase).map(|_| ())
    }

    pub(crate) fn open(model_dir: &Path, phrase: String) -> Result<Self, TurnError> {
        let config = keyword_config(model_dir, &phrase)?;
        let spotter = KeywordSpotter::create(&config).ok_or_else(|| {
            TurnError::CustomWake("could not initialize the English spotter".into())
        })?;
        // Warm the native inference kernels once, before starting audio capture.
        let warm = spotter.create_stream();
        warm.accept_waveform(SAMPLE_RATE_HZ as i32, &[0.0; SAMPLE_RATE_HZ / 2]);
        while spotter.is_ready(&warm) {
            spotter.decode(&warm);
        }
        let stream = spotter.create_stream();
        Ok(Self {
            stream,
            spotter,
            phrase,
            pending: [0.0; INPUT_BLOCK],
            used: 0,
            processed: 0,
            quiet_blocks: 0,
        })
    }

    pub(crate) fn reset(&mut self) {
        self.stream = self.spotter.create_stream();
        self.used = 0;
        self.processed = 0;
        self.quiet_blocks = 0;
    }

    pub(crate) fn processed_samples(&self) -> u64 {
        self.processed
    }

    pub(crate) fn push(&mut self, mut pcm: &[f32]) -> Option<WakeMatch> {
        let mut event = None;
        while !pcm.is_empty() {
            let count = (INPUT_BLOCK - self.used).min(pcm.len());
            for (sample, input) in self.pending[self.used..self.used + count]
                .iter_mut()
                .zip(pcm)
            {
                *sample = if input.is_finite() {
                    input.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
            }
            self.used += count;
            pcm = &pcm[count..];
            if self.used != INPUT_BLOCK {
                continue;
            }

            self.used = 0;
            self.processed = self.processed.saturating_add(INPUT_BLOCK as u64);
            let power = self
                .pending
                .iter()
                .map(|sample| sample * sample)
                .sum::<f32>();
            self.quiet_blocks = if power < QUIET_MEAN_SQUARE * INPUT_BLOCK as f32 {
                self.quiet_blocks.saturating_add(1)
            } else {
                0
            };
            if self.quiet_blocks > QUIET_BLOCKS {
                continue;
            }
            self.stream
                .accept_waveform(SAMPLE_RATE_HZ as i32, &self.pending);
            while self.spotter.is_ready(&self.stream) {
                self.spotter.decode(&self.stream);
                if self
                    .spotter
                    .get_result(&self.stream)
                    .is_some_and(|result| result.keyword == LABEL)
                {
                    event.get_or_insert_with(|| WakeMatch {
                        phrase: self.phrase.clone(),
                        score: 1.0,
                        processed_samples: self.processed,
                    });
                    // Drop old feature history so the same detection cannot fire twice.
                    self.stream = self.spotter.create_stream();
                }
            }
            // Allow trailing silence to confirm a keyword, then let the next
            // utterance begin without encoder history from unrelated speech.
            if self.quiet_blocks == QUIET_BLOCKS {
                self.stream = self.spotter.create_stream();
            }
        }
        event
    }
}

fn keyword_config(model_dir: &Path, phrase: &str) -> Result<KeywordSpotterConfig, TurnError> {
    let path = model_dir.join(BUNDLE);
    let asset = |name| -> Result<PathBuf, TurnError> {
        let file = path.join(name);
        if file.is_file() {
            Ok(file)
        } else {
            Err(TurnError::CustomWake(format!(
                "missing {}; run crates/turn/scripts/Setup-Turn.ps1 or copy the model folder from the core",
                file.display()
            )))
        }
    };
    let encoder = asset(ENCODER)?;
    let decoder = asset(DECODER)?;
    let joiner = asset(JOINER)?;
    let tokens = asset("tokens.txt")?;
    let bpe = asset("bpe.model")?;
    let processor = SentencePieceProcessor::open(&bpe)
        .map_err(|error| TurnError::CustomWake(format!("read {}: {error}", bpe.display())))?;
    let pieces = processor
        .encode(&phrase.to_ascii_uppercase())
        .map_err(|error| TurnError::CustomWake(format!("encode {phrase:?}: {error}")))?;
    let vocab = std::fs::read_to_string(&tokens)
        .map_err(|error| TurnError::CustomWake(format!("read {}: {error}", tokens.display())))?;
    if pieces.is_empty()
        || pieces.iter().any(|piece| {
            piece.starts_with('<')
                || !vocab
                    .lines()
                    .any(|line| line.split_ascii_whitespace().next() == Some(piece))
        })
    {
        return Err(TurnError::CustomWake(format!(
            "the English wake model cannot encode {phrase:?}"
        )));
    }
    let mut config = KeywordSpotterConfig {
        keywords_buf: Some(format!("{} @{LABEL}\n", pieces.join(" "))),
        ..Default::default()
    };
    config.model_config.num_threads = 1;
    config.model_config.provider = Some("cpu".into());
    config.model_config.transducer.encoder = Some(encoder.to_string_lossy().into_owned());
    config.model_config.transducer.decoder = Some(decoder.to_string_lossy().into_owned());
    config.model_config.transducer.joiner = Some(joiner.to_string_lossy().into_owned());
    config.model_config.tokens = Some(tokens.to_string_lossy().into_owned());
    Ok(config)
}
