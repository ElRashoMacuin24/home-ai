use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use home_exploration::{
    agent, computer, lab,
    machine::{self, CommandSpec, MachineConfig},
    security::{self, KaliConfig},
    Store,
};
use serde_json::Value;
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
};

#[derive(Parser)]
#[command(about = "Native machine agent, Kali environments, and evidence-backed lab lessons")]
struct Cli {
    #[arg(long, global = true, default_value = ".local/exploration.redb")]
    database: PathBuf,
    #[arg(long, global = true, default_value = "local")]
    user: String,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Plan and execute native multi-worker tasks on your configured machines.
    Agent {
        #[command(subcommand)]
        command: AgentCommand,
    },
    /// Control a local, SSH, or WSL machine and retain execution receipts.
    Machine {
        #[command(subcommand)]
        command: MachineCommand,
    },
    /// Manage an optional Kali WSL 2 environment.
    Lab {
        #[command(subcommand)]
        command: LabCommand,
    },
    /// Run an exact Kali tool argv over SSH and retain its evidence.
    Kali {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        scope: String,
        #[arg(long, default_value_t = 120)]
        seconds: u64,
        #[arg(long, default_value = ".local/security-evidence")]
        evidence: PathBuf,
        #[arg(required = true, last = true)]
        argv: Vec<String>,
    },
    /// Explain recorded tool evidence with the local model.
    Teach {
        #[arg(long, default_value = "http://127.0.0.1:8081")]
        endpoint: String,
        #[arg(long)]
        #[arg(conflicts_with = "task", required_unless_present = "task")]
        evidence: Option<PathBuf>,
        #[arg(long)]
        task: Option<String>,
        #[arg(long)]
        report: Option<PathBuf>,
        question: String,
    },
    /// Inspect local task and asset graphs.
    Graph {
        #[arg(long)]
        task: Option<String>,
    },
    /// Import recorded voice turns into the local evidence graph.
    Import { logs: Vec<PathBuf> },
    /// Record the original training, evaluation, or tool report in the evidence graph.
    Record {
        #[arg(long)]
        kind: String,
        #[arg(long)]
        artifact: PathBuf,
    },
}

#[derive(Subcommand)]
enum AgentCommand {
    Create {
        config: PathBuf,
        #[arg(long)]
        run: bool,
        #[arg(long, default_value = "http://127.0.0.1:8081")]
        endpoint: String,
        #[arg(long, default_value = ".local/security-evidence")]
        evidence: PathBuf,
    },
    Run {
        task: String,
        #[arg(long, default_value = "http://127.0.0.1:8081")]
        endpoint: String,
        #[arg(long, default_value = ".local/security-evidence")]
        evidence: PathBuf,
    },
    Status {
        task: String,
    },
    Control {
        task: String,
        #[arg(value_parser=["pause", "resume", "cancel"])]
        action: String,
    },
    Approve {
        task: String,
        action: String,
        #[arg(long)]
        deny: bool,
    },
    Retest {
        task: String,
        finding: String,
        #[arg(long, default_value = ".local/security-evidence")]
        evidence: PathBuf,
    },
}

#[derive(Args)]
struct MachineArgs {
    #[arg(long)]
    config: PathBuf,
    #[arg(long, default_value = ".local/security-evidence")]
    evidence: PathBuf,
}

#[derive(Subcommand)]
enum MachineCommand {
    Exec {
        #[command(flatten)]
        connection: MachineArgs,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long, default_value_t = 120)]
        seconds: u64,
        #[arg(required = true, last = true)]
        argv: Vec<String>,
    },
    Inventory {
        #[command(flatten)]
        connection: MachineArgs,
    },
    Read {
        #[command(flatten)]
        connection: MachineArgs,
        path: String,
    },
    /// Write a small UTF-8 source file to an exact destination path.
    Write {
        #[command(flatten)]
        connection: MachineArgs,
        path: String,
        #[arg(long)]
        source: PathBuf,
    },
}

#[derive(Subcommand)]
enum LabCommand {
    Status,
    /// Verify Kali boot, guest commands, and a UTF-8 file round trip.
    Verify {
        #[arg(long, default_value = "kali-linux")]
        distribution: String,
        #[arg(long)]
        linux_user: Option<String>,
    },
    Install {
        #[arg(long, default_value = "kali-linux")]
        distribution: String,
    },
    Import {
        #[arg(long)]
        distribution: String,
        #[arg(long)]
        location: PathBuf,
        #[arg(long)]
        archive: PathBuf,
        #[arg(long)]
        sha256: String,
    },
    Start {
        distribution: String,
    },
    Stop {
        distribution: String,
    },
    Export {
        distribution: String,
        archive: PathBuf,
    },
    /// Save a machine connection for the managed Kali environment.
    Configure {
        #[arg(long, default_value = "kali-linux")]
        distribution: String,
        #[arg(long)]
        linux_user: Option<String>,
        #[arg(long)]
        output: PathBuf,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Agent { command } => {
            // Live inspection and control use atomic sidecars while the runner
            // owns redb's exclusive cross-process database lock.
            match command {
                AgentCommand::Status { task } => {
                    print(&agent::inspect(&cli.database, &cli.user, &task)?)?;
                    return Ok(());
                }
                AgentCommand::Control { task, action } => {
                    print(&agent::request_control(
                        &cli.database,
                        &cli.user,
                        &task,
                        &action,
                    )?)?;
                    return Ok(());
                }
                AgentCommand::Approve { task, action, deny } => {
                    print(&agent::request_approval(
                        &cli.database,
                        &cli.user,
                        &task,
                        &action,
                        !deny,
                    )?)?;
                    return Ok(());
                }
                _ => (),
            }
            let store = Store::open(&cli.database)?;
            match command {
                AgentCommand::Create {
                    config,
                    run,
                    endpoint,
                    evidence,
                } => {
                    let config = serde_json::from_value(read(&config)?)?;
                    let mut state = agent::create(&store, &cli.user, config)?;
                    if run {
                        state = agent::run(
                            &store,
                            &cli.user,
                            &state.task,
                            &home_ai_llm::LlamaCppBackend::new(&endpoint)?,
                            &evidence,
                        )
                        .await?;
                    }
                    print(&state)?;
                }
                AgentCommand::Run {
                    task,
                    endpoint,
                    evidence,
                } => print(
                    &agent::run(
                        &store,
                        &cli.user,
                        &task,
                        &home_ai_llm::LlamaCppBackend::new(&endpoint)?,
                        &evidence,
                    )
                    .await?,
                )?,
                AgentCommand::Status { .. }
                | AgentCommand::Control { .. }
                | AgentCommand::Approve { .. } => unreachable!("handled before database open"),
                AgentCommand::Retest {
                    task,
                    finding,
                    evidence,
                } => print(&agent::retest(&store, &cli.user, &task, &finding, &evidence).await?)?,
            }
        }
        Command::Machine { command } => {
            let (connection, spec) = match command {
                MachineCommand::Exec {
                    connection,
                    cwd,
                    seconds,
                    argv,
                } => (
                    connection,
                    CommandSpec {
                        argv,
                        cwd,
                        timeout_seconds: seconds,
                    },
                ),
                MachineCommand::Inventory { connection } => {
                    let machine = serde_json::from_value(read(&connection.config)?)?;
                    (connection, computer::inventory(&machine))
                }
                MachineCommand::Read { connection, path } => {
                    let machine = serde_json::from_value(read(&connection.config)?)?;
                    (connection, computer::read(&machine, &path)?)
                }
                MachineCommand::Write {
                    connection,
                    path,
                    source,
                } => {
                    let machine = serde_json::from_value(read(&connection.config)?)?;
                    let text =
                        std::fs::read_to_string(&source).context("read local UTF-8 source")?;
                    (connection, computer::write(&machine, &path, &text)?)
                }
            };
            let machine: MachineConfig = serde_json::from_value(read(&connection.config)?)?;
            let receipt = machine::execute(&machine, &spec).await?;
            let path = connection
                .evidence
                .join(format!("machine-{}.json", uuid::Uuid::new_v4()));
            write(&path, &serde_json::to_vec_pretty(&receipt)?)?;
            let task =
                Store::open(&cli.database)?.record_artifact(&cli.user, "machine_receipt", &path)?;
            print(&serde_json::json!({"task":task,"evidence":path,"receipt":receipt}))?;
            anyhow::ensure!(
                receipt.exit_code == Some(0) && !receipt.timed_out,
                "machine command exited unsuccessfully; receipt retained"
            );
        }
        Command::Lab { command } => {
            let action = match command {
                LabCommand::Verify {
                    distribution,
                    linux_user,
                } => {
                    print(&lab::verify_guest(&distribution, &linux_user).await?)?;
                    return Ok(());
                }
                LabCommand::Status => {
                    print(&lab::probe().await?)?;
                    return Ok(());
                }
                LabCommand::Install { distribution } => lab::LabAction::Install { distribution },
                LabCommand::Import {
                    distribution,
                    location,
                    archive,
                    sha256,
                } => lab::LabAction::Import {
                    distribution,
                    location,
                    archive,
                    sha256,
                },
                LabCommand::Start { distribution } => lab::LabAction::Start { distribution },
                LabCommand::Stop { distribution } => lab::LabAction::Stop { distribution },
                LabCommand::Export {
                    distribution,
                    archive,
                } => lab::LabAction::Export {
                    distribution,
                    archive,
                },
                LabCommand::Configure {
                    distribution,
                    linux_user,
                    output,
                } => {
                    let machine = lab::machine_config(&distribution, &linux_user)?;
                    write(&output, &serde_json::to_vec_pretty(&machine)?)?;
                    print(&serde_json::json!({"connection":output,"machine":machine}))?;
                    return Ok(());
                }
            };
            let result = lab::apply(&action).await?;
            print(&result)?;
            anyhow::ensure!(
                result.exit_code == Some(0) && !result.timed_out,
                "Kali environment operation failed; inspect its diagnostic output"
            );
        }
        Command::Kali {
            config,
            scope,
            seconds,
            evidence,
            argv,
        } => {
            let config: KaliConfig = serde_json::from_value(read(&config)?)?;
            let run = security::run_kali(&config, &scope, &argv, seconds).await?;
            let task =
                security::save_tool(&Store::open(cli.database)?, &cli.user, &run, &evidence)?;
            print(&serde_json::json!({"task":task,"run":run}))?;
            anyhow::ensure!(run.exit_code == Some(0), "Kali tool exited unsuccessfully");
        }
        Command::Teach {
            endpoint,
            evidence,
            task,
            report,
            question,
        } => {
            let lesson = if let Some(task) = task {
                security::teach_task(
                    &Store::open(cli.database)?,
                    &cli.user,
                    &task,
                    &endpoint,
                    &question,
                )
                .await?
            } else {
                security::teach_report(
                    &endpoint,
                    &question,
                    &read(&evidence.context("supply an evidence file or task")?)?,
                )
                .await?
            };
            if let Some(report) = report {
                write(&report, &serde_json::to_vec_pretty(&lesson)?)?;
            }
            println!("{}", lesson.answer);
        }
        Command::Graph { task } => {
            let store = Store::open(cli.database)?;
            if let Some(task) = task {
                print(&store.snapshot(&cli.user, &task)?)?;
            } else {
                print(
                    &serde_json::json!({"tasks":store.tasks(&cli.user)?,"assets":store.assets(&cli.user)?}),
                )?;
            }
        }
        Command::Import { logs } => {
            let store = Store::open(cli.database)?;
            let mut imported = 0;
            for path in logs {
                for record in home_telemetry::InteractionLog::replay(path)? {
                    store.record_turn(&record?)?;
                    imported += 1;
                }
            }
            print(&serde_json::json!({"imported":imported}))?;
        }
        Command::Record { kind, artifact } => {
            let task = Store::open(cli.database)?.record_artifact(&cli.user, &kind, &artifact)?;
            print(&serde_json::json!({"task":task,"kind":kind,"artifact":artifact}))?;
        }
    }
    Ok(())
}

fn read(path: &Path) -> Result<Value> {
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    // Windows PowerShell 5.1 writes UTF-8 JSON with this marker by default.
    serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes))
        .context("parse JSON")
}
fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent().filter(|path| !path.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, bytes)?;
    Ok(())
}
fn print(value: &impl serde::Serialize) -> Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer_pretty(&mut out, value)?;
    writeln!(out)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_windows_powershell_utf8_json_and_preserves_errors() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("task.json");
        std::fs::write(&path, b"\xef\xbb\xbf{\"scope\":\"local\"}").unwrap();
        assert_eq!(read(&path).unwrap()["scope"], "local");
        std::fs::write(&path, b"\xef\xbb\xbfinvalid").unwrap();
        assert!(read(&path).is_err());
    }
}
