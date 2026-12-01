use crate::config::{ModelFormat, ModelPreset};
use anyhow::{ensure, Context, Result};
use home_ai_llm::LlamaCppBackend;
use std::{fs::File, path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    process::{Child, Command},
    time::{sleep, Instant},
};

/// Owns at most one additional model without taking ownership of existing servers.
pub(crate) struct DeepHost {
    managed: bool,
    timeout: Duration,
    active: Option<(ModelPreset, Child)>,
}

impl DeepHost {
    pub fn new(startup_timeout: Option<u64>) -> Self {
        Self {
            managed: startup_timeout.is_some(),
            timeout: Duration::from_secs(startup_timeout.unwrap_or(5)),
            active: None,
        }
    }

    pub async fn select(&mut self, preset: &ModelPreset) -> Result<()> {
        let backend = LlamaCppBackend::new(&preset.endpoint)?;
        if backend.health().await.is_ok() {
            if self
                .active
                .as_ref()
                .is_some_and(|(current, _)| current.id != preset.id)
            {
                self.stop_owned().await?;
            }
            return Ok(());
        }
        ensure!(
            self.managed,
            "Start {} at {} first",
            preset.label,
            preset.endpoint
        );
        let launch = Launch::resolve(preset)?;
        let previous = self.stop_owned().await?;
        match self.start(preset, backend, launch).await {
            Ok(()) => Ok(()),
            Err(error) => {
                if let Some(previous) = previous {
                    if let Err(restore) = self.restart(&previous).await {
                        anyhow::bail!(
                            "{error:#}. Could not restore {}: {restore:#}",
                            previous.label
                        );
                    }
                }
                Err(error)
            }
        }
    }

    async fn restart(&mut self, preset: &ModelPreset) -> Result<()> {
        self.start(
            preset,
            LlamaCppBackend::new(&preset.endpoint)?,
            Launch::resolve(preset)?,
        )
        .await
    }

    async fn stop_owned(&mut self) -> Result<Option<ModelPreset>> {
        let Some((preset, mut child)) = self.active.take() else {
            return Ok(None);
        };
        if child.try_wait()?.is_none() {
            child.kill().await.context("stop the previous deep model")?;
        }
        Ok(Some(preset))
    }

    async fn start(
        &mut self,
        preset: &ModelPreset,
        backend: LlamaCppBackend,
        launch: Launch,
    ) -> Result<()> {
        let directory = tempfile::Builder::new()
            .prefix("deep-model-")
            .tempdir_in(".local/assistant-launch")
            .context("create model log directory")?
            .keep();
        let log = directory.join("server.log");
        let stderr = File::create(&log)?;
        let mut command = Command::new(&launch.runtime);
        command
            .args([
                "--offline",
                "--host",
                "127.0.0.1",
                "--port",
                &launch.port.to_string(),
                "--no-ui",
                "--gpu-layers",
                "all",
                "--parallel",
                "2",
                "--ctx-size",
                "8192",
                "--flash-attn",
                "on",
                "--temp",
                "0",
                "--cache-ram",
                "0",
                "--no-cache-idle-slots",
                "--log-verbosity",
                "4",
                "--cors-origins",
                &preset.endpoint,
                "--no-cors-credentials",
            ])
            .arg("--model")
            .arg(&launch.weights)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stderr.try_clone()?))
            .stderr(Stdio::from(stderr))
            .kill_on_drop(true);
        if launch.embedded_template {
            command.arg("--jinja");
        }
        if preset.id == "inkling" {
            command.arg("--special");
        }
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let mut child = command
            .spawn()
            .with_context(|| format!("start {}", preset.label))?;
        let deadline = Instant::now() + self.timeout;
        loop {
            if let Some(status) = child.try_wait()? {
                anyhow::bail!(
                    "{} exited with {status}. Log at {}",
                    preset.label,
                    log.display()
                );
            }
            if backend.health().await.is_ok() && child.try_wait()?.is_none() {
                self.active = Some((preset.clone(), child));
                return Ok(());
            }
            if Instant::now() >= deadline {
                child.kill().await.ok();
                anyhow::bail!(
                    "{} did not become ready. Log at {}",
                    preset.label,
                    log.display()
                );
            }
            sleep(Duration::from_millis(220)).await;
        }
    }
}

struct Launch {
    port: u16,
    runtime: PathBuf,
    weights: PathBuf,
    embedded_template: bool,
}

impl Launch {
    fn resolve(preset: &ModelPreset) -> Result<Self> {
        let port = preset
            .endpoint
            .trim_end_matches('/')
            .strip_prefix("http://127.0.0.1:")
            .and_then(|port| port.parse().ok())
            .filter(|port| *port != 0)
            .context("automatic model startup needs an IPv4 loopback port")?;
        let (runtime, weights) = match (&preset.server, &preset.weights) {
            (Some(runtime), Some(weights)) => (runtime.clone(), weights.clone()),
            (None, None) if cfg!(windows) && preset.id == "qwen-deep" && port == 8081 => (
                ".local/llama-b12308-cuda-13.5/llama-server.exe".into(),
                ".local/models/Qwen3-30B-A3B-Q4_K_M.gguf".into(),
            ),
            _ => anyhow::bail!("Start {} at {} first", preset.label, preset.endpoint),
        };
        ensure!(
            runtime.is_file() && weights.is_file(),
            "{} is missing its local runtime or weights",
            preset.label
        );
        std::fs::create_dir_all(".local/assistant-launch")?;
        Ok(Self {
            port,
            runtime: runtime.canonicalize()?,
            weights: weights.canonicalize()?,
            embedded_template: preset.format == ModelFormat::ServerTemplate,
        })
    }
}
