//! Evidence-linked task and asset graphs. Call database operations from a worker.
//! The planner may create bounded intents. Completion and lesson proposals remain
//! tied to the observations actually returned by tools or local evaluators.

use anyhow::{bail, ensure, Context, Result};
use home_telemetry::{InteractionRecord, TurnStatus};
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

pub mod agent;
pub mod browser;
pub mod computer;
pub mod desktop;
pub mod diagnostic_proxy;
pub mod lab;
pub mod machine;
pub mod security;

const TASKS: TableDefinition<&str, &[u8]> = TableDefinition::new("exploration_tasks_v1");
const ASSETS: TableDefinition<&str, &[u8]> = TableDefinition::new("exploration_assets_v1");
const LESSONS: TableDefinition<&str, &[u8]> = TableDefinition::new("exploration_lessons_v1");
const MAX_INTENTS: usize = 64;
const MAX_EVIDENCE: usize = 256;
const MAX_TEXT: usize = 8192;
const MAX_ARTIFACT_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone)]
pub struct Store(Arc<Database>, Arc<PathBuf>);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Budget {
    pub tokens: u64,
    pub turns: u32,
    pub workers: u16,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            tokens: 8192,
            turns: 24,
            workers: 2,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskSpec {
    pub user: String,
    pub goal: String,
    pub budget: Budget,
    #[serde(default)]
    pub assets: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IntentSpec {
    pub instruction: String,
    pub kind: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub assets: Vec<String>,
    pub token_limit: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Running,
    Completed,
    Exhausted,
    Failed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum IntentState {
    Pending,
    Claimed { lease: String, expires_unix_ms: u64 },
    Completed,
    Failed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Intent {
    pub id: String,
    pub spec: IntentSpec,
    pub state: IntentState,
    pub attempts: u32,
    pub tokens: u64,
    pub evidence: Vec<String>,
    pub summary: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Evidence {
    pub id: String,
    pub kind: String,
    pub sha256: String,
    pub observed_unix_ms: u64,
    pub data: Value,
    pub artifact_path: Option<PathBuf>,
}

impl Evidence {
    /// A tool response is hashed from its exact serialized JSON data.
    pub fn observation(kind: &str, data: Value) -> Result<Self> {
        short(kind, "evidence kind", 64)?;
        let encoded = serde_json::to_vec(&data)?;
        ensure!(
            encoded.len() <= MAX_TEXT * 8,
            "evidence data exceeds 64 KiB"
        );
        Ok(Self {
            id: Uuid::new_v4().to_string(),
            kind: kind.into(),
            sha256: hash(&encoded),
            observed_unix_ms: now_ms(),
            data,
            artifact_path: None,
        })
    }

    /// The hash binds a small local report to the observations used by a task.
    pub fn artifact(kind: &str, path: &Path) -> Result<Self> {
        let path = path
            .canonicalize()
            .with_context(|| format!("open evidence {}", path.display()))?;
        let mut file = File::open(&path)?;
        let size = file.metadata()?.len();
        ensure!(
            size <= MAX_ARTIFACT_BYTES,
            "evidence artifact exceeds 64 MiB"
        );
        let mut digest = Sha256::new();
        let read = std::io::copy(
            &mut file.by_ref().take(MAX_ARTIFACT_BYTES + 1),
            &mut DigestWriter(&mut digest),
        )?;
        ensure!(read == size, "evidence artifact changed while reading");
        let mut evidence = Self::observation(kind, json!({"path":path,"size":size}))?;
        evidence.sha256 = format!("{:x}", digest.finalize());
        evidence.artifact_path = Some(path);
        Ok(evidence)
    }
}

struct DigestWriter<'a>(&'a mut Sha256);
impl std::io::Write for DigestWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Asset {
    pub id: String,
    pub user: String,
    pub kind: String,
    pub key: String,
    pub data: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Edge {
    pub from: String,
    pub relation: String,
    pub to: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Task {
    pub schema_version: u16,
    pub id: String,
    pub spec: TaskSpec,
    pub status: TaskStatus,
    pub intents: Vec<Intent>,
    pub evidence: Vec<Evidence>,
    pub edges: Vec<Edge>,
    pub spent_tokens: u64,
    pub spent_turns: u32,
    pub created_unix_ms: u64,
    pub updated_unix_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Claim {
    pub task: String,
    pub user: String,
    pub intent: String,
    pub lease: String,
    pub expires_unix_ms: u64,
    pub spec: IntentSpec,
}

#[derive(Clone, Debug)]
pub struct Outcome {
    pub success: bool,
    pub summary: String,
    pub tokens: u32,
    pub evidence: Vec<Evidence>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Lesson {
    pub id: String,
    pub user: String,
    pub task: String,
    pub cue: String,
    pub action: String,
    pub evidence: Vec<String>,
    pub status: String,
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent().filter(|path| !path.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let db = Database::create(path)?;
        let write = db.begin_write()?;
        write.open_table(TASKS)?;
        write.open_table(ASSETS)?;
        write.open_table(LESSONS)?;
        write.commit()?;
        Ok(Self(Arc::new(db), Arc::new(path.canonicalize()?)))
    }

    /// Stable location for adjacent atomic agent state and control files.
    pub fn path(&self) -> &Path {
        &self.1
    }

    pub fn asset(&self, user: &str, kind: &str, key: &str, data: Value) -> Result<Asset> {
        owner(user)?;
        short(kind, "asset kind", 64)?;
        short(key, "asset key", 256)?;
        let identity = format!("{user}\0{kind}\0{key}");
        let id = hash(identity.as_bytes());
        let asset = Asset {
            id: id.clone(),
            user: user.into(),
            kind: kind.into(),
            key: key.into(),
            data,
        };
        let bytes = serde_json::to_vec(&asset)?;
        ensure!(bytes.len() <= MAX_TEXT, "asset exceeds 8 KiB");
        let write = self.0.begin_write()?;
        write
            .open_table(ASSETS)?
            .insert(id.as_str(), bytes.as_slice())?;
        write.commit()?;
        Ok(asset)
    }

    pub fn assets(&self, user: &str) -> Result<Vec<Asset>> {
        owner(user)?;
        let read = self.0.begin_read()?;
        read.open_table(ASSETS)?
            .iter()?
            .filter_map(|row| match row {
                Ok((_, value)) => match serde_json::from_slice::<Asset>(value.value()) {
                    Ok(asset) if asset.user == user => Some(Ok(asset)),
                    Ok(_) => None,
                    Err(error) => Some(Err(error.into())),
                },
                Err(error) => Some(Err(error.into())),
            })
            .collect()
    }

    pub fn create(&self, spec: TaskSpec) -> Result<Task> {
        owner(&spec.user)?;
        short(&spec.goal, "task goal", MAX_TEXT)?;
        ensure!(
            spec.budget.tokens > 0
                && spec.budget.turns > 0
                && (1..=8).contains(&spec.budget.workers),
            "invalid task budget"
        );
        self.check_assets(&spec.user, &spec.assets)?;
        let at = now_ms();
        let task = Task {
            schema_version: 1,
            id: Uuid::new_v4().to_string(),
            spec,
            status: TaskStatus::Running,
            intents: Vec::new(),
            evidence: Vec::new(),
            edges: Vec::new(),
            spent_tokens: 0,
            spent_turns: 0,
            created_unix_ms: at,
            updated_unix_ms: at,
        };
        let write = self.0.begin_write()?;
        save(&write, &task)?;
        write.commit()?;
        Ok(task)
    }

    pub fn add_intent(&self, user: &str, task_id: &str, spec: IntentSpec) -> Result<Intent> {
        short(&spec.instruction, "intent instruction", MAX_TEXT)?;
        short(&spec.kind, "intent kind", 64)?;
        ensure!(spec.token_limit > 0, "intent token limit is zero");
        self.check_assets(user, &spec.assets)?;
        self.update(user, task_id, |task| {
            ensure!(
                matches!(task.status, TaskStatus::Running),
                "task is terminal"
            );
            ensure!(
                task.intents.len() < MAX_INTENTS,
                "task intent limit reached"
            );
            ensure!(
                spec.depends_on
                    .iter()
                    .all(|id| task.intents.iter().any(|intent| &intent.id == id)),
                "unknown intent dependency"
            );
            let intent = Intent {
                id: Uuid::new_v4().to_string(),
                spec,
                state: IntentState::Pending,
                attempts: 0,
                tokens: 0,
                evidence: Vec::new(),
                summary: None,
            };
            task.edges.push(Edge {
                from: task.id.clone(),
                relation: "spawns".into(),
                to: intent.id.clone(),
            });
            for dependency in &intent.spec.depends_on {
                task.edges.push(Edge {
                    from: dependency.clone(),
                    relation: "prerequisite_for".into(),
                    to: intent.id.clone(),
                });
            }
            for asset in &intent.spec.assets {
                task.edges.push(Edge {
                    from: intent.id.clone(),
                    relation: "anchors".into(),
                    to: asset.clone(),
                });
            }
            task.intents.push(intent.clone());
            Ok(intent)
        })
    }

    /// Atomically claims one ready intent, reserving its token cap and a turn.
    /// Expired claims can be retried and retain their charged attempt budget.
    pub fn claim_ready(
        &self,
        user: &str,
        task_id: &str,
        at: u64,
        lease_ms: u64,
    ) -> Result<Option<Claim>> {
        ensure!(
            (100..=3_600_000).contains(&lease_ms),
            "invalid worker lease duration"
        );
        self.update(user, task_id, |task| {
            if !matches!(task.status, TaskStatus::Running) { return Ok(None); }
            for intent in &mut task.intents {
                if matches!(&intent.state, IntentState::Claimed { expires_unix_ms, .. } if *expires_unix_ms <= at) {
                    intent.state = IntentState::Pending;
                }
            }
            let active = task.intents.iter().filter(|intent| matches!(intent.state, IntentState::Claimed { .. })).count();
            if active >= usize::from(task.spec.budget.workers) { return Ok(None); }
            let ready = task.intents.iter().position(|intent| matches!(intent.state, IntentState::Pending) && intent.spec.depends_on.iter().all(|id| task.intents.iter().any(|dependency| &dependency.id == id && matches!(dependency.state, IntentState::Completed))));
            let Some(index) = ready else { return Ok(None); };
            let intent = &mut task.intents[index];
            if task.spent_turns >= task.spec.budget.turns || task.spent_tokens.saturating_add(u64::from(intent.spec.token_limit)) > task.spec.budget.tokens {
                if active == 0 { task.status = TaskStatus::Exhausted; }
                return Ok(None);
            }
            let expires_unix_ms = at.checked_add(lease_ms).context("worker lease overflow")?;
            let lease = Uuid::new_v4().to_string();
            intent.state = IntentState::Claimed { lease:lease.clone(), expires_unix_ms };
            intent.attempts += 1;
            task.spent_turns += 1;
            task.spent_tokens += u64::from(intent.spec.token_limit);
            Ok(Some(Claim { task:task.id.clone(), user:user.into(), intent:intent.id.clone(), lease, expires_unix_ms, spec:intent.spec.clone() }))
        })
    }

    pub fn complete(&self, claim: &Claim, outcome: Outcome, at: u64) -> Result<()> {
        short(&outcome.summary, "outcome summary", MAX_TEXT)?;
        ensure!(
            !outcome.success || !outcome.evidence.is_empty(),
            "successful outcomes require evidence"
        );
        let ids: HashSet<_> = outcome
            .evidence
            .iter()
            .map(|evidence| &evidence.id)
            .collect();
        ensure!(ids.len() == outcome.evidence.len(), "duplicate evidence id");
        self.update(&claim.user, &claim.task, |task| {
            let intent = task.intents.iter_mut().find(|intent| intent.id == claim.intent).context("unknown intent")?;
            ensure!(matches!(&intent.state, IntentState::Claimed { lease, expires_unix_ms } if lease == &claim.lease && *expires_unix_ms == claim.expires_unix_ms && *expires_unix_ms > at), "worker lease is stale");
            ensure!(outcome.tokens <= intent.spec.token_limit, "worker exceeded token reservation");
            ensure!(task.evidence.len() + outcome.evidence.len() <= MAX_EVIDENCE, "task evidence limit reached");
            for evidence in &outcome.evidence {
                validate_evidence(evidence)?;
                ensure!(!task.evidence.iter().any(|old| old.id == evidence.id), "duplicate evidence id");
                task.edges.push(Edge { from:intent.id.clone(), relation:if outcome.success { "proves" } else { "yields" }.into(), to:evidence.id.clone() });
                intent.evidence.push(evidence.id.clone());
            }
            task.evidence.extend(outcome.evidence);
            task.spent_tokens -= u64::from(intent.spec.token_limit - outcome.tokens);
            intent.tokens += u64::from(outcome.tokens);
            intent.state = if outcome.success { IntentState::Completed } else { IntentState::Failed };
            intent.summary = Some(outcome.summary);
            Ok(())
        })
    }

    pub fn finish(&self, user: &str, task_id: &str) -> Result<Task> {
        self.update(user, task_id, |task| {
            ensure!(
                task.intents.iter().all(|intent| matches!(
                    intent.state,
                    IntentState::Completed | IntentState::Failed
                )),
                "task has unfinished intents"
            );
            ensure!(!task.intents.is_empty(), "task has no intents");
            task.status = if task
                .intents
                .iter()
                .all(|intent| matches!(intent.state, IntentState::Completed))
            {
                TaskStatus::Completed
            } else {
                TaskStatus::Failed
            };
            Ok(task.clone())
        })
    }

    pub fn snapshot(&self, user: &str, task_id: &str) -> Result<Task> {
        let read = self.0.begin_read()?;
        let table = read.open_table(TASKS)?;
        let bytes = table.get(task_id)?.context("unknown task")?;
        let task: Task = serde_json::from_slice(bytes.value())?;
        ensure!(task.spec.user == user, "task belongs to another user");
        Ok(task)
    }

    pub fn tasks(&self, user: &str) -> Result<Vec<Task>> {
        owner(user)?;
        let read = self.0.begin_read()?;
        read.open_table(TASKS)?
            .iter()?
            .filter_map(|row| match row {
                Ok((_, value)) => match serde_json::from_slice::<Task>(value.value()) {
                    Ok(task) if task.spec.user == user => Some(Ok(task)),
                    Ok(_) => None,
                    Err(error) => Some(Err(error.into())),
                },
                Err(error) => Some(Err(error.into())),
            })
            .collect()
    }

    pub fn propose_lesson(
        &self,
        user: &str,
        task_id: &str,
        cue: &str,
        action: &str,
        evidence: Vec<String>,
    ) -> Result<Lesson> {
        short(cue, "lesson cue", 512)?;
        short(action, "lesson action", 2048)?;
        let task = self.snapshot(user, task_id)?;
        ensure!(
            matches!(task.status, TaskStatus::Completed),
            "lessons require a completed task"
        );
        ensure!(
            !evidence.is_empty()
                && evidence
                    .iter()
                    .all(|id| task.evidence.iter().any(|item| &item.id == id)),
            "lesson evidence does not belong to task"
        );
        let lesson = Lesson {
            id: Uuid::new_v4().to_string(),
            user: user.into(),
            task: task_id.into(),
            cue: cue.into(),
            action: action.into(),
            evidence,
            status: "candidate".into(),
        };
        let bytes = serde_json::to_vec(&lesson)?;
        let write = self.0.begin_write()?;
        write
            .open_table(LESSONS)?
            .insert(lesson.id.as_str(), bytes.as_slice())?;
        write.commit()?;
        Ok(lesson)
    }

    /// Shadow lessons are returned as data for inspection and held-out probes.
    pub fn shadow_lessons(&self, user: &str, query: &str, limit: usize) -> Result<Vec<Lesson>> {
        owner(user)?;
        ensure!(limit <= 16, "lesson query limit exceeds 16");
        if limit == 0 {
            return Ok(Vec::new());
        }
        let words: Vec<_> = query
            .split_whitespace()
            .filter(|word| word.len() > 3)
            .map(str::to_lowercase)
            .collect();
        let read = self.0.begin_read()?;
        let table = read.open_table(LESSONS)?;
        let mut found = Vec::new();
        for row in table.iter()? {
            let (_, bytes) = row?;
            let lesson: Lesson = serde_json::from_slice(bytes.value())?;
            if lesson.user == user
                && words
                    .iter()
                    .any(|word| lesson.cue.to_lowercase().contains(word))
            {
                found.push(lesson);
            }
            if found.len() >= limit {
                break;
            }
        }
        Ok(found)
    }

    /// Import one actual turn into a repeatable graph with user-scoped anchors.
    /// The stable task ID makes replay idempotent.
    pub fn record_turn(&self, record: &InteractionRecord) -> Result<String> {
        let user = record
            .context
            .get("user")
            .and_then(Value::as_str)
            .unwrap_or("local");
        owner(user)?;
        let id = format!("turn-{}", record.turn_id);
        if let Ok(existing) = self.snapshot(user, &id) {
            let original = existing
                .evidence
                .iter()
                .find(|item| item.kind == "interaction")
                .context("turn evidence is missing")?;
            ensure!(
                original.sha256 == hash(&serde_json::to_vec(record)?),
                "turn ID was replayed with different evidence"
            );
            return Ok(id);
        }
        let mut anchors = Vec::new();
        if let Some(room) = &record.room_id {
            anchors.push(
                self.asset(user, "room", room.as_str(), json!({"room_id":room}))?
                    .id,
            );
        }
        if let Some(model) = record.context.get("model").and_then(Value::as_str) {
            anchors.push(self.asset(user, "model", model, json!({"model":model}))?.id);
        }
        let mut evidence = vec![Evidence::observation(
            "interaction",
            serde_json::to_value(record)?,
        )?];
        let mut intents = Vec::new();
        let mut edges = Vec::new();
        for (index, tool) in record.tool_calls.iter().enumerate() {
            let asset = self.asset(user, "tool", &tool.name, json!({"name":tool.name}))?;
            let observation = Evidence::observation(
                "tool_result",
                json!({"turn_id":record.turn_id,"name":tool.name,"arguments":tool.arguments,"result":tool.result,"error":tool.error}),
            )?;
            let node = format!("{id}-tool-{index}");
            edges.push(Edge {
                from: id.clone(),
                relation: "spawns".into(),
                to: node.clone(),
            });
            edges.push(Edge {
                from: node.clone(),
                relation: "anchors".into(),
                to: asset.id.clone(),
            });
            edges.push(Edge {
                from: node.clone(),
                relation: "yields".into(),
                to: observation.id.clone(),
            });
            intents.push(Intent {
                id: node,
                spec: IntentSpec {
                    instruction: tool.name.clone(),
                    kind: "recorded_tool".into(),
                    depends_on: Vec::new(),
                    assets: vec![asset.id],
                    token_limit: 1,
                },
                state: if tool.error.is_none() && tool.result.is_some() {
                    IntentState::Completed
                } else {
                    IntentState::Failed
                },
                attempts: 1,
                tokens: 0,
                evidence: vec![observation.id.clone()],
                summary: tool.error.clone(),
            });
            evidence.push(observation);
        }
        let node = format!("{id}-reply");
        edges.push(Edge {
            from: id.clone(),
            relation: "spawns".into(),
            to: node.clone(),
        });
        edges.push(Edge {
            from: node.clone(),
            relation: "yields".into(),
            to: evidence[0].id.clone(),
        });
        intents.push(Intent {
            id: node,
            spec: IntentSpec {
                instruction: record.transcript.clone(),
                kind: "recorded_reply".into(),
                depends_on: Vec::new(),
                assets: anchors.clone(),
                token_limit: 1,
            },
            state: if record.status == TurnStatus::Completed {
                IntentState::Completed
            } else {
                IntentState::Failed
            },
            attempts: 1,
            tokens: 0,
            evidence: vec![evidence[0].id.clone()],
            summary: record.spoken_response.clone(),
        });
        let success = record.status == TurnStatus::Completed
            && record.error.is_none()
            && intents
                .iter()
                .all(|intent| matches!(intent.state, IntentState::Completed));
        let task = Task {
            schema_version: 1,
            id: id.clone(),
            spec: TaskSpec {
                user: user.into(),
                goal: record.transcript.clone(),
                budget: Budget::default(),
                assets: anchors,
            },
            status: if success {
                TaskStatus::Completed
            } else {
                TaskStatus::Failed
            },
            intents,
            evidence,
            edges,
            spent_tokens: 0,
            spent_turns: 1,
            created_unix_ms: record.unix_time_ms,
            updated_unix_ms: record.unix_time_ms,
        };
        let write = self.0.begin_write()?;
        if write.open_table(TASKS)?.get(id.as_str())?.is_none() {
            save(&write, &task)?;
        }
        write.commit()?;
        Ok(id)
    }

    /// Record an actual training, evaluation or tool report as a completed import.
    /// The import proves the file's identity. Its own content carries the result.
    /// Repeated imports by the same user and kind share one graph task.
    pub fn record_artifact(&self, user: &str, kind: &str, path: &Path) -> Result<String> {
        owner(user)?;
        short(kind, "artifact kind", 64)?;
        let evidence = Evidence::artifact(kind, path)?;
        let identity = format!("{user}\0{kind}\0{}", evidence.sha256);
        let id = format!("artifact-{}", hash(identity.as_bytes()));
        let asset = self.asset(user, kind, &evidence.sha256, evidence.data.clone())?;
        let intent_id = format!("{id}-import");
        let at = now_ms();
        let task = Task {
            schema_version: 1,
            id: id.clone(),
            spec: TaskSpec {
                user: user.into(),
                goal: format!("Record {kind} artifact {}", evidence.sha256),
                budget: Budget {
                    tokens: 1,
                    turns: 1,
                    workers: 1,
                },
                assets: vec![asset.id.clone()],
            },
            status: TaskStatus::Completed,
            intents: vec![Intent {
                id: intent_id.clone(),
                spec: IntentSpec {
                    instruction: format!("Hash and retain the original {kind} report"),
                    kind: kind.into(),
                    depends_on: Vec::new(),
                    assets: vec![asset.id.clone()],
                    token_limit: 1,
                },
                state: IntentState::Completed,
                attempts: 1,
                tokens: 0,
                evidence: vec![evidence.id.clone()],
                summary: Some("The original local artifact was read and hashed.".into()),
            }],
            edges: vec![
                Edge {
                    from: id.clone(),
                    relation: "spawns".into(),
                    to: intent_id.clone(),
                },
                Edge {
                    from: intent_id.clone(),
                    relation: "anchors".into(),
                    to: asset.id,
                },
                Edge {
                    from: intent_id,
                    relation: "yields".into(),
                    to: evidence.id.clone(),
                },
            ],
            evidence: vec![evidence],
            spent_tokens: 0,
            spent_turns: 1,
            created_unix_ms: at,
            updated_unix_ms: at,
        };
        let write = self.0.begin_write()?;
        let existing = {
            let table = write.open_table(TASKS)?;
            let existing = table
                .get(id.as_str())?
                .map(|bytes| serde_json::from_slice::<Task>(bytes.value()))
                .transpose()?;
            existing
        };
        if let Some(existing) = existing {
            ensure!(
                existing.spec.user == user
                    && existing.evidence.len() == 1
                    && existing.evidence[0].sha256 == task.evidence[0].sha256,
                "artifact identity conflicts with stored graph"
            );
            validate_evidence(&existing.evidence[0])?;
        } else {
            validate_evidence(&task.evidence[0])?;
            save(&write, &task)?;
        }
        write.commit()?;
        Ok(id)
    }

    fn check_assets(&self, user: &str, assets: &[String]) -> Result<()> {
        ensure!(assets.len() <= 32, "too many asset anchors");
        let read = self.0.begin_read()?;
        let table = read.open_table(ASSETS)?;
        for asset in assets {
            let bytes = table.get(asset.as_str())?.context("unknown asset anchor")?;
            let stored: Asset = serde_json::from_slice(bytes.value())?;
            ensure!(stored.user == user, "asset belongs to another user");
        }
        Ok(())
    }

    fn update<T>(
        &self,
        user: &str,
        task_id: &str,
        action: impl FnOnce(&mut Task) -> Result<T>,
    ) -> Result<T> {
        owner(user)?;
        let write = self.0.begin_write()?;
        let mut task: Task = {
            let table = write.open_table(TASKS)?;
            let bytes = table.get(task_id)?.context("unknown task")?;
            serde_json::from_slice(bytes.value())?
        };
        ensure!(task.spec.user == user, "task belongs to another user");
        let result = action(&mut task)?;
        task.updated_unix_ms = now_ms();
        save(&write, &task)?;
        write.commit()?;
        Ok(result)
    }
}

fn save(write: &redb::WriteTransaction, task: &Task) -> Result<()> {
    let bytes = serde_json::to_vec(task)?;
    ensure!(bytes.len() <= 8 * 1024 * 1024, "task graph exceeds 8 MiB");
    write
        .open_table(TASKS)?
        .insert(task.id.as_str(), bytes.as_slice())?;
    Ok(())
}

fn validate_evidence(evidence: &Evidence) -> Result<()> {
    short(&evidence.id, "evidence id", 64)?;
    short(&evidence.kind, "evidence kind", 64)?;
    ensure!(
        evidence.sha256.len() == 64 && evidence.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid evidence hash"
    );
    let encoded = serde_json::to_vec(&evidence.data)?;
    ensure!(
        encoded.len() <= MAX_TEXT * 8,
        "evidence data exceeds 64 KiB"
    );
    if let Some(path) = &evidence.artifact_path {
        let checked = Evidence::artifact(&evidence.kind, path)?;
        ensure!(
            checked.sha256 == evidence.sha256 && checked.data == evidence.data,
            "artifact evidence changed"
        );
    } else {
        ensure!(
            hash(&encoded) == evidence.sha256,
            "observation evidence changed"
        );
    }
    Ok(())
}

fn short(text: &str, label: &str, max: usize) -> Result<()> {
    ensure!(
        !text.trim().is_empty() && text.len() <= max && !text.contains('\0'),
        "invalid {label}"
    );
    Ok(())
}
fn owner(user: &str) -> Result<()> {
    short(user, "user", 64)?;
    if !user
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        bail!("invalid user identifier");
    }
    Ok(())
}
fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}
