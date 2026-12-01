use crate::{config::Config, print_json, turns};
use anyhow::{ensure, Context, Result};
use home_ai_llm::LlamaCppBackend;
use home_telemetry::InteractionLog;
use serde::Serialize;
use std::{fs, path::Path};

const SHARED_CONTEXT: &str = "This is a short spoken answer for someone doing housework. Use plain language and three brief sentences, with no heading or numbered list. Give three practical ways to ";
const TASKS: &[&str] = &[
    "keep a small kitchen tidy.",
    "save water around the house.",
    "organize a busy entryway.",
    "prepare for a power outage.",
];
const PRIME_TASK: &str = "reduce wasted food at home.";

#[derive(Serialize)]
struct Report<'a> {
    model: &'a str,
    runs_per_mode: u16,
    max_tokens: u32,
    warmup: Row,
    uncached: ModeReport,
    prefix_reused: ModeReport,
}

#[derive(Serialize)]
struct ModeReport {
    ttft_ms: Percentiles,
    generation_tokens_per_second: Percentiles,
    rows: Vec<Row>,
}

#[derive(Serialize)]
struct Percentiles {
    p50: f64,
    p95: f64,
}

#[derive(Serialize)]
struct Row {
    case: usize,
    ttft_ms: f64,
    generation_tokens_per_second: f64,
    generated_tokens: u64,
    prompt_tokens_processed: u64,
    prompt_tokens_cached: Option<u64>,
    prompt_ms: f64,
}

pub async fn run(
    config: &Config,
    runs: u16,
    max_tokens: u32,
    report_path: Option<&Path>,
    max_p95_ttft_ms: Option<f64>,
) -> Result<()> {
    if let Some(limit) = max_p95_ttft_ms {
        ensure!(
            limit.is_finite() && limit > 0.0,
            "TTFT limit must be positive and finite"
        );
    }
    let backend = LlamaCppBackend::new(&config.llm.endpoint)?;
    let mut log = InteractionLog::open(&config.interaction_log)?;
    let mut uncached = Vec::with_capacity(runs.into());
    let mut prefix_reused = Vec::with_capacity(runs.into());
    let prime = format!("{SHARED_CONTEXT}{PRIME_TASK}");
    let warmup = run_sample(
        config,
        &backend,
        &mut log,
        &prime,
        max_tokens,
        0,
        "bench_warmup",
    )
    .await?;

    for round in 0..usize::from(runs) {
        let case = round % TASKS.len();
        let transcript = format!("{SHARED_CONTEXT}{}", TASKS[case]);
        // Alternate order to spread out clock and load drift. Each cached measurement follows
        // a distinct prompt with the same prefix in the same server slot.
        let reuse_order = if round % 2 == 0 {
            [false, true]
        } else {
            [true, false]
        };
        for reuse in reuse_order {
            let kind = if reuse {
                run_sample(config, &backend, &mut log, &prime, 1, case, "bench_prime").await?;
                "bench_reused"
            } else {
                "bench_uncached"
            };
            let row = run_sample(
                config,
                &backend,
                &mut log,
                &transcript,
                max_tokens,
                case,
                kind,
            )
            .await?;
            if reuse {
                prefix_reused.push(row);
            } else {
                uncached.push(row);
            }
        }
    }

    let report = Report {
        model: &config.llm.model_label,
        runs_per_mode: runs,
        max_tokens,
        warmup,
        uncached: ModeReport::new(uncached),
        prefix_reused: ModeReport::new(prefix_reused),
    };
    if let Some(path) = report_path {
        if let Ok(existing_report) = fs::canonicalize(path) {
            ensure!(
                existing_report != fs::canonicalize(&config.interaction_log)?,
                "benchmark report and interaction log must use different files"
            );
        }
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, serde_json::to_vec_pretty(&report)?)
            .with_context(|| format!("write benchmark report {}", path.display()))?;
    }
    print_json(&report)?;
    ensure!(
        report
            .uncached
            .rows
            .iter()
            .all(|row| row.prompt_tokens_cached == Some(0)),
        "server did not report zero cached tokens for every uncached run"
    );
    ensure!(
        report
            .prefix_reused
            .rows
            .iter()
            .all(|row| row.prompt_tokens_cached.unwrap_or_default() > 0),
        "server did not report cached tokens for every prefix-reuse run"
    );
    if let Some(limit) = max_p95_ttft_ms {
        let actual = report.prefix_reused.ttft_ms.p95;
        ensure!(
            actual <= limit,
            "cached p95 TTFT {actual:.2} ms exceeds {limit} ms"
        );
    }
    Ok(())
}

async fn run_sample(
    config: &Config,
    backend: &LlamaCppBackend,
    log: &mut InteractionLog,
    transcript: &str,
    max_tokens: u32,
    case: usize,
    kind: &str,
) -> Result<Row> {
    let sample = turns::run(
        backend,
        &config.llm,
        log,
        turns::TurnInput {
            transcript,
            max_tokens,
            cache_prompt: kind != "bench_uncached",
            kind,
        },
        |_| Ok(()),
    )
    .await?
    .context("benchmark interrupted")?;
    Ok(Row {
        case,
        ttft_ms: sample.ttft_ms,
        generation_tokens_per_second: sample.stats.generation_tokens_per_second,
        generated_tokens: sample.stats.generated_tokens,
        prompt_tokens_processed: sample.stats.prompt_tokens_processed,
        prompt_tokens_cached: sample.stats.prompt_tokens_cached,
        prompt_ms: sample.stats.prompt_ms,
    })
}

impl ModeReport {
    fn new(rows: Vec<Row>) -> Self {
        Self {
            ttft_ms: Percentiles::new(rows.iter().map(|row| row.ttft_ms)),
            generation_tokens_per_second: Percentiles::new(
                rows.iter().map(|row| row.generation_tokens_per_second),
            ),
            rows,
        }
    }
}

impl Percentiles {
    fn new(values: impl Iterator<Item = f64>) -> Self {
        let mut sorted: Vec<_> = values.collect();
        sorted.sort_unstable_by(f64::total_cmp);
        let nearest_rank = |percent: usize| sorted[(sorted.len() * percent).div_ceil(100) - 1];
        Self {
            p50: nearest_rank(50),
            p95: nearest_rank(95),
        }
    }
}
