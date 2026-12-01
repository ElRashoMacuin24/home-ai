use crate::{
    agent_profiles::{Profile, Profiles},
    config::ModelPreset,
    swarm,
};
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashSet;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recommendation {
    existing: Vec<String>,
    new_agents: Vec<NewAgent>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn existing(profiles: &Profiles) -> Profile {
        profiles
            .save(Profile {
                id: String::new(),
                name: "Cedar".into(),
                personality: "Direct and concise".into(),
                model_id: "qwen".into(),
                voice_reference: None,
            })
            .unwrap()
    }

    #[test]
    fn new_agent_is_saved_only_after_approval_and_existing_profiles_are_exact() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let profiles = Profiles::open(&directory.path().join("agents.json"), ["qwen"])?;
        let cedar = existing(&profiles);
        let recommendation = || Recommendation {
            existing: vec![cedar.id.clone()],
            new_agents: vec![NewAgent {
                name: "Maple".into(),
                personality: "Patient and practical".into(),
                model_id: "qwen".into(),
            }],
        };
        let draft = AgentPlan::validate(
            profiles.clone(),
            "Manager",
            "Make a lesson",
            vec![cedar.clone()],
            recommendation(),
        )?;
        assert!(draft.preview().contains("Create and assign Maple"));
        assert_eq!(profiles.list()?.len(), 1);
        drop(draft);
        assert_eq!(profiles.list()?.len(), 1);

        let stale = AgentPlan::validate(
            profiles.clone(),
            "Manager",
            "Make a lesson",
            vec![cedar.clone()],
            recommendation(),
        )?;
        let edited = profiles.save(Profile {
            personality: "Use examples".into(),
            ..cedar.clone()
        })?;
        assert!(stale
            .approve()
            .unwrap_err()
            .to_string()
            .contains("changed after review"));
        assert_eq!(profiles.list()?.len(), 1);

        let approved = AgentPlan::validate(
            profiles.clone(),
            "Manager",
            "Make a lesson",
            vec![edited.clone()],
            Recommendation {
                existing: vec![edited.id],
                new_agents: recommendation().new_agents,
            },
        )?
        .approve()?;
        assert_eq!(approved.len(), 2);
        assert_eq!(profiles.get("Maple")?.unwrap().voice_reference, None);
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewAgent {
    name: String,
    personality: String,
    model_id: String,
}

pub(crate) struct AgentPlan {
    profiles: Profiles,
    manager: String,
    goal: String,
    existing: Vec<Profile>,
    create: Option<Profile>,
}

impl AgentPlan {
    pub(crate) async fn recommend(
        profiles: Profiles,
        models: &[ModelPreset],
        manager: &ModelPreset,
        manager_profile: Option<&Profile>,
        goal: &str,
    ) -> Result<Self> {
        let mut available = profiles.list()?;
        if let Some(profile) = manager_profile {
            available.retain(|candidate| candidate.id != profile.id);
        }
        let ids: Vec<_> = models.iter().map(|model| &model.id).collect();
        let mut roster = json!({"type":"string"});
        if !available.is_empty() {
            roster["enum"] = json!(available
                .iter()
                .map(|profile| &profile.id)
                .collect::<Vec<_>>());
        }
        let schema = json!({
            "type":"object", "additionalProperties":false,
            "required":["existing","new_agents"],
            "properties":{
                "existing":{"type":"array","maxItems":available.len(),"items":roster},
                "new_agents":{"type":"array","maxItems":1,"items":{
                    "type":"object","additionalProperties":false,
                    "required":["name","personality","model_id"],
                    "properties":{
                        "name":{"type":"string","maxLength":40},
                        "personality":{"type":"string","maxLength":240},
                        "model_id":{"type":"string","enum":ids}
                    }
                }}
            }
        });
        let input = json!({
            "goal":goal,
            "saved_agents": available.iter().map(|profile| json!({
                "id":profile.id, "name":profile.name, "personality":profile.personality, "model_id":profile.model_id
            })).collect::<Vec<_>>(),
            "allowed_model_ids":ids,
            "default_model":manager.id,
        });
        let proposal = swarm::generate(
            manager,
            "Propose a text-only project roster. Return JSON with existing agent IDs and zero or one new agent. Prefer saved agents that fit the goal. If none fit, propose a new specialist with a short distinct name, communication style, and an allowed model ID. Propose at least one worker. You cannot create agents, change permissions, run commands, or start work. An operator reviews the proposal first.",
            &input.to_string(),
            480,
            Some(schema),
        ).await?;
        let recommendation: Recommendation = serde_json::from_str(&proposal.text)
            .context("The project manager did not return a valid agent proposal.")?;
        Self::validate(
            profiles,
            manager_profile.map_or(&manager.label, |profile| &profile.name),
            goal,
            available,
            recommendation,
        )
    }

    fn validate(
        profiles: Profiles,
        manager: &str,
        goal: &str,
        available: Vec<Profile>,
        recommendation: Recommendation,
    ) -> Result<Self> {
        let size = recommendation.existing.len() + recommendation.new_agents.len();
        ensure!(
            (1..=swarm::MAX_WORKERS).contains(&size) && recommendation.new_agents.len() <= 1,
            "The manager must request one to {} workers and at most one new agent.",
            swarm::MAX_WORKERS
        );
        let mut seen = HashSet::new();
        let existing = recommendation
            .existing
            .into_iter()
            .map(|id| {
                ensure!(
                    seen.insert(id.clone()),
                    "The manager requested the same agent twice."
                );
                available
                    .iter()
                    .find(|profile| profile.id == id)
                    .cloned()
                    .context("The manager requested an unknown agent.")
            })
            .collect::<Result<Vec<_>>>()?;
        let create = recommendation
            .new_agents
            .into_iter()
            .next()
            .map(|agent| Profile {
                id: String::new(),
                name: agent.name,
                personality: agent.personality,
                model_id: agent.model_id,
                voice_reference: None,
            });
        if let Some(profile) = &create {
            profiles.validate_new(profile)?;
        }
        Ok(Self {
            profiles,
            manager: manager.to_owned(),
            goal: goal.to_owned(),
            existing,
            create,
        })
    }

    pub(crate) fn preview(&self) -> String {
        use std::fmt::Write;
        let mut text = format!(
            "Approve the project manager's agent roster\nManager {}\nProject {}\n\n",
            self.manager, self.goal
        );
        for (verb, profile) in self
            .existing
            .iter()
            .map(|profile| ("Assign", profile))
            .chain(
                self.create
                    .iter()
                    .map(|profile| ("Create and assign", profile)),
            )
        {
            let _ = writeln!(
                text,
                "{verb} {}\nModel {}\nPersonality {}\n",
                profile.name, profile.model_id, profile.personality
            );
        }
        text.push_str("Agents work on this project with the existing local model permissions.");
        text
    }

    pub(crate) fn approve(self) -> Result<Vec<Profile>> {
        for profile in &self.existing {
            ensure!(
                self.profiles.get(&profile.id)?.as_ref() == Some(profile),
                "An agent changed after review. Ask the project manager for a new proposal."
            );
        }
        let mut roster = self.existing;
        if let Some(profile) = self.create {
            roster.push(self.profiles.save(profile)?);
        }
        Ok(roster)
    }
}
