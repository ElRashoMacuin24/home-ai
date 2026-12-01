use crate::{read_json, Candidate, CandidateKind, GateReceipt, Registry};
use anyhow::{ensure, Context, Result};
use home_evals::evaluate::{GateOutcome, Report};
use std::path::Path;

pub fn compare(baseline: &Path, candidate: &Path) -> Result<GateOutcome> {
    let baseline: Report = read_json(baseline)?;
    let candidate: Report = read_json(candidate)?;
    Ok(home_evals::evaluate::compare(&baseline, &candidate))
}

pub fn compare_candidate(
    registry: &Registry,
    id: &str,
    baseline: &Path,
    candidate: &Path,
    repair: Option<&Path>,
) -> Result<GateOutcome> {
    let manifest = registry
        .candidates
        .get(id)
        .context("candidate is not registered")?;
    let mut baseline_report: Report = read_json(baseline)?;
    let candidate_report: Report = read_json(candidate)?;
    let training = manifest
        .training
        .as_ref()
        .map(|artifact| read_json::<serde_json::Value>(&artifact.path))
        .transpose()?;
    let compact = training
        .as_ref()
        .and_then(|value| value.get("compact_prompt"))
        .and_then(serde_json::Value::as_bool)
        == Some(true);
    // The compact deployment changes the system prefix deliberately. Its fixture
    // questions, checks, budgets and engine still match the active baseline.
    if compact
        && baseline_report.prompt_config_sha256 == home_evals::evaluate::prompt_config_hash(false)
        && candidate_report.prompt_config_sha256 == home_evals::evaluate::prompt_config_hash(true)
    {
        baseline_report
            .prompt_config_sha256
            .clone_from(&candidate_report.prompt_config_sha256);
    }
    let mut outcome = home_evals::evaluate::compare(&baseline_report, &candidate_report);
    if manifest.kind == CandidateKind::Draft {
        if candidate_report.binding.speculation_types.is_empty()
            || candidate_report.binding.speculation_types == "none"
            || !candidate_report
                .binding
                .draft_tokens
                .is_some_and(|width| (1..=16).contains(&width))
        {
            outcome.passed = false;
            outcome
                .reasons
                .push("draft evaluation is missing a verified decoding profile".into());
        }
        let target: std::collections::BTreeMap<_, _> = baseline_report
            .cases
            .iter()
            .map(|case| ((&case.id, case.repeat), &case.response))
            .collect();
        if candidate_report
            .cases
            .iter()
            .any(|case| target.get(&(&case.id, case.repeat)).copied() != Some(&case.response))
        {
            outcome.passed = false;
            outcome
                .reasons
                .push("draft generation differed from the target's greedy output".into());
        }
    }
    if manifest.kind == CandidateKind::Surgery {
        let training: serde_json::Value = read_json(
            &manifest
                .training
                .as_ref()
                .context("surgery manifest is missing")?
                .path,
        )?;
        let failures = training
            .pointer("/surgery/failures_sha256")
            .and_then(serde_json::Value::as_str)
            .context("surgery lacks the failure-case fingerprint")?;
        let repaired = if let Some(path) = repair {
            let report: home_evals::evaluate::RepairReport = read_json(path)?;
            report.model_sha256 == manifest.base.sha256
                && report.adapter_sha256 == manifest.artifact.sha256
                && report.cases_sha256 == failures
                && home_evals::evaluate::validate_repair(&report).is_ok()
        } else {
            false
        };
        if !repaired {
            outcome.passed = false;
            outcome
                .reasons
                .push("experimental surgery did not repair every bound development failure".into());
        }
    }
    Ok(outcome)
}

pub(crate) fn validate(registry: &Registry, receipt: &GateReceipt) -> Result<()> {
    let baseline = registry
        .candidates
        .get(&receipt.baseline)
        .context("gate baseline is missing")?;
    let candidate = registry
        .candidates
        .get(&receipt.candidate)
        .context("gate candidate is missing")?;
    ensure!(
        candidate.id != baseline.id,
        "candidate must differ from the baseline"
    );
    let baseline_report: Report = read_json(&receipt.baseline_report.path)?;
    let candidate_report: Report = read_json(&receipt.candidate_report.path)?;
    match_artifact(baseline, &baseline_report)?;
    match_artifact(candidate, &candidate_report)?;
    let outcome = compare_candidate(
        registry,
        &receipt.candidate,
        &receipt.baseline_report.path,
        &receipt.candidate_report.path,
        receipt
            .repair_report
            .as_ref()
            .map(|artifact| artifact.path.as_path()),
    )?;
    ensure!(
        receipt.passed == outcome.passed && receipt.outcome == serde_json::to_value(outcome)?,
        "gate receipt does not match the recorded evaluations"
    );
    Ok(())
}

fn match_artifact(candidate: &Candidate, report: &Report) -> Result<()> {
    ensure!(
        candidate.base.sha256 == report.model_sha256,
        "evaluation used a different target model"
    );
    match candidate.kind {
        CandidateKind::Baseline => {
            ensure!(
                report.adapter_sha256.is_none() && report.draft_sha256.is_none(),
                "baseline evaluation has an adapter or draft attached"
            );
            ensure!(
                report.prompt_config_sha256 == home_evals::evaluate::prompt_config_hash(false),
                "baseline evaluation uses a different deployment prompt"
            );
        }
        CandidateKind::Lora | CandidateKind::Surgery => {
            ensure!(
                report.adapter_sha256.as_deref() == Some(&candidate.artifact.sha256),
                "evaluation used a different adapter"
            );
            ensure!(
                report.draft_sha256.is_none(),
                "evaluate the adapter independently of draft changes"
            );
        }
        CandidateKind::Draft => {
            ensure!(
                report.draft_sha256.as_deref() == Some(&candidate.artifact.sha256),
                "evaluation used a different draft"
            );
            ensure!(
                report.adapter_sha256.is_none(),
                "evaluate the draft independently of adapter changes"
            );
        }
    }
    if let Some(dataset) = &candidate.dataset {
        ensure!(
            dataset.sha256 == report.dataset_manifest_sha256,
            "evaluation used a different held-out dataset"
        );
    }
    if let Some(training) = &candidate.training {
        let manifest: serde_json::Value = read_json(&training.path)?;
        let compact = manifest
            .get("compact_prompt")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        ensure!(
            report.prompt_config_sha256 == home_evals::evaluate::prompt_config_hash(compact),
            "evaluation used a different prompt from the candidate deployment"
        );
    }
    Ok(())
}
