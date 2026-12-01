//! Exact-argv machine execution for the native agent.
//!
//! Local processes use the host OS directly. SSH supports POSIX hosts (GNU
//! `timeout`, as installed on Kali) and Windows hosts with Windows PowerShell.
//! WSL runs inside a named existing distribution. Authentication and enrollment
//! belong to the user's SSH setup; this transport never accepts a new host key.
//! Output is drained continuously with a 2 MiB retained limit per stream.
//! Windows local descendants are assigned to a kill-on-close Job Object; Unix
//! local descendants share a process group. Remote timeout wrappers stop the
//! command, but detached remote processes can escape their parent/session.

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    time::timeout,
};

const OUTPUT_LIMIT: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MachineConfig {
    pub id: String,
    pub transport: Transport,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Transport {
    Local {},
    Ssh {
        host: String,
        user: String,
        #[serde(default = "ssh_port")]
        port: u16,
        #[serde(default)]
        identity: Option<PathBuf>,
        #[serde(default)]
        os: RemoteOs,
    },
    Wsl {
        distribution: String,
        #[serde(default)]
        user: Option<String>,
    },
}

fn ssh_port() -> u16 {
    22
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteOs {
    #[default]
    Posix,
    #[serde(rename = "powershell")]
    PowerShell,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandSpec {
    pub argv: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default = "command_timeout")]
    pub timeout_seconds: u64,
}

fn command_timeout() -> u64 {
    120
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommandReceipt {
    pub machine: String,
    pub command: CommandSpec,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub elapsed_ms: f64,
    pub timed_out: bool,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

impl MachineConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(safe_name(&self.id, 128), "invalid machine id");
        match &self.transport {
            Transport::Local {} => (),
            Transport::Ssh {
                host,
                user,
                port,
                identity,
                ..
            } => {
                ensure!(
                    !host.is_empty()
                        && host.len() <= 253
                        && !host.starts_with('-')
                        && host
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b':')),
                    "invalid SSH host"
                );
                ensure!(
                    safe_name(user, 128) && !user.starts_with('-'),
                    "invalid SSH user"
                );
                ensure!(*port > 0, "invalid SSH port");
                if let Some(identity) = identity {
                    ensure!(
                        !identity.as_os_str().is_empty()
                            && !identity.to_string_lossy().contains(['\0', '\n', '\r']),
                        "invalid SSH identity path"
                    );
                }
            }
            Transport::Wsl { distribution, user } => {
                ensure!(
                    safe_name(distribution, 128) && !distribution.starts_with('-'),
                    "invalid WSL distribution"
                );
                if let Some(user) = user {
                    ensure!(
                        safe_name(user, 128) && !user.starts_with('-'),
                        "invalid WSL user"
                    );
                }
            }
        }
        Ok(())
    }
}

impl CommandSpec {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.argv.is_empty()
                && self.argv.len() <= 128
                && !self.argv[0].is_empty()
                && self
                    .argv
                    .iter()
                    .all(|s| s.len() <= 32_768 && !s.contains('\0'))
                && self.argv.iter().map(String::len).sum::<usize>() <= 262_144,
            "invalid command argv"
        );
        ensure!(
            (1..=1800).contains(&self.timeout_seconds),
            "command timeout must be 1 to 1800 seconds"
        );
        if let Some(cwd) = &self.cwd {
            ensure!(
                !cwd.is_empty() && cwd.len() <= 32_768 && !cwd.contains('\0'),
                "invalid working directory"
            );
        }
        Ok(())
    }
}

fn safe_name(s: &str, max: usize) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
}

/// Execute a command, including nonzero exits and timeouts in its receipt.
/// Dropping this future kills the local process tree/SSH connection. A remote
/// command also has its own timeout, so loss of the connection is bounded.
pub async fn execute(machine: &MachineConfig, spec: &CommandSpec) -> Result<CommandReceipt> {
    machine.validate()?;
    spec.validate()?;
    let remote = !matches!(machine.transport, Transport::Local {});
    let mut command = build_command(machine, spec)?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x08000000);
    #[cfg(unix)]
    command.process_group(0);
    let started = Instant::now();
    let mut child = command
        .spawn()
        .with_context(|| format!("start command on machine {}", machine.id))?;
    let guard = ProcessGuard::new(&mut child)?;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut stdout_truncated = false;
    let mut stderr_truncated = false;
    let out = child.stdout.take().context("machine stdout unavailable")?;
    let err = child.stderr.take().context("machine stderr unavailable")?;
    // Remote timeout has five seconds to kill a command group and SSH has a
    // separate ten-second connection deadline. Local commands use the exact budget.
    let duration = Duration::from_secs(spec.timeout_seconds + if remote { 20 } else { 0 });
    let captured = timeout(duration, async {
        let (status, _, _) = tokio::try_join!(
            child.wait(),
            drain(out, &mut stdout, &mut stdout_truncated),
            drain(err, &mut stderr, &mut stderr_truncated)
        )?;
        Ok::<_, std::io::Error>(status)
    })
    .await;
    let (exit_code, timed_out) = match captured {
        Ok(result) => {
            let status = result.context("capture machine process")?;
            (
                status.code(),
                remote && matches!(status.code(), Some(124 | 137)),
            )
        }
        Err(_) => {
            drop(guard);
            let _ = child.kill().await;
            return Ok(receipt(
                machine,
                spec,
                started,
                None,
                true,
                stdout,
                stderr,
                stdout_truncated,
                stderr_truncated,
            ));
        }
    };
    drop(guard);
    Ok(receipt(
        machine,
        spec,
        started,
        exit_code,
        timed_out,
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
    ))
}

#[allow(clippy::too_many_arguments)]
fn receipt(
    machine: &MachineConfig,
    spec: &CommandSpec,
    started: Instant,
    exit_code: Option<i32>,
    timed_out: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_truncated: bool,
    stderr_truncated: bool,
) -> CommandReceipt {
    CommandReceipt {
        machine: machine.id.clone(),
        command: spec.clone(),
        exit_code,
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        timed_out,
        stdout_truncated,
        stderr_truncated,
    }
}

fn build_command(machine: &MachineConfig, spec: &CommandSpec) -> Result<Command> {
    let command = match &machine.transport {
        Transport::Local {} => {
            let mut command = Command::new(&spec.argv[0]);
            command.args(&spec.argv[1..]);
            if let Some(cwd) = &spec.cwd {
                command.current_dir(cwd);
            }
            command
        }
        Transport::Ssh {
            host,
            user,
            port,
            identity,
            os,
        } => {
            let mut command = Command::new("ssh");
            command.args([
                "-T",
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "ConnectTimeout=10",
                "-p",
                &port.to_string(),
            ]);
            if let Some(identity) = identity {
                command.arg("-i").arg(identity);
            }
            command.arg("--").arg(format!("{user}@{host}"));
            command.arg(match os {
                RemoteOs::Posix => posix_command(spec),
                RemoteOs::PowerShell => powershell_command(spec)?,
            });
            command
        }
        Transport::Wsl { distribution, user } => {
            let mut command = Command::new("wsl.exe");
            command.arg("--distribution").arg(distribution);
            if let Some(user) = user {
                command.arg("--user").arg(user);
            }
            command
                .args(["--exec", "sh", "-c"])
                .arg(posix_command(spec));
            command
        }
    };
    Ok(command)
}

fn posix_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

fn posix_command(spec: &CommandSpec) -> String {
    let argv = spec
        .argv
        .iter()
        .map(|a| posix_quote(a))
        .collect::<Vec<_>>()
        .join(" ");
    let prefix = spec
        .cwd
        .as_ref()
        .map(|cwd| format!("cd -- {} && ", posix_quote(cwd)))
        .unwrap_or_default();
    format!(
        "{prefix}exec timeout --signal=TERM --kill-after=5s -- {}s {argv}",
        spec.timeout_seconds
    )
}

// Windows PowerShell's native '&' call rewrites quotes and drops empty args.
// ProcessStartInfo instead receives an explicitly serialized Windows argv.
fn powershell_command(spec: &CommandSpec) -> Result<String> {
    let ps_quote = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let args = spec.argv[1..]
        .iter()
        .map(|s| windows_quote(s))
        .collect::<Vec<_>>()
        .join(" ");
    let cwd = spec
        .cwd
        .as_ref()
        .map(|s| format!("$s.WorkingDirectory={};", ps_quote(s)))
        .unwrap_or_default();
    let script = format!("$ErrorActionPreference='Stop';$ProgressPreference='SilentlyContinue';$s=New-Object System.Diagnostics.ProcessStartInfo;$s.FileName={};$s.Arguments={};$s.UseShellExecute=$false;$s.CreateNoWindow=$true;$s.RedirectStandardOutput=$true;$s.RedirectStandardError=$true;$s.RedirectStandardInput=$true;{cwd}$p=New-Object System.Diagnostics.Process;$p.StartInfo=$s;[void]$p.Start();$p.StandardInput.Close();$o=$p.StandardOutput.BaseStream.CopyToAsync([Console]::OpenStandardOutput());$e=$p.StandardError.BaseStream.CopyToAsync([Console]::OpenStandardError());$timedOut=!$p.WaitForExit({});if($timedOut){{& taskkill.exe /PID $p.Id /T /F | Out-Null;try{{$p.Kill()}}catch{{}}}};[void][Threading.Tasks.Task]::WaitAll([Threading.Tasks.Task[]]@($o,$e),5000);if($timedOut){{exit 124}};exit $p.ExitCode",ps_quote(&spec.argv[0]),ps_quote(&args),spec.timeout_seconds*1000);
    let bytes = script
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    let command = format!(
        "powershell.exe -NoProfile -NonInteractive -EncodedCommand {}",
        base64(&bytes)
    );
    ensure!(
        command.len() <= 32_000,
        "encoded Windows remote command exceeds 32000 characters"
    );
    Ok(command)
}

fn windows_quote(s: &str) -> String {
    let mut result = String::from("\"");
    let mut slashes = 0;
    for c in s.chars() {
        if c == '\\' {
            slashes += 1;
            continue;
        }
        if c == '"' {
            result.extend(std::iter::repeat_n('\\', slashes * 2 + 1));
        } else {
            result.extend(std::iter::repeat_n('\\', slashes));
        }
        result.push(c);
        slashes = 0;
    }
    result.extend(std::iter::repeat_n('\\', slashes * 2));
    result.push('"');
    result
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        out.push(ALPHABET[((n >> 18) & 63) as usize] as char);
        out.push(ALPHABET[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

async fn drain(
    mut reader: impl AsyncRead + Unpin,
    output: &mut Vec<u8>,
    truncated: &mut bool,
) -> std::io::Result<()> {
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            return Ok(());
        }
        let retained = n.min(OUTPUT_LIMIT - output.len());
        output.extend_from_slice(&chunk[..retained]);
        *truncated |= retained < n;
    }
}

#[cfg(windows)]
struct ProcessGuard(*mut std::ffi::c_void);
#[cfg(windows)]
unsafe impl Send for ProcessGuard {}
#[cfg(windows)]
impl ProcessGuard {
    fn new(child: &mut Child) -> Result<Self> {
        #[repr(C)]
        #[derive(Default)]
        struct Basic {
            process_time: i64,
            job_time: i64,
            flags: u32,
            min_working_set: usize,
            max_working_set: usize,
            active: u32,
            affinity: usize,
            priority: u32,
            scheduling: u32,
        }
        #[repr(C)]
        #[derive(Default)]
        struct Extended {
            basic: Basic,
            io: [u64; 6],
            process_memory: usize,
            job_memory: usize,
            peak_process: usize,
            peak_job: usize,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateJobObjectW(
                attributes: *const std::ffi::c_void,
                name: *const u16,
            ) -> *mut std::ffi::c_void;
            fn SetInformationJobObject(
                job: *mut std::ffi::c_void,
                class: u32,
                data: *const std::ffi::c_void,
                length: u32,
            ) -> i32;
            fn AssignProcessToJobObject(
                job: *mut std::ffi::c_void,
                process: *mut std::ffi::c_void,
            ) -> i32;
        }
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        ensure!(
            !handle.is_null(),
            "create process job: {}",
            std::io::Error::last_os_error()
        );
        let guard = Self(handle);
        let mut limits = Extended::default();
        limits.basic.flags = 0x2000;
        ensure!(
            unsafe {
                SetInformationJobObject(
                    handle,
                    9,
                    (&limits as *const Extended).cast(),
                    std::mem::size_of::<Extended>() as u32,
                )
            } != 0,
            "set process job limits: {}",
            std::io::Error::last_os_error()
        );
        let process = child.raw_handle().context("process handle unavailable")?;
        let assigned = unsafe { AssignProcessToJobObject(handle, process) };
        if assigned == 0 {
            let error = std::io::Error::last_os_error();
            ensure!(child.try_wait()?.is_some(), "assign process job: {error}");
        }
        Ok(guard)
    }
}
#[cfg(windows)]
impl Drop for ProcessGuard {
    fn drop(&mut self) {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        }
        unsafe {
            CloseHandle(self.0);
        }
    }
}

#[cfg(unix)]
struct ProcessGuard(u32);
#[cfg(unix)]
impl ProcessGuard {
    fn new(child: &mut Child) -> Result<Self> {
        Ok(Self(child.id().context("process id unavailable")?))
    }
}
#[cfg(unix)]
impl Drop for ProcessGuard {
    fn drop(&mut self) {
        unsafe extern "C" {
            fn kill(pid: i32, signal: i32) -> i32;
        }
        unsafe {
            kill(-(self.0 as i32), 9);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn local() -> MachineConfig {
        MachineConfig {
            id: "test-local".into(),
            transport: Transport::Local {},
        }
    }
    fn spec(argv: Vec<String>) -> CommandSpec {
        CommandSpec {
            argv,
            cwd: None,
            timeout_seconds: 10,
        }
    }
    #[test]
    fn quoting_retains_shell_metacharacters() {
        assert_eq!(
            posix_quote("a'$(touch /tmp/no)"),
            "'a'\"'\"'$(touch /tmp/no)'"
        );
        assert_eq!(windows_quote(""), "\"\"");
        assert_eq!(windows_quote("a\"b\\"), "\"a\\\"b\\\\\"");
        assert_eq!(base64(b"hello"), "aGVsbG8=");
        let cmd = posix_command(&spec(vec!["echo".into(), "; $HOME".into()]));
        assert!(cmd.ends_with("-- 10s 'echo' '; $HOME'"));
    }
    #[test]
    fn invalid_destinations_and_unknown_config_are_rejected() {
        let config = MachineConfig {
            id: "a".into(),
            transport: Transport::Ssh {
                host: "-oProxyCommand=bad".into(),
                user: "student".into(),
                port: 22,
                identity: None,
                os: RemoteOs::Posix,
            },
        };
        assert!(config.validate().is_err());
        assert!(serde_json::from_str::<MachineConfig>(
            r#"{"id":"a","transport":{"kind":"local","unrecognized":true}}"#
        )
        .is_err());
        assert!(spec(vec!["echo\0ignored".into()]).validate().is_err());
    }
    #[tokio::test]
    async fn drains_both_streams_and_preserves_failure() {
        #[cfg(windows)]
        let argv = vec![
            "powershell.exe",
            "-NoProfile",
            "-Command",
            "[Console]::Out.Write('out');[Console]::Error.Write('err');exit 7",
        ];
        #[cfg(unix)]
        let argv = vec!["sh", "-c", "printf out; printf err >&2; exit 7"];
        let run = execute(
            &local(),
            &spec(argv.into_iter().map(str::to_owned).collect()),
        )
        .await
        .unwrap();
        assert_eq!(run.exit_code, Some(7));
        assert_eq!(run.stdout, "out");
        assert_eq!(run.stderr, "err");
        assert!(!run.timed_out);
    }
    #[tokio::test]
    async fn timeout_preserves_partial_output() {
        #[cfg(windows)]
        let argv = vec![
            "powershell.exe",
            "-NoProfile",
            "-Command",
            "[Console]::Out.Write('before'); Start-Sleep -Seconds 20",
        ];
        #[cfg(unix)]
        let argv = vec!["sh", "-c", "printf before; sleep 20"];
        let mut command = spec(argv.into_iter().map(str::to_owned).collect());
        command.timeout_seconds = 1;
        let run = execute(&local(), &command).await.unwrap();
        assert!(run.timed_out);
        assert_eq!(run.stdout, "before");
        assert!(run.elapsed_ms < 5000.0);
    }
    #[tokio::test]
    async fn retained_output_is_bounded_while_full_stream_drains() {
        #[cfg(windows)]
        let argv = vec![
            "powershell.exe",
            "-NoProfile",
            "-Command",
            "[Console]::Out.Write(('x' * 2200000));[Console]::Error.Write('done')",
        ];
        #[cfg(unix)]
        let argv = vec!["sh", "-c", "head -c 2200000 /dev/zero; printf done >&2"];
        let run = execute(
            &local(),
            &spec(argv.into_iter().map(str::to_owned).collect()),
        )
        .await
        .unwrap();
        assert_eq!(run.exit_code, Some(0));
        assert_eq!(run.stdout.len(), OUTPUT_LIMIT);
        assert!(run.stdout_truncated);
        assert_eq!(run.stderr, "done");
    }

    #[tokio::test]
    async fn honors_the_configured_working_directory() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let argv = vec![
            "powershell.exe",
            "-NoProfile",
            "-Command",
            "[Console]::Out.Write((Get-Location).Path)",
        ];
        #[cfg(unix)]
        let argv = vec!["pwd"];
        let mut command = spec(argv.into_iter().map(str::to_owned).collect());
        command.cwd = Some(dir.path().to_string_lossy().into_owned());
        let run = execute(&local(), &command).await.unwrap();
        assert_eq!(run.exit_code, Some(0), "{}", run.stderr);
        assert_eq!(std::path::Path::new(run.stdout.trim()), dir.path());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn cancelling_the_future_kills_local_descendants() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("descendant.pid");
        let script = format!("$p=Start-Process -WindowStyle Hidden -FilePath powershell.exe -ArgumentList '-NoProfile','-Command','Start-Sleep -Seconds 60' -PassThru;[IO.File]::WriteAllText('{}',[string]$p.Id);Start-Sleep -Seconds 60", marker.to_string_lossy().replace('\'',"''"));
        let mut command = spec(vec![
            "powershell.exe".into(),
            "-NoProfile".into(),
            "-Command".into(),
            script,
        ]);
        command.timeout_seconds = 20;
        let task = tokio::spawn(async move { execute(&local(), &command).await });
        let started = Instant::now();
        while !marker.exists() && started.elapsed() < Duration::from_secs(5) {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let pid = std::fs::read_to_string(&marker).expect("descendant started");
        let check = spec(vec![
            "powershell.exe".into(),
            "-NoProfile".into(),
            "-Command".into(),
            format!(
                "if(Get-Process -Id {} -ErrorAction SilentlyContinue){{exit 1}}",
                pid.trim()
            ),
        ]);
        let run = execute(&local(), &check).await.unwrap();
        assert_eq!(run.exit_code, Some(0), "descendant remained alive: {}", pid);
    }
    #[cfg(windows)]
    #[tokio::test]
    async fn encoded_remote_windows_wrapper_preserves_argv() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("echo-args.ps1");
        std::fs::write(
            &script,
            "[Console]::Out.Write(($args | ConvertTo-Json -Compress))",
        )
        .unwrap();
        // Execute the remote wrapper locally without SSH to test its actual
        // Windows PowerShell / ProcessStartInfo boundary.
        let argv = vec![
            "powershell.exe".into(),
            "-NoProfile".into(),
            "-ExecutionPolicy".into(),
            "Bypass".into(),
            "-File".into(),
            script.to_string_lossy().into_owned(),
            "space value".into(),
            "quote\"value".into(),
            "$literal;`".into(),
            "".into(),
        ];
        let wrapper = powershell_command(&spec(argv)).unwrap();
        let encoded = wrapper.rsplit(' ').next().unwrap();
        let run = execute(
            &local(),
            &spec(vec![
                "powershell.exe".into(),
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-EncodedCommand".into(),
                encoded.into(),
            ]),
        )
        .await
        .unwrap();
        assert_eq!(
            run.exit_code,
            Some(0),
            "stdout={} stderr={}",
            run.stdout,
            run.stderr
        );
        let values: Vec<String> = serde_json::from_str(&run.stdout).unwrap();
        assert_eq!(
            values,
            vec!["space value", "quote\"value", "$literal;`", ""]
        );
    }
}
