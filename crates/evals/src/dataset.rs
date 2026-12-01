use crate::hashing::{sha256_bytes, sha256_file};
use anyhow::{bail, ensure, Context, Result};
use home_telemetry::{InteractionRecord, ToolCall, TurnStatus};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, File, OpenOptions},
    io::{BufWriter, Read, Write},
    path::{Component, Path, PathBuf},
};

const MAX_LOG_BYTES: u64 = 128 * 1024 * 1024;
const MAX_TEXT_BYTES: usize = 32 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Artifact {
    pub path: PathBuf,
    pub sha256: String,
    pub rows: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SourceLog {
    pub path: PathBuf,
    pub sha256: String,
    pub records: usize,
    pub ignored_tail_bytes: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BaseModel {
    pub path: PathBuf,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub schema_version: u16,
    pub scope: String,
    pub base_model: BaseModel,
    pub base_model_sha256: String,
    pub split_seed: String,
    pub heldout_percent: u8,
    pub grouping: String,
    pub groups: usize,
    pub source_records: usize,
    pub duplicate_turn_ids: usize,
    pub duplicate_targets: usize,
    pub excluded_records: BTreeMap<String, usize>,
    pub train: Artifact,
    pub heldout: Artifact,
    pub events: Artifact,
    pub inputs: Vec<SourceLog>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DatasetRow {
    pub schema_version: u16,
    pub id: String,
    pub group_id: String,
    pub prompt: String,
    pub completion: String,
    pub source_turn_ids: Vec<String>,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolCall>,
    pub corrections: Vec<String>,
    pub user: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct EventRow {
    pub schema_version: u16,
    pub turn_id: String,
    pub group_id: String,
    pub split: String,
    pub transcript: String,
    pub status: TurnStatus,
    pub generated_response: String,
    pub spoken_response: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    pub corrections: Vec<String>,
    pub error: Option<String>,
    pub exclusion: Option<String>,
    pub user: Option<String>,
}

pub struct BuildOptions<'a> {
    pub logs: &'a [PathBuf],
    pub base_model: &'a Path,
    pub output: &'a Path,
    pub seed: &'a str,
    pub heldout_percent: u8,
    pub user: Option<&'a str>,
}

pub fn build(options: BuildOptions<'_>) -> Result<Manifest> {
    ensure!(
        !options.logs.is_empty(),
        "choose at least one local interaction log"
    );
    ensure!(
        (1..=50).contains(&options.heldout_percent),
        "heldout percentage must be 1–50"
    );
    ensure!(
        !options.output.exists(),
        "dataset destination already exists; choose a new immutable build directory"
    );
    let base_hash = sha256_file(options.base_model)?;
    let mut sources = Vec::new();
    let mut records = Vec::new();
    let mut turn_ids = HashMap::new();
    let mut duplicate_turn_ids = 0;
    let mut sorted_logs = options.logs.to_vec();
    sorted_logs.sort();
    sorted_logs.dedup();
    for path in sorted_logs {
        let (source, replay) = snapshot(&path)?;
        for record in replay {
            let id = record.turn_id.to_string();
            let digest = sha256_bytes(&serde_json::to_vec(&record)?);
            match turn_ids.insert(id.clone(), digest.clone()) {
                Some(previous) => {
                    ensure!(
                        previous == digest,
                        "turn ID {id} has conflicting records in the selected logs"
                    );
                    duplicate_turn_ids += 1;
                }
                None => records.push(record),
            }
        }
        sources.push(source);
    }
    records.sort_by(|a, b| a.turn_id.as_str().cmp(b.turn_id.as_str()));
    ensure!(
        !records.is_empty(),
        "the selected logs contain no complete interactions"
    );
    let groups = group_records(&records);
    let private_sessions: BTreeSet<_> = records
        .iter()
        .filter(|record| private_memory(record))
        .filter_map(|record| record.session_id.as_ref().map(ToString::to_string))
        .collect();
    let eligibility: Vec<_> = records
        .iter()
        .map(|record| {
            let scoped = options.user.map_or_else(
                || {
                    !private_memory(record)
                        && record
                            .session_id
                            .as_ref()
                            .is_none_or(|session| !private_sessions.contains(session.as_str()))
                },
                |expected| user(record).as_deref() == Some(expected),
            );
            if scoped {
                eligible_target(record)
            } else {
                Err("outside_training_scope".into())
            }
        })
        .collect();
    let eligible_groups: BTreeSet<_> = eligibility
        .iter()
        .enumerate()
        .filter_map(|(index, result)| result.as_ref().ok().map(|_| groups[index].clone()))
        .collect();
    ensure!(
        eligible_groups.len() >= 2,
        "need at least two independent session/content groups for training and heldout evaluation"
    );
    let mut heldout: BTreeSet<_> = eligible_groups
        .iter()
        .filter(|group| {
            let digest = sha256_bytes(format!("{}:{group}", options.seed).as_bytes());
            u64::from_str_radix(&digest[..16], 16).expect("SHA-256 is hexadecimal") % 100
                < u64::from(options.heldout_percent)
        })
        .cloned()
        .collect();
    // A small local corpus can hash entirely into one side. Move one whole group.
    if heldout.is_empty() {
        heldout.insert(
            eligible_groups
                .iter()
                .next_back()
                .expect("two groups")
                .clone(),
        );
    }
    if heldout.len() == eligible_groups.len() {
        heldout.remove(eligible_groups.iter().next().expect("two groups"));
    }
    let mut rows: BTreeMap<String, DatasetRow> = BTreeMap::new();
    let mut events = Vec::with_capacity(records.len());
    let mut excluded = BTreeMap::new();
    let mut duplicate_targets = 0;
    for (index, (record, target)) in records.iter().zip(eligibility).enumerate() {
        let group_id = groups[index].clone();
        let split = if heldout.contains(&group_id) {
            "heldout"
        } else {
            "train"
        };
        let exclusion = target.as_ref().err().cloned();
        if let Some(reason) = &exclusion {
            *excluded.entry(reason.clone()).or_insert(0) += 1;
        }
        if let Ok(target) = target {
            let prompt = record.context.get("prompt").and_then(serde_json::Value::as_str).filter(|prompt| !prompt.trim().is_empty()).map(str::to_owned).unwrap_or_else(|| format!("<|im_start|>user\n{}<|im_end|>\n<|im_start|>assistant\n<think>\n\n</think>\n\n", record.transcript));
            let id = sha256_bytes(format!("{prompt}\0{target}").as_bytes());
            if let Some(existing) = rows.get_mut(&id) {
                existing.source_turn_ids.push(record.turn_id.to_string());
                duplicate_targets += 1;
            } else {
                rows.insert(
                    id.clone(),
                    DatasetRow {
                        schema_version: 1,
                        id,
                        group_id: group_id.clone(),
                        prompt,
                        completion: target.to_owned(),
                        source_turn_ids: vec![record.turn_id.to_string()],
                        messages: vec![
                            ChatMessage {
                                role: "user".into(),
                                content: record.transcript.clone(),
                            },
                            ChatMessage {
                                role: "assistant".into(),
                                content: target.to_owned(),
                            },
                        ],
                        tools: record.tool_calls.clone(),
                        corrections: record.corrections.clone(),
                        user: user(record),
                    },
                );
            }
        }
        events.push(EventRow {
            schema_version: 1,
            turn_id: record.turn_id.to_string(),
            group_id,
            split: split.into(),
            transcript: record.transcript.clone(),
            status: record.status,
            generated_response: record.response.clone(),
            spoken_response: record.spoken_response.clone(),
            tool_calls: record.tool_calls.clone(),
            corrections: record.corrections.clone(),
            error: record.error.clone(),
            exclusion,
            user: user(record),
        });
    }
    let (test, train): (Vec<_>, Vec<_>) = rows
        .into_values()
        .partition(|row| heldout.contains(&row.group_id));
    ensure!(
        !train.is_empty() && !test.is_empty(),
        "independent split produced an empty dataset partition"
    );
    fs::create_dir_all(options.output)?;
    let train = write_jsonl(options.output, "train.jsonl", &train)?;
    let heldout = write_jsonl(options.output, "heldout.jsonl", &test)?;
    let events = write_jsonl(options.output, "events.jsonl", &events)?;
    let manifest = Manifest {
        schema_version: 1,
        scope: options.user.map_or_else(|| "shared".into(), |user| format!("user:{user}")),
        base_model: BaseModel { path: fs::canonicalize(options.base_model)?, sha256: base_hash.clone() },
        base_model_sha256: base_hash, split_seed: options.seed.into(), heldout_percent: options.heldout_percent,
        grouping: "Connected components of normalized transcript and recorded session ID; identical prompt/target pairs deduplicated. Interrupted/failed turns remain in the same component.".into(),
        groups: groups.iter().collect::<BTreeSet<_>>().len(), source_records: records.len(), duplicate_turn_ids, duplicate_targets,
        excluded_records: excluded, train, heldout, events, inputs: sources,
    };
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(options.output.join("manifest.json"))?;
    serde_json::to_writer_pretty(&mut file, &manifest)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    Ok(manifest)
}

fn user(record: &InteractionRecord) -> Option<String> {
    record
        .context
        .get("user")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

fn private_memory(record: &InteractionRecord) -> bool {
    let route = record
        .context
        .get("route")
        .and_then(serde_json::Value::as_str);
    if matches!(route, Some("remember" | "recall" | "security"))
        || record.tool_calls.iter().any(|tool| {
            matches!(
                tool.name.as_str(),
                "remember" | "recall" | "security_task_status"
            )
        })
    {
        return true;
    }
    let prompt = record
        .context
        .get("prompt")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_lowercase();
    [
        "relevant local memory",
        "remember that ",
        "remember my ",
        "what do you remember",
        "i saved this.",
        "here's what i saved.",
    ]
    .iter()
    .any(|marker| prompt.contains(marker))
}

fn eligible_target(record: &InteractionRecord) -> std::result::Result<&str, String> {
    if record.status != TurnStatus::Completed {
        return Err(format!("{:?}", record.status).to_lowercase());
    }
    if record.error.is_some() {
        return Err("turn_error".into());
    }
    let generation = record.context.get("generation");
    if generation
        .and_then(|value| value.get("stop_reason"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(|reason| matches!(reason, "limit" | "length"))
        || generation
            .and_then(|value| value.get("context_truncated"))
            .and_then(serde_json::Value::as_bool)
            == Some(true)
        || record
            .context
            .get("kind")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|kind| kind.starts_with("bench_"))
    {
        return Err("truncated_generation".into());
    }
    if record.tool_calls.iter().any(|tool| tool.error.is_some()) {
        return Err("tool_error".into());
    }
    if !record.corrections.is_empty() {
        return Err("corrected_target_needs_review".into());
    }
    if record.transcript.trim().is_empty() {
        return Err("empty_transcript".into());
    }
    let target = record
        .spoken_response
        .as_deref()
        .unwrap_or(&record.response)
        .trim();
    if target.is_empty() {
        return Err("empty_target".into());
    }
    if record.transcript.len() > MAX_TEXT_BYTES
        || target.len() > MAX_TEXT_BYTES
        || record
            .context
            .get("prompt")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|prompt| prompt.len() > MAX_TEXT_BYTES)
    {
        return Err("oversize_text".into());
    }
    Ok(target)
}

fn snapshot(path: &Path) -> Result<(SourceLog, Vec<InteractionRecord>)> {
    let mut file =
        File::open(path).with_context(|| format!("read interaction log {}", path.display()))?;
    file.lock_shared()?;
    let result = (|| {
        ensure!(
            file.metadata()?.len() <= MAX_LOG_BYTES,
            "interaction log exceeds 128 MiB"
        );
        let mut raw = Vec::new();
        file.read_to_end(&mut raw)?;
        let committed = raw
            .iter()
            .rposition(|&byte| byte == b'\n')
            .map_or(0, |index| index + 1);
        let mut records = Vec::new();
        for (index, line) in raw[..committed]
            .split(|&byte| byte == b'\n')
            .filter(|line| !line.is_empty())
            .enumerate()
        {
            let value: serde_json::Value = serde_json::from_slice(line).with_context(|| {
                format!("invalid JSON at {} line {}", path.display(), index + 1)
            })?;
            ensure!(
                value
                    .get("schema_version")
                    .and_then(serde_json::Value::as_u64)
                    == Some(1),
                "unsupported interaction schema at {} line {}",
                path.display(),
                index + 1
            );
            records.push(serde_json::from_value(value).with_context(|| {
                format!(
                    "invalid interaction at {} line {}",
                    path.display(),
                    index + 1
                )
            })?);
        }
        Ok((
            SourceLog {
                path: fs::canonicalize(path)?,
                sha256: sha256_bytes(&raw),
                records: records.len(),
                ignored_tail_bytes: raw.len() - committed,
            },
            records,
        ))
    })();
    let unlock = file.unlock();
    let records = result?;
    unlock?;
    Ok(records)
}

fn normalize(text: &str) -> String {
    text.split(|character: char| !character.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

fn group_records(records: &[InteractionRecord]) -> Vec<String> {
    let mut parents: Vec<_> = (0..records.len()).collect();
    let mut seen = HashMap::new();
    for (index, record) in records.iter().enumerate() {
        let mut keys = vec![format!("transcript:{}", normalize(&record.transcript))];
        if record.transcript.trim().is_empty() {
            keys.clear();
        }
        if let Some(session) = &record.session_id {
            keys.push(format!("session:{session}"));
        }
        for key in keys {
            if let Some(previous) = seen.insert(key, index) {
                let a = root(&mut parents, index);
                let b = root(&mut parents, previous);
                parents[a] = b;
            }
        }
    }
    let mut contents: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
    for (index, record) in records.iter().enumerate() {
        contents
            .entry(root(&mut parents, index))
            .or_default()
            .insert(normalize(&record.transcript));
    }
    let ids: BTreeMap<_, _> = contents
        .into_iter()
        .map(|(group, contents)| {
            (
                group,
                sha256_bytes(
                    contents
                        .into_iter()
                        .collect::<Vec<_>>()
                        .join("\n")
                        .as_bytes(),
                ),
            )
        })
        .collect();
    (0..records.len())
        .map(|index| ids[&root(&mut parents, index)].clone())
        .collect()
}

fn root(parents: &mut [usize], mut index: usize) -> usize {
    while parents[index] != index {
        parents[index] = parents[parents[index]];
        index = parents[index];
    }
    index
}

fn write_jsonl<T: Serialize>(directory: &Path, name: &str, rows: &[T]) -> Result<Artifact> {
    let path = directory.join(name);
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)?;
    let mut writer = BufWriter::new(file);
    for row in rows {
        serde_json::to_writer(&mut writer, row)?;
        writer.write_all(b"\n")?;
    }
    writer.flush()?;
    writer.get_ref().sync_all()?;
    Ok(Artifact {
        path: PathBuf::from(name),
        sha256: sha256_file(&path)?,
        rows: rows.len(),
    })
}

pub fn verify_manifest(path: &Path) -> Result<Manifest> {
    let manifest: Manifest = serde_json::from_reader(File::open(path)?)?;
    ensure!(
        manifest.schema_version == 1,
        "unsupported dataset manifest version"
    );
    ensure!(
        manifest.base_model.sha256 == manifest.base_model_sha256,
        "dataset base model hash fields disagree"
    );
    let directory = path.parent().unwrap_or(Path::new("."));
    for artifact in [&manifest.train, &manifest.heldout, &manifest.events] {
        let mut components = artifact.path.components();
        ensure!(
            matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none(),
            "dataset artifact must be a direct relative filename"
        );
    }
    let mut groups = BTreeSet::new();
    for (split, artifact) in [("train", &manifest.train), ("heldout", &manifest.heldout)] {
        let source = directory.join(&artifact.path);
        ensure!(
            sha256_file(&source)? == artifact.sha256,
            "{split} dataset hash mismatch"
        );
        let mut count = 0;
        for line in fs::read_to_string(&source)?.lines() {
            let row: DatasetRow = serde_json::from_str(line)?;
            ensure!(
                row.schema_version == 1,
                "unsupported {split} row schema version"
            );
            if split == "heldout" && groups.contains(&row.group_id) {
                bail!("train/heldout group leakage detected");
            }
            if split == "train" {
                groups.insert(row.group_id);
            }
            count += 1;
        }
        ensure!(
            count == artifact.rows && count > 0,
            "{split} row count mismatch or empty split"
        );
    }
    ensure!(
        sha256_file(&directory.join(&manifest.events.path))? == manifest.events.sha256,
        "events dataset hash mismatch"
    );
    let mut events = 0;
    for line in fs::read_to_string(directory.join(&manifest.events.path))?.lines() {
        let row: EventRow = serde_json::from_str(line)?;
        ensure!(
            row.schema_version == 1,
            "unsupported event row schema version"
        );
        events += 1;
    }
    ensure!(
        events == manifest.events.rows && events == manifest.source_records,
        "events row count differs from the manifest or source records"
    );
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use home_proto::{SessionId, TurnId};

    fn record(id: &str, transcript: &str, session: Option<&str>) -> InteractionRecord {
        let mut record = InteractionRecord::new(TurnId::new(id).unwrap(), transcript);
        record.session_id = session.map(|session| SessionId::new(session).unwrap());
        record.spoken_response = Some("An audible reply.".into());
        record
    }

    #[test]
    fn duplicate_transcripts_and_their_entire_sessions_share_one_group() {
        let records = vec![
            record("one", "Where is the lamp?", Some("a")),
            record("two", "Turn it on.", Some("a")),
            record("three", "WHERE IS THE LAMP", Some("b")),
            record("four", "Turn it off.", Some("b")),
            record("five", "Unrelated", None),
        ];
        let groups = group_records(&records);
        assert!(groups[..4].iter().all(|group| group == &groups[0]));
        assert_ne!(groups[0], groups[4]);
    }

    #[test]
    fn dataset_keeps_interruption_evidence_and_excludes_private_session_targets() {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().join("base.gguf");
        fs::write(&base, b"a model fingerprint fixture").unwrap();
        let mut records = vec![
            record("one", "Question one", Some("private")),
            record("two", "Remember that my key is purple", Some("private")),
            record("three", "Question three", None),
            record("four", "Question four", None),
            record("five", "Question five", None),
        ];
        records[1].context = serde_json::json!({"route":"remember","user":"alice"});
        records[4].status = TurnStatus::Interrupted;
        records[4].spoken_response = Some("Only this prefix".into());
        records[4].response = "Only this prefix and unheard continuation".into();
        let log = directory.path().join("turns.jsonl");
        let mut file = File::create(&log).unwrap();
        for record in records {
            serde_json::to_writer(&mut file, &record).unwrap();
            file.write_all(b"\n").unwrap();
        }
        file.write_all(b"{partial").unwrap();
        drop(file);
        let output = directory.path().join("dataset");
        let manifest = build(BuildOptions {
            logs: &[log],
            base_model: &base,
            output: &output,
            seed: "test",
            heldout_percent: 20,
            user: None,
        })
        .unwrap();
        assert_eq!(manifest.train.rows + manifest.heldout.rows, 2);
        assert_eq!(manifest.excluded_records["outside_training_scope"], 2);
        assert_eq!(manifest.excluded_records["interrupted"], 1);
        assert_eq!(manifest.inputs[0].ignored_tail_bytes, 8);
        assert!(fs::read_to_string(output.join("events.jsonl"))
            .unwrap()
            .contains("unheard continuation"));
        verify_manifest(&output.join("manifest.json")).unwrap();
        fs::write(output.join("train.jsonl"), b"tampered").unwrap();
        assert!(verify_manifest(&output.join("manifest.json")).is_err());
    }

    #[test]
    fn verification_rejects_non_filename_artifacts_and_incorrect_event_counts() {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().join("base.gguf");
        fs::write(&base, b"model").unwrap();
        let log = directory.path().join("turns.jsonl");
        let mut file = File::create(&log).unwrap();
        for record in [
            record("one", "First question", None),
            record("two", "Second question", None),
        ] {
            serde_json::to_writer(&mut file, &record).unwrap();
            file.write_all(b"\n").unwrap();
        }
        drop(file);
        let output = directory.path().join("dataset");
        let manifest = build(BuildOptions {
            logs: &[log],
            base_model: &base,
            output: &output,
            seed: "paths",
            heldout_percent: 20,
            user: None,
        })
        .unwrap();
        let path = output.join("manifest.json");
        for field in ["train", "heldout", "events"] {
            for invalid in ["..", ".", "/", "nested/file.jsonl", "../events.jsonl"] {
                let mut edited = serde_json::to_value(&manifest).unwrap();
                edited[field]["path"] = serde_json::json!(invalid);
                fs::write(&path, serde_json::to_vec(&edited).unwrap()).unwrap();
                assert!(
                    verify_manifest(&path)
                        .unwrap_err()
                        .to_string()
                        .contains("direct relative filename"),
                    "{field}: {invalid}"
                );
            }
        }
        let mut edited = manifest.clone();
        edited.events.rows += 1;
        fs::write(&path, serde_json::to_vec(&edited).unwrap()).unwrap();
        assert!(verify_manifest(&path)
            .unwrap_err()
            .to_string()
            .contains("events row count"));
        let events = output.join(&manifest.events.path);
        fs::write(&events, b"{}\n").unwrap();
        edited = manifest;
        edited.events.sha256 = sha256_file(&events).unwrap();
        fs::write(&path, serde_json::to_vec(&edited).unwrap()).unwrap();
        assert!(verify_manifest(&path).is_err());
    }
}
