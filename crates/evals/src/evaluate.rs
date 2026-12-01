use anyhow::{ensure, Context, Result};
use futures_util::StreamExt;
use home_ai_llm::{Backend, CompletionEvent, CompletionRequest, LlamaCppBackend};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Instant,
};

use crate::{
    dataset::verify_manifest,
    hashing::{sha256_bytes, sha256_file},
};

const PREFIX: &str = "<|im_start|>system\nYou are a home voice assistant. Use short conversational sentences without lists, markup, or emoji.<|im_end|>\n<|im_start|>user\n";
const COMPACT_PREFIX: &str =
    "<|im_start|>system\nReply briefly in natural spoken English.<|im_end|>\n<|im_start|>user\n";
const SUFFIX: &str = "<|im_end|>\n<|im_start|>assistant\n<think>\n\n</think>\n\n";

pub fn prompt_config_hash(compact: bool) -> String {
    let prefix = if compact { COMPACT_PREFIX } else { PREFIX };
    sha256_bytes(format!("{prefix}\0{SUFFIX}\0<|im_end|>").as_bytes())
}

pub fn prompt_template(compact: bool) -> (&'static str, &'static str, &'static str) {
    (
        if compact { COMPACT_PREFIX } else { PREFIX },
        SUFFIX,
        "<|im_end|>",
    )
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Quality {
    pub passed: usize,
    pub total: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Stats {
    pub samples: usize,
    pub p50: f64,
    pub p95: f64,
    pub max: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServerBinding {
    pub endpoint: String,
    pub model_path: String,
    pub adapter_paths: Vec<String>,
    pub draft_path: Option<String>,
    pub props_sha256: String,
    #[serde(default)]
    pub speculation_types: String,
    #[serde(default)]
    pub draft_tokens: Option<u32>,
    #[serde(default)]
    pub process: Option<ProcessBinding>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProcessBinding {
    pub executable_sha256: String,
    pub command_line_sha256: String,
    pub draft_path: Option<String>,
    #[serde(default)]
    pub speculation_types: String,
    #[serde(default)]
    pub draft_tokens: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Report {
    pub schema_version: u16,
    pub model_sha256: String,
    pub adapter_sha256: Option<String>,
    pub draft_sha256: Option<String>,
    pub dataset_manifest_sha256: String,
    pub fixtures_sha256: String,
    pub prompt_config_sha256: String,
    pub engine_version: String,
    pub max_tokens: u32,
    pub repeats: u16,
    pub quality: BTreeMap<String, Quality>,
    pub ttft_ms: Stats,
    pub tokens_per_second: Stats,
    pub cases: Vec<CaseResult>,
    pub binding: ServerBinding,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CaseResult {
    pub id: String,
    pub category: String,
    pub repeat: u16,
    pub response: String,
    pub passed: bool,
    pub ttft_ms: f64,
    pub tokens_per_second: f64,
    pub generated_tokens: u64,
    pub prompt_tokens_processed: u64,
    pub prompt_tokens_cached: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GateOutcome {
    pub passed: bool,
    pub reasons: Vec<String>,
    pub improvements: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RepairReport {
    pub schema_version: u16,
    pub model_sha256: String,
    pub adapter_sha256: String,
    pub cases_sha256: String,
    pub engine_version: String,
    pub binding: ServerBinding,
    pub total: usize,
    pub repaired: usize,
    pub repeats: u16,
    pub results: Vec<RepairResult>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RepairResult {
    pub id: String,
    pub repeat: u16,
    pub expected: String,
    pub response: String,
    pub passed: bool,
}

pub struct RepairOptions<'a> {
    pub endpoint: &'a str,
    pub model: &'a Path,
    pub adapter: &'a Path,
    pub cases: &'a Path,
    pub report: &'a Path,
    pub repeats: u16,
}

#[derive(Deserialize)]
struct RepairCase {
    id: String,
    prompt: String,
    completion: String,
}

pub async fn repair(options: RepairOptions<'_>) -> Result<RepairReport> {
    ensure!(
        (1..=20).contains(&options.repeats),
        "repair repeats must be 1–20"
    );
    let (binding, engine_version) =
        binding(options.endpoint, options.model, Some(options.adapter), None).await?;
    let cases: Vec<RepairCase> = fs::read_to_string(options.cases)?
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    ensure!(
        !cases.is_empty() && cases.len() <= 100,
        "repair needs 1–100 development cases"
    );
    let mut ids = std::collections::BTreeSet::new();
    for case in &cases {
        ensure!(
            !case.id.is_empty()
                && ids.insert(&case.id)
                && !case.prompt.is_empty()
                && case.prompt.len() <= 8192
                && !case.completion.trim().is_empty(),
            "invalid or duplicate development repair case"
        );
    }
    let backend = LlamaCppBackend::new(options.endpoint)?;
    let mut results = Vec::new();
    for repeat in 0..options.repeats {
        for case in &cases {
            let request = CompletionRequest {
                prompt: case.prompt.clone(),
                max_tokens: 96,
                cache_prompt: true,
                slot: Some(0),
                stop: vec!["<|im_end|>".into()],
            };
            let mut stream = backend.complete(request).await?;
            let mut response = String::new();
            let mut finished = false;
            while let Some(event) = stream.next().await {
                match event? {
                    CompletionEvent::Text(text) => response.push_str(&text),
                    CompletionEvent::Finished(stats) => {
                        ensure!(
                            !stats.context_truncated,
                            "repair development prompt was truncated"
                        );
                        finished = true;
                    }
                }
            }
            ensure!(finished, "repair stream ended without final timings");
            results.push(RepairResult {
                id: case.id.clone(),
                repeat,
                expected: case.completion.clone(),
                passed: response.trim() == case.completion.trim(),
                response,
            });
        }
    }
    let report = RepairReport {
        schema_version: 1,
        model_sha256: sha256_file(options.model)?,
        adapter_sha256: sha256_file(options.adapter)?,
        cases_sha256: sha256_file(options.cases)?,
        engine_version,
        binding,
        total: results.len(),
        repaired: results.iter().filter(|result| result.passed).count(),
        repeats: options.repeats,
        results,
    };
    if let Some(parent) = options.report.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(options.report, serde_json::to_vec_pretty(&report)?)?;
    Ok(report)
}

pub fn validate_repair(report: &RepairReport) -> Result<()> {
    ensure!(
        report.schema_version == 1
            && report.total > 0
            && report.repeats > 0
            && report.total == report.results.len(),
        "invalid repair report counts"
    );
    let mut ids = std::collections::BTreeSet::new();
    let mut coverage: BTreeMap<&str, usize> = BTreeMap::new();
    for result in &report.results {
        ensure!(
            ids.insert((&result.id, result.repeat)) && result.repeat < report.repeats,
            "duplicate or invalid repair repetitions"
        );
        ensure!(
            !result.expected.trim().is_empty()
                && result.passed == (result.response.trim() == result.expected.trim()),
            "repair result disagrees with its expected response"
        );
        *coverage.entry(&result.id).or_default() += 1;
    }
    ensure!(
        coverage
            .values()
            .all(|count| *count == usize::from(report.repeats)),
        "incomplete repair repetitions"
    );
    let repaired = report.results.iter().filter(|result| result.passed).count();
    ensure!(
        repaired == report.repaired,
        "repair summary disagrees with its cases"
    );
    ensure!(
        repaired == report.total,
        "development failures remain unrepaired ({repaired}/{})",
        report.total
    );
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EvalCase {
    pub id: String,
    pub category: String,
    pub prompt: String,
    pub check: Check,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Check {
    Exact { expected: String },
    Json { expected: Value },
    Contains { all: Vec<String> },
    Speech { max_words: usize },
}

pub struct RunOptions<'a> {
    pub endpoint: &'a str,
    pub model: &'a Path,
    pub adapter: Option<&'a Path>,
    pub draft: Option<&'a Path>,
    pub dataset_manifest: &'a Path,
    pub fixtures: &'a Path,
    pub report: &'a Path,
    pub repeats: u16,
    pub max_tokens: u32,
    pub compact: bool,
}

pub async fn run(options: RunOptions<'_>) -> Result<Report> {
    ensure!(
        (1..=20).contains(&options.repeats),
        "eval repeats must be 1–20"
    );
    ensure!(
        (8..=512).contains(&options.max_tokens),
        "eval max tokens must be 8–512"
    );
    let manifest = verify_manifest(options.dataset_manifest)?;
    let model_sha256 = sha256_file(options.model)?;
    ensure!(
        manifest.base_model_sha256 == model_sha256,
        "evaluation model does not match the dataset's base model"
    );
    let fixtures = load_cases(options.fixtures)?;
    let (binding, engine_version) = bind_server(&options).await?;
    let backend = LlamaCppBackend::new(options.endpoint)?;
    backend.health().await?;
    let prefix = if options.compact {
        COMPACT_PREFIX
    } else {
        PREFIX
    };
    let request = |text: &str| CompletionRequest {
        prompt: format!("{prefix}{text}{SUFFIX}"),
        max_tokens: options.max_tokens,
        cache_prompt: true,
        slot: Some(0),
        stop: vec!["<|im_end|>".into()],
    };
    // Warm the kernel and slot using a prompt outside the scored fixture set.
    let mut warm = backend.complete(request("Say ready in one word.")).await?;
    while let Some(event) = warm.next().await {
        event?;
    }
    let mut cases = Vec::new();
    let mut quality: BTreeMap<String, Quality> = BTreeMap::new();
    for repeat in 0..options.repeats {
        for case in &fixtures {
            let start = Instant::now();
            let mut stream = backend.complete(request(&case.prompt)).await?;
            let mut response = String::new();
            let mut first = None;
            let mut stats = None;
            while let Some(event) = stream.next().await {
                match event? {
                    CompletionEvent::Text(text) => {
                        if !text.is_empty() {
                            first.get_or_insert_with(|| start.elapsed().as_secs_f64() * 1000.0);
                        }
                        response.push_str(&text);
                    }
                    CompletionEvent::Finished(result) => stats = Some(result),
                }
            }
            let stats = stats.context("eval stream ended without generation statistics")?;
            ensure!(!stats.context_truncated, "eval prompt was truncated");
            let ttft_ms = first.context("eval produced no nonempty text")?;
            let passed = check(&case.check, &response);
            let category = quality.entry(case.category.clone()).or_insert(Quality {
                passed: 0,
                total: 0,
            });
            category.total += 1;
            category.passed += usize::from(passed);
            cases.push(CaseResult {
                id: case.id.clone(),
                category: case.category.clone(),
                repeat,
                response,
                passed,
                ttft_ms,
                tokens_per_second: stats.generation_tokens_per_second,
                generated_tokens: stats.generated_tokens,
                prompt_tokens_processed: stats.prompt_tokens_processed,
                prompt_tokens_cached: stats.prompt_tokens_cached,
            });
        }
    }
    let report = Report {
        schema_version: 1,
        model_sha256,
        adapter_sha256: options.adapter.map(sha256_file).transpose()?,
        draft_sha256: options.draft.map(sha256_file).transpose()?,
        dataset_manifest_sha256: sha256_file(options.dataset_manifest)?,
        fixtures_sha256: sha256_file(options.fixtures)?,
        prompt_config_sha256: prompt_config_hash(options.compact),
        engine_version,
        max_tokens: options.max_tokens,
        repeats: options.repeats,
        ttft_ms: stats(cases.iter().map(|case| case.ttft_ms))?,
        tokens_per_second: stats(cases.iter().map(|case| case.tokens_per_second))?,
        quality,
        cases,
        binding,
    };
    if let Some(parent) = options.report.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(options.report, serde_json::to_vec_pretty(&report)?)?;
    Ok(report)
}

pub fn compare(baseline: &Report, candidate: &Report) -> GateOutcome {
    let mut reasons = Vec::new();
    let mut improvements = Vec::new();
    reasons.extend(
        validate_report(baseline)
            .into_iter()
            .map(|reason| format!("baseline {reason}")),
    );
    reasons.extend(
        validate_report(candidate)
            .into_iter()
            .map(|reason| format!("candidate {reason}")),
    );
    if baseline.schema_version != 1 || candidate.schema_version != 1 {
        reasons.push("unsupported evaluation report version".into());
    }
    if baseline.model_sha256 != candidate.model_sha256 {
        reasons.push("base model hashes differ".into());
    }
    if baseline.dataset_manifest_sha256 != candidate.dataset_manifest_sha256 {
        reasons.push("dataset manifest hashes differ".into());
    }
    if baseline.fixtures_sha256 != candidate.fixtures_sha256 {
        reasons.push("evaluation fixture hashes differ".into());
    }
    if baseline.prompt_config_sha256 != candidate.prompt_config_sha256 {
        reasons.push("prompt configuration hashes differ".into());
    }
    if baseline.engine_version != candidate.engine_version {
        reasons.push("inference engine versions differ".into());
    }
    if let (Some(before), Some(after)) = (&baseline.binding.process, &candidate.binding.process) {
        if before.executable_sha256 != after.executable_sha256 {
            reasons.push("inference engine executable hashes differ".into());
        }
    }
    if baseline.max_tokens != candidate.max_tokens || baseline.repeats != candidate.repeats {
        reasons.push("evaluation generation budgets differ".into());
    }
    let coverage = |report: &Report| {
        report
            .cases
            .iter()
            .map(|case| (case.id.clone(), case.category.clone(), case.repeat))
            .collect::<std::collections::BTreeSet<_>>()
    };
    if coverage(baseline) != coverage(candidate) {
        reasons.push("evaluation case identities or repetitions differ".into());
    }
    if baseline.quality.keys().collect::<Vec<_>>() != candidate.quality.keys().collect::<Vec<_>>() {
        reasons.push("evaluation category coverage differs".into());
    }
    for (name, before) in &baseline.quality {
        match candidate.quality.get(name) {
            Some(after) if after.total == before.total && after.total > 0 => {
                if after.passed < before.passed {
                    reasons.push(format!(
                        "{name} quality regressed from {}/{} to {}/{}",
                        before.passed, before.total, after.passed, after.total
                    ));
                }
                if after.passed > before.passed {
                    improvements.push(format!(
                        "{name} quality improved by {} cases",
                        after.passed - before.passed
                    ));
                }
            }
            _ => reasons.push(format!("{name} case counts differ or are empty")),
        }
    }
    let latency = candidate.ttft_ms.p95;
    if !latency.is_finite()
        || latency <= 0.0
        || latency > 300.0
        || latency > baseline.ttft_ms.p95 * 1.10
    {
        reasons
            .push("p95 time to first token exceeded 300 ms or regressed by more than 10%".into());
    }
    if latency.is_finite() && latency < baseline.ttft_ms.p95 * 0.98 {
        improvements.push("p95 time to first token improved by at least 2%".into());
    }
    if !candidate.tokens_per_second.p50.is_finite()
        || candidate.tokens_per_second.p50 < baseline.tokens_per_second.p50 * 0.90
    {
        reasons.push("median decode throughput regressed by more than 10%".into());
    }
    if candidate.tokens_per_second.p50 > baseline.tokens_per_second.p50 * 1.02 {
        improvements.push("median decode throughput improved by at least 2%".into());
    }
    if improvements.is_empty() {
        reasons.push("candidate showed no measured quality or latency improvement".into());
    }
    GateOutcome {
        passed: reasons.is_empty(),
        reasons,
        improvements,
    }
}

fn validate_report(report: &Report) -> Vec<String> {
    let mut reasons = Vec::new();
    if report.repeats == 0 || report.cases.is_empty() {
        reasons.push("has no scored cases or repetitions".into());
    }
    for hash in [
        &report.model_sha256,
        &report.dataset_manifest_sha256,
        &report.fixtures_sha256,
        &report.prompt_config_sha256,
    ]
    .into_iter()
    .chain(report.adapter_sha256.iter())
    .chain(report.draft_sha256.iter())
    {
        if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            reasons.push("contains an invalid artifact fingerprint".into());
            break;
        }
    }
    let mut quality: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut ids = std::collections::BTreeSet::new();
    let mut repeated: BTreeMap<&str, usize> = BTreeMap::new();
    for case in &report.cases {
        if !ids.insert((&case.id, case.repeat)) || case.repeat >= report.repeats {
            reasons.push("has duplicate or out-of-range case repetitions".into());
        }
        *repeated.entry(&case.id).or_default() += 1;
        let counts = quality.entry(case.category.clone()).or_default();
        counts.0 += usize::from(case.passed);
        counts.1 += 1;
    }
    if repeated
        .values()
        .any(|count| *count != usize::from(report.repeats))
    {
        reasons.push("has incomplete case repetitions".into());
    }
    let totals: BTreeMap<_, _> = report
        .quality
        .iter()
        .map(|(name, value)| (name.clone(), (value.passed, value.total)))
        .collect();
    if quality != totals {
        reasons.push("quality totals do not match the scored cases".into());
    }
    for category in ["tools", "math", "spoken_style", "coding", "regression"] {
        if quality.get(category).is_none_or(|(_, total)| *total == 0) {
            reasons.push(format!("has no {category} cases"));
        }
    }
    for (name, values, recorded) in [
        (
            "time to first token",
            report
                .cases
                .iter()
                .map(|case| case.ttft_ms)
                .collect::<Vec<_>>(),
            &report.ttft_ms,
        ),
        (
            "decode throughput",
            report
                .cases
                .iter()
                .map(|case| case.tokens_per_second)
                .collect::<Vec<_>>(),
            &report.tokens_per_second,
        ),
    ] {
        match stats(values.into_iter()) {
            Ok(actual)
                if actual.samples == recorded.samples
                    && actual.p50 == recorded.p50
                    && actual.p95 == recorded.p95
                    && actual.max == recorded.max => {}
            _ => reasons.push(format!(
                "{name} summary does not match its finite measured samples"
            )),
        }
    }
    reasons
}

pub fn load_cases(path: &Path) -> Result<Vec<EvalCase>> {
    let mut ids = std::collections::BTreeSet::new();
    let cases: Vec<EvalCase> = fs::read_to_string(path)?
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    ensure!(
        !cases.is_empty() && cases.len() <= 500,
        "choose 1–500 evaluation cases"
    );
    for case in &cases {
        ensure!(
            !case.id.is_empty() && ids.insert(&case.id),
            "evaluation IDs must be unique and nonempty"
        );
        ensure!(
            !case.prompt.is_empty() && case.prompt.len() <= 8192 && !case.prompt.contains("<|"),
            "invalid evaluation prompt"
        );
    }
    Ok(cases)
}

fn check(check: &Check, response: &str) -> bool {
    match check {
        Check::Exact { expected } => response.trim() == expected.trim(),
        Check::Json { expected } => {
            serde_json::from_str::<Value>(response.trim()).is_ok_and(|actual| actual == *expected)
        }
        Check::Contains { all } => {
            !all.is_empty()
                && all
                    .iter()
                    .all(|part| response.to_lowercase().contains(&part.to_lowercase()))
        }
        Check::Speech { max_words } => {
            let words = response.split_whitespace().count();
            words > 0
                && words <= *max_words
                && !response.contains(['#', '*', '`'])
                && !response.lines().any(|line| {
                    let line = line.trim_start();
                    line.starts_with(['-', '•'])
                        || line.as_bytes().first().is_some_and(u8::is_ascii_digit)
                            && line.contains(". ")
                })
        }
    }
}

fn stats(values: impl Iterator<Item = f64>) -> Result<Stats> {
    let mut values: Vec<_> = values.collect();
    ensure!(
        !values.is_empty()
            && values
                .iter()
                .all(|value| value.is_finite() && *value >= 0.0),
        "invalid or empty timing samples"
    );
    values.sort_unstable_by(f64::total_cmp);
    let rank = |percent: usize| values[(values.len() * percent).div_ceil(100) - 1];
    Ok(Stats {
        samples: values.len(),
        p50: rank(50),
        p95: rank(95),
        max: *values.last().expect("nonempty samples"),
    })
}

async fn bind_server(options: &RunOptions<'_>) -> Result<(ServerBinding, String)> {
    binding(
        options.endpoint,
        options.model,
        options.adapter,
        options.draft,
    )
    .await
}

pub async fn verify_binding(
    endpoint: &str,
    model: &Path,
    adapter: Option<&Path>,
    draft: Option<&Path>,
) -> Result<ServerBinding> {
    Ok(binding(endpoint, model, adapter, draft).await?.0)
}

async fn binding(
    endpoint: &str,
    expected_model: &Path,
    expected_adapter: Option<&Path>,
    expected_draft: Option<&Path>,
) -> Result<(ServerBinding, String)> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(10))
        .build()?;
    let endpoint = endpoint.trim_end_matches('/');
    // LlamaCppBackend validates loopback transport before any HTTP request here.
    let _ = LlamaCppBackend::new(endpoint)?;
    let props: Value = client
        .get(format!("{endpoint}/props"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(
        props
            .pointer("/default_generation_settings/params/temperature")
            .and_then(Value::as_f64)
            == Some(0.0),
        "quality evaluation requires deterministic temperature zero"
    );
    let model = find_string(&props, &["model_path", "model"])
        .context("server /props did not expose its loaded model path")?;
    ensure!(
        same_file_name(model, expected_model),
        "loaded server model {model:?} does not match {}",
        expected_model.display()
    );
    let adapters: Value = client
        .get(format!("{endpoint}/lora-adapters"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let adapters = adapters
        .as_array()
        .context("server returned invalid adapter state")?;
    let active: Vec<_> = adapters
        .iter()
        .filter(|adapter| {
            adapter
                .get("scale")
                .and_then(Value::as_f64)
                .is_some_and(|scale| scale != 0.0)
        })
        .collect();
    if let Some(path) = expected_adapter {
        ensure!(
            active.len() == 1,
            "expected exactly one active server adapter"
        );
        let actual = active[0]
            .get("path")
            .and_then(Value::as_str)
            .context("active adapter path unavailable")?;
        ensure!(
            same_file_name(actual, path),
            "loaded adapter path differs from the evaluated artifact"
        );
        ensure!(
            active[0].get("scale").and_then(Value::as_f64) == Some(1.0),
            "evaluated adapter scale must be one"
        );
    } else {
        ensure!(active.is_empty(), "baseline server has active adapters");
    }
    let process = inspect_process(endpoint)?;
    let (speculation_types, draft_tokens) = speculation_profile(&props, process.as_ref())?;
    let draft_path = find_string(&props, &["model_draft", "draft_model", "draft_model_path"])
        .map(str::to_owned)
        .or_else(|| {
            process
                .as_ref()
                .and_then(|process| process.draft_path.clone())
        });
    if let Some(path) = expected_draft {
        ensure!(
            draft_path
                .as_deref()
                .is_some_and(|actual| same_file_name(actual, path)),
            "server /props cannot verify the requested draft model"
        );
    } else {
        ensure!(
            draft_path.as_ref().is_none_or(String::is_empty),
            "server has an unexpected draft model"
        );
    }
    let engine_version = find_string(&props, &["build_info", "version"])
        .context("server build version is unavailable")?
        .to_owned();
    Ok((
        ServerBinding {
            endpoint: endpoint.into(),
            model_path: model.into(),
            adapter_paths: active
                .iter()
                .filter_map(|adapter| {
                    adapter
                        .get("path")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect(),
            draft_path,
            props_sha256: sha256_bytes(&serde_json::to_vec(&props)?),
            speculation_types,
            draft_tokens,
            process,
        },
        engine_version,
    ))
}

fn find_string<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .or_else(|| {
            value.as_object()?.values().find_map(|child| {
                child
                    .is_object()
                    .then(|| find_string(child, keys))
                    .flatten()
            })
        })
}

fn same_file_name(actual: &str, expected: &Path) -> bool {
    let actual = PathBuf::from(actual);
    fs::canonicalize(&actual)
        .ok()
        .zip(fs::canonicalize(expected).ok())
        .is_some_and(|(actual, expected)| actual == expected)
}

fn speculation_profile(
    props: &Value,
    process: Option<&ProcessBinding>,
) -> Result<(String, Option<u32>)> {
    let params = props.pointer("/default_generation_settings/params");
    let types = params
        .and_then(|params| params.get("speculative.types"))
        .and_then(Value::as_str)
        .filter(|types| !types.is_empty())
        .or_else(|| {
            process
                .map(|process| process.speculation_types.as_str())
                .filter(|types| !types.is_empty())
        })
        .unwrap_or("none")
        .to_owned();
    let tokens = [
        "speculative.n_max",
        "speculative.draft.n_max",
        "speculative.draft_n_max",
        "spec_draft_n_max",
    ]
    .into_iter()
    .find_map(|key| params.and_then(|params| params.get(key)))
    .map(|value| {
        let value = value
            .as_u64()
            .context("server draft width must be a positive integer")?;
        u32::try_from(value)
            .ok()
            .filter(|value| *value > 0)
            .context("server draft width must fit a positive u32")
    })
    .transpose()?
    .or_else(|| process.and_then(|process| process.draft_tokens));
    Ok((types, tokens))
}

#[cfg(any(windows, test))]
fn argument_value(arguments: &[String], flags: &[&str]) -> Option<String> {
    arguments.iter().enumerate().find_map(|(index, argument)| {
        if flags.contains(&argument.as_str()) {
            return arguments.get(index + 1).cloned();
        }
        argument
            .split_once('=')
            .filter(|(flag, _)| flags.contains(flag))
            .map(|(_, value)| value.to_owned())
    })
}

#[cfg(windows)]
fn inspect_process(endpoint: &str) -> Result<Option<ProcessBinding>> {
    use std::os::windows::process::CommandExt;
    let url = reqwest::Url::parse(endpoint)?;
    let port = url
        .port_or_known_default()
        .context("evaluation endpoint has no port")?;
    let script = format!("$ErrorActionPreference='Stop'; $owners=@(Get-NetTCPConnection -State Listen -LocalPort {port} | Select-Object -ExpandProperty OwningProcess -Unique); if ($owners.Count -ne 1) {{ throw 'Expected one inference listener' }}; $proc=Get-CimInstance Win32_Process -Filter ('ProcessId = '+$owners[0]); [pscustomobject]@{{path=$proc.ExecutablePath; command=$proc.CommandLine}} | ConvertTo-Json -Compress");
    let output = std::process::Command::new("powershell.exe")
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &script,
        ])
        .creation_flags(0x08000000)
        .output()
        .context("inspect the local inference process")?;
    ensure!(
        output.status.success(),
        "could not verify the listener's inference process"
    );
    let process: Value = serde_json::from_slice(&output.stdout)?;
    let path = process
        .get("path")
        .and_then(Value::as_str)
        .context("server executable path unavailable")?;
    let line = process
        .get("command")
        .and_then(Value::as_str)
        .context("server command line unavailable")?;
    let arguments = windows_arguments(line)?;
    let draft_path = argument_value(&arguments, &["--model-draft", "-md"]);
    let speculation_types = argument_value(&arguments, &["--spec-type"]).unwrap_or_default();
    let draft_tokens = argument_value(&arguments, &["--spec-draft-n-max"])
        .map(|value| {
            value
                .parse::<u32>()
                .ok()
                .filter(|value| *value > 0)
                .context("invalid draft width in server command line")
        })
        .transpose()?;
    Ok(Some(ProcessBinding {
        executable_sha256: sha256_file(Path::new(path))?,
        command_line_sha256: sha256_bytes(line.as_bytes()),
        draft_path,
        speculation_types,
        draft_tokens,
    }))
}

#[cfg(not(windows))]
fn inspect_process(_endpoint: &str) -> Result<Option<ProcessBinding>> {
    Ok(None)
}

#[cfg(windows)]
fn windows_arguments(line: &str) -> Result<Vec<String>> {
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn CommandLineToArgvW(line: *const u16, count: *mut i32) -> *mut *mut u16;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(memory: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    }
    let line: Vec<_> = line.encode_utf16().chain(Some(0)).collect();
    let mut count = 0;
    // Win32 owns one contiguous argument allocation until LocalFree.
    let allocation = unsafe { CommandLineToArgvW(line.as_ptr(), &mut count) };
    ensure!(
        !allocation.is_null() && count > 0,
        "could not parse server command line"
    );
    let mut arguments = Vec::with_capacity(count as usize);
    for argument in unsafe { std::slice::from_raw_parts(allocation, count as usize) } {
        let mut len = 0;
        while unsafe { *argument.add(len) } != 0 {
            len += 1;
        }
        arguments.push(String::from_utf16_lossy(unsafe {
            std::slice::from_raw_parts(*argument, len)
        }));
    }
    unsafe {
        LocalFree(allocation.cast());
    }
    Ok(arguments)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report() -> Report {
        let categories = ["tools", "math", "spoken_style", "coding", "regression"];
        let cases: Vec<_> = categories
            .iter()
            .map(|category| CaseResult {
                id: (*category).into(),
                category: (*category).into(),
                repeat: 0,
                response: "answer".into(),
                passed: true,
                ttft_ms: 10.0,
                tokens_per_second: 100.0,
                generated_tokens: 1,
                prompt_tokens_processed: 1,
                prompt_tokens_cached: Some(0),
            })
            .collect();
        Report {
            schema_version: 1,
            model_sha256: "a".repeat(64),
            adapter_sha256: None,
            draft_sha256: None,
            dataset_manifest_sha256: "b".repeat(64),
            fixtures_sha256: "c".repeat(64),
            prompt_config_sha256: "d".repeat(64),
            engine_version: "test".into(),
            max_tokens: 96,
            repeats: 1,
            quality: categories
                .into_iter()
                .map(|category| {
                    (
                        category.into(),
                        Quality {
                            passed: 1,
                            total: 1,
                        },
                    )
                })
                .collect(),
            ttft_ms: stats(cases.iter().map(|case| case.ttft_ms)).unwrap(),
            tokens_per_second: stats(cases.iter().map(|case| case.tokens_per_second)).unwrap(),
            cases,
            binding: ServerBinding {
                endpoint: "http://127.0.0.1:8080".into(),
                model_path: "base.gguf".into(),
                adapter_paths: vec![],
                draft_path: None,
                props_sha256: "e".repeat(64),
                speculation_types: "none".into(),
                draft_tokens: None,
                process: None,
            },
        }
    }

    #[test]
    fn gate_rejects_unchanged_invalid_or_regressed_evidence() {
        let baseline = report();
        assert!(!compare(&baseline, &baseline).passed);
        let mut improved = baseline.clone();
        for case in &mut improved.cases {
            case.ttft_ms = 8.0;
        }
        improved.ttft_ms = stats(improved.cases.iter().map(|case| case.ttft_ms)).unwrap();
        assert!(compare(&baseline, &improved).passed);
        let mut fake = improved.clone();
        fake.quality.get_mut("math").unwrap().total = 0;
        assert!(!compare(&baseline, &fake).passed);
        fake = improved.clone();
        fake.cases[0].ttft_ms = f64::NAN;
        assert!(!compare(&baseline, &fake).passed);
        fake = improved;
        fake.cases[0].passed = false;
        fake.quality.get_mut("tools").unwrap().passed = 0;
        assert!(!compare(&baseline, &fake).passed);
    }

    #[test]
    fn repair_gate_recomputes_answers_and_repetition_coverage() {
        let binding = report().binding;
        let mut repair = RepairReport {
            schema_version: 1,
            model_sha256: "a".repeat(64),
            adapter_sha256: "b".repeat(64),
            cases_sha256: "c".repeat(64),
            engine_version: "test".into(),
            binding,
            total: 1,
            repaired: 1,
            repeats: 1,
            results: vec![RepairResult {
                id: "development".into(),
                repeat: 0,
                expected: "30".into(),
                response: "24".into(),
                passed: true,
            }],
        };
        assert!(validate_repair(&repair).is_err());
        repair.results[0].response = "30".into();
        assert!(validate_repair(&repair).is_ok());
        repair.repeats = 3;
        assert!(validate_repair(&repair).is_err());
    }

    #[test]
    fn speculation_profile_binds_props_and_actual_process_arguments() {
        let arguments = vec![
            "llama-server.exe".into(),
            "--model-draft=C:\\Models\\draft.gguf".into(),
            "--spec-type".into(),
            "draft-simple,ngram-simple".into(),
            "--spec-draft-n-max".into(),
            "8".into(),
        ];
        let process = ProcessBinding {
            executable_sha256: "a".repeat(64),
            command_line_sha256: "b".repeat(64),
            draft_path: argument_value(&arguments, &["--model-draft", "-md"]),
            speculation_types: argument_value(&arguments, &["--spec-type"]).unwrap(),
            draft_tokens: argument_value(&arguments, &["--spec-draft-n-max"])
                .and_then(|value| value.parse().ok()),
        };
        assert_eq!(
            process.draft_path.as_deref(),
            Some("C:\\Models\\draft.gguf")
        );
        assert_eq!(
            speculation_profile(&serde_json::json!({}), Some(&process)).unwrap(),
            ("draft-simple,ngram-simple".into(), Some(8))
        );
        let props = serde_json::json!({"default_generation_settings":{"params":{"speculative.types":"draft-simple", "speculative.draft.n_max":3}}});
        assert_eq!(
            speculation_profile(&props, Some(&process)).unwrap(),
            ("draft-simple".into(), Some(3))
        );
        let invalid =
            serde_json::json!({"default_generation_settings":{"params":{"speculative.n_max":0}}});
        assert!(speculation_profile(&invalid, Some(&process)).is_err());
        let old = serde_json::json!({"endpoint":"http://127.0.0.1:8080", "model_path":"model.gguf", "adapter_paths":[], "draft_path":null, "props_sha256":"a".repeat(64)});
        let old: ServerBinding = serde_json::from_value(old).unwrap();
        assert!(old.speculation_types.is_empty() && old.draft_tokens.is_none());
    }
}
