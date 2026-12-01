use anyhow::{ensure, Result};
use clap::{Parser, Subcommand};
use home_evals::{
    dataset::{self, BuildOptions},
    evaluate::{self, RepairOptions, Report, RunOptions},
};
use std::{fs, path::PathBuf};

#[derive(Parser)]
#[command(about = "Local interaction datasets and model quality/latency gates")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Dataset {
        #[arg(long)]
        base_model: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long, default_value = "home-ai-v1")]
        seed: String,
        #[arg(long, default_value_t = 20)]
        heldout_percent: u8,
        /// Include only this user's private records in a scoped dataset.
        #[arg(long)]
        user: Option<String>,
        #[arg(required = true)]
        logs: Vec<PathBuf>,
    },
    Verify {
        manifest: PathBuf,
    },
    Run {
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        endpoint: String,
        #[arg(long)]
        model: PathBuf,
        #[arg(long)]
        adapter: Option<PathBuf>,
        #[arg(long)]
        draft: Option<PathBuf>,
        #[arg(long)]
        dataset_manifest: PathBuf,
        #[arg(long, default_value = "crates/evals/fixtures/quality.jsonl")]
        fixtures: PathBuf,
        #[arg(long)]
        report: PathBuf,
        #[arg(long, default_value_t = 3)]
        repeats: u16,
        #[arg(long, default_value_t = 96)]
        max_tokens: u32,
        /// Measure the compact system prompt used by compact adapter training.
        #[arg(long)]
        compact: bool,
    },
    Compare {
        #[arg(long)]
        baseline: PathBuf,
        #[arg(long)]
        candidate: PathBuf,
        #[arg(long)]
        report: PathBuf,
    },
    Repair {
        #[arg(long, default_value = "http://127.0.0.1:8082")]
        endpoint: String,
        #[arg(long)]
        model: PathBuf,
        #[arg(long)]
        adapter: PathBuf,
        #[arg(long)]
        cases: PathBuf,
        #[arg(long)]
        report: PathBuf,
        #[arg(long, default_value_t = 3)]
        repeats: u16,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Repair {
            endpoint,
            model,
            adapter,
            cases,
            report,
            repeats,
        } => {
            let result = evaluate::repair(RepairOptions {
                endpoint: &endpoint,
                model: &model,
                adapter: &adapter,
                cases: &cases,
                report: &report,
                repeats,
            })
            .await?;
            println!("{}", serde_json::to_string_pretty(&result)?);
            evaluate::validate_repair(&result)?;
        }
        Command::Dataset {
            base_model,
            output,
            seed,
            heldout_percent,
            user,
            logs,
        } => {
            let result = dataset::build(BuildOptions {
                logs: &logs,
                base_model: &base_model,
                output: &output,
                seed: &seed,
                heldout_percent,
                user: user.as_deref(),
            })?;
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
        Command::Verify { manifest } => {
            println!(
                "{}",
                serde_json::to_string_pretty(&dataset::verify_manifest(&manifest)?)?
            );
        }
        Command::Run {
            endpoint,
            model,
            adapter,
            draft,
            dataset_manifest,
            fixtures,
            report,
            repeats,
            max_tokens,
            compact,
        } => {
            let result = evaluate::run(RunOptions {
                endpoint: &endpoint,
                model: &model,
                adapter: adapter.as_deref(),
                draft: draft.as_deref(),
                dataset_manifest: &dataset_manifest,
                fixtures: &fixtures,
                report: &report,
                repeats,
                max_tokens,
                compact,
            })
            .await?;
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
        Command::Compare {
            baseline,
            candidate,
            report,
        } => {
            let baseline: Report = serde_json::from_slice(&fs::read(baseline)?)?;
            let candidate: Report = serde_json::from_slice(&fs::read(candidate)?)?;
            let result = evaluate::compare(&baseline, &candidate);
            if let Some(parent) = report.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(report, serde_json::to_vec_pretty(&result)?)?;
            println!("{}", serde_json::to_string_pretty(&result)?);
            ensure!(result.passed, "candidate did not clear promotion gates");
        }
    }
    Ok(())
}
