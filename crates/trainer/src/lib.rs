//! Hash-bound model deployment and one-step rollback. Training and inference
//! engines produce immutable candidates. Registry updates hold a process lock.

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateKind {
    Baseline,
    Lora,
    Draft,
    Surgery,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
    pub path: PathBuf,
    pub sha256: String,
}

impl Artifact {
    pub fn open(path: &Path) -> Result<Self> {
        let path = path
            .canonicalize()
            .with_context(|| format!("open artifact {}", path.display()))?;
        let sha256 = hash_file(&path)?;
        Ok(Self { path, sha256 })
    }

    pub fn verify(&self) -> Result<()> {
        ensure!(
            hash_file(&self.path)? == self.sha256,
            "artifact changed after registration: {}",
            self.path.display()
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Candidate {
    pub id: String,
    pub kind: CandidateKind,
    pub base: Artifact,
    pub artifact: Artifact,
    pub dataset: Option<Artifact>,
    pub training: Option<Artifact>,
    pub created_unix_ms: u64,
}

impl Candidate {
    pub fn new(
        id: String,
        kind: CandidateKind,
        base: &Path,
        artifact: &Path,
        dataset: Option<&Path>,
        training: Option<&Path>,
    ) -> Result<Self> {
        ensure!(
            !id.is_empty()
                && id.len() <= 64
                && id
                    .bytes()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_')),
            "candidate ID must be 1–64 letters, digits, hyphens or underscores"
        );
        let candidate = Self {
            id,
            kind,
            base: Artifact::open(base)?,
            artifact: Artifact::open(artifact)?,
            dataset: dataset.map(Artifact::open).transpose()?,
            training: training.map(Artifact::open).transpose()?,
            created_unix_ms: now_ms(),
        };
        candidate.verify()?;
        Ok(candidate)
    }

    pub fn verify(&self) -> Result<()> {
        self.base.verify()?;
        self.artifact.verify()?;
        if self.kind == CandidateKind::Baseline {
            ensure!(
                self.base.sha256 == self.artifact.sha256,
                "baseline artifact must equal its model"
            );
        } else {
            let dataset = self
                .dataset
                .as_ref()
                .context("trained candidate needs a dataset manifest")?;
            dataset.verify()?;
            let manifest = home_evals::dataset::verify_manifest(&dataset.path)?;
            ensure!(
                manifest.base_model_sha256 == self.base.sha256,
                "dataset belongs to a different base model"
            );
            let training = self
                .training
                .as_ref()
                .context("trained candidate needs a training manifest")?;
            training.verify()?;
            let training_manifest: serde_json::Value = read_json(&training.path)?;
            let kind = match self.kind {
                CandidateKind::Lora => "lora",
                CandidateKind::Draft => "draft",
                CandidateKind::Surgery => "surgery",
                CandidateKind::Baseline => unreachable!(),
            };
            ensure!(
                training_manifest
                    .get("kind")
                    .and_then(serde_json::Value::as_str)
                    == Some(kind),
                "training manifest kind differs from candidate kind"
            );
            ensure!(
                training_manifest
                    .get("base_model_sha256")
                    .and_then(serde_json::Value::as_str)
                    == Some(&self.base.sha256),
                "training manifest uses a different target base"
            );
            ensure!(
                training_manifest
                    .get("dataset_manifest_sha256")
                    .and_then(serde_json::Value::as_str)
                    == Some(&dataset.sha256),
                "training manifest uses a different dataset"
            );
            let artifacts = training_manifest
                .get("artifacts")
                .and_then(serde_json::Value::as_array)
                .context("training manifest lacks output artifacts")?;
            ensure!(
                !artifacts.is_empty() && artifacts.len() <= 512,
                "invalid training artifact count"
            );
            let directory = training
                .path
                .parent()
                .context("training manifest has no parent")?;
            let role = if self.kind == CandidateKind::Draft {
                "draft"
            } else {
                "lora"
            };
            let mut selected = false;
            for entry in artifacts {
                let relative = Path::new(
                    entry
                        .get("path")
                        .and_then(serde_json::Value::as_str)
                        .context("artifact has no path")?,
                );
                ensure!(
                    !relative.as_os_str().is_empty()
                        && relative
                            .components()
                            .all(|component| matches!(component, std::path::Component::Normal(_))),
                    "training artifact path must stay within its candidate directory"
                );
                let artifact = Artifact::open(&directory.join(relative))?;
                ensure!(
                    artifact.path.starts_with(directory),
                    "training artifact resolves outside the candidate directory"
                );
                ensure!(
                    entry.get("sha256").and_then(serde_json::Value::as_str)
                        == Some(&artifact.sha256),
                    "a training output changed after the run"
                );
                if artifact.path == self.artifact.path {
                    ensure!(
                        entry.get("role").and_then(serde_json::Value::as_str) == Some(role),
                        "candidate is not an exported model or adapter"
                    );
                    selected = true;
                }
            }
            ensure!(
                selected,
                "candidate artifact is absent from the training manifest"
            );
            if self.kind == CandidateKind::Surgery {
                let patch = training_manifest
                    .get("surgery")
                    .context("surgery has no tensor repair description")?;
                ensure!(
                    patch
                        .get("changed_parameters")
                        .and_then(serde_json::Value::as_u64)
                        .is_some_and(|count| count > 0 && count <= 8192)
                        && patch
                            .get("relative_delta_norm")
                            .and_then(serde_json::Value::as_f64)
                            .is_some_and(|norm| norm.is_finite() && norm > 0.0 && norm <= 0.10001)
                        && patch
                            .get("base_restoration_exact")
                            .and_then(serde_json::Value::as_bool)
                            == Some(true),
                    "surgery failed its edit bound or exact restoration check"
                );
            }
            let scope = serde_json::to_value(&manifest)?.get("scope").cloned();
            ensure!(
                scope
                    .as_ref()
                    .is_none_or(|scope| scope.as_str() == Some("shared")),
                "user-scoped training cannot be deployed as the shared household model"
            );
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GateReceipt {
    pub candidate: String,
    pub baseline: String,
    pub candidate_report: Artifact,
    pub baseline_report: Artifact,
    #[serde(default)]
    pub repair_report: Option<Artifact>,
    pub outcome: serde_json::Value,
    pub passed: bool,
    pub created_unix_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Activation {
    pub from: String,
    pub to: String,
    pub action: String,
    pub unix_ms: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Registry {
    pub schema_version: u16,
    pub generation: u64,
    pub active: String,
    pub previous: Option<String>,
    pub candidates: BTreeMap<String, Candidate>,
    pub gates: BTreeMap<String, GateReceipt>,
    pub history: Vec<Activation>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Deployment {
    pub candidate: String,
    pub generation: u64,
    pub model: PathBuf,
    pub adapter: Option<PathBuf>,
    pub draft: Option<PathBuf>,
    pub compact_prompt: bool,
    pub prefix: String,
    pub suffix: String,
    pub stop: Vec<String>,
    pub next_user: String,
    pub speculation: String,
    pub draft_tokens: u32,
}

impl Registry {
    pub fn load(path: &Path) -> Result<Self> {
        let value: Self = read_json(path)?;
        ensure!(
            value.schema_version == 1,
            "unsupported model registry version"
        );
        ensure!(
            value.candidates.contains_key(&value.active),
            "active candidate is missing"
        );
        Ok(value)
    }

    pub fn deployment(&self) -> Result<Deployment> {
        let active = self
            .candidates
            .get(&self.active)
            .context("active candidate is missing")?;
        active.verify()?;
        let mut speculation = "none".to_owned();
        let mut draft_tokens = 3;
        if active.kind != CandidateKind::Baseline {
            let gate = self
                .gates
                .get(&active.id)
                .context("active candidate has no evaluation receipt")?;
            ensure!(gate.passed, "active candidate did not pass its evaluation");
            gate.baseline_report.verify()?;
            gate.candidate_report.verify()?;
            if let Some(repair) = &gate.repair_report {
                repair.verify()?;
            }
            validate_gate(self, gate)?;
            if active.kind == CandidateKind::Draft {
                let report: home_evals::evaluate::Report = read_json(&gate.candidate_report.path)?;
                ensure!(
                    !report.binding.speculation_types.is_empty()
                        && report.binding.speculation_types != "none",
                    "draft gate is missing its serving profile"
                );
                speculation = report.binding.speculation_types;
                draft_tokens = report
                    .binding
                    .draft_tokens
                    .context("draft gate is missing its measured width")?;
            }
        }
        let compact_prompt = active
            .training
            .as_ref()
            .map(|training| read_json::<serde_json::Value>(&training.path))
            .transpose()?
            .is_some_and(|manifest| {
                manifest
                    .get("compact_prompt")
                    .and_then(serde_json::Value::as_bool)
                    == Some(true)
            });
        let (prefix, suffix, stop) = home_evals::evaluate::prompt_template(compact_prompt);
        Ok(Deployment {
            candidate: active.id.clone(),
            generation: self.generation,
            model: active.base.path.clone(),
            adapter: matches!(active.kind, CandidateKind::Lora | CandidateKind::Surgery)
                .then(|| active.artifact.path.clone()),
            draft: (active.kind == CandidateKind::Draft).then(|| active.artifact.path.clone()),
            compact_prompt,
            prefix: prefix.into(),
            suffix: suffix.into(),
            stop: vec![stop.into()],
            next_user: "<|im_end|>\n<|im_start|>user\n".into(),
            speculation,
            draft_tokens,
        })
    }
}

pub fn initialize(path: &Path, baseline: Candidate) -> Result<Registry> {
    ensure!(
        baseline.kind == CandidateKind::Baseline,
        "initialize from an unmodified baseline"
    );
    let _lock = lock(path)?;
    ensure!(!path.exists(), "model registry already exists");
    baseline.verify()?;
    let registry = Registry {
        schema_version: 1,
        generation: 0,
        active: baseline.id.clone(),
        previous: None,
        candidates: BTreeMap::from([(baseline.id.clone(), baseline)]),
        gates: BTreeMap::new(),
        history: Vec::new(),
    };
    write_atomic(path, &registry)?;
    Ok(registry)
}

pub fn stage(path: &Path, candidate: Candidate) -> Result<Registry> {
    let _lock = lock(path)?;
    let mut registry = Registry::load(path)?;
    candidate.verify()?;
    ensure!(
        !registry.candidates.contains_key(&candidate.id),
        "candidate ID already registered"
    );
    let baseline = &registry.candidates[&registry.active];
    ensure!(
        candidate.base.sha256 == baseline.base.sha256,
        "candidate uses a different base model from the active deployment"
    );
    registry.candidates.insert(candidate.id.clone(), candidate);
    registry.generation += 1;
    write_atomic(path, &registry)?;
    Ok(registry)
}

pub fn record_gate(path: &Path, receipt: GateReceipt) -> Result<Registry> {
    let _lock = lock(path)?;
    let mut registry = Registry::load(path)?;
    ensure!(
        receipt.baseline == registry.active,
        "active deployment changed during evaluation"
    );
    let candidate = registry
        .candidates
        .get(&receipt.candidate)
        .context("candidate is not registered")?;
    candidate.verify()?;
    receipt.baseline_report.verify()?;
    receipt.candidate_report.verify()?;
    if let Some(repair) = &receipt.repair_report {
        repair.verify()?;
    }
    validate_gate(&registry, &receipt)?;
    registry.gates.insert(receipt.candidate.clone(), receipt);
    registry.generation += 1;
    write_atomic(path, &registry)?;
    Ok(registry)
}

pub fn promote(path: &Path, id: &str) -> Result<Registry> {
    let _lock = lock(path)?;
    let mut registry = Registry::load(path)?;
    let gate = registry
        .gates
        .get(id)
        .context("candidate has no recorded held-out evaluation")?;
    ensure!(
        gate.baseline == registry.active,
        "gate was measured against an older deployment"
    );
    ensure!(gate.passed, "candidate failed its evaluation gate");
    gate.baseline_report.verify()?;
    gate.candidate_report.verify()?;
    if let Some(repair) = &gate.repair_report {
        repair.verify()?;
    }
    validate_gate(&registry, gate)?;
    registry
        .candidates
        .get(id)
        .context("candidate is missing")?
        .verify()?;
    let previous = std::mem::replace(&mut registry.active, id.to_owned());
    registry.previous = Some(previous.clone());
    registry.generation += 1;
    registry.history.push(Activation {
        from: previous,
        to: id.into(),
        action: "promote".into(),
        unix_ms: now_ms(),
    });
    write_atomic(path, &registry)?;
    Ok(registry)
}

pub fn rollback(path: &Path) -> Result<Registry> {
    rollback_active(path, None)
}

pub fn rollback_if_active(path: &Path, expected: &str) -> Result<Registry> {
    rollback_active(path, Some(expected))
}

fn rollback_active(path: &Path, expected: Option<&str>) -> Result<Registry> {
    let _lock = lock(path)?;
    let mut registry = Registry::load(path)?;
    ensure!(
        expected.is_none_or(|id| id == registry.active),
        "active deployment changed before rollback"
    );
    let previous = registry
        .previous
        .take()
        .context("there is no prior deployment")?;
    registry
        .candidates
        .get(&previous)
        .context("rollback candidate is missing")?
        .verify()?;
    let from = std::mem::replace(&mut registry.active, previous.clone());
    registry.generation += 1;
    registry.history.push(Activation {
        from,
        to: previous,
        action: "rollback".into(),
        unix_ms: now_ms(),
    });
    write_atomic(path, &registry)?;
    Ok(registry)
}

fn validate_gate(registry: &Registry, receipt: &GateReceipt) -> Result<()> {
    crate::gate::validate(registry, receipt)
}

fn lock(path: &Path) -> Result<File> {
    if let Some(parent) = path.parent().filter(|path| !path.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.with_extension("lock"))?;
    lock.lock()?;
    Ok(lock)
}

pub fn write_atomic(path: &Path, value: &impl Serialize) -> Result<()> {
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(&mut temporary, value)?;
    temporary.write_all(b"\n")?;
    temporary.as_file().sync_all()?;
    temporary
        .persist(path)
        .map_err(|error| error.error)
        .with_context(|| format!("replace {}", path.display()))?;
    Ok(())
}

pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let file = File::open(path)?;
    ensure!(
        file.metadata()?.len() <= 32 * 1024 * 1024,
        "JSON artifact exceeds 32 MiB"
    );
    serde_json::from_reader(file).with_context(|| format!("read {}", path.display()))
}

pub fn hash_file(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut digest = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub mod gate;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn candidate(directory: &Path, id: &str) -> Candidate {
        let model = directory.join("base.gguf");
        if !model.exists() {
            fs::write(&model, b"unit-test-model").unwrap();
        }
        Candidate::new(
            id.into(),
            CandidateKind::Baseline,
            &model,
            &model,
            None,
            None,
        )
        .unwrap()
    }

    fn report(candidate: &Candidate, latency: f64) -> serde_json::Value {
        let categories = ["tools", "math", "spoken_style", "coding", "regression"];
        let quality: BTreeMap<_, _> = categories
            .iter()
            .map(|category| (*category, json!({"passed":1,"total":1})))
            .collect();
        let cases: Vec<_> = categories.iter().map(|category| json!({
            "id":category,"category":category,"repeat":0,"response":"unit test","passed":true,
            "ttft_ms":latency,"tokens_per_second":400.0,"generated_tokens":8,
            "prompt_tokens_processed":16,"prompt_tokens_cached":0,
        })).collect();
        json!({
            "schema_version":1,"model_sha256":candidate.base.sha256,"adapter_sha256":null,"draft_sha256":null,
            "dataset_manifest_sha256":"b".repeat(64),"fixtures_sha256":"c".repeat(64),
            "prompt_config_sha256":home_evals::evaluate::prompt_config_hash(false),"engine_version":"unit-test-engine",
            "max_tokens":96,"repeats":1,"quality":quality,"cases":cases,
            "ttft_ms":{"samples":5,"p50":latency,"p95":latency,"max":latency},
            "tokens_per_second":{"samples":5,"p50":400.0,"p95":400.0,"max":400.0},
            "binding":{"endpoint":"http://127.0.0.1:1","model_path":candidate.base.path,
                "adapter_paths":[],"draft_path":null,"props_sha256":"d".repeat(64),"process":null},
        })
    }

    #[test]
    fn activation_requires_bound_gate_and_rollback_restores_previous_deployment() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("registry.json");
        let base = candidate(directory.path(), "baseline");
        initialize(&path, base.clone()).unwrap();
        let next = candidate(directory.path(), "candidate");
        stage(&path, next.clone()).unwrap();
        assert!(promote(&path, "candidate").is_err());
        let before = directory.path().join("before.json");
        let after = directory.path().join("after.json");
        write_atomic(&before, &report(&base, 10.0)).unwrap();
        write_atomic(&after, &report(&next, 8.0)).unwrap();
        let outcome = crate::gate::compare(&before, &after).unwrap();
        assert!(outcome.passed, "{:?}", outcome.reasons);
        let receipt = GateReceipt {
            candidate: next.id,
            baseline: base.id,
            candidate_report: Artifact::open(&after).unwrap(),
            baseline_report: Artifact::open(&before).unwrap(),
            repair_report: None,
            passed: outcome.passed,
            outcome: serde_json::to_value(outcome).unwrap(),
            created_unix_ms: now_ms(),
        };
        record_gate(&path, receipt).unwrap();
        assert_eq!(promote(&path, "candidate").unwrap().active, "candidate");
        assert!(rollback_if_active(&path, "an-older-candidate").is_err());
        assert_eq!(Registry::load(&path).unwrap().active, "candidate");
        assert_eq!(rollback(&path).unwrap().active, "baseline");
        assert!(rollback(&path).is_err());
        fs::write(&after, b"changed report").unwrap();
        assert!(promote(&path, "candidate").is_err());
        assert_eq!(Registry::load(&path).unwrap().active, "baseline");
    }

    #[test]
    fn concurrent_staging_retains_updates_and_changed_artifacts_block_launch() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("registry.json");
        initialize(&path, candidate(directory.path(), "baseline")).unwrap();
        let workers: Vec<_> = (0..4)
            .map(|index| {
                let staged = candidate(directory.path(), &format!("candidate-{index}"));
                let path = path.clone();
                std::thread::spawn(move || stage(&path, staged).unwrap())
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        let registry = Registry::load(&path).unwrap();
        assert_eq!(registry.candidates.len(), 5);
        fs::write(directory.path().join("base.gguf"), b"different base").unwrap();
        assert!(registry.deployment().is_err());
    }

    #[test]
    fn artifact_hashing_fits_a_small_windows_stack() {
        let directory = tempfile::tempdir().unwrap();
        let model = directory.path().join("base.gguf");
        fs::write(&model, b"unit-test-model").unwrap();
        std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(move || {
                assert_eq!(hash_file(&model).unwrap().len(), 64);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn draft_output_changes_and_unrepaired_surgery_fail_even_with_faster_reports() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("registry.json");
        let baseline = candidate(directory.path(), "baseline");
        let mut registry = initialize(&path, baseline.clone()).unwrap();
        let before = directory.path().join("before.json");
        let after = directory.path().join("after.json");
        write_atomic(&before, &report(&baseline, 10.0)).unwrap();
        let mut changed = report(&baseline, 8.0);
        changed["cases"][0]["response"] = json!("a different greedy answer");
        write_atomic(&after, &changed).unwrap();
        let mut draft = candidate(directory.path(), "draft");
        draft.kind = CandidateKind::Draft;
        registry.candidates.insert(draft.id.clone(), draft);
        let result =
            crate::gate::compare_candidate(&registry, "draft", &before, &after, None).unwrap();
        assert!(!result.passed);
        assert!(result
            .reasons
            .iter()
            .any(|reason| reason.contains("greedy output")));

        let training = directory.path().join("repair-manifest.json");
        write_atomic(
            &training,
            &json!({"surgery":{"failures_sha256":"a".repeat(64)}}),
        )
        .unwrap();
        let mut surgery = candidate(directory.path(), "surgery");
        surgery.kind = CandidateKind::Surgery;
        surgery.training = Some(Artifact::open(&training).unwrap());
        registry.candidates.insert(surgery.id.clone(), surgery);
        write_atomic(&after, &report(&baseline, 8.0)).unwrap();
        let result =
            crate::gate::compare_candidate(&registry, "surgery", &before, &after, None).unwrap();
        assert!(!result.passed);
        assert!(result
            .reasons
            .iter()
            .any(|reason| reason.contains("did not repair")));
    }
}
