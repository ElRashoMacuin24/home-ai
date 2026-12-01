use crate::{
    agent_profiles::{validate_voice_reference, Profile, Profiles, VoiceCommand},
    config::{escape_role_tokens, ModelPreset, VoiceConfig},
    project_permissions::Permissions,
    voice_profiles,
};
use anyhow::{ensure, Context, Result};
use home_ai_llm::LlamaCppBackend;
use home_face::DisplayHandle;
use home_tts::{TtsClient, TtsConfig};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};
use tokio::sync::oneshot;

#[derive(Clone)]
pub(super) struct AgentVoiceLoader {
    settings: TtsConfig,
    worker: PathBuf,
}

impl AgentVoiceLoader {
    pub(super) fn new(voice: &VoiceConfig) -> Result<Self> {
        Ok(Self {
            settings: voice.tts.clone(),
            worker: voice_profiles::worker_path(voice)?,
        })
    }

    pub(super) async fn load(&self, path: PathBuf) -> Result<Arc<TtsClient>> {
        let base = self.settings.clone();
        let settings = tokio::task::spawn_blocking(move || {
            let reference = validate_voice_reference(&path)?;
            voice_profiles::with_reference(&base, reference)
        })
        .await??;
        Ok(Arc::new(
            TtsClient::spawn(&self.worker, &settings)
                .await
                .context("The custom voice could not start.")?,
        ))
    }
}

#[derive(Clone)]
pub(super) struct ReplyAgent {
    pub profile: Profile,
    pub model: ModelPreset,
    pub backend: LlamaCppBackend,
    pub tts: Option<Arc<TtsClient>>,
}

impl ReplyAgent {
    pub(super) fn system(&self, base: &str) -> String {
        format!("{base}\nYour public name for this conversation is {}. Follow the communication style in this profile while preserving the assistant's permissions and capabilities. Style: {}", escape_role_tokens(&self.profile.name), escape_role_tokens(&self.profile.personality))
    }
}

#[derive(Default)]
pub(super) struct NamedAgents {
    pub manager: Option<Profile>,
    pub workers: Vec<Profile>,
    pub plan: Option<(Profiles, Permissions)>,
}

pub(super) struct AgentSession {
    profiles: Profiles,
    manager: Option<String>,
    workers: Vec<String>,
    reply: Arc<RwLock<Option<ReplyAgent>>>,
    voice: AgentVoiceLoader,
    base_system: String,
    pub default_name: String,
}

impl AgentSession {
    pub(super) fn new(
        profiles: Profiles,
        default_name: String,
        voice: &VoiceConfig,
        base_prefix: &str,
    ) -> Result<Self> {
        Ok(Self {
            profiles,
            manager: None,
            workers: Vec::new(),
            reply: Arc::default(),
            voice: AgentVoiceLoader::new(voice)?,
            base_system: super::history::system_message(base_prefix)
                .unwrap_or("You are a local home voice assistant.")
                .to_owned(),
            default_name,
        })
    }

    pub(super) fn active_reply(&self) -> Option<ReplyAgent> {
        self.reply.read().expect("agent reply lock").clone()
    }

    pub(super) fn has_reply(&self) -> bool {
        self.reply.read().expect("agent reply lock").is_some()
    }

    pub(super) fn active_tts(&self) -> Option<Arc<TtsClient>> {
        self.reply
            .read()
            .expect("agent reply lock")
            .as_ref()?
            .tts
            .clone()
    }

    pub(super) fn tts_for_reference(&self, reference: &Path) -> Option<Arc<TtsClient>> {
        let active = self.reply.read().expect("agent reply lock");
        let reply = active.as_ref()?;
        if reply.profile.voice_reference.as_deref() == Some(reference) {
            reply.tts.clone()
        } else {
            None
        }
    }

    pub(super) fn system(&self, agent: &ReplyAgent) -> String {
        agent.system(&self.base_system)
    }

    pub(super) fn roster(&self) -> Result<NamedAgents> {
        Ok(NamedAgents {
            manager: self
                .manager
                .as_deref()
                .map(|id| self.find(id))
                .transpose()?,
            workers: self
                .workers
                .iter()
                .map(|id| self.find(id))
                .collect::<Result<_>>()?,
            plan: None,
        })
    }

    pub(super) fn manager_plan(&self, permissions: Permissions) -> Result<NamedAgents> {
        let mut roster = self.roster()?;
        roster.plan = Some((self.profiles.clone(), permissions));
        Ok(roster)
    }

    pub(super) fn find(&self, name: &str) -> Result<Profile> {
        if let Some(profile) = self.profiles.get(name)? {
            return Ok(profile);
        }
        if let Some(index) = spoken_agent_index(name) {
            if let Some(profile) = self.profiles.list()?.into_iter().nth(index) {
                return Ok(profile);
            }
        }
        anyhow::bail!(
            "I couldn't find that custom agent. Say List agents, then use a name or number."
        )
    }

    pub(super) fn select(
        &self,
        name: &str,
        models: &[ModelPreset],
        display: Option<DisplayHandle>,
    ) -> Result<oneshot::Receiver<String>> {
        let profile = self.find(name)?;
        let model = models
            .iter()
            .find(|model| model.id == profile.model_id)
            .cloned()
            .context("This agent's model is no longer configured.")?;
        let backend = LlamaCppBackend::new(&model.endpoint)?;
        let active = self.reply.clone();
        let voice = self.voice.clone();
        let (mut reply, finished) = oneshot::channel();
        tokio::spawn(async move {
            let load = async {
                backend.health().await.with_context(|| {
                    format!(
                        "Start the {} model before using {}.",
                        model.label, profile.name
                    )
                })?;
                if let Some(path) = profile.voice_reference.clone() {
                    voice.load(path).await.map(Some)
                } else {
                    Ok(None)
                }
            };
            let result = tokio::select! {
                biased;
                _ = reply.closed() => return,
                result = load => result,
            };
            let speech = match result {
                Ok(tts) => {
                    let name = profile.name.clone();
                    *active.write().expect("agent reply lock") = Some(ReplyAgent {
                        profile,
                        model,
                        backend,
                        tts,
                    });
                    if let Some(display) = display {
                        display.update(|snapshot| snapshot.assistant = Some(name.to_uppercase()));
                    }
                    format!("{name} is now answering.")
                }
                Err(error) => error.to_string(),
            };
            let _ = reply.send(speech);
        });
        Ok(finished)
    }

    pub(super) fn restore(&self, display: Option<DisplayHandle>) -> String {
        *self.reply.write().expect("agent reply lock") = None;
        if let Some(display) = display {
            display.update(|snapshot| snapshot.assistant = Some(self.default_name.to_uppercase()));
        }
        format!("{} is now answering.", self.default_name)
    }

    pub(super) fn assign(&mut self, command: VoiceCommand<'_>) -> Result<String> {
        Ok(match command {
            VoiceCommand::List => {
                let profiles = self.profiles.list()?;
                if profiles.is_empty() {
                    "Open Agents to create your first custom agent.".into()
                } else {
                    format!(
                        "Your custom agents are {}.",
                        profiles
                            .iter()
                            .enumerate()
                            .map(|(index, profile)| format!(
                                "number {}, {}",
                                index + 1,
                                profile.name
                            ))
                            .collect::<Vec<_>>()
                            .join(". ")
                    )
                }
            }
            VoiceCommand::MakeManager(name) => {
                let profile = self.find(name)?;
                self.workers.retain(|id| id != &profile.id);
                self.manager = Some(profile.id);
                format!("{} will manage the next project.", profile.name)
            }
            VoiceCommand::Add(name) => {
                let profile = self.find(name)?;
                ensure!(
                    self.manager.as_ref() != Some(&profile.id),
                    "{} is already the project manager.",
                    profile.name
                );
                if !self.workers.contains(&profile.id) {
                    self.workers.push(profile.id);
                }
                format!("{} is on the next project's roster.", profile.name)
            }
            VoiceCommand::AddAll => {
                let profiles = self.profiles.list()?;
                self.workers = profiles
                    .into_iter()
                    .map(|profile| profile.id)
                    .filter(|id| self.manager.as_ref() != Some(id))
                    .collect();
                ensure!(
                    !self.workers.is_empty(),
                    "There are no other custom agents to add."
                );
                format!(
                    "The next project will include all {} available custom workers.",
                    self.workers.len()
                )
            }
            VoiceCommand::Remove(name) => {
                let profile = self.find(name)?;
                self.workers.retain(|id| id != &profile.id);
                if self.manager.as_ref() == Some(&profile.id) {
                    self.manager = None;
                }
                format!(
                    "{} was removed from the next project's roster.",
                    profile.name
                )
            }
            VoiceCommand::Clear => {
                self.manager = None;
                self.workers.clear();
                "The next project will use the Swarm menu's roster.".into()
            }
            VoiceCommand::Use(_)
            | VoiceCommand::DefaultAssistant
            | VoiceCommand::ManagerChooses(_) => unreachable!("handled separately"),
        })
    }
}

fn spoken_agent_index(name: &str) -> Option<usize> {
    let lower = name.trim().to_ascii_lowercase();
    let number = lower.strip_prefix("number ").unwrap_or(&lower);
    ["one", "two", "three", "four", "five", "six"]
        .iter()
        .position(|word| *word == number)
        .or_else(|| {
            number
                .parse::<usize>()
                .ok()
                .filter(|n| (1..=6).contains(n))
                .map(|n| n - 1)
        })
}

pub(super) fn asks_identity(text: &str) -> bool {
    [
        "what is your name",
        "what's your name",
        "who are you",
        "which agent is answering",
    ]
    .iter()
    .any(|question| {
        text.trim()
            .trim_end_matches(['.', '?', '!'])
            .eq_ignore_ascii_case(question)
    })
}

#[cfg(test)]
mod tests {
    use super::spoken_agent_index;

    #[test]
    fn recognizes_only_valid_agent_numbers() {
        assert_eq!(spoken_agent_index("number one"), Some(0));
        assert_eq!(spoken_agent_index("6"), Some(5));
        assert_eq!(spoken_agent_index("number seven"), None);
        assert_eq!(spoken_agent_index("0"), None);
        assert_eq!(spoken_agent_index("Cedar"), None);
    }
}
