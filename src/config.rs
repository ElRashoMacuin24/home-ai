use anyhow::{ensure, Context, Result};
use home_tts::TtsConfig;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::Write,
    path::Path,
    path::PathBuf,
    sync::{Arc, RwLock},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub interaction_log: PathBuf,
    pub llm: LlmConfig,
    pub voice: Option<VoiceConfig>,
    pub phase2: Option<Phase2Config>,
    #[serde(default)]
    pub exploration_store: Option<PathBuf>,
    #[serde(default)]
    assistant_profile: Option<String>,
    #[serde(default)]
    assistant_profiles: Vec<AssistantProfile>,
    #[serde(default)]
    assistant_settings: Option<PathBuf>,
    #[serde(default)]
    pub internet_access: bool,
    #[serde(default = "default_project_permissions_dir")]
    pub project_permissions_dir: PathBuf,
    #[serde(default)]
    assistant_models: Vec<ModelPreset>,
    #[serde(skip)]
    selected_model: Option<String>,
    #[serde(skip)]
    base_prefix: String,
    #[serde(skip)]
    swarm_roster: SharedRoster,
}

fn default_project_permissions_dir() -> PathBuf {
    PathBuf::from(".local")
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SwarmRoster {
    pub manager: String,
    pub workers: Vec<String>,
}

pub(crate) type SharedRoster = Arc<RwLock<Option<SwarmRoster>>>;

pub(crate) struct SettingsUpdate {
    pub name: String,
    pub wake_phrase: String,
    pub prefix: String,
    pub model: ModelPreset,
    pub save: Box<dyn FnOnce() -> Result<()> + Send>,
}

pub(crate) type ApplySettings = Arc<dyn Fn(SettingsUpdate) -> Result<()> + Send + Sync>;
pub(crate) type ApplyInternet = Arc<dyn Fn(bool) -> Result<()> + Send + Sync>;

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AssistantPreferences {
    #[serde(default)]
    names: BTreeMap<String, String>,
    #[serde(default)]
    wake_phrase: Option<String>,
    #[serde(default)]
    model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    swarm: Option<SwarmRoster>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    internet_access: Option<bool>,
}

impl AssistantPreferences {
    fn read(path: &Path) -> Result<Self> {
        match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("parse settings {}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).with_context(|| format!("read settings {}", path.display())),
        }
    }

    fn save(
        path: &Path,
        profile: &AssistantProfile,
        wake_phrase: String,
        model_id: String,
    ) -> Result<()> {
        Self::edit(path, |settings| {
            settings
                .names
                .insert(profile.id.clone(), profile.name.clone());
            settings.wake_phrase = Some(wake_phrase);
            settings.model_id = Some(model_id);
        })
    }

    fn edit(path: &Path, change: impl FnOnce(&mut Self)) -> Result<()> {
        let parent = path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path.with_extension("lock"))?;
        lock.lock()?;
        let mut settings = Self::read(path)?;
        change(&mut settings);
        let mut output = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer_pretty(&mut output, &settings)?;
        output.write_all(b"\n")?;
        output.as_file().sync_all()?;
        output
            .persist(path)
            .with_context(|| format!("save settings {}", path.display()))?;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelFormat {
    #[default]
    ChatMl,
    ServerTemplate,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPreset {
    pub id: String,
    pub label: String,
    pub endpoint: String,
    #[serde(default)]
    pub format: ModelFormat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weights: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<PathBuf>,
}

/// One assistant identity and speaking style, with an optional dedicated voice.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantProfile {
    pub id: String,
    pub name: String,
    pub personality: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tts: Option<TtsConfig>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LlmConfig {
    pub endpoint: String,
    pub model_label: String,
    pub prefix: String,
    pub suffix: String,
    pub stop: Vec<String>,
    pub next_user: Option<String>,
    /// Registry selected by the server launcher for the current process.
    #[serde(default)]
    pub deployment_registry: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoiceConfig {
    pub stt_dir: PathBuf,
    pub stt_threads: usize,
    pub vad_model: PathBuf,
    pub vad_threshold: f32,
    pub end_silence_ms: u32,
    pub max_reply_tokens: u32,
    pub output_gain: f32,
    pub tts: TtsConfig,
    pub tts_worker: Option<PathBuf>,
    #[serde(default)]
    pub cues: home_cues::CueConfig,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Phase2Config {
    pub deep_endpoint: String,
    pub deep_model_label: String,
    #[serde(default)]
    pub deep_format: ModelFormat,
    pub deep_server: Option<PathBuf>,
    pub deep_weights: Option<PathBuf>,
    pub memory_path: PathBuf,
    pub reminders_path: PathBuf,
    pub user: String,
    pub wake_dir: PathBuf,
    pub wake_phrase: String,
    pub awake_seconds: u64,
    pub smart_turn_model: PathBuf,
    pub semantic_threshold: f32,
    pub pause_min_ms: u32,
    pub pause_max_ms: u32,
    #[serde(default = "enabled")]
    pub speculation: bool,
    #[serde(default)]
    pub native_agent: Option<NativeAgentConfig>,
    #[serde(default = "enabled")]
    pub desktop_control: bool,
    #[serde(default)]
    pub desktop_control_users: Vec<String>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeAgentConfig {
    pub database: PathBuf,
    pub task: String,
}

fn enabled() -> bool {
    true
}

impl Config {
    pub async fn verify_deployment(&self) -> Result<()> {
        if let Some(path) = &self.llm.deployment_registry {
            let deployment = home_trainer::Registry::load(path)?.deployment()?;
            let binding = home_evals::evaluate::verify_binding(
                &self.llm.endpoint,
                &deployment.model,
                deployment.adapter.as_deref(),
                deployment.draft.as_deref(),
            )
            .await?;
            ensure!(
                binding.speculation_types == deployment.speculation,
                "running inference uses a different decoding profile from the registered gate"
            );
            if deployment.draft.is_some() {
                ensure!(
                    binding.draft_tokens == Some(deployment.draft_tokens),
                    "running draft width differs from the registered gate"
                );
            }
        }
        Ok(())
    }

    pub fn load_with_profile(path: &Path, profile_override: Option<&str>) -> Result<Self> {
        let json = fs::read(path).with_context(|| format!("read config {}", path.display()))?;
        let mut config: Self = serde_json::from_slice(&json)
            .with_context(|| format!("parse config {}", path.display()))?;
        if let Some(path) = &config.llm.deployment_registry {
            let deployment = home_trainer::Registry::load(path)?.deployment()?;
            config.llm.model_label = deployment.candidate;
            config.llm.prefix = deployment.prefix;
            config.llm.suffix = deployment.suffix;
            config.llm.stop = deployment.stop;
            config.llm.next_user = Some(deployment.next_user);
        }
        ensure!(
            !config.interaction_log.as_os_str().is_empty() && !config.llm.model_label.is_empty(),
            "interaction_log and llm.model_label must be set"
        );
        let preferences = config
            .assistant_settings
            .as_deref()
            .map(AssistantPreferences::read)
            .transpose()?
            .unwrap_or_default();
        if let Some(internet_access) = preferences.internet_access {
            config.internet_access = internet_access;
        }
        if let Some(phase2) = &mut config.phase2 {
            if let Some(wake_phrase) = preferences.wake_phrase.as_ref() {
                phase2.wake_phrase = wake_phrase.clone();
            }
            ensure!(
                phase2.user.len() <= 64
                    && !phase2.user.trim().is_empty()
                    && !phase2.deep_model_label.trim().is_empty()
                    && !phase2.wake_phrase.trim().is_empty()
                    && (5..=600).contains(&phase2.awake_seconds)
                    && (0.05..=0.99).contains(&phase2.semantic_threshold)
                    && (64..=200).contains(&phase2.pause_min_ms)
                    && (phase2.pause_min_ms..=1000).contains(&phase2.pause_max_ms),
                "invalid Phase 2 profile, wake settings, or turn thresholds"
            );
            ensure!(
                phase2.desktop_control_users.len() <= 16
                    && phase2
                        .desktop_control_users
                        .iter()
                        .all(|user| !user.trim().is_empty()
                            && user.len() <= 64
                            && !user.chars().any(char::is_control)),
                "invalid desktop control user list"
            );
        }
        config.select_profile(profile_override, &preferences.names)?;
        config.load_models(preferences.model_id.as_deref())?;
        if let Some(roster) = preferences.swarm {
            config.validate_swarm_roster(&roster)?;
            *config.swarm_roster.write().expect("swarm roster lock") = Some(roster);
        }
        Ok(config)
    }

    pub fn profiles(&self) -> &[AssistantProfile] {
        &self.assistant_profiles
    }

    pub fn active_profile(&self) -> Option<&AssistantProfile> {
        let id = self.assistant_profile.as_deref()?;
        self.assistant_profiles
            .iter()
            .find(|profile| profile.id == id)
    }

    fn load_models(&mut self, selected: Option<&str>) -> Result<()> {
        let mut models = vec![ModelPreset {
            id: "qwen-fast".into(),
            label: self.llm.model_label.clone(),
            endpoint: self.llm.endpoint.clone(),
            format: ModelFormat::ChatMl,
            weights: None,
            server: None,
        }];
        if let Some(phase2) = &self.phase2 {
            ensure!(
                phase2.deep_server.is_some() == phase2.deep_weights.is_some(),
                "phase2.deep_server and phase2.deep_weights must be set together"
            );
            models.push(ModelPreset {
                id: "qwen-deep".into(),
                label: phase2.deep_model_label.clone(),
                endpoint: phase2.deep_endpoint.clone(),
                format: phase2.deep_format,
                weights: phase2.deep_weights.clone(),
                server: phase2.deep_server.clone(),
            });
        }
        ensure!(
            self.assistant_models.len() <= 12,
            "configure at most twelve additional models"
        );
        for model in std::mem::take(&mut self.assistant_models) {
            ensure!(
                !model.id.is_empty()
                    && model.id.len() <= 40
                    && model
                        .id
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                "invalid model ID"
            );
            ensure!(
                !model.label.trim().is_empty()
                    && model.label.len() <= 80
                    && !model.label.chars().any(char::is_control),
                "invalid model name"
            );
            ensure!(
                !models.iter().any(|existing| existing.id == model.id),
                "duplicate model ID {}",
                model.id
            );
            home_ai_llm::LlamaCppBackend::new(&model.endpoint)
                .with_context(|| format!("invalid endpoint for model {}", model.id))?;
            ensure!(
                model.server.is_some() == model.weights.is_some(),
                "model {} must specify both server and weights or neither",
                model.id
            );
            models.push(model);
        }
        self.assistant_models = models;
        if self.phase2.is_some() {
            self.choose_model(selected.unwrap_or("qwen-deep"))?;
        }
        Ok(())
    }

    pub fn models(&self) -> &[ModelPreset] {
        &self.assistant_models
    }

    pub fn active_model(&self) -> Option<&ModelPreset> {
        let id = self.selected_model.as_deref()?;
        self.models().iter().find(|model| model.id == id)
    }

    pub fn choose_model(&mut self, model: &str) -> Result<()> {
        let preset = self
            .models()
            .iter()
            .find(|entry| entry.id == model)
            .cloned()
            .with_context(|| format!("unknown model {model:?}"))?;
        let phase2 = self
            .phase2
            .as_mut()
            .context("choosing a deep reply model requires Phase 2 settings")?;
        phase2.deep_endpoint = preset.endpoint;
        phase2.deep_model_label = preset.label;
        phase2.deep_format = preset.format;
        self.selected_model = Some(preset.id);
        Ok(())
    }

    pub(crate) fn swarm_roster(&self) -> SharedRoster {
        self.swarm_roster.clone()
    }

    pub(crate) fn agent_profiles(&self) -> Result<crate::agent_profiles::Profiles> {
        let defaults = self.project_permissions_dir.join("assistant-settings.json");
        crate::agent_profiles::Profiles::beside_settings(
            self.assistant_settings.as_deref().unwrap_or(&defaults),
            self.models().iter().map(|model| &model.id),
        )
    }

    pub(crate) fn assistant_base_prefix(&self) -> &str {
        &self.base_prefix
    }

    fn validate_swarm_roster(&self, roster: &SwarmRoster) -> Result<()> {
        validate_roster(self.models(), roster)
    }

    pub(crate) fn save_roster_callback(
        &self,
    ) -> impl Fn(SwarmRoster) -> Result<()> + Send + Sync + 'static {
        let models = self.models().to_vec();
        let roster_pref = self.swarm_roster();
        let path = self.assistant_settings.clone();
        move |roster| {
            validate_roster(&models, &roster)?;
            if let Some(path) = &path {
                AssistantPreferences::edit(path, |prefs| prefs.swarm = Some(roster.clone()))?;
            }
            *roster_pref.write().expect("swarm roster lock") = Some(roster);
            Ok(())
        }
    }

    pub fn settings_menu(
        &self,
        apply: Option<ApplySettings>,
        apply_internet: ApplyInternet,
    ) -> Option<home_face::SettingsMenu> {
        let path = self.assistant_settings.clone()?;
        let internet_path = path.clone();
        let profile = self.active_profile()?.clone();
        let listening = self.phase2.as_ref()?;
        let model = self.active_model()?.id.clone();
        let models = self.models().to_vec();
        let wake_dir = listening.wake_dir.clone();
        let current_phrase = listening.wake_phrase.clone();
        let base_prefix = self.base_prefix.clone();
        Some(home_face::SettingsMenu {
            initial: home_face::AssistantSettings {
                name: profile.name.clone(),
                wake_phrase: listening.wake_phrase.clone(),
                model_id: model,
                internet_access: self.internet_access,
            },
            model_choices: models
                .iter()
                .map(|model| home_face::ModelChoice {
                    id: model.id.clone(),
                    label: model.label.clone(),
                })
                .collect(),
            save: Arc::new(move |updated| {
                let mut profile = profile.clone();
                profile.name = updated.name.trim().to_owned();
                profile.validate()?;
                let phrase = updated
                    .wake_phrase
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                if phrase != current_phrase {
                    home_turn::validate_wake_phrase(&wake_dir, &phrase)?;
                }
                let model = models
                    .iter()
                    .find(|model| model.id == updated.model_id)
                    .context("choose a model from the list")?;
                if let (Some(server), Some(weights)) = (&model.server, &model.weights) {
                    ensure!(
                        server.is_file() && weights.is_file(),
                        "{} is not installed. Run Setup-Inkling.ps1 or configure the model paths.",
                        model.label
                    );
                }
                let prefix = profile.apply_to_system_prompt(&base_prefix)?;
                let name = profile.name.clone();
                let path = path.clone();
                let persisted_phrase = phrase.clone();
                let save: Box<dyn FnOnce() -> Result<()> + Send> = Box::new(move || {
                    AssistantPreferences::save(&path, &profile, persisted_phrase, updated.model_id)
                });
                if let Some(apply) = &apply {
                    apply(SettingsUpdate {
                        name,
                        wake_phrase: phrase,
                        prefix,
                        model: model.clone(),
                        save,
                    })
                } else {
                    save()
                }
            }),
            set_internet_access: Arc::new(move |enabled| {
                let persist = |enabled| {
                    AssistantPreferences::edit(&internet_path, |prefs| {
                        prefs.internet_access = Some(enabled);
                    })
                };
                if !enabled {
                    apply_internet(false)?;
                    return persist(false)
                        .context("Internet access is off. Could not save the setting");
                }
                persist(true)?;
                if let Err(error) = apply_internet(true) {
                    let disable = apply_internet(false);
                    let rollback = persist(false);
                    disable.context("Could not turn Internet access off after an error")?;
                    rollback.context("Internet access is off. Could not save the setting")?;
                    return Err(error);
                }
                Ok(())
            }),
        })
    }

    fn select_profile(
        &mut self,
        profile_override: Option<&str>,
        names: &BTreeMap<String, String>,
    ) -> Result<()> {
        self.base_prefix.clone_from(&self.llm.prefix);
        let mut profiles = [
            (
                "home",
                "Home AI",
                "Stay composed, observant, and practical. Lead with the useful answer. Use understated wit sparingly.",
            ),
            (
                "mira",
                "Mira",
                "Be warm, curious, and patient. Guide one step at a time. Use a small example when it clarifies the answer.",
            ),
            (
                "atlas",
                "Atlas",
                "Speak directly and precisely. Give the result first and the minimum explanation needed to act. Keep greetings brief.",
            ),
        ]
        .into_iter()
        .map(|(id, name, personality)| AssistantProfile {
            id: id.into(),
            name: name.into(),
            personality: personality.into(),
            tts: None,
        })
        .collect::<Vec<_>>();

        let mut ids = HashSet::new();
        for profile in std::mem::take(&mut self.assistant_profiles) {
            profile.validate()?;
            ensure!(
                ids.insert(profile.id.clone()),
                "duplicate assistant profile {}",
                profile.id
            );
            if let Some(builtin) = profiles.iter_mut().find(|entry| entry.id == profile.id) {
                *builtin = profile;
            } else {
                profiles.push(profile);
            }
        }
        for profile in &mut profiles {
            if let Some(name) = names.get(&profile.id) {
                profile.name.clone_from(name);
                profile.validate()?;
            }
        }
        self.assistant_profiles = profiles;
        if let Some(id) = profile_override {
            self.assistant_profile = Some(id.to_owned());
        }
        if let Some(id) = &self.assistant_profile {
            let profile = self
                .active_profile()
                .with_context(|| format!("unknown assistant profile {id:?}"))?;
            let prefix = profile.apply_to_system_prompt(&self.llm.prefix)?;
            let voice_override = profile.tts.clone();
            self.llm.prefix = prefix;
            if let (Some(voice), Some(tts)) = (&mut self.voice, voice_override) {
                voice.tts = tts;
            }
        }
        Ok(())
    }

    pub fn voice(&self) -> Result<&VoiceConfig> {
        let voice = self
            .voice
            .as_ref()
            .context("voice configuration is missing")?;
        ensure!(
            self.llm
                .next_user
                .as_ref()
                .is_some_and(|text| !text.is_empty()),
            "llm.next_user must be configured for voice conversation history"
        );
        ensure!(
            (1..=16).contains(&voice.stt_threads)
                && (0.05..=0.95).contains(&voice.vad_threshold)
                && (60..=1000).contains(&voice.end_silence_ms)
                && (1..=512).contains(&voice.max_reply_tokens)
                && (0.02..=1.0).contains(&voice.output_gain),
            "invalid voice threads, VAD threshold, endpoint silence, reply budget or gain"
        );
        Ok(voice)
    }
}

fn validate_roster(models: &[ModelPreset], roster: &SwarmRoster) -> Result<()> {
    ensure!(
        (1..=2).contains(&roster.workers.len()),
        "Choose one or two voice swarm specialists."
    );
    for id in std::iter::once(&roster.manager).chain(&roster.workers) {
        ensure!(
            models.iter().any(|model| &model.id == id),
            "Unknown swarm model {id}."
        );
    }
    Ok(())
}

impl AssistantProfile {
    fn validate(&self) -> Result<()> {
        ensure!(
            (1..=32).contains(&self.id.len())
                && self.id.as_bytes()[0].is_ascii_lowercase()
                && self.id.bytes().all(|byte| {
                    byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
                }),
            "assistant profile ID must start with a lowercase letter and contain only lowercase letters, digits, or hyphens"
        );
        ensure!(
            (1..=64).contains(&self.name.trim().len()) && !self.name.chars().any(char::is_control),
            "assistant profile {} requires a short, single-line name",
            self.id
        );
        ensure!(
            (1..=1024).contains(&self.personality.trim().len())
                && !self
                    .personality
                    .chars()
                    .any(|c| c != '\n' && c != '\t' && c.is_control()),
            "assistant profile {} requires a concise personality description",
            self.id
        );
        ensure!(
            !["<|", "<think>", "</think>", "<s>", "</s>"]
                .iter()
                .any(|&marker| { self.name.contains(marker) || self.personality.contains(marker) }),
            "assistant profile {} cannot contain model control tokens",
            self.id
        );
        Ok(())
    }

    fn apply_to_system_prompt(&self, prefix: &str) -> Result<String> {
        const SYSTEM: &str = "<|im_start|>system\n";
        const END: &str = "<|im_end|>";
        let (body, rest) = prefix
            .strip_prefix(SYSTEM)
            .and_then(|body| body.split_once(END))
            .context(
                "assistant profiles require a ChatML system message at the start of llm.prefix",
            )?;
        ensure!(
            !body.contains("<|"),
            "llm.prefix has an invalid ChatML system message"
        );
        Ok(format!(
            "{SYSTEM}{body}\nYour assistant name is {}. {}{END}{rest}",
            self.name.trim(),
            self.personality.trim()
        ))
    }
}

impl LlmConfig {
    pub fn render_prompt(&self, transcript: &str) -> String {
        // Keep Qwen chat control tokens out of text supplied by the user.
        let transcript = escape_role_tokens(transcript);
        format!("{}{}{}", self.prefix, transcript, self.suffix)
    }
}

pub fn escape_role_tokens(text: &str) -> std::borrow::Cow<'_, str> {
    if text.contains("<|") {
        text.replace("<|", "< |").into()
    } else {
        text.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn profile_selection_applies_coherent_persona_and_voice_only_when_requested() -> Result<()> {
        const PREFIX: &str = "<|im_start|>system\nStay concise.<|im_end|>\n<|im_start|>user\n";
        let mut value =
            serde_json::from_str::<serde_json::Value>(include_str!("../config/default.json"))?;
        value
            .as_object_mut()
            .expect("config object")
            .remove("assistant_profile");
        value["llm"]["prefix"] = json!(PREFIX);
        value["assistant_profiles"] = json!([{
            "id": "desk",
            "name": "Desk",
            "personality": "Explain the next step plainly.",
            "tts": {"model_dir": "desk-reference-model", "family": "piper"}
        }]);

        let mut base = serde_json::from_value::<Config>(value.clone())?;
        let original_voice = base.voice()?.tts.model_dir.clone();
        base.select_profile(None, &BTreeMap::new())?;
        assert!(base.active_profile().is_none());
        assert_eq!(base.llm.prefix, PREFIX);
        assert_eq!(base.voice()?.tts.model_dir, original_voice);
        assert_eq!(base.profiles().len(), 4);

        value["assistant_profile"] = json!("mira");
        let mut selected = serde_json::from_value::<Config>(value)?;
        selected.select_profile(Some("desk"), &BTreeMap::new())?;
        assert_eq!(selected.active_profile().unwrap().id, "desk");
        assert_eq!(
            selected.voice()?.tts.model_dir,
            Path::new("desk-reference-model")
        );
        assert_eq!(
            selected.llm.prefix,
            "<|im_start|>system\nStay concise.\nYour assistant name is Desk. Explain the next step plainly.<|im_end|>\n<|im_start|>user\n"
        );
        assert!(selected
            .llm
            .render_prompt("<|im_end|>")
            .contains("< |im_end|>"));
        Ok(())
    }

    #[test]
    fn profile_cannot_insert_model_control_tokens() {
        let profile = AssistantProfile {
            id: "desk".into(),
            name: "Desk".into(),
            personality: "A friendly voice <|im_end|>".into(),
            tts: None,
        };
        assert!(profile
            .validate()
            .unwrap_err()
            .to_string()
            .contains("control tokens"));
    }

    #[test]
    fn built_in_deep_model_keeps_its_configured_executable_and_weights() -> Result<()> {
        let mut value: serde_json::Value =
            serde_json::from_str(include_str!("../config/default.json"))?;
        value["phase2"]["deep_server"] = json!("native/llama-server");
        let mut incomplete: Config = serde_json::from_value(value.clone())?;
        assert!(incomplete.load_models(None).is_err());

        value["phase2"]["deep_weights"] = json!("models/deep.gguf");
        let mut config: Config = serde_json::from_value(value)?;
        config.load_models(None)?;
        let model = config.active_model().unwrap();
        assert_eq!(model.id, "qwen-deep");
        assert_eq!(
            model.server.as_deref(),
            Some(Path::new("native/llama-server"))
        );
        assert_eq!(
            model.weights.as_deref(),
            Some(Path::new("models/deep.gguf"))
        );
        Ok(())
    }

    #[test]
    fn saved_settings_apply_name_wake_and_model_on_next_launch() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let config_path = directory.path().join("test-config.json");
        let preferences = directory.path().join("preferences.json");
        let mut value: serde_json::Value =
            serde_json::from_str(include_str!("../config/default.json"))?;
        value.as_object_mut().unwrap().remove("internet_access");
        value["assistant_settings"] = json!(preferences);
        value["phase2"]["wake_dir"] = json!(directory.path().join("uninstalled-wake-model"));
        fs::write(&config_path, serde_json::to_vec(&value)?)?;
        fs::write(&preferences, br#"{}"#)?;

        let config = Config::load_with_profile(&config_path, Some("mira"))?;
        assert!(!config.internet_access);
        let internet = Arc::new(std::sync::Mutex::new(Vec::new()));
        let received = internet.clone();
        let menu = config
            .settings_menu(
                None,
                Arc::new(move |enabled| {
                    received.lock().unwrap().push(enabled);
                    Ok(())
                }),
            )
            .expect("configured profile and menu");
        assert_eq!(menu.model_choices.len(), 3);
        assert!(!menu.initial.internet_access);
        (menu.set_internet_access)(true)?;
        // Normalizing the unchanged phrase should allow other settings to be saved
        // even when the wake model has yet to be installed.
        (menu.save)(home_face::AssistantSettings {
            name: "Mira Desk".into(),
            wake_phrase: " Hello  Home ".into(),
            model_id: "qwen-fast".into(),
            internet_access: false,
        })?;
        let restarted = Config::load_with_profile(&config_path, Some("mira"))?;
        assert_eq!(restarted.active_profile().unwrap().name, "Mira Desk");
        assert_eq!(restarted.phase2.as_ref().unwrap().wake_phrase, "Hello Home");
        assert_eq!(restarted.active_model().unwrap().id, "qwen-fast");
        assert!(restarted.internet_access);
        (menu.set_internet_access)(false)?;
        let saved = AssistantPreferences::read(&preferences)?;
        assert_eq!(saved.internet_access, Some(false));
        assert_eq!(saved.names["mira"], "Mira Desk");
        assert_eq!(saved.model_id.as_deref(), Some("qwen-fast"));
        assert_eq!(saved.wake_phrase.as_deref(), Some("Hello Home"));
        assert_eq!(*internet.lock().unwrap(), [true, false]);
        assert_eq!(
            restarted.phase2.as_ref().unwrap().deep_endpoint,
            restarted.llm.endpoint
        );
        let mut other = Config::load_with_profile(&config_path, Some("atlas"))?;
        assert_eq!(other.active_profile().unwrap().name, "Atlas");
        other.choose_model("inkling")?;
        assert_eq!(
            other.phase2.as_ref().unwrap().deep_format,
            ModelFormat::ServerTemplate
        );
        assert!(other.choose_model("unknown").is_err());
        assert_eq!(other.active_model().unwrap().id, "inkling");
        Ok(())
    }
}
