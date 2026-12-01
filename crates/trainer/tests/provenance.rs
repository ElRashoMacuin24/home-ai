use home_evals::dataset::{build, BuildOptions};
use home_trainer::{hash_file, Candidate, CandidateKind, Registry};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

struct Fixture {
    root: tempfile::TempDir,
    base: PathBuf,
    dataset: PathBuf,
    output: PathBuf,
    training: PathBuf,
}

impl Fixture {
    fn new(user: Option<&str>) -> Self {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("base.gguf");
        fs::write(&base, b"a fixed serving-model fingerprint").unwrap();
        let log = root.path().join("turns.jsonl");
        let mut lines = Vec::new();
        for index in 0..3 {
            let record = json!({
                "schema_version": 1,
                "unix_time_ms": 1,
                "turn_id": format!("turn-{index}"),
                "room_id": null,
                "session_id": null,
                "transcript": format!("Question {index} about a separate topic"),
                "context": {"kind":"voice", "route":"direct", "user":user},
                "response": format!("The answer for topic {index}."),
                "spoken_response": format!("The answer for topic {index}."),
                "tool_calls": [],
                "corrections": [],
                "status": "completed",
                "error": null,
                "timings": {"offsets_us":{}},
            });
            serde_json::to_writer(&mut lines, &record).unwrap();
            lines.push(b'\n');
        }
        fs::write(&log, lines).unwrap();
        let dataset = root.path().join("dataset");
        build(BuildOptions {
            logs: &[log],
            base_model: &base,
            output: &dataset,
            seed: "provenance-test",
            heldout_percent: 20,
            user,
        })
        .unwrap();
        let output = root.path().join("candidate");
        fs::create_dir(&output).unwrap();
        fs::write(output.join("adapter.gguf"), b"an exported adapter fixture").unwrap();
        fs::write(output.join("metrics.json"), b"{\"response_nll\":1.0}").unwrap();
        fs::write(output.join("tensor-backup.bin"), b"an exact tensor backup").unwrap();
        let training = output.join("training-manifest.json");
        let manifest = json!({
            "schema_version": 1,
            "kind": "lora",
            "base_model_sha256": hash_file(&base).unwrap(),
            "dataset_manifest_sha256": hash_file(&dataset.join("manifest.json")).unwrap(),
            "compact_prompt": false,
            "artifacts": [
                artifact(&output, "adapter.gguf", "lora"),
                artifact(&output, "metrics.json", "metrics"),
                artifact(&output, "tensor-backup.bin", "tensor_patch"),
            ],
        });
        fs::write(&training, serde_json::to_vec(&manifest).unwrap()).unwrap();
        Self {
            root,
            base,
            dataset,
            output,
            training,
        }
    }

    fn candidate(&self, filename: &str) -> anyhow::Result<Candidate> {
        Candidate::new(
            "candidate".into(),
            CandidateKind::Lora,
            &self.base,
            &self.output.join(filename),
            Some(&self.dataset.join("manifest.json")),
            Some(&self.training),
        )
    }
}

fn artifact(directory: &Path, filename: &str, role: &str) -> Value {
    json!({"path":filename, "sha256":hash_file(&directory.join(filename)).unwrap(), "role":role})
}

#[test]
fn an_audit_report_cannot_be_staged_as_the_serving_adapter() {
    let fixture = Fixture::new(None);
    fixture.candidate("adapter.gguf").unwrap();
    let error = fixture.candidate("metrics.json").unwrap_err();
    assert!(error
        .to_string()
        .contains("not an exported model or adapter"));
}

#[test]
fn changing_a_secondary_tensor_backup_blocks_deployment() {
    let fixture = Fixture::new(None);
    let candidate = fixture.candidate("adapter.gguf").unwrap();
    candidate.verify().unwrap();
    let registry = Registry {
        schema_version: 1,
        generation: 1,
        active: candidate.id.clone(),
        previous: None,
        candidates: BTreeMap::from([(candidate.id.clone(), candidate)]),
        gates: BTreeMap::new(),
        history: Vec::new(),
    };
    assert!(registry
        .deployment()
        .unwrap_err()
        .to_string()
        .contains("no evaluation receipt"));
    fs::write(
        fixture.output.join("tensor-backup.bin"),
        b"a changed backup",
    )
    .unwrap();
    let error = registry.deployment().unwrap_err();
    assert!(error.to_string().contains("training output changed"));
}

#[test]
fn a_training_artifact_cannot_escape_its_candidate_directory() {
    let fixture = Fixture::new(None);
    let outside = fixture.root.path().join("outside.bin");
    fs::write(&outside, b"outside the candidate directory").unwrap();
    let mut manifest: Value =
        serde_json::from_slice(&fs::read(&fixture.training).unwrap()).unwrap();
    manifest["artifacts"].as_array_mut().unwrap().push(json!({
        "path":"../outside.bin", "sha256":hash_file(&outside).unwrap(), "role":"metadata",
    }));
    fs::write(&fixture.training, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let error = fixture.candidate("adapter.gguf").unwrap_err();
    assert!(error.to_string().contains("within its candidate directory"));
}

#[test]
fn a_private_user_dataset_cannot_be_staged_as_the_household_model() {
    let fixture = Fixture::new(Some("alice"));
    let error = fixture.candidate("adapter.gguf").unwrap_err();
    assert!(error.to_string().contains("user-scoped training"));
}
