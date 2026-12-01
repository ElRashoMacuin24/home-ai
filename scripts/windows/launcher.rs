#![windows_subsystem = "windows"]

use std::{
    env,
    error::Error,
    ffi::c_void,
    fs, io,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    ptr,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const ERROR_ALREADY_EXISTS: i32 = 183;
const MESSAGE_INFORMATION: u32 = 0x40;
const MESSAGE_ERROR: u32 = 0x10;

#[link(name = "kernel32")]
extern "system" {
    fn CreateMutexW(attributes: *mut c_void, owned: i32, name: *const u16) -> *mut c_void;
    fn CloseHandle(handle: *mut c_void) -> i32;
}

#[link(name = "user32")]
extern "system" {
    fn MessageBoxW(window: *mut c_void, text: *const u16, caption: *const u16, kind: u32) -> i32;
}

type Result<T> = std::result::Result<T, Box<dyn Error>>;

struct LauncherLock(*mut c_void);

impl LauncherLock {
    fn acquire() -> io::Result<Option<Self>> {
        let name = wide("Local\\Home AI voice launcher 4416a8ab-78b8-4972-a157-c4b93107514b");
        // The handle keeps this named object alive for the lifetime of the launcher.
        let handle = unsafe { CreateMutexW(ptr::null_mut(), 0, name.as_ptr()) };
        let status = io::Error::last_os_error();
        if handle.is_null() {
            return Err(status);
        }
        let lock = Self(handle);
        if status.raw_os_error() == Some(ERROR_ALREADY_EXISTS) {
            Ok(None)
        } else {
            Ok(Some(lock))
        }
    }
}

impl Drop for LauncherLock {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

struct Install {
    root: PathBuf,
    launcher: PathBuf,
    assistant: PathBuf,
    config: PathBuf,
}

impl Install {
    fn find(executable: &Path) -> Result<Self> {
        let release = executable
            .parent()
            .ok_or("The launcher path is incomplete.")?;
        let root = release
            .parent()
            .and_then(Path::parent)
            .ok_or("Keep Home AI.exe in the installation's target\\release folder.")?
            .to_path_buf();
        let launcher = require_file(root.join("scripts").join("Start-Assistant.ps1"))?;
        let assistant = require_file(release.join("home-ai.exe"))?;
        require_file(release.join("home-tts-worker.exe"))?;
        let configuration = root.join("config");
        let local_config = configuration.join("local.json");
        let config = if local_config.exists() {
            require_file(local_config)?
        } else {
            require_file(configuration.join("default.json"))?
        };
        Ok(Self {
            root,
            launcher,
            assistant,
            config,
        })
    }

    fn check(&self) -> Result<()> {
        let check = Command::new(&self.assistant)
            .arg("--version")
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .output()?;
        if !check.status.success() || check.stdout.is_empty() {
            return Err(format!(
                "Home AI could not run its version check ({}). {}",
                check.status,
                String::from_utf8_lossy(&check.stderr).trim()
            )
            .into());
        }
        Ok(())
    }

    fn launch(&self) -> Result<()> {
        let Some(_lock) = LauncherLock::acquire()? else {
            message("Home AI is already open or starting.", MESSAGE_INFORMATION);
            return Ok(());
        };
        let system =
            env::var_os("SystemRoot").ok_or("Windows could not locate its system folder.")?;
        let shell = PathBuf::from(system).join("System32/WindowsPowerShell/v1.0/powershell.exe");
        let log_dir = self.root.join(".local").join("assistant-launch");
        fs::create_dir_all(&log_dir)?;
        let log_path = log_dir.join("launcher.log");
        let log = fs::File::create(&log_path)?;
        let result = Command::new(shell)
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&self.launcher)
            .arg("-Config")
            .arg(&self.config)
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .map_err(|error| {
                format!(
                    "Windows could not start the assistant. {error}\n\nLog: {}",
                    log_path.display()
                )
            })?;
        if !result.success() {
            return Err(format!(
                "Home AI exited with code {}. Open the launch log for the details.\n\n{}",
                result.code().unwrap_or(1),
                log_path.display()
            )
            .into());
        }
        Ok(())
    }
}

fn require_file(path: PathBuf) -> Result<PathBuf> {
    if !path.is_file() {
        return Err(format!("Home AI needs this file before it can start.\n\n{}\n\nRun the Windows setup from the Home AI folder.", path.display()).into());
    }
    Ok(path)
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn message(text: &str, kind: u32) {
    let text = wide(text);
    let caption = wide("Home AI");
    unsafe { MessageBoxW(ptr::null_mut(), text.as_ptr(), caption.as_ptr(), kind) };
}

fn main() -> ExitCode {
    let check = env::args_os().nth(1).is_some_and(|arg| arg == "--check");
    let run = || -> Result<()> {
        let install = Install::find(&env::current_exe()?)?;
        if check {
            install.check()
        } else {
            install.launch()
        }
    };
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            if check {
                eprintln!("{error}");
            } else {
                message(&error.to_string(), MESSAGE_ERROR);
            }
            ExitCode::FAILURE
        }
    }
}
