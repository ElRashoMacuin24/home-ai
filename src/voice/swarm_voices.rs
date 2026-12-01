use super::agents::AgentVoiceLoader;
use crate::config::VoiceConfig;
use anyhow::Result;
use home_tts::TtsClient;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::{
    oneshot::{self, error::TryRecvError},
    Semaphore,
};

// A project can use all six saved profiles, but loading Pocket models at
// once would compete with live recognition and synthesis.
const MAX_PROJECT_VOICES: usize = 6;
const MAX_STARTUPS: usize = 2;

pub(super) enum VoiceState {
    Ready(Arc<TtsClient>),
    Loading,
    Unavailable,
}

enum CachedVoice {
    Ready(Arc<TtsClient>),
    Loading(oneshot::Receiver<Option<Arc<TtsClient>>>),
    Unavailable,
}

impl CachedVoice {
    fn state(&mut self) -> VoiceState {
        if let Self::Loading(result) = self {
            *self = match result.try_recv() {
                Ok(Some(tts)) => Self::Ready(tts),
                Ok(None) | Err(TryRecvError::Closed) => Self::Unavailable,
                Err(TryRecvError::Empty) => return VoiceState::Loading,
            };
        }
        match self {
            Self::Ready(tts) => VoiceState::Ready(tts.clone()),
            Self::Loading(_) => VoiceState::Loading,
            Self::Unavailable => VoiceState::Unavailable,
        }
    }
}

pub(super) struct SwarmVoices {
    loader: AgentVoiceLoader,
    startups: Arc<Semaphore>,
    project_id: Option<u64>,
    voices: HashMap<PathBuf, CachedVoice>,
}

impl SwarmVoices {
    pub(super) fn new(voice: &VoiceConfig) -> Result<Self> {
        Ok(Self {
            loader: AgentVoiceLoader::new(voice)?,
            startups: Arc::new(Semaphore::new(MAX_STARTUPS)),
            project_id: None,
            voices: HashMap::new(),
        })
    }

    /// Dropping pending receivers cancels their background work and releases
    /// completed workers unless playback still holds a reference.
    pub(super) fn retain_project(&mut self, project_id: Option<u64>) {
        if self.project_id != project_id {
            self.voices.clear();
            self.project_id = project_id;
        }
    }

    /// Starts loading on first use and never waits for a worker on the audio loop.
    pub(super) fn voice(&mut self, project_id: u64, reference: &Path) -> VoiceState {
        self.retain_project(Some(project_id));
        if let Some(voice) = self.voices.get_mut(reference) {
            return voice.state();
        }
        if self.voices.len() >= MAX_PROJECT_VOICES {
            return VoiceState::Unavailable;
        }

        let loader = self.loader.clone();
        let startups = self.startups.clone();
        let path = reference.to_path_buf();
        let (mut ready, result) = oneshot::channel();
        tokio::spawn(async move {
            let start = async {
                let _slot = startups
                    .acquire()
                    .await
                    .expect("voice startup semaphore is open");
                loader.load(path).await
            };
            let result = tokio::select! {
                biased;
                _ = ready.closed() => return,
                result = start => result,
            };
            if let Err(error) = &result {
                tracing::warn!(project_id, %error, "custom voice unavailable for project announcements");
            }
            let _ = ready.send(result.ok());
        });
        self.voices
            .insert(reference.to_path_buf(), CachedVoice::Loading(result));
        VoiceState::Loading
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn caches_a_failed_load_until_the_project_changes() {
        let config = serde_json::from_value(serde_json::json!({
            "stt_dir": "stt",
            "stt_threads": 1,
            "vad_model": "vad.onnx",
            "vad_threshold": 0.5,
            "end_silence_ms": 500,
            "max_reply_tokens": 50,
            "output_gain": 1.0,
            "tts": { "model_dir": "tts" },
        }))
        .unwrap();
        let mut voices = SwarmVoices::new(&config).unwrap();
        let invalid = Path::new("a-relative-reference.wav");
        assert!(matches!(voices.voice(2, invalid), VoiceState::Loading));
        tokio::time::timeout(Duration::from_secs(2), async {
            while matches!(voices.voice(2, invalid), VoiceState::Loading) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        assert!(matches!(voices.voice(2, invalid), VoiceState::Unavailable));
        assert!(matches!(voices.voice(3, invalid), VoiceState::Loading));
        voices.retain_project(None);
        assert!(voices.voices.is_empty());
    }
}
