use anyhow::{Context, Result};
use clap::{Args, ValueEnum};
use home_face::{
    AgentMenu, AgentProfile, DisplayHandle, DisplayOptions, ModelChoice, PermissionsMenu,
    SettingsMenu, SwarmMenu, ThemePreset,
};
use std::{
    future::Future,
    path::PathBuf,
    sync::{atomic::Ordering, Arc},
    thread::JoinHandle,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
enum Palette {
    #[default]
    Amber,
    Green,
    Cyan,
    Clean,
    LowPower,
}

#[derive(Args, Default)]
pub struct DisplayArgs {
    /// CRT preset for the native display.
    #[arg(long, value_enum, default_value_t)]
    preset: Palette,
    /// JSON theme file, reloaded when it changes.
    #[arg(long)]
    theme: Option<PathBuf>,
    /// Save renderer timing summaries as JSON.
    #[arg(long)]
    render_report: Option<PathBuf>,
    /// Save a PNG of the native display.
    #[arg(long)]
    screenshot: Option<PathBuf>,
    #[arg(long, value_parser = clap::value_parser!(u32).range(480..=3840))]
    display_width: Option<u32>,
    #[arg(long, value_parser = clap::value_parser!(u32).range(320..=2160))]
    display_height: Option<u32>,
    #[arg(skip)]
    settings: Option<SettingsMenu>,
    #[arg(skip)]
    agents: Option<AgentMenu>,
    #[arg(skip)]
    swarm: Option<SwarmMenu>,
    #[arg(skip)]
    permissions: Option<PermissionsMenu>,
}

impl DisplayArgs {
    pub fn with_settings(mut self, settings: Option<SettingsMenu>) -> Self {
        self.settings = settings;
        self
    }

    pub fn with_permissions(mut self, permissions: PermissionsMenu) -> Self {
        self.permissions = Some(permissions);
        self
    }

    pub fn with_agents(
        mut self,
        profiles: crate::agent_profiles::Profiles,
        models: &[crate::config::ModelPreset],
    ) -> Self {
        let read = profiles.clone();
        self.agents = Some(AgentMenu {
            view: Arc::new(move || match read.list() {
                Ok(profiles) => profiles
                    .into_iter()
                    .map(|profile| AgentProfile {
                        id: profile.id,
                        name: profile.name,
                        personality: profile.personality,
                        model_id: profile.model_id,
                        voice_reference: profile.voice_reference,
                    })
                    .collect(),
                Err(error) => {
                    tracing::warn!(%error, "could not list custom agents");
                    Vec::new()
                }
            }),
            save: Arc::new(move |profile| {
                profiles
                    .save(crate::agent_profiles::Profile {
                        id: profile.id,
                        name: profile.name,
                        personality: profile.personality,
                        model_id: profile.model_id,
                        voice_reference: profile.voice_reference,
                    })
                    .map(|_| ())
            }),
            model_choices: models
                .iter()
                .map(|model| ModelChoice {
                    id: model.id.clone(),
                    label: model.label.clone(),
                })
                .collect(),
        });
        self
    }

    pub fn with_swarm(
        mut self,
        config: &crate::config::Config,
        model_gate: crate::voice::ModelGate,
        projects: crate::voice::SwarmJobs,
        permissions: Option<crate::project_permissions::Permissions>,
    ) -> Self {
        let models = config.models().to_vec();
        let runtime = tokio::runtime::Handle::current();
        let saved = config
            .swarm_roster()
            .read()
            .expect("swarm roster lock")
            .clone();
        let manager = config.active_model().unwrap_or(&models[0]).id.clone();
        let roster = saved.unwrap_or_else(|| {
            let mut workers = vec![models[0].id.clone()];
            if manager != models[0].id {
                workers.push(manager.clone());
            }
            crate::config::SwarmRoster { manager, workers }
        });
        let save_roster = config.save_roster_callback();
        let inspect = projects.clone();
        let cancel_project = projects.clone();
        self.swarm = Some(SwarmMenu {
            model_choices: models
                .iter()
                .map(|model| ModelChoice {
                    id: model.id.clone(),
                    label: model.label.clone(),
                })
                .collect(),
            manager_model_id: roster.manager,
            worker_model_ids: roster.workers,
            apply_roster: Some(Arc::new(move |roster| {
                save_roster(crate::config::SwarmRoster {
                    manager: roster.manager_model_id,
                    workers: roster.worker_model_ids,
                })
            })),
            project: Some(Arc::new(move || inspect.project())),
            cancel_project: Some(Arc::new(move |id| cancel_project.cancel_project(id))),
            run: Arc::new(move |request, progress, cancel| {
                runtime.block_on(async {
                    let _lease = model_gate
                        .try_read()
                        .context("The deep model is changing. Start the project when it's ready")?;
                    let mut updates = projects.subscribe();
                    let guarded = crate::permission_commands::recognize(&request.goal)
                        .filter(crate::permission_commands::Command::is_project_work);
                    let id = if let Some(command) = guarded {
                        let permissions = permissions
                            .clone()
                            .context("Project actions require the live Windows assistant.")?;
                        let roster = crate::config::SwarmRoster {
                            manager: request.manager_model_id,
                            workers: request.worker_model_ids,
                        };
                        projects.start_guarded(command, &models, roster, permissions, false)?
                    } else {
                        projects.start_text(
                            request.goal,
                            &models,
                            &request.manager_model_id,
                            &request.worker_model_ids,
                        )?
                    };
                    let stopped = async {
                        while !cancel.load(Ordering::Acquire) {
                            tokio::time::sleep(Duration::from_millis(40)).await;
                        }
                    };
                    tokio::pin!(stopped);
                    loop {
                        let snapshot = updates.borrow_and_update().clone();
                        if let Some(snapshot) = snapshot {
                            anyhow::ensure!(snapshot.id == id, "Another project is now open");
                            if !snapshot.running {
                                anyhow::ensure!(
                                    snapshot.succeeded,
                                    "{}\n{}",
                                    snapshot.status,
                                    snapshot.output
                                );
                                return Ok(snapshot.output.clone());
                            }
                            let _ =
                                progress.send(format!("{}\n{}", snapshot.status, snapshot.output));
                        }
                        tokio::select! {
                            biased;
                            _ = &mut stopped => {
                                projects.cancel_project(id);
                                anyhow::bail!("Project cancelled");
                            }
                            updated = updates.changed() => updated.context("The project closed")?,
                        }
                    }
                })
            }),
        });
        self
    }

    fn options(self) -> DisplayOptions {
        let defaults = DisplayOptions::default();
        DisplayOptions {
            width: self.display_width.unwrap_or(defaults.width),
            height: self.display_height.unwrap_or(defaults.height),
            preset: match self.preset {
                Palette::Amber => ThemePreset::Amber,
                Palette::Green => ThemePreset::Green,
                Palette::Cyan => ThemePreset::Cyan,
                Palette::Clean => ThemePreset::Clean,
                Palette::LowPower => ThemePreset::LowPower,
            },
            theme_path: self.theme,
            screenshot_path: self.screenshot,
            report_path: self.render_report,
            settings: self.settings,
            agents: self.agents,
            swarm: self.swarm,
            permissions: self.permissions,
            ..defaults
        }
    }
}

struct CloseDisplay(DisplayHandle);

impl Drop for CloseDisplay {
    fn drop(&mut self) {
        self.0.finish();
    }
}

fn start_voice<F, Fut>(voice: F) -> Result<JoinHandle<Result<()>>>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<()>>,
{
    std::thread::Builder::new()
        .name("voice-runtime".into())
        // Construct and poll the audio pipeline off the small Windows main stack.
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .enable_all()
                .build()
                .context("start voice runtime")?;
            runtime.block_on(async move { voice().await })
        })
        .context("start voice worker")
}

pub fn run_headless<F, Fut>(voice: F) -> Result<()>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<()>>,
{
    start_voice(voice)?
        .join()
        .map_err(|_| anyhow::anyhow!("voice worker panicked"))?
}

/// Windows owns the window event loop on the main thread. Voice and inference
/// run on their own runtime and can exit independently of a blocked present.
pub fn run<F, Fut>(options: DisplayArgs, wait_for_first_frame: bool, voice: F) -> Result<()>
where
    F: FnOnce(DisplayHandle, CancellationToken) -> Fut + Send + 'static,
    Fut: Future<Output = Result<()>>,
{
    let display = DisplayHandle::new();
    let handle = display.clone();
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let close = CloseDisplay(handle.clone());
    let worker = start_voice(move || async move {
        let _close = close;
        while wait_for_first_frame && !handle.is_ready() {
            anyhow::ensure!(
                !worker_stop.is_cancelled(),
                "display closed before the first frame"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        voice(handle, worker_stop).await
    })?;

    let rendered = home_face::run(display, options.options());
    stop.cancel();
    let spoken = worker
        .join()
        .map_err(|_| anyhow::anyhow!("voice worker panicked"))?;
    rendered?;
    spoken
}
