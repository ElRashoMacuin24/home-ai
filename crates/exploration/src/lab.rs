//! Optional Kali execution environments for operator-managed diagnostics.
//!
//! WSL 2 provides the managed lightweight VM on Windows. Existing physical or
//! virtual machines use the machine module's SSH transport. No operation here
//! unregisters a distribution, removes files, or restarts Windows.

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    time::timeout,
};

use crate::{
    computer,
    machine::{self, CommandReceipt, CommandSpec, MachineConfig, Transport},
};

const MAX_OUTPUT: usize = 128 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DistributionState {
    Running,
    Stopped,
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DistributionStatus {
    pub name: String,
    pub state: DistributionState,
    /// Parsed from WSL's verbose listing; absent when the listing is unavailable.
    pub version: Option<u8>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LabStatus {
    pub available: bool,
    pub distributions: Vec<DistributionStatus>,
    pub diagnostic: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum LabAction {
    /// Install the official Kali distribution without launching or rebooting.
    Install {
        distribution: String,
    },
    /// Import a supplied root filesystem after verifying its expected SHA-256.
    Import {
        distribution: String,
        location: PathBuf,
        archive: PathBuf,
        sha256: String,
    },
    Start {
        distribution: String,
    },
    Stop {
        distribution: String,
    },
    /// Export to a new file. Existing archives are never overwritten.
    Export {
        distribution: String,
        archive: PathBuf,
    },
    /// Emit an execution target without mutating the distribution.
    Configure {
        distribution: String,
        user: Option<String>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LabResult {
    pub action: LabAction,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub elapsed_ms: f64,
    pub timed_out: bool,
    pub machine: Option<MachineConfig>,
}

/// Probe actual WSL registrations. A failed command is reported as unavailable,
/// with its original diagnostic, rather than inferred to mean "Kali ready".
pub async fn probe() -> Result<LabStatus> {
    if !cfg!(windows) {
        return Ok(LabStatus {
            available: false,
            distributions: vec![],
            diagnostic: "Managed WSL 2 environments require Windows; use a local or SSH target on this host.".into(),
        });
    }
    let names = match run_wsl(&["--list".into(), "--quiet".into()], 10).await {
        Ok(result) => result,
        Err(error) => {
            return Ok(LabStatus {
                available: false,
                distributions: vec![],
                diagnostic: error.to_string(),
            });
        }
    };
    if names.exit_code != Some(0) || names.timed_out {
        return Ok(LabStatus {
            available: false,
            distributions: vec![],
            diagnostic: format!("{}{}", names.stdout, names.stderr),
        });
    }
    if names.stdout.trim().is_empty() {
        return Ok(LabStatus {
            available: true,
            distributions: vec![],
            diagnostic:
                "WSL is available; no Linux distributions are registered for this Windows account."
                    .into(),
        });
    }
    let running = run_wsl(&["--list".into(), "--running".into(), "--quiet".into()], 10).await?;
    let verbose = run_wsl(&["--list".into(), "--verbose".into()], 10).await?;
    let running_names = if running.exit_code == Some(0) && !running.timed_out {
        Some(running.stdout.as_str())
    } else {
        None
    };
    let version_listing = if verbose.exit_code == Some(0) && !verbose.timed_out {
        verbose.stdout.as_str()
    } else {
        ""
    };
    let mut diagnostics = Vec::new();
    for (label, result) in [
        ("running distributions", &running),
        ("WSL versions", &verbose),
    ] {
        if result.exit_code != Some(0) || result.timed_out {
            diagnostics.push(format!(
                "Could not inspect {label}: {}{}",
                result.stdout, result.stderr
            ));
        } else if !result.stderr.trim().is_empty() {
            diagnostics.push(result.stderr.clone());
        }
    }
    Ok(LabStatus {
        available: true,
        distributions: parse_distributions(&names.stdout, running_names, version_listing),
        diagnostic: diagnostics.join("\n").trim().into(),
    })
}

/// Perform one explicitly requested environment operation. Process success only
/// describes that command; callers should probe again after Windows restarts.
pub async fn apply(action: &LabAction) -> Result<LabResult> {
    if let LabAction::Configure { distribution, user } = action {
        return Ok(LabResult {
            action: action.clone(),
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
            elapsed_ms: 0.0,
            timed_out: false,
            machine: Some(machine_config(distribution, user)?),
        });
    }
    ensure!(cfg!(windows), "Managed WSL 2 environments require Windows");
    if let LabAction::Import {
        location,
        archive,
        sha256,
        ..
    } = action
    {
        let archive_to_hash = archive.clone();
        let expected = sha256.clone();
        tokio::task::spawn_blocking(move || verify_archive(&archive_to_hash, &expected))
            .await
            .context("Verify Kali archive worker")??;
        ensure!(
            !location.exists() || (location.is_dir() && location.read_dir()?.next().is_none()),
            "WSL import location must be a new or empty directory"
        );
    }
    if let LabAction::Export { archive, .. } = action {
        ensure!(
            !archive.exists(),
            "Export archive already exists; choose a new path"
        );
        ensure!(
            archive.parent().is_some_and(Path::is_dir),
            "Export archive's parent directory must exist"
        );
    }
    let argv = command_args(action)?;
    let seconds = match action {
        LabAction::Install { .. } | LabAction::Import { .. } | LabAction::Export { .. } => 1800,
        _ => 60,
    };
    let result = run_wsl(&argv, seconds).await?;
    Ok(LabResult {
        action: action.clone(),
        exit_code: result.exit_code,
        stdout: result.stdout,
        stderr: result.stderr,
        elapsed_ms: result.elapsed_ms,
        timed_out: result.timed_out,
        machine: None,
    })
}

pub fn machine_config(distribution: &str, user: &Option<String>) -> Result<MachineConfig> {
    validate_name(distribution)?;
    if let Some(user) = user {
        ensure!(
            !user.is_empty()
                && user.len() <= 64
                && !user.starts_with('-')
                && user
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte)),
            "Invalid Linux account name"
        );
    }
    let config = MachineConfig {
        id: distribution.into(),
        transport: Transport::Wsl {
            distribution: distribution.into(),
            user: user.clone(),
        },
    };
    config.validate()?;
    Ok(config)
}

#[derive(Debug, Serialize)]
pub struct GuestVerification {
    pub distribution: String,
    pub kernel: String,
    pub user_id: u32,
    pub file_round_trip: bool,
    pub elapsed_ms: f64,
}

/// Verify the application transport against a running Kali guest. A private
/// temporary directory is used for a text round trip and removed afterwards.
pub async fn verify_guest(distribution: &str, user: &Option<String>) -> Result<GuestVerification> {
    let started = Instant::now();
    let config = machine_config(distribution, user)?;
    let release = guest_command(&config, &["cat", "/etc/os-release"]).await?;
    ensure!(
        release
            .stdout
            .lines()
            .any(|line| matches!(line, "ID=kali" | "ID=\"kali\"")),
        "Registered guest did not identify itself as Kali"
    );
    let kernel = guest_command(&config, &["uname", "-r"])
        .await?
        .stdout
        .trim()
        .to_owned();
    ensure!(!kernel.is_empty(), "Guest kernel version is missing");
    let user_id = guest_command(&config, &["id", "-u"])
        .await?
        .stdout
        .trim()
        .parse()
        .context("Parse guest user ID")?;
    let location = guest_command(
        &config,
        &["mktemp", "-d", "--", "/tmp/home-ai-verify.XXXXXXXXXX"],
    )
    .await?;
    let directory = location.stdout.trim();
    ensure!(
        directory
            .strip_prefix("/tmp/home-ai-verify.")
            .is_some_and(|suffix| suffix.len() == 10
                && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())),
        "Guest returned an unexpected temporary directory"
    );
    let file = format!("{directory}/round-trip.txt");
    let round_trip = async {
        let text = "Home AI guest verification\nExact UTF-8: café\n";
        checked_guest_command(&config, &computer::write(&config, &file, text)?).await?;
        let read = checked_guest_command(&config, &computer::read(&config, &file)?).await?;
        ensure!(read.stdout == text, "Guest returned different text");
        Ok::<(), anyhow::Error>(())
    }
    .await;
    let remove_file = guest_command(&config, &["rm", "-f", "--", &file]).await;
    let remove_directory = guest_command(&config, &["rmdir", "--", directory]).await;
    round_trip?;
    remove_file?;
    remove_directory?;
    Ok(GuestVerification {
        distribution: distribution.into(),
        kernel,
        user_id,
        file_round_trip: true,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    })
}

async fn guest_command(config: &MachineConfig, argv: &[&str]) -> Result<CommandReceipt> {
    checked_guest_command(
        config,
        &CommandSpec {
            argv: argv.iter().map(|argument| (*argument).into()).collect(),
            cwd: None,
            timeout_seconds: 15,
        },
    )
    .await
}

async fn checked_guest_command(
    config: &MachineConfig,
    spec: &CommandSpec,
) -> Result<CommandReceipt> {
    let receipt = machine::execute(config, spec).await?;
    ensure!(
        receipt.exit_code == Some(0) && !receipt.timed_out,
        "Guest command {} failed: {}{}",
        spec.argv[0],
        receipt.stdout.replace('\0', ""),
        receipt.stderr.replace('\0', "")
    );
    Ok(receipt)
}

/// Exposed for reviewable plans and command-contract tests. argv is always passed
/// directly to wsl.exe; no PowerShell command interpolation is used.
pub fn command_args(action: &LabAction) -> Result<Vec<String>> {
    let name = match action {
        LabAction::Install { distribution }
        | LabAction::Import { distribution, .. }
        | LabAction::Start { distribution }
        | LabAction::Stop { distribution }
        | LabAction::Export { distribution, .. }
        | LabAction::Configure { distribution, .. } => distribution,
    };
    validate_name(name)?;
    Ok(match action {
        LabAction::Install { .. } => {
            ensure!(name == "kali-linux", "The managed installer uses the official kali-linux distribution; use import for a custom image");
            vec![
                "--install".into(),
                "--distribution".into(),
                name.clone(),
                "--no-launch".into(),
            ]
        }
        LabAction::Import {
            location, archive, ..
        } => vec![
            "--import".into(),
            name.clone(),
            path_arg(location)?,
            path_arg(archive)?,
            "--version".into(),
            "2".into(),
        ],
        // Boot and verify execution without a visible interactive terminal.
        // WSL can stop an idle distribution; subsequent commands wake it again.
        LabAction::Start { .. } => vec![
            "--distribution".into(),
            name.clone(),
            "--exec".into(),
            "/bin/true".into(),
        ],
        LabAction::Stop { .. } => vec!["--terminate".into(), name.clone()],
        LabAction::Export { archive, .. } => {
            vec!["--export".into(), name.clone(), path_arg(archive)?]
        }
        LabAction::Configure { .. } => {
            bail!("configure emits a machine configuration; it has no WSL command")
        }
    })
}

fn validate_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 128
            && !name.starts_with('-')
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)),
        "Use a distribution name containing letters, digits, dots, underscores or hyphens"
    );
    Ok(())
}

fn path_arg(path: &Path) -> Result<String> {
    let path = std::path::absolute(path).context("Resolve WSL path")?;
    let path = path.to_str().context("WSL path must be valid Unicode")?;
    ensure!(!path.is_empty() && !path.contains('\0'), "Invalid WSL path");
    Ok(path.into())
}

fn verify_archive(archive: &Path, expected: &str) -> Result<()> {
    ensure!(
        expected.len() == 64 && expected.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "Supply the root filesystem archive's expected SHA-256"
    );
    let mut file = std::fs::File::open(archive).context("Open Kali root filesystem archive")?;
    ensure!(
        file.metadata()?.is_file(),
        "Root filesystem archive must be a file"
    );
    let mut digest = Sha256::new();
    let mut bytes = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut bytes)?;
        if read == 0 {
            break;
        }
        digest.update(&bytes[..read]);
    }
    ensure!(
        format!("{:x}", digest.finalize()).eq_ignore_ascii_case(expected),
        "Kali archive SHA-256 does not match the expected value"
    );
    Ok(())
}

fn parse_distributions(
    names: &str,
    running: Option<&str>,
    verbose: &str,
) -> Vec<DistributionStatus> {
    let running: Option<Vec<&str>> = running.map(|text| text.lines().map(str::trim).collect());
    names
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(|name| {
            let version = verbose
                .lines()
                .filter_map(|line| {
                    let line = line.trim().trim_start_matches('*').trim_start();
                    let rest = line.strip_prefix(name)?;
                    if !rest.starts_with(char::is_whitespace) {
                        return None;
                    }
                    rest.split_whitespace()
                        .next_back()?
                        .parse::<u8>()
                        .ok()
                        .filter(|version| *version == 1 || *version == 2)
                })
                .next();
            DistributionStatus {
                name: name.into(),
                state: match &running {
                    Some(names) if names.contains(&name) => DistributionState::Running,
                    Some(_) => DistributionState::Stopped,
                    None => DistributionState::Unknown,
                },
                version,
            }
        })
        .collect()
}

struct ProcessResult {
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
    elapsed_ms: f64,
    timed_out: bool,
}

async fn run_wsl(argv: &[String], seconds: u64) -> Result<ProcessResult> {
    run_process("wsl.exe", argv, seconds).await
}

async fn run_process(executable: &str, argv: &[String], seconds: u64) -> Result<ProcessResult> {
    let start = Instant::now();
    let mut command = Command::new(executable);
    command
        .args(argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = command
        .spawn()
        .with_context(|| format!("Launch {executable}"))?;
    let stdout = child.stdout.take().context("Capture environment stdout")?;
    let stderr = child.stderr.take().context("Capture environment stderr")?;
    let output = async {
        let (status, stdout, stderr) =
            tokio::try_join!(child.wait(), drain(stdout), drain(stderr))?;
        Ok::<_, std::io::Error>((status, stdout, stderr))
    };
    match timeout(Duration::from_secs(seconds), output).await {
        Ok(result) => {
            let (status, stdout, stderr) = result?;
            Ok(ProcessResult {
                exit_code: status.code(),
                stdout: decode(&stdout),
                stderr: decode(&stderr),
                elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
                timed_out: false,
            })
        }
        Err(_) => {
            let _ = child.kill().await;
            Ok(ProcessResult { exit_code: None, stdout: String::new(), stderr: format!("Environment command timed out after {seconds} seconds. The WSL operation may continue inside Windows; probe its state before retrying."), elapsed_ms: start.elapsed().as_secs_f64() * 1000.0, timed_out: true })
        }
    }
}

async fn drain(mut input: impl AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    let mut kept = Vec::new();
    let mut buffer = [0_u8; 8192];
    loop {
        let read = input.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        let take = read.min(MAX_OUTPUT.saturating_sub(kept.len()));
        kept.extend_from_slice(&buffer[..take]);
    }
    Ok(kept)
}

fn decode(bytes: &[u8]) -> String {
    let utf16 = bytes.starts_with(&[0xff, 0xfe])
        || bytes
            .windows(4)
            .any(|window| window == [b'\r', 0, b'\n', 0])
        || bytes.iter().take(256).filter(|byte| **byte == 0).count() > bytes.len().min(256) / 4;
    if utf16 {
        let bytes = bytes.strip_prefix(&[0xff, 0xfe]).unwrap_or(bytes);
        String::from_utf16_lossy(
            &bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect::<Vec<_>>(),
        )
    } else {
        String::from_utf8_lossy(bytes)
            .trim_start_matches('\u{feff}')
            .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_wsl_contract_and_no_implicit_destructive_operations() -> Result<()> {
        let install = command_args(&LabAction::Install {
            distribution: "kali-linux".into(),
        })?;
        assert_eq!(
            install,
            ["--install", "--distribution", "kali-linux", "--no-launch"]
        );
        let (location, archive) = if cfg!(windows) {
            ("C:\\Lab images\\Kali", "C:\\Downloads\\kali rootfs.tar")
        } else {
            ("/tmp/Lab images/Kali", "/tmp/Downloads/kali rootfs.tar")
        };
        let import = command_args(&LabAction::Import {
            distribution: "home-ai-kali".into(),
            location: location.into(),
            archive: archive.into(),
            sha256: "a".repeat(64),
        })?;
        assert_eq!(import[2], location);
        assert_eq!(&import[4..], ["--version", "2"]);
        assert!(command_args(&LabAction::Start {
            distribution: "--shutdown".into()
        })
        .is_err());
        assert!(command_args(&LabAction::Install {
            distribution: "unknown-distro".into()
        })
        .is_err());
        assert!(!install
            .iter()
            .any(|arg| arg == "--unregister" || arg == "--shutdown"));
        Ok(())
    }

    #[test]
    fn localized_listing_uses_running_names_and_exact_distribution_prefix() {
        let listing = "NAME STATE VERSION\n* kali-linux     En cours 2\n  kali-linux-extra Arrêté 1\n  Debian Arrêté 2\n";
        let status = parse_distributions(
            "kali-linux\nkali-linux-extra\nDebian\n",
            Some("kali-linux\n"),
            listing,
        );
        assert_eq!(status.len(), 3);
        assert!(matches!(status[0].state, DistributionState::Running));
        assert!(matches!(status[1].state, DistributionState::Stopped));
        assert_eq!(status[0].version, Some(2));
        assert_eq!(status[1].version, Some(1));
        assert!(matches!(
            parse_distributions("kali-linux", None, "")[0].state,
            DistributionState::Unknown
        ));
    }

    #[test]
    fn archive_digest_is_checked_before_import() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let archive = temp.path().join("kali.tar");
        std::fs::write(&archive, b"explicit local fixture")?;
        let actual = format!("{:x}", Sha256::digest(b"explicit local fixture"));
        verify_archive(&archive, &actual)?;
        assert!(verify_archive(&archive, &"0".repeat(64)).is_err());
        assert!(verify_archive(&archive, "missing").is_err());
        Ok(())
    }

    #[test]
    fn utf16_wsl_output_and_wsl_target_are_preserved() -> Result<()> {
        let text = "kali-linux\r\nDebian\r\n日本語ディストリビューション\r\n";
        let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(decode(&bytes), text);
        let config = machine_config("home-ai-kali", &Some("student".into()))?;
        assert_eq!(config.id, "home-ai-kali");
        config.validate()?;
        assert!(machine_config("kali-linux", &Some("-root".into())).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn output_is_drained_and_timeout_reported() -> Result<()> {
        #[cfg(windows)]
        let executable = "powershell.exe";
        #[cfg(not(windows))]
        let executable = "sh";
        #[cfg(windows)]
        let argv = vec![
            "-NoProfile".into(),
            "-Command".into(),
            "Start-Sleep -Seconds 8".into(),
        ];
        #[cfg(not(windows))]
        let argv = vec!["-c".into(), "sleep 8".into()];
        let result = run_process(executable, &argv, 1).await?;
        assert!(result.timed_out);
        assert_eq!(result.exit_code, None);
        assert!(result.elapsed_ms < 6000.0);
        let bytes = vec![42_u8; MAX_OUTPUT * 2];
        assert_eq!(drain(bytes.as_slice()).await?.len(), MAX_OUTPUT);
        Ok(())
    }
}
