//! Common computer operations expressed through the same audited machine runner.

use crate::machine::{CommandSpec, MachineConfig, RemoteOs, Transport};
use anyhow::{ensure, Result};

pub fn powershell(machine: &MachineConfig) -> bool {
    match &machine.transport {
        Transport::Local {} => cfg!(windows),
        Transport::Ssh { os, .. } => matches!(os, RemoteOs::PowerShell),
        Transport::Wsl { .. } => false,
    }
}

fn ps(script: String) -> Vec<String> {
    vec!["powershell.exe".into(), "-NoProfile".into(), "-NonInteractive".into(), "-Command".into(), format!("[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false);$OutputEncoding=[Console]::OutputEncoding;{script}")]
}

fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

pub fn read(machine: &MachineConfig, path: &str) -> Result<CommandSpec> {
    valid_path(path)?;
    let argv = if powershell(machine) {
        ps(format!(
            "$ErrorActionPreference='Stop'; Get-Content -Encoding UTF8 -Raw -LiteralPath {}",
            literal(path)
        ))
    } else {
        vec!["cat".into(), "--".into(), path.into()]
    };
    Ok(spec(argv))
}

/// UTF-8 text editing. Callers retain the source artifact and execution receipt.
pub fn write(machine: &MachineConfig, path: &str, text: &str) -> Result<CommandSpec> {
    valid_path(path)?;
    ensure!(
        text.len() <= 4 * 1024,
        "text write exceeds 4 KiB; use a file-transfer tool for larger files"
    );
    let argv = if powershell(machine) {
        ps(format!("$ErrorActionPreference='Stop'; [IO.File]::WriteAllBytes({}, [Text.Encoding]::UTF8.GetBytes({}))", literal(path), literal(text)))
    } else {
        // The script is constant; path and content are separate positional argv.
        vec![
            "sh".into(),
            "-c".into(),
            "printf '%s' \"$2\" > \"$1\"".into(),
            "home-ai-write".into(),
            path.into(),
            text.into(),
        ]
    };
    Ok(spec(argv))
}

pub fn inventory(machine: &MachineConfig) -> CommandSpec {
    let tools = [
        "nmap",
        "nuclei",
        "nikto",
        "sqlmap",
        "ffuf",
        "gobuster",
        "tshark",
        "tcpdump",
        "curl",
        "python3",
        "git",
        "bash",
        "powershell.exe",
    ];
    let argv = if powershell(machine) {
        let names = tools
            .iter()
            .map(|t| literal(t))
            .collect::<Vec<_>>()
            .join(",");
        ps(format!("$ErrorActionPreference='Stop'; [ordered]@{{os=[Environment]::OSVersion.VersionString; tools=@(Get-Command {names} -ErrorAction SilentlyContinue | Select-Object Name,Source)}} | ConvertTo-Json -Depth 4"))
    } else {
        vec![
            "sh".into(),
            "-c".into(),
            format!(
                "uname -s; for tool in {}; do command -v \"$tool\" || :; done",
                tools.join(" ")
            ),
        ]
    };
    spec(argv)
}

fn spec(argv: Vec<String>) -> CommandSpec {
    CommandSpec {
        argv,
        cwd: None,
        timeout_seconds: 30,
    }
}

fn valid_path(path: &str) -> Result<()> {
    ensure!(
        !path.is_empty() && path.len() <= 4096 && !path.contains('\0'),
        "invalid remote path"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::execute;

    #[tokio::test]
    async fn literal_text_round_trips_through_real_local_machine() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("literal ' $ file.txt");
        let path = path.to_str().unwrap();
        let machine = MachineConfig {
            id: "local".into(),
            transport: Transport::Local {},
        };
        let text = "quotes \" ' $() ` ; \\ newline\nUnicode café";
        let receipt = execute(&machine, &write(&machine, path, text).unwrap())
            .await
            .unwrap();
        assert_eq!(receipt.exit_code, Some(0), "{}", receipt.stderr);
        assert_eq!(std::fs::read_to_string(path).unwrap(), text);
        let receipt = execute(&machine, &read(&machine, path).unwrap())
            .await
            .unwrap();
        assert_eq!(receipt.exit_code, Some(0));
        assert!(receipt.stdout.starts_with(text));
    }

    #[test]
    fn empty_file_and_invalid_path_are_explicit() {
        let machine = MachineConfig {
            id: "local".into(),
            transport: Transport::Local {},
        };
        assert!(write(&machine, "ok.txt", "").is_ok());
        assert!(read(&machine, "a\0b").is_err());
        assert!(write(&machine, "x", &"a".repeat(4097)).is_err());
    }
}
