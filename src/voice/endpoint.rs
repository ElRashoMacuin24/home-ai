use crate::config::Phase2Config;
use anyhow::{Context, Result};
use home_telemetry::{Stage, TurnTrace};
use home_turn::SmartTurn;
use std::{collections::VecDeque, sync::mpsc};
use tokio::sync::oneshot;

const CAPACITY: usize = 8 * super::input::RATE as usize;
// Run the model during the first pause, while leaving time for low-energy endings.
const MINIMUM_COMMIT_SAMPLES: u64 = 128 * 16;

pub struct Endpoint {
    audio: VecDeque<f32>,
    requests: mpsc::SyncSender<(u64, Vec<f32>)>,
    scores: mpsc::Receiver<(u64, Result<f32, home_turn::TurnError>)>,
    epoch: u64,
    pending: bool,
    score: Option<f32>,
    threshold: f32,
    minimum_samples: u64,
}

impl Endpoint {
    pub async fn open(config: &Phase2Config) -> Result<Self> {
        let (requests, jobs) = mpsc::sync_channel::<(u64, Vec<f32>)>(1);
        let (results, scores) = mpsc::channel();
        let (ready, started) = oneshot::channel();
        let path = config.smart_turn_model.clone();
        std::thread::Builder::new()
            .name("semantic-endpoint".into())
            .spawn(move || {
                let mut model = match SmartTurn::open(&path) {
                    Ok(model) => model,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                if ready.send(Ok(())).is_err() {
                    return;
                }
                while let Ok((epoch, samples)) = jobs.recv() {
                    if results.send((epoch, model.predict(&samples))).is_err() {
                        return;
                    }
                }
            })
            .context("start semantic endpoint worker")?;
        started
            .await
            .context("semantic endpoint worker stopped")??;
        Ok(Self {
            audio: VecDeque::with_capacity(CAPACITY),
            requests,
            scores,
            epoch: 0,
            pending: false,
            score: None,
            threshold: config.semantic_threshold,
            minimum_samples: u64::from(config.pause_min_ms) * 16,
        })
    }

    pub fn reset(&mut self) {
        self.audio.clear();
        self.reset_pause();
    }

    fn reset_pause(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.pending = false;
        self.score = None;
    }

    pub fn push(&mut self, samples: &[f32]) {
        let overflow = (self.audio.len() + samples.len()).saturating_sub(CAPACITY);
        self.audio.drain(..overflow);
        self.audio.extend(samples);
    }

    pub fn evaluate(&mut self, quiet_samples: u64, trace: &TurnTrace) -> bool {
        if quiet_samples == 0 {
            if self.pending || self.score.is_some() {
                self.reset_pause();
            }
            return false;
        }
        while let Ok((epoch, prediction)) = self.scores.try_recv() {
            if epoch == self.epoch {
                match prediction {
                    Ok(score) => {
                        self.score = Some(score);
                        trace.mark(Stage::SemanticDecision);
                    }
                    Err(error) => {
                        tracing::warn!(%error, "semantic turn model failed; using the silence limit")
                    }
                }
            }
        }
        if !self.pending
            && self.score.is_none()
            && quiet_samples >= self.minimum_samples
            && self.audio.len() >= self.minimum_samples as usize
        {
            let snapshot = self.audio.iter().copied().collect();
            if self.requests.try_send((self.epoch, snapshot)).is_ok() {
                self.pending = true;
                trace.mark(Stage::SemanticRequested);
            }
        }
        quiet_samples >= self.minimum_samples.max(MINIMUM_COMMIT_SAMPLES)
            && self.score.is_some_and(|score| score >= self.threshold)
    }

    pub fn score(&self) -> Option<f32> {
        self.score
    }
}
