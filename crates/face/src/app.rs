use std::{
    fs,
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use home_ui::{Canvas, Effects, Theme, ThemeLoader, ThemePreset};
use winit::{
    application::ApplicationHandler,
    dpi::{PhysicalPosition, PhysicalSize},
    event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    keyboard::{KeyCode, ModifiersState, PhysicalKey},
    window::{Fullscreen, Window, WindowId},
};

use crate::{
    agents,
    gpu::{Display, Gpu},
    metrics::Measures,
    permissions,
    scene::{self, Frame, Gallery, HEIGHT, STATES, WIDTH},
    settings::{self, EditAction, Editor},
    swarm, DisplayHandle, DisplayOptions, DisplaySnapshot, FaceState, RenderReport,
};

/// Runs the native display event loop on the main thread until the window or voice runtime closes.
pub fn run(handle: DisplayHandle, options: DisplayOptions) -> Result<RenderReport> {
    let result = run_inner(handle.clone(), options);
    handle.finish();
    result
}

fn run_inner(handle: DisplayHandle, options: DisplayOptions) -> Result<RenderReport> {
    anyhow::ensure!(
        options.width > 0 && options.height > 0,
        "display dimensions must be positive"
    );
    anyhow::ensure!(options.frames != Some(0), "frame count must be positive");
    let events = EventLoop::new().context("create native display event loop")?;
    let mut app = App::new(handle, options);
    events
        .run_app(&mut app)
        .context("run native display event loop")?;
    if let Some(error) = app.error.take() {
        return Err(error);
    }
    app.finalize()
}

struct App {
    handle: DisplayHandle,
    options: DisplayOptions,
    gpu: Option<Gpu>,
    displays: Vec<Display>,
    canvases: Vec<Canvas>,
    theme: Theme,
    loader: Option<ThemeLoader>,
    gallery: Gallery,
    snapshot: DisplaySnapshot,
    revision: u64,
    measures: Measures,
    started: Option<Instant>,
    last_present: Option<Instant>,
    wake_shown: Option<Instant>,
    previous_wake: u64,
    previous_state: u64,
    previous_speech: u64,
    ready: bool,
    boot_skipped: bool,
    samples: [f32; 64],
    next_sample: Option<Instant>,
    amplitude: f32,
    cursor: [f32; 2],
    modifiers: ModifiersState,
    settings_editor: Option<Editor>,
    settings_open: bool,
    swarm_editor: Option<swarm::Editor>,
    swarm_open: bool,
    permissions_editor: Option<permissions::Editor>,
    permissions_open: bool,
    agents_editor: Option<agents::Editor>,
    agents_open: bool,
    previous_permissions_command: u64,
    handoff: Handoff,
    next_draw: Option<Instant>,
    frame_count: u64,
    secondary_frames: u64,
    handoff_count: u64,
    skipped: u64,
    error: Option<anyhow::Error>,
}

impl App {
    fn new(handle: DisplayHandle, options: DisplayOptions) -> Self {
        let theme = Theme::preset(options.preset);
        let loader = options
            .theme_path
            .clone()
            .map(|path| ThemeLoader::new(path, theme.clone()));
        let preset = ThemePreset::ALL
            .iter()
            .position(|&p| p == options.preset)
            .unwrap_or_default();
        let boot_skipped = options.frames.is_some()
            || options.report_path.is_some()
            || options.screenshot_path.is_some();
        let permissions_editor = options.permissions.as_ref().map(permissions::Editor::new);
        Self {
            handle,
            options,
            theme,
            loader,
            gallery: Gallery { preset, effect: 0 },
            gpu: None,
            displays: Vec::new(),
            canvases: Vec::new(),
            snapshot: DisplaySnapshot::default(),
            revision: 0,
            measures: Measures::default(),
            started: None,
            last_present: None,
            wake_shown: None,
            previous_wake: 0,
            previous_state: 0,
            previous_speech: 0,
            ready: false,
            boot_skipped,
            samples: [0.0; 64],
            next_sample: None,
            amplitude: 0.0,
            cursor: [0.0; 2],
            modifiers: ModifiersState::empty(),
            settings_editor: None,
            settings_open: false,
            swarm_editor: None,
            swarm_open: false,
            permissions_editor,
            permissions_open: false,
            agents_editor: None,
            agents_open: false,
            previous_permissions_command: 0,
            handoff: Handoff::default(),
            next_draw: None,
            frame_count: 0,
            secondary_frames: 0,
            handoff_count: 0,
            skipped: 0,
            error: None,
        }
    }

    fn initialize(&mut self, events: &ActiveEventLoop) -> Result<()> {
        self.reload_theme(Instant::now());
        self.publish_sound();
        let primary = self.open_window(events, 0)?;
        let measure = self.options.report_path.is_some() || self.options.frames.is_some();
        let (gpu, display) = Gpu::open(primary, self.options.uncapped, measure)?;
        eprintln!(
            "Home Signal display on {} ({:?})",
            gpu.info().name,
            gpu.info().backend
        );
        self.displays.push(display);
        self.canvases.push(Canvas::new(WIDTH, HEIGHT));
        self.gpu = Some(gpu);
        if self.options.handoff {
            self.add_room(events)?;
        }
        self.started = Some(Instant::now());
        Ok(())
    }

    fn open_window(&self, events: &ActiveEventLoop, room: usize) -> Result<Arc<Window>> {
        let title = match (room, self.options.gallery, self.options.handoff) {
            (1, _, _) => "Home Signal - Room B",
            (_, true, _) => "Home Signal - Style Gallery",
            (_, _, true) => "Home Signal - Room A",
            _ => "Home Signal",
        };
        let monitor = events.primary_monitor();
        let side_by_side = monitor
            .as_ref()
            .is_some_and(|m| m.size().width >= self.options.width + 820);
        let size = if room == 1 {
            PhysicalSize::new(self.options.width.min(768), self.options.height.min(480))
        } else {
            PhysicalSize::new(self.options.width, self.options.height)
        };
        let mut attributes = Window::default_attributes()
            .with_title(title)
            .with_inner_size(size);
        if self.options.fullscreen && room == 0 {
            attributes = attributes.with_fullscreen(Some(Fullscreen::Borderless(monitor.clone())));
        }
        if (self.options.handoff || room == 1) && side_by_side {
            if let Some(monitor) = monitor {
                let left = monitor.position().x
                    + if room == 1 {
                        self.options.width as i32 + 48
                    } else {
                        16
                    };
                attributes = attributes
                    .with_position(PhysicalPosition::new(left, monitor.position().y + 54));
            }
        }
        Ok(Arc::new(events.create_window(attributes)?))
    }

    fn add_room(&mut self, events: &ActiveEventLoop) -> Result<()> {
        let window = self.open_window(events, 1)?;
        let gpu = self
            .gpu
            .as_ref()
            .context("display GPU was not initialized")?;
        self.displays.push(gpu.add_display(window, true)?);
        self.canvases.push(Canvas::new(WIDTH, HEIGHT));
        eprintln!("Home Signal handoff display connected");
        Ok(())
    }

    fn publish_sound(&self) {
        self.handle
            .set_sound_theme(&self.theme.sound.palette, self.theme.sound.gain);
    }

    fn reload_theme(&mut self, now: Instant) {
        if let Some(loader) = &mut self.loader {
            match loader.poll(now) {
                Ok(true) => {
                    self.theme = loader.theme().clone();
                    self.publish_sound();
                }
                Ok(false) => {}
                Err(error) => eprintln!("Home Signal theme: {error}"),
            }
        }
    }

    fn redraw(&mut self, index: usize) -> Result<()> {
        let before_acquire = Instant::now();
        let Some(gpu) = &mut self.gpu else {
            return Ok(());
        };
        let Some(output) = self.displays[index].acquire(gpu)? else {
            if index == 0 {
                self.skipped += 1;
                self.next_draw = Some(before_acquire + Duration::from_millis(32));
            }
            return Ok(());
        };
        let now = Instant::now();
        if index == 0 {
            self.poll_permissions();
            if let (Some(editor), Some(menu)) =
                (&mut self.settings_editor, &mut self.options.settings)
            {
                editor.poll(menu);
            }
            if let Some(editor) = &mut self.agents_editor {
                editor.poll();
            }
            self.next_draw = None;
            self.reload_theme(now);
        }
        let (published_state, state_stamp) = self.handle.state();
        let wake_stamp = self.handle.wake();
        let speech_stamp = self.handle.speech();
        let (active, gaze, signal) = self.handoff.sample(index, now);
        let (remote_gaze, remote_static) = self.handle.remote_handoff(now);
        self.boot_skipped |= remote_static > 0.0;
        if active && wake_stamp != self.previous_wake {
            self.wake_shown = Some(now);
            self.boot_skipped = true;
        }
        let started = self.started.unwrap_or(now);
        let seconds = now.saturating_duration_since(started).as_secs_f32();
        let state = if active {
            published_state
        } else {
            FaceState::Sleeping
        };
        let wake = self.wake_shown.map_or(0.0, |started| {
            (1.0 - now.saturating_duration_since(started).as_secs_f32() / 0.45).max(0.0)
        });
        let boot = (!self.boot_skipped && published_state == FaceState::Idle && seconds < 0.42)
            .then_some(seconds / 0.42);
        if index == 0 {
            self.handle
                .read_snapshot(&mut self.revision, &mut self.snapshot);
            let input = if self.options.gallery
                && matches!(published_state, FaceState::Listening | FaceState::Speaking)
            {
                (seconds * 6.8).sin().abs() * (seconds * 19.0).cos().abs() * 0.82
            } else {
                self.handle.amplitude()
            };
            self.amplitude += (input.sqrt() - self.amplitude)
                * if input.sqrt() > self.amplitude {
                    0.60
                } else {
                    0.28
                };
            if self.next_sample.is_none_or(|next| now >= next) {
                self.samples.rotate_left(1);
                self.samples[63] = self.amplitude;
                self.next_sample = Some(now + Duration::from_millis(22));
            }
        }
        let room = if self.displays.len() > 1 {
            Some(if index == 0 { "ROOM A" } else { "ROOM B" })
        } else {
            None
        };
        let alert_theme;
        let theme = if state == FaceState::Alert {
            alert_theme = self.theme.clone().for_alert();
            &alert_theme
        } else {
            &self.theme
        };
        let settings_available = index == 0 && self.settings_available();
        let swarm_available = index == 0 && self.swarm_available();
        let permissions_available = index == 0 && self.permissions_available();
        let agents_available = index == 0 && self.agents_available();
        if index == 0 {
            if let Some(editor) = &mut self.permissions_editor {
                self.canvases[index].set_font(theme.font);
                editor.prepare(&self.canvases[index]);
            }
            if let Some(editor) = &mut self.swarm_editor {
                if let Some(menu) = &mut self.options.swarm {
                    editor.poll_roster(menu);
                }
                editor.poll();
                if let Some(menu) = &self.options.swarm {
                    editor.poll_shared(menu);
                }
                self.canvases[index].set_font(theme.font);
                editor.prepare(&self.canvases[index]);
            }
        }
        scene::draw(
            &mut self.canvases[index],
            Frame {
                state,
                snapshot: &self.snapshot,
                room,
                seconds,
                since_state: if state_stamp == 0 {
                    seconds
                } else {
                    self.handle.elapsed_from(state_stamp, now) as f32 / 1000.0
                },
                amplitude: if active { self.amplitude } else { 0.0 },
                scope: if active { &self.samples } else { &[0.0; 64] },
                wake: if active { wake } else { 0.0 },
                gaze: gaze + remote_gaze,
                static_strength: signal.max(remote_static),
                gallery: self.options.gallery.then_some(self.gallery),
                boot,
                settings_available,
                settings_editor: if index == 0 && self.settings_open {
                    self.settings_editor.as_ref()
                } else {
                    None
                },
                swarm_available,
                swarm_editor: if index == 0 && self.swarm_open {
                    self.swarm_editor.as_ref()
                } else {
                    None
                },
                permissions_available,
                permissions_editor: if index == 0 && self.permissions_open {
                    self.permissions_editor.as_ref()
                } else {
                    None
                },
                agents_available,
                agents_editor: if index == 0 && self.agents_open {
                    self.agents_editor.as_ref()
                } else {
                    None
                },
            },
            theme,
        );
        let gpu = self
            .gpu
            .as_mut()
            .context("display GPU was not initialized")?;
        let submitted = self.displays[index].present(
            gpu,
            output,
            &self.canvases[index],
            theme,
            seconds,
            index == 0,
        );
        if active {
            if self.ready && state_stamp != 0 && state_stamp != self.previous_state {
                self.measures
                    .state
                    .push(self.handle.elapsed_from(state_stamp, submitted));
            }
            if wake_stamp != 0 && wake_stamp != self.previous_wake {
                self.measures
                    .wake
                    .push(self.handle.elapsed_from(wake_stamp, submitted));
            }
            if state == FaceState::Listening
                && speech_stamp != 0
                && speech_stamp != self.previous_speech
            {
                self.measures
                    .speech
                    .push(self.handle.elapsed_from(speech_stamp, submitted));
                self.previous_speech = speech_stamp;
            }
            self.previous_state = state_stamp;
            self.previous_wake = wake_stamp;
        }
        if index != 0 {
            self.secondary_frames += 1;
            return Ok(());
        }
        if self.frame_count >= 5 {
            self.measures
                .cpu
                .push(ms(submitted.saturating_duration_since(now)));
            self.measures
                .acquire
                .push(ms(now.saturating_duration_since(before_acquire)));
            if let Some(previous) = self.last_present {
                self.measures
                    .interval
                    .push(ms(submitted.saturating_duration_since(previous)));
            }
            gpu.collect(&mut self.measures.gpu, false);
        } else {
            gpu.collect(&mut Default::default(), false);
        }
        self.last_present = Some(submitted);
        self.frame_count += 1;
        if !self.ready {
            self.ready = true;
            self.handle.0.ready.store(true, Ordering::Release);
        }
        Ok(())
    }

    fn finalize(mut self) -> Result<RenderReport> {
        let mut report = RenderReport::default();
        if let (Some(gpu), Some(display)) = (&mut self.gpu, self.displays.first()) {
            gpu.collect(&mut self.measures.gpu, true);
            let info = gpu.info();
            report.adapter = info.name;
            report.backend = format!("{:?}", info.backend);
            report.present_mode = format!("{:?}", display.present_mode());
            report.monitor_refresh_hz = display
                .window
                .current_monitor()
                .and_then(|m| m.refresh_rate_millihertz())
                .map(|hz| f64::from(hz) / 1000.0);
            [report.width, report.height] = display.extent();
            report.windows = self.displays.len();
            if let (Some(path), Some(started), Some(presented)) = (
                &self.options.screenshot_path,
                self.started,
                self.last_present,
            ) {
                let theme = if self.handle.state().0 == FaceState::Alert {
                    self.theme.clone().for_alert()
                } else {
                    self.theme.clone()
                };
                gpu.capture(
                    display,
                    &self.canvases[0],
                    &theme,
                    presented.saturating_duration_since(started).as_secs_f32(),
                    path,
                )?;
                if let Some(secondary) = self.displays.get(1).filter(|_| self.secondary_frames > 0)
                {
                    let mut name = path.file_stem().unwrap_or_default().to_os_string();
                    name.push("-room-b.png");
                    gpu.capture(
                        secondary,
                        &self.canvases[1],
                        &theme,
                        presented.saturating_duration_since(started).as_secs_f32(),
                        &path.with_file_name(name),
                    )?;
                }
            }
        }
        report.presented_frames = self.frame_count;
        report.secondary_frames = self.secondary_frames;
        report.handoffs = self.handoff_count;
        report.skipped_frames = self.skipped;
        report.cpu_render_ms = self.measures.cpu.stats();
        report.gpu_render_ms = self.measures.gpu.stats();
        report.surface_acquire_ms = self.measures.acquire.stats();
        report.present_interval_ms = self.measures.interval.stats();
        report.state_to_present_ms = self.measures.state.stats();
        report.wake_to_present_ms = self.measures.wake.stats();
        report.speech_to_present_ms = self.measures.speech.stats();
        if let Some(path) = &self.options.report_path {
            fs::write(path, serde_json::to_vec_pretty(&report)?)
                .with_context(|| format!("write render report {}", path.display()))?;
        }
        Ok(report)
    }

    fn key(&mut self, events: &ActiveEventLoop, key: KeyCode) -> Result<()> {
        match key {
            KeyCode::Escape => events.exit(),
            KeyCode::F2 if self.settings_available() => self.open_settings(),
            KeyCode::F3 if self.swarm_available() => self.open_swarm(),
            KeyCode::F4 if self.permissions_available() => self.open_permissions(),
            KeyCode::Space => self.boot_skipped = true,
            KeyCode::KeyH if self.options.handoff || self.options.gallery => {
                if self.displays.len() == 1 {
                    self.add_room(events)?;
                }
                self.handoff_count += u64::from(self.handoff.begin(Instant::now()));
            }
            KeyCode::KeyW if self.options.gallery => {
                self.handle.mark_wake(Instant::now());
                self.handle.set_state(FaceState::Attentive);
            }
            key if self.options.gallery => self.gallery_key(key),
            _ => {}
        }
        Ok(())
    }

    fn settings_available(&self) -> bool {
        !self.options.gallery && self.options.settings.is_some()
    }

    fn swarm_available(&self) -> bool {
        !self.options.gallery && self.options.swarm.is_some()
    }

    fn form_available(&self) -> bool {
        self.settings_available()
            || self.swarm_available()
            || self.permissions_available()
            || self.agents_available()
    }

    fn permissions_available(&self) -> bool {
        !self.options.gallery && self.options.permissions.is_some()
    }

    fn agents_available(&self) -> bool {
        !self.options.gallery && self.options.agents.is_some()
    }

    fn open_agents(&mut self) {
        if !self.agents_available() {
            return;
        }
        if let Some(editor) = &mut self.agents_editor {
            editor.reopen();
        } else {
            self.agents_editor = self.options.agents.as_ref().map(agents::Editor::new);
        }
        self.permissions_open = false;
        self.swarm_open = false;
        self.settings_open = false;
        self.agents_open = true;
        self.boot_skipped = true;
        self.displays[0].window.set_ime_allowed(true);
    }

    fn close_agents(&mut self) {
        self.agents_open = false;
        self.displays[0].window.set_ime_allowed(false);
    }

    fn poll_permissions(&mut self) {
        let mut requested = false;
        if let (Some(editor), Some(menu)) =
            (&mut self.permissions_editor, &self.options.permissions)
        {
            editor.poll(menu);
            requested = editor.take_open_request();
        }
        if requested {
            self.open_permissions();
        }
        let command = self.handle.permissions_command();
        if command != self.previous_permissions_command {
            self.previous_permissions_command = command;
            if command & 1 == 1 {
                self.open_permissions();
            } else {
                self.permissions_open = false;
                self.displays[0].window.set_ime_allowed(false);
            }
        }
    }

    fn open_permissions(&mut self) {
        if !self.permissions_available() {
            return;
        }
        if let (Some(editor), Some(menu)) =
            (&mut self.permissions_editor, &self.options.permissions)
        {
            editor.reopen(menu);
        }
        self.swarm_open = false;
        self.settings_open = false;
        self.agents_open = false;
        self.permissions_open = true;
        self.boot_skipped = true;
        self.displays[0].window.set_ime_allowed(true);
    }

    fn edit_permissions(&mut self, action: permissions::EditAction) {
        match action {
            permissions::EditAction::KeepOpen => {}
            permissions::EditAction::Close => {
                self.permissions_open = false;
                self.displays[0].window.set_ime_allowed(false);
            }
            permissions::EditAction::Submit(action) => {
                if let (Some(editor), Some(menu)) =
                    (&mut self.permissions_editor, &self.options.permissions)
                {
                    editor.submit(menu, action);
                }
            }
        }
    }

    fn open_swarm(&mut self) {
        if self.swarm_available() {
            self.permissions_open = false;
            self.agents_open = false;
            if self.swarm_editor.is_none() {
                self.swarm_editor = self.options.swarm.as_ref().map(swarm::Editor::new);
            }
            if let (Some(editor), Some(menu)) = (&mut self.swarm_editor, &self.options.swarm) {
                editor.reopen(menu);
            }
            self.settings_open = false;
            self.swarm_open = true;
            self.boot_skipped = true;
            self.displays[0].window.set_ime_allowed(true);
        }
    }

    fn edit_swarm(&mut self, action: swarm::EditAction) {
        match action {
            swarm::EditAction::KeepOpen => {}
            swarm::EditAction::Close => {
                self.swarm_open = false;
                self.displays[0].window.set_ime_allowed(false);
            }
            swarm::EditAction::Run => {
                if let (Some(editor), Some(menu)) = (&mut self.swarm_editor, &self.options.swarm) {
                    editor.start(menu);
                }
            }
            swarm::EditAction::ApplyRoster => {
                if let (Some(editor), Some(menu)) = (&mut self.swarm_editor, &self.options.swarm) {
                    editor.apply_roster(menu);
                }
            }
            swarm::EditAction::CancelProject(id) => {
                if let (Some(editor), Some(menu)) = (&mut self.swarm_editor, &self.options.swarm) {
                    editor.cancel_shared(menu, id);
                }
            }
        }
    }

    fn open_settings(&mut self) {
        if self.settings_available() {
            self.permissions_open = false;
            self.swarm_open = false;
            self.agents_open = false;
            if self.settings_editor.is_none() {
                self.settings_editor = self.options.settings.as_ref().map(Editor::new);
            }
            self.settings_open = true;
            self.boot_skipped = true;
            self.displays[0].window.set_ime_allowed(true);
        }
    }

    fn edit_settings(&mut self, action: EditAction) {
        match action {
            EditAction::KeepOpen => {}
            EditAction::Close => {
                self.settings_open = false;
                if self
                    .settings_editor
                    .as_ref()
                    .is_some_and(|editor| !editor.is_applying())
                {
                    self.settings_editor = None;
                }
                self.displays[0].window.set_ime_allowed(false);
            }
            EditAction::Save => {
                if let (Some(editor), Some(menu)) =
                    (&mut self.settings_editor, &mut self.options.settings)
                {
                    editor.save(menu);
                }
            }
        }
    }

    fn gallery_key(&mut self, key: KeyCode) {
        let effects = Effects::controls();
        match key {
            KeyCode::BracketLeft | KeyCode::BracketRight => {
                let count = ThemePreset::ALL.len();
                let offset = if key == KeyCode::BracketLeft {
                    count - 1
                } else {
                    1
                };
                self.gallery.preset = (self.gallery.preset + offset) % count;
                self.theme = Theme::preset(ThemePreset::ALL[self.gallery.preset]);
                self.publish_sound();
            }
            KeyCode::ArrowUp => {
                self.gallery.effect = (self.gallery.effect + effects.len() - 1) % effects.len()
            }
            KeyCode::ArrowDown => self.gallery.effect = (self.gallery.effect + 1) % effects.len(),
            KeyCode::ArrowLeft | KeyCode::ArrowRight => {
                let effect = effects[self.gallery.effect];
                let delta = if key == KeyCode::ArrowLeft {
                    -0.05
                } else {
                    0.05
                };
                self.theme
                    .effects
                    .set(effect, self.theme.effects.get(effect) + delta);
            }
            KeyCode::KeyR => {
                self.theme = self.loader.as_ref().map_or_else(
                    || Theme::preset(ThemePreset::ALL[self.gallery.preset]),
                    |loader| loader.theme().clone(),
                );
                self.publish_sound();
            }
            _ => {
                if let Some(index) = [
                    KeyCode::Digit1,
                    KeyCode::Digit2,
                    KeyCode::Digit3,
                    KeyCode::Digit4,
                    KeyCode::Digit5,
                    KeyCode::Digit6,
                    KeyCode::Digit7,
                ]
                .iter()
                .position(|&k| k == key)
                {
                    self.boot_skipped = true;
                    self.handle.set_state(STATES[index]);
                }
            }
        }
    }

    fn select_effect(&mut self) {
        for (index, &effect) in Effects::controls().iter().enumerate() {
            let rect = scene::effect_rect(index);
            if rect.contains(self.cursor) {
                self.gallery.effect = index;
                let track = Canvas::slider_track(rect);
                if track.contains(self.cursor) {
                    self.theme
                        .effects
                        .set(effect, (self.cursor[0] - track.x) / track.w);
                }
                break;
            }
        }
    }

    fn fail(&mut self, events: &ActiveEventLoop, error: anyhow::Error) {
        self.error = Some(error);
        events.exit();
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, events: &ActiveEventLoop) {
        if self.gpu.is_none() {
            if let Err(error) = self.initialize(events) {
                self.fail(events, error);
            }
        }
    }

    fn window_event(&mut self, events: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(index) = self.displays.iter().position(|d| d.window.id() == id) else {
            return;
        };
        match event {
            WindowEvent::CloseRequested if index == 0 => events.exit(),
            WindowEvent::CloseRequested => {
                self.displays.remove(index);
                self.canvases.remove(index);
                self.handoff = Handoff::default();
            }
            WindowEvent::Resized(size) => {
                if let Some(gpu) = &self.gpu {
                    self.displays[index].resize(gpu, size);
                }
            }
            WindowEvent::RedrawRequested if self.displays.len() == 1 => {
                if let Err(error) = self.redraw(index) {
                    self.fail(events, error);
                }
            }
            WindowEvent::ModifiersChanged(modifiers) if index == 0 && self.form_available() => {
                self.modifiers = modifiers.state();
            }
            WindowEvent::Ime(Ime::Commit(text)) if index == 0 => {
                if self.agents_open {
                    if let Some(editor) = &mut self.agents_editor {
                        editor.insert(&text);
                    }
                } else if self.permissions_open {
                    if let Some(editor) = &mut self.permissions_editor {
                        editor.insert(&text);
                    }
                } else if self.swarm_open {
                    if let Some(editor) = &mut self.swarm_editor {
                        editor.insert(&text);
                    }
                } else if self.settings_open {
                    if let Some(editor) = &mut self.settings_editor {
                        editor.insert(&text);
                    }
                }
            }
            WindowEvent::KeyboardInput { event, .. }
                if index == 0
                    && event.state == ElementState::Pressed
                    && !event.repeat
                    && !self.agents_open
                    && event.physical_key == PhysicalKey::Code(KeyCode::F5)
                    && self.agents_available() =>
            {
                self.open_agents();
            }
            WindowEvent::KeyboardInput { event, .. }
                if index == 0
                    && event.state == ElementState::Pressed
                    && !event.repeat
                    && !self.permissions_open
                    && event.physical_key == PhysicalKey::Code(KeyCode::F4)
                    && self.permissions_available() =>
            {
                self.open_permissions();
            }
            WindowEvent::KeyboardInput { event, .. }
                if index == 0 && event.state == ElementState::Pressed && self.agents_open =>
            {
                if self
                    .agents_editor
                    .as_mut()
                    .is_some_and(|editor| editor.key(&event, self.modifiers))
                {
                    self.close_agents();
                }
            }
            WindowEvent::KeyboardInput { event, .. }
                if index == 0 && event.state == ElementState::Pressed && self.permissions_open =>
            {
                if let Some(editor) = &mut self.permissions_editor {
                    let action = editor.key(&event, self.modifiers);
                    self.edit_permissions(action);
                }
            }
            WindowEvent::KeyboardInput { event, .. }
                if index == 0 && event.state == ElementState::Pressed && self.swarm_open =>
            {
                if let Some(editor) = &mut self.swarm_editor {
                    let action = editor.key(&event, self.modifiers);
                    self.edit_swarm(action);
                }
            }
            WindowEvent::KeyboardInput { event, .. }
                if index == 0 && event.state == ElementState::Pressed && self.settings_open =>
            {
                if let Some(editor) = &mut self.settings_editor {
                    let action = editor.key(&event, self.modifiers);
                    self.edit_settings(action);
                }
            }
            WindowEvent::KeyboardInput { event, .. }
                if event.state == ElementState::Pressed && !event.repeat =>
            {
                if let PhysicalKey::Code(key) = event.physical_key {
                    if let Err(error) = self.key(events, key) {
                        self.fail(events, error);
                    }
                }
            }
            WindowEvent::CursorMoved { position, .. }
                if self.options.gallery || (index == 0 && self.form_available()) =>
            {
                let [width, height] = self.displays[index].extent().map(|v| v as f32);
                let scale = (width / WIDTH as f32).min(height / HEIGHT as f32);
                self.cursor = [
                    (position.x as f32 - (width - WIDTH as f32 * scale) * 0.5) / scale,
                    (position.y as f32 - (height - HEIGHT as f32 * scale) * 0.5) / scale,
                ];
            }
            WindowEvent::MouseInput {
                button: MouseButton::Left,
                state: ElementState::Pressed,
                ..
            } if self.options.gallery => self.select_effect(),
            WindowEvent::MouseInput {
                button: MouseButton::Left,
                state: ElementState::Pressed,
                ..
            } if index == 0 && self.form_available() => {
                if self.agents_open {
                    if self
                        .agents_editor
                        .as_mut()
                        .is_some_and(|editor| editor.click(self.cursor))
                    {
                        self.close_agents();
                    }
                } else if self.permissions_open {
                    if let Some(editor) = &mut self.permissions_editor {
                        let action = editor.click(self.cursor);
                        self.edit_permissions(action);
                    }
                } else if self.swarm_open {
                    if let Some(editor) = &mut self.swarm_editor {
                        let action = editor.click(self.cursor);
                        self.edit_swarm(action);
                    }
                } else if self.settings_open {
                    if let Some(editor) = &mut self.settings_editor {
                        let action = editor.click(self.cursor);
                        self.edit_settings(action);
                    }
                } else if settings::BUTTON.contains(self.cursor) {
                    self.open_settings();
                } else if swarm::BUTTON.contains(self.cursor) {
                    self.open_swarm();
                } else if permissions::BUTTON.contains(self.cursor) {
                    self.open_permissions();
                } else if agents::BUTTON.contains(self.cursor) {
                    self.open_agents();
                }
            }
            WindowEvent::MouseWheel { delta, .. } if index == 0 && self.agents_open => {
                let rows = match delta {
                    MouseScrollDelta::LineDelta(_, y) => -(y * 3.0).round() as isize,
                    MouseScrollDelta::PixelDelta(position) => -(position.y / 18.0).round() as isize,
                };
                if let Some(editor) = &mut self.agents_editor {
                    editor.scroll(self.cursor, rows);
                }
            }
            WindowEvent::MouseWheel { delta, .. } if index == 0 && self.permissions_open => {
                let rows = match delta {
                    MouseScrollDelta::LineDelta(_, y) => -(y * 3.0).round() as isize,
                    MouseScrollDelta::PixelDelta(position) => -(position.y / 18.0).round() as isize,
                };
                if let Some(editor) = &mut self.permissions_editor {
                    editor.scroll(self.cursor, rows);
                }
            }
            WindowEvent::MouseWheel { delta, .. } if index == 0 && self.swarm_open => {
                let rows = match delta {
                    MouseScrollDelta::LineDelta(_, y) => -(y * 3.0).round() as isize,
                    MouseScrollDelta::PixelDelta(position) => -(position.y / 18.0).round() as isize,
                };
                if let Some(editor) = &mut self.swarm_editor {
                    editor.scroll_by(rows);
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, events: &ActiveEventLoop) {
        let now = Instant::now();
        let timed_out = self
            .started
            .zip(self.options.exit_after)
            .is_some_and(|(started, limit)| now.saturating_duration_since(started) >= limit);
        if self.handle.is_finished()
            || self
                .options
                .frames
                .is_some_and(|limit| self.frame_count >= limit)
            || timed_out
        {
            events.exit();
            return;
        }
        if self.ready
            && self.displays.len() == 2
            && self
                .started
                .zip(self.options.handoff_demo_at)
                .is_some_and(|(started, delay)| now.saturating_duration_since(started) >= delay)
        {
            self.options.handoff_demo_at = None;
            self.handoff_count += u64::from(self.handoff.begin(now));
        }
        if let Some(next) = self.next_draw.filter(|&next| now < next) {
            events.set_control_flow(ControlFlow::WaitUntil(next));
            return;
        }
        if self.displays.len() == 2 {
            // On Windows, successive invalidations can favor the top window. Present
            // both rooms on the same tick so each side of a handoff advances together.
            for index in 0..2 {
                if let Err(error) = self.redraw(index) {
                    self.fail(events, error);
                    return;
                }
            }
            let next = self.next_draw.unwrap_or(now + Duration::from_millis(16));
            self.next_draw = Some(next);
            events.set_control_flow(ControlFlow::WaitUntil(next));
            return;
        }
        for display in &self.displays {
            display.window.request_redraw();
        }
        events.set_control_flow(ControlFlow::WaitUntil(now + Duration::from_millis(16)));
    }
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

#[derive(Default)]
struct Handoff {
    room: usize,
    started: Option<Instant>,
}

impl Handoff {
    fn begin(&mut self, now: Instant) -> bool {
        if self
            .started
            .is_none_or(|last| now.saturating_duration_since(last).as_millis() >= 640)
        {
            self.room = 1 - self.room;
            self.started = Some(now);
            true
        } else {
            false
        }
    }

    fn sample(&self, index: usize, now: Instant) -> (bool, f32, f32) {
        let age = self.started.map_or(1.0, |start| {
            now.saturating_duration_since(start).as_secs_f32()
        });
        let arrives = index == self.room;
        let direction = if self.room == 1 { 1.0 } else { -1.0 };
        let static_strength = (1.0 - (age - 0.30).abs() / 0.095).max(0.0);
        if age < 0.30 && !arrives {
            let progress = age / 0.30;
            (
                true,
                direction * 360.0 * progress * progress,
                static_strength,
            )
        } else if (0.30..0.64).contains(&age) && arrives {
            let remaining = (0.64 - age) / 0.34;
            (
                true,
                -direction * 360.0 * remaining * remaining,
                static_strength,
            )
        } else {
            (arrives && age >= 0.30, 0.0, static_strength)
        }
    }
}
