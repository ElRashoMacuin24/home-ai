use super::{history::system_message, Engine};
use crate::{
    config::{ApplySettings, ModelFormat, ModelPreset, SettingsUpdate},
    model_runtime::DeepHost,
};
use anyhow::{Context, Result};
use home_ai_llm::LlamaCppBackend;
use home_turn::WakeWord;
use std::{path::PathBuf, sync::Arc};
use tokio::{
    sync::{mpsc, oneshot, Mutex, RwLock},
    task::JoinHandle,
};

pub(crate) type ModelGate = Arc<RwLock<()>>;
pub(crate) type SettingsReceiver = mpsc::Receiver<Request>;

pub(crate) struct Request {
    update: SettingsUpdate,
    ack: oneshot::Sender<Result<()>>,
}

pub(crate) fn channel() -> (ApplySettings, SettingsReceiver) {
    let (send, receive) = mpsc::channel(1);
    let callback = Arc::new(move |update| {
        let (ack, response) = oneshot::channel();
        send.try_send(Request { update, ack }).map_err(|_| {
            anyhow::anyhow!("The assistant cannot accept a settings change right now.")
        })?;
        response
            .blocking_recv()
            .context("The assistant stopped while applying settings")?
    });
    (callback, receive)
}

pub(super) struct LiveSettings {
    receive: SettingsReceiver,
    waiting: Option<Request>,
    task: Option<JoinHandle<Result<Applied>>>,
    ready: Option<Applied>,
    host: Arc<Mutex<DeepHost>>,
    model_gate: ModelGate,
    wake_dir: PathBuf,
    current: ModelPreset,
}

struct Applied {
    parts: SettingsParts,
    ack: oneshot::Sender<Result<()>>,
}

struct SettingsParts {
    name: String,
    phrase: String,
    prefix: String,
    model: ModelPreset,
    backend: LlamaCppBackend,
    wake: Option<WakeWord>,
    system: Option<Arc<str>>,
}

impl LiveSettings {
    pub fn new(
        receive: SettingsReceiver,
        host: Arc<Mutex<DeepHost>>,
        model_gate: ModelGate,
        wake_dir: PathBuf,
        current: ModelPreset,
    ) -> Self {
        Self {
            receive,
            waiting: None,
            task: None,
            ready: None,
            host,
            model_gate,
            wake_dir,
            current,
        }
    }

    pub async fn tick(&mut self, engine: &mut Engine<'_>) -> Result<()> {
        if self.task.as_ref().is_some_and(JoinHandle::is_finished) {
            let task = self.task.take().expect("settings task is finished");
            match task.await? {
                Ok(applied) => self.ready = Some(applied),
                Err(error) => {
                    tracing::warn!(%error, "could not apply settings");
                    engine.deep_switching = false;
                }
            }
        }
        if engine.idle() {
            if let Some(Applied {
                parts: applied,
                ack,
            }) = self.ready.take()
            {
                let services = engine
                    .services
                    .as_mut()
                    .context("Voice settings require Phase 2")?;
                let services = Arc::make_mut(services);
                services.wake_phrase.clone_from(&applied.phrase);
                services.deep_uses_fast_slot =
                    same_endpoint(&engine.config.endpoint, &applied.model.endpoint);
                services.deep = applied.backend;
                services.deep_model_label.clone_from(&applied.model.label);
                services.deep_system = applied.system;
                services.set_prompt_prefix(&applied.prefix);
                engine.config.to_mut().prefix = applied.prefix;
                if let Some(wake) = applied.wake {
                    engine.input.replace_wake(wake);
                }
                engine.draft = None;
                if let Some(agents) = &mut engine.agents {
                    agents.default_name.clone_from(&applied.name);
                }
                if let Some(display) = &engine.display {
                    display.handle().update(|snapshot| {
                        if !engine
                            .agents
                            .as_ref()
                            .is_some_and(super::agents::AgentSession::has_reply)
                        {
                            snapshot.assistant = Some(applied.name.to_uppercase());
                        }
                    });
                }
                engine.active_model = Some(applied.model.id.clone());
                self.current = applied.model;
                engine.deep_switching = false;
                let _ = ack.send(Ok(()));
            }
        }
        if self.task.is_some() || self.ready.is_some() {
            return Ok(());
        }
        if self.waiting.is_none() {
            self.waiting = self.receive.try_recv().ok();
        }
        let Some(request) = &self.waiting else {
            return Ok(());
        };
        let change_model = request.update.model.id != self.current.id;
        let lease = if change_model {
            if engine.swarm.is_running() || !engine.idle() {
                return Ok(());
            }
            let Ok(lease) = self.model_gate.clone().try_write_owned() else {
                return Ok(());
            };
            engine.deep_switching = true;
            Some(lease)
        } else {
            None
        };
        let request = self.waiting.take().expect("settings request exists");
        let previous = self.current.clone();
        let host = self.host.clone();
        let wake_dir = self.wake_dir.clone();
        let open_wake = engine.input.has_wake()
            && engine
                .services
                .as_ref()
                .is_some_and(|services| services.wake_phrase != request.update.wake_phrase);
        self.task = Some(tokio::spawn(async move {
            let _lease = lease;
            let Request { update, ack } = request;
            match prepare(update, previous, host, wake_dir, open_wake, change_model).await {
                Ok(parts) => Ok(Applied { ack, parts }),
                Err(error) => {
                    let _ = ack.send(Err(anyhow::anyhow!("{error:#}")));
                    Err(error)
                }
            }
        }));
        Ok(())
    }
}

impl Drop for LiveSettings {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

async fn prepare(
    update: SettingsUpdate,
    previous: ModelPreset,
    host: Arc<Mutex<DeepHost>>,
    wake_dir: PathBuf,
    open_wake: bool,
    change_model: bool,
) -> Result<SettingsParts> {
    let SettingsUpdate {
        name,
        wake_phrase,
        prefix,
        model,
        save,
    } = update;
    let wake = if open_wake {
        let phrase = wake_phrase.clone();
        Some(tokio::task::spawn_blocking(move || WakeWord::open(&wake_dir, &phrase)).await??)
    } else {
        None
    };
    let system = if model.format == ModelFormat::ServerTemplate {
        Some(Arc::from(
            system_message(&prefix).context("Missing system message")?,
        ))
    } else {
        None
    };
    let backend = LlamaCppBackend::new(&model.endpoint)?;
    if change_model {
        host.lock().await.select(&model).await?;
    }
    let outcome = tokio::task::spawn_blocking(save)
        .await
        .context("Save settings worker stopped")
        .and_then(|result| result);
    if let Err(error) = outcome {
        if change_model {
            host.lock()
                .await
                .select(&previous)
                .await
                .context("Restore prior model after settings save failed")?;
        }
        return Err(error);
    }
    Ok(SettingsParts {
        name,
        phrase: wake_phrase,
        prefix,
        model,
        backend,
        wake,
        system,
    })
}

pub(super) fn same_endpoint(first: &str, second: &str) -> bool {
    first
        .trim_end_matches('/')
        .eq_ignore_ascii_case(second.trim_end_matches('/'))
}
