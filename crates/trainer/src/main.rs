use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use home_trainer::{Artifact, Candidate, CandidateKind, GateReceipt, Registry};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    version,
    about = "Local training candidate registry, evaluation gates, and rollback"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, ValueEnum)]
enum Kind {
    Lora,
    Draft,
    Surgery,
}

impl From<Kind> for CandidateKind {
    fn from(kind: Kind) -> Self {
        match kind {
            Kind::Lora => Self::Lora,
            Kind::Draft => Self::Draft,
            Kind::Surgery => Self::Surgery,
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Run the local CUDA training engine on an immutable dataset build.
    Train {
        #[arg(long, value_enum)]
        kind: Kind,
        #[arg(long)]
        dataset: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long, default_value_t = 40, value_parser = clap::value_parser!(u32).range(1..=10000))]
        steps: u32,
        #[arg(long)]
        compact: bool,
        #[arg(long)]
        failures: Option<PathBuf>,
        #[arg(long)]
        proposal: Option<PathBuf>,
        #[arg(long, default_value_t = 0.0003)]
        learning_rate: f64,
        #[arg(long)]
        model: Option<PathBuf>,
        #[arg(long, default_value = ".local/training-venv/Scripts/python.exe")]
        python: PathBuf,
    },
    Init {
        #[arg(long)]
        registry: PathBuf,
        #[arg(long, default_value = "baseline")]
        id: String,
        #[arg(long)]
        model: PathBuf,
    },
    Stage {
        #[arg(long)]
        registry: PathBuf,
        #[arg(long)]
        id: String,
        #[arg(long, value_enum)]
        kind: Kind,
        #[arg(long)]
        base: PathBuf,
        #[arg(long)]
        artifact: PathBuf,
        #[arg(long)]
        dataset_manifest: PathBuf,
        #[arg(long)]
        training_manifest: PathBuf,
    },
    Gate {
        #[arg(long)]
        registry: PathBuf,
        #[arg(long)]
        candidate: String,
        #[arg(long)]
        baseline_report: PathBuf,
        #[arg(long)]
        candidate_report: PathBuf,
        #[arg(long)]
        repair_report: Option<PathBuf>,
    },
    Promote {
        #[arg(long)]
        registry: PathBuf,
        #[arg(long)]
        candidate: String,
    },
    Rollback {
        #[arg(long)]
        registry: PathBuf,
        #[arg(long)]
        expected_current: Option<String>,
    },
    Deployment {
        #[arg(long)]
        registry: PathBuf,
    },
    Status {
        #[arg(long)]
        registry: PathBuf,
    },
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Train {
            kind,
            dataset,
            output,
            steps,
            compact,
            failures,
            proposal,
            learning_rate,
            model,
            python,
        } => {
            home_evals::dataset::verify_manifest(&dataset.join("manifest.json"))?;
            let (name, default_model) = match kind {
                Kind::Lora => ("lora", ".local/models/training/Qwen3-1.7B"),
                Kind::Draft => ("draft", ".local/models/training/Qwen3-0.6B"),
                Kind::Surgery => ("surgery", ".local/models/training/Qwen3-1.7B"),
            };
            let runtime = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("runtime/train.py");
            let mut command = std::process::Command::new(python);
            command
                .arg(runtime)
                .args(["--kind", name])
                .arg("--model")
                .arg(model.unwrap_or_else(|| default_model.into()))
                .arg("--dataset")
                .arg(dataset)
                .arg("--output")
                .arg(output)
                .arg("--steps")
                .arg(steps.to_string())
                .arg("--learning-rate")
                .arg(learning_rate.to_string());
            if compact {
                command.arg("--compact");
            }
            if let Some(failures) = failures {
                command.arg("--failures").arg(failures);
            }
            if let Some(proposal) = proposal {
                command.arg("--proposal").arg(proposal);
            }
            let status = command
                .status()
                .context("start the local training engine; run scripts/Setup-Training.ps1 first")?;
            anyhow::ensure!(
                status.success(),
                "CUDA training engine exited with {status}"
            );
            Ok(())
        }
        Command::Init {
            registry,
            id,
            model,
        } => print(&home_trainer::initialize(
            &registry,
            Candidate::new(id, CandidateKind::Baseline, &model, &model, None, None)?,
        )?),
        Command::Stage {
            registry,
            id,
            kind,
            base,
            artifact,
            dataset_manifest,
            training_manifest,
        } => {
            let candidate = Candidate::new(
                id,
                kind.into(),
                &base,
                &artifact,
                Some(&dataset_manifest),
                Some(&training_manifest),
            )?;
            print(&home_trainer::stage(&registry, candidate)?)
        }
        Command::Gate {
            registry,
            candidate,
            baseline_report,
            candidate_report,
            repair_report,
        } => {
            let current = Registry::load(&registry)?;
            let report = home_trainer::gate::compare_candidate(
                &current,
                &candidate,
                &baseline_report,
                &candidate_report,
                repair_report.as_deref(),
            )?;
            let passed = report.passed;
            let receipt = GateReceipt {
                candidate,
                baseline: current.active,
                candidate_report: Artifact::open(&candidate_report)?,
                baseline_report: Artifact::open(&baseline_report)?,
                repair_report: repair_report.as_deref().map(Artifact::open).transpose()?,
                outcome: serde_json::to_value(report)?,
                passed,
                created_unix_ms: home_trainer::now_ms(),
            };
            let current = home_trainer::record_gate(&registry, receipt)?;
            print(&current)?;
            anyhow::ensure!(
                passed,
                "candidate failed its held-out quality and latency gate"
            );
            Ok(())
        }
        Command::Promote {
            registry,
            candidate,
        } => print(&home_trainer::promote(&registry, &candidate)?),
        Command::Rollback {
            registry,
            expected_current,
        } => {
            let state = if let Some(expected) = expected_current {
                home_trainer::rollback_if_active(&registry, &expected)?
            } else {
                home_trainer::rollback(&registry)?
            };
            print(&state)
        }
        Command::Deployment { registry } => print(&Registry::load(&registry)?.deployment()?),
        Command::Status { registry } => print(&Registry::load(&registry)?),
    }
}

fn print(value: &impl serde::Serialize) -> Result<()> {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    serde_json::to_writer_pretty(&mut out, value)?;
    writeln!(out).context("write training result")
}
