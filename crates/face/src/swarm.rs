use std::{
    fmt,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender, TryRecvError},
        Arc,
    },
    thread,
};

use home_ui::{Canvas, Rect, Theme};
use winit::{
    event::KeyEvent,
    keyboard::{KeyCode, ModifiersState, PhysicalKey},
};

use crate::{settings::draw_action, ModelChoice};

/// A text project selected in the native Swarm panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwarmRequest {
    pub goal: String,
    pub manager_model_id: String,
    pub worker_model_ids: Vec<String>,
}

/// Models used when a spoken request starts a text collaboration project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwarmRoster {
    pub manager_model_id: String,
    pub worker_model_ids: Vec<String>,
}

/// An immutable snapshot of the current shared voice or text project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwarmProject {
    pub id: u64,
    pub goal: String,
    pub status: String,
    pub output: String,
    pub running: bool,
    pub succeeded: bool,
}

pub type ApplyRoster = dyn Fn(SwarmRoster) -> anyhow::Result<()> + Send + Sync;

/// Runs on a dedicated worker thread. Send brief progress, honor cancellation,
/// and return the final text or an error. The display never waits on this callback.
pub type SwarmRunner =
    dyn Fn(SwarmRequest, Sender<String>, Arc<AtomicBool>) -> anyhow::Result<String> + Send + Sync;

#[derive(Clone)]
pub struct SwarmMenu {
    pub model_choices: Vec<ModelChoice>,
    pub manager_model_id: String,
    pub worker_model_ids: Vec<String>,
    pub run: Arc<SwarmRunner>,
    /// Invoked on a worker thread, independently of a project goal.
    pub apply_roster: Option<Arc<ApplyRoster>>,
    /// Return a cached Arc, replacing it only when project content changes.
    /// These accessors run on the display thread and must return promptly.
    pub project: Option<Arc<dyn Fn() -> Option<Arc<SwarmProject>> + Send + Sync>>,
    /// Cancel only the supplied project ID, returning false if it is no longer current.
    pub cancel_project: Option<Arc<dyn Fn(u64) -> bool + Send + Sync>>,
}

impl fmt::Debug for SwarmMenu {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SwarmMenu")
            .field("model_choices", &self.model_choices)
            .field("manager_model_id", &self.manager_model_id)
            .field("worker_model_ids", &self.worker_model_ids)
            .finish_non_exhaustive()
    }
}

pub(crate) const BUTTON: Rect = Rect::new(699.0, 59.0, 122.0, 37.0);
const PANEL: Rect = Rect::new(126.0, 135.0, 1028.0, 600.0);
const GOAL: Rect = Rect::new(152.0, 222.0, 976.0, 43.0);
const NEW_PROJECT: Rect = Rect::new(948.0, 174.0, 180.0, 34.0);
const MODELS: [Rect; 3] = [
    Rect::new(152.0, 307.0, 312.0, 43.0),
    Rect::new(484.0, 307.0, 312.0, 43.0),
    Rect::new(816.0, 307.0, 312.0, 43.0),
];
const OUTPUT: Rect = Rect::new(152.0, 397.0, 976.0, 238.0);
const APPLY_ROSTER: Rect = Rect::new(650.0, 655.0, 176.0, 43.0);
const RUN: Rect = Rect::new(846.0, 655.0, 128.0, 43.0);
const CLOSE: Rect = Rect::new(992.0, 655.0, 136.0, 43.0);
const MAX_GOAL_BYTES: usize = 6000;
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
const OUTPUT_ROWS: usize = 13;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Goal,
    Manager,
    WorkerOne,
    WorkerTwo,
    ApplyRoster,
    Run,
    Output,
    Close,
    NewProject,
}

impl Focus {
    const ALL: [Self; 9] = [
        Self::Goal,
        Self::Manager,
        Self::WorkerOne,
        Self::WorkerTwo,
        Self::ApplyRoster,
        Self::Run,
        Self::Output,
        Self::Close,
        Self::NewProject,
    ];

    fn next(self, reverse: bool) -> Self {
        let offset = if reverse { Self::ALL.len() - 1 } else { 1 };
        Self::ALL[(self as usize + offset) % Self::ALL.len()]
    }

    fn model(self) -> Option<usize> {
        match self {
            Self::Manager => Some(0),
            Self::WorkerOne => Some(1),
            Self::WorkerTwo => Some(2),
            _ => None,
        }
    }
}

struct Running {
    cancel: Arc<AtomicBool>,
    progress: Receiver<String>,
    result: Receiver<Result<String, String>>,
}

struct PendingRoster {
    requested: SwarmRoster,
    result: Receiver<Result<(), String>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

pub(crate) struct Editor {
    choices: Vec<ModelChoice>,
    models: [String; 3],
    goal: String,
    caret: usize,
    select_all: bool,
    focus: Focus,
    status: String,
    output: String,
    lines: Vec<String>,
    columns: usize,
    dirty: bool,
    failed: bool,
    scroll: usize,
    running: Option<Running>,
    roster_available: bool,
    applying_roster: Option<PendingRoster>,
    shared_enabled: bool,
    shared: Option<Arc<SwarmProject>>,
    displayed_project: Option<Arc<SwarmProject>>,
    viewing_project: bool,
    cancel_requested: Option<u64>,
    notice: Option<String>,
}

pub(crate) enum EditAction {
    KeepOpen,
    Run,
    ApplyRoster,
    Close,
    CancelProject(u64),
}

impl Editor {
    pub(crate) fn new(menu: &SwarmMenu) -> Self {
        let first = menu
            .model_choices
            .first()
            .map_or("", |model| model.id.as_str());
        let valid = |id: &str| menu.model_choices.iter().any(|choice| choice.id == id);
        let manager = if valid(&menu.manager_model_id) {
            &menu.manager_model_id
        } else {
            first
        };
        let worker = menu
            .worker_model_ids
            .first()
            .filter(|id| valid(id))
            .map_or(first, String::as_str);
        let second = menu
            .worker_model_ids
            .get(1)
            .filter(|id| valid(id))
            .map_or("", String::as_str);
        Self {
            choices: menu.model_choices.clone(),
            models: [manager.into(), worker.into(), second.into()],
            goal: String::new(),
            caret: 0,
            select_all: false,
            focus: Focus::Goal,
            status: "Choose models and describe the result you need.".into(),
            output: String::new(),
            lines: Vec::new(),
            columns: 86,
            dirty: false,
            failed: false,
            scroll: 0,
            running: None,
            roster_available: menu.apply_roster.is_some(),
            applying_roster: None,
            shared_enabled: menu.project.is_some(),
            shared: None,
            displayed_project: None,
            viewing_project: false,
            cancel_requested: None,
            notice: None,
        }
    }

    pub(crate) fn insert(&mut self, text: &str) {
        if self.focus != Focus::Goal || self.running.is_some() || self.viewing_project {
            return;
        }
        let text: String = text.chars().filter(|ch| !ch.is_control()).collect();
        if text.is_empty() {
            return;
        }
        if self.select_all {
            self.goal.clear();
            self.caret = 0;
            self.select_all = false;
        }
        for character in text.chars() {
            if self.goal.len() + character.len_utf8() > MAX_GOAL_BYTES {
                break;
            }
            self.goal.insert(self.caret, character);
            self.caret += character.len_utf8();
        }
    }

    fn cycle_model(&mut self, slot: usize, reverse: bool) {
        if self.busy() {
            return;
        }
        let optional = usize::from(slot == 2);
        let count = self.choices.len() + optional;
        if count == 0 {
            return;
        }
        let current = if optional == 1 && self.models[slot].is_empty() {
            Some(0)
        } else {
            self.choices
                .iter()
                .position(|choice| choice.id == self.models[slot])
                .map(|i| i + optional)
        };
        let next = current.map_or(if reverse { count - 1 } else { 0 }, |index| {
            (index + if reverse { count - 1 } else { 1 }) % count
        });
        self.models[slot] = if optional == 1 && next == 0 {
            String::new()
        } else {
            self.choices[next - optional].id.clone()
        };
    }

    fn cancel_or_close(&mut self) -> EditAction {
        if let Some(running) = &self.running {
            running.cancel.store(true, Ordering::Release);
            self.status = "Canceling project...".into();
            EditAction::KeepOpen
        } else if let Some(project) = self
            .displayed_project
            .as_ref()
            .filter(|project| project.running)
        {
            if self.cancel_requested == Some(project.id) {
                return EditAction::KeepOpen;
            }
            EditAction::CancelProject(project.id)
        } else {
            EditAction::Close
        }
    }

    pub(crate) fn click(&mut self, cursor: [f32; 2]) -> EditAction {
        if CLOSE.contains(cursor) {
            return self.cancel_or_close();
        }
        if NEW_PROJECT.contains(cursor) && self.can_draft() {
            self.begin_draft();
            return EditAction::KeepOpen;
        }
        if APPLY_ROSTER.contains(cursor) && self.roster_available && !self.busy() {
            return EditAction::ApplyRoster;
        }
        if RUN.contains(cursor) && !self.busy() && !self.viewing_project {
            return EditAction::Run;
        }
        if GOAL.contains(cursor) && !self.viewing_project {
            self.focus = Focus::Goal;
            self.caret = self.goal.len();
            self.select_all = true;
        } else if OUTPUT.contains(cursor) {
            self.focus = Focus::Output;
        } else {
            for (slot, rect) in MODELS.iter().enumerate() {
                if rect.contains(cursor) {
                    self.focus = Focus::ALL[slot + 1];
                    if cursor[0] < rect.x + 40.0 {
                        self.cycle_model(slot, true);
                    }
                    if cursor[0] >= rect.right() - 40.0 {
                        self.cycle_model(slot, false);
                    }
                    break;
                }
            }
        }
        EditAction::KeepOpen
    }

    pub(crate) fn key(&mut self, event: &KeyEvent, modifiers: ModifiersState) -> EditAction {
        let command = modifiers.control_key() || modifiers.super_key();
        match event.physical_key {
            PhysicalKey::Code(KeyCode::Escape | KeyCode::F3) if !event.repeat => {
                if self.shared_enabled {
                    return EditAction::Close;
                }
                return self.cancel_or_close();
            }
            PhysicalKey::Code(KeyCode::Tab) => {
                self.focus = self.focus.next(modifiers.shift_key());
                if self.focus == Focus::ApplyRoster && !self.roster_available {
                    self.focus = self.focus.next(modifiers.shift_key());
                }
                if self.focus == Focus::NewProject && !self.can_draft() {
                    self.focus = self.focus.next(modifiers.shift_key());
                }
                self.select_all = self.focus == Focus::Goal;
                self.caret = self.goal.len();
            }
            PhysicalKey::Code(KeyCode::Enter | KeyCode::NumpadEnter) if !event.repeat => {
                if self.focus == Focus::NewProject && self.can_draft() {
                    self.begin_draft();
                    return EditAction::KeepOpen;
                }
                if self.focus == Focus::Close {
                    return self.cancel_or_close();
                }
                if self.focus == Focus::ApplyRoster && self.roster_available && !self.busy() {
                    return EditAction::ApplyRoster;
                }
                if !self.busy()
                    && !self.viewing_project
                    && (command || matches!(self.focus, Focus::Goal | Focus::Run))
                {
                    return EditAction::Run;
                }
            }
            PhysicalKey::Code(KeyCode::Space) if !event.repeat && self.focus == Focus::Close => {
                return self.cancel_or_close()
            }
            PhysicalKey::Code(KeyCode::Space)
                if !event.repeat && self.focus == Focus::NewProject && self.can_draft() =>
            {
                self.begin_draft();
            }
            PhysicalKey::Code(KeyCode::Space)
                if !event.repeat
                    && self.focus == Focus::ApplyRoster
                    && self.roster_available
                    && !self.busy() =>
            {
                return EditAction::ApplyRoster;
            }
            PhysicalKey::Code(KeyCode::Space)
                if !event.repeat
                    && self.focus == Focus::Run
                    && !self.busy()
                    && !self.viewing_project =>
            {
                return EditAction::Run
            }
            PhysicalKey::Code(
                KeyCode::ArrowLeft | KeyCode::ArrowRight | KeyCode::ArrowUp | KeyCode::ArrowDown,
            ) if self.focus.model().is_some() => {
                let reverse = matches!(
                    event.physical_key,
                    PhysicalKey::Code(KeyCode::ArrowLeft | KeyCode::ArrowUp)
                );
                self.cycle_model(self.focus.model().expect("model field focused"), reverse);
            }
            PhysicalKey::Code(KeyCode::PageUp) => self.scroll_by(-OUTPUT_ROWS.cast_signed()),
            PhysicalKey::Code(KeyCode::PageDown) => self.scroll_by(OUTPUT_ROWS.cast_signed()),
            PhysicalKey::Code(KeyCode::KeyV) if !event.repeat && command => self.paste(),
            PhysicalKey::Code(KeyCode::Insert) if !event.repeat && modifiers.shift_key() => {
                self.paste()
            }
            PhysicalKey::Code(KeyCode::Home) if self.focus == Focus::Output => self.scroll = 0,
            PhysicalKey::Code(KeyCode::End) if self.focus == Focus::Output => {
                self.scroll = usize::MAX
            }
            PhysicalKey::Code(KeyCode::ArrowUp) if self.focus == Focus::Output => {
                self.scroll_by(-1)
            }
            PhysicalKey::Code(KeyCode::ArrowDown) if self.focus == Focus::Output => {
                self.scroll_by(1)
            }
            _ if self.focus == Focus::Goal && self.running.is_none() && !self.viewing_project => {
                self.edit_goal(event, command)
            }
            _ => {}
        }
        EditAction::KeepOpen
    }

    fn paste(&mut self) {
        if self.focus != Focus::Goal || self.running.is_some() || self.viewing_project {
            return;
        }
        match crate::clipboard::read_text() {
            Ok(Some(text)) => self.insert(&text),
            Ok(None) => {}
            Err(error) => {
                self.status = error.to_string();
                self.failed = true;
            }
        }
    }

    fn edit_goal(&mut self, event: &KeyEvent, command: bool) {
        match event.physical_key {
            PhysicalKey::Code(KeyCode::KeyA) if command => self.select_all = true,
            PhysicalKey::Code(KeyCode::Home) => {
                self.caret = 0;
                self.select_all = false;
            }
            PhysicalKey::Code(KeyCode::End) => {
                self.caret = self.goal.len();
                self.select_all = false;
            }
            PhysicalKey::Code(KeyCode::ArrowLeft | KeyCode::ArrowRight) => {
                let left = event.physical_key == PhysicalKey::Code(KeyCode::ArrowLeft);
                self.caret = if self.select_all {
                    if left {
                        0
                    } else {
                        self.goal.len()
                    }
                } else if left {
                    previous_char(&self.goal, self.caret)
                } else {
                    next_char(&self.goal, self.caret)
                };
                self.select_all = false;
            }
            PhysicalKey::Code(KeyCode::Backspace | KeyCode::Delete) => {
                let range = if self.select_all {
                    0..self.goal.len()
                } else if event.physical_key == PhysicalKey::Code(KeyCode::Backspace) {
                    previous_char(&self.goal, self.caret)..self.caret
                } else {
                    self.caret..next_char(&self.goal, self.caret)
                };
                self.caret = range.start;
                self.select_all = false;
                self.goal.replace_range(range, "");
            }
            _ if !command => {
                if let Some(text) = &event.text {
                    self.insert(text);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn scroll_by(&mut self, rows: isize) {
        // Clamp against an upper bound before drawing so End followed by Up works.
        let max = self.lines.len().saturating_sub(OUTPUT_ROWS);
        self.scroll = self.scroll.min(max).saturating_add_signed(rows).min(max);
    }

    pub(crate) fn start(&mut self, menu: &SwarmMenu) {
        if self.busy() || self.viewing_project {
            return;
        }
        let goal = self.goal.trim();
        if goal.is_empty() {
            self.status = "Enter a project goal.".into();
            self.failed = true;
            self.focus = Focus::Goal;
            return;
        }
        if !self.valid_models() {
            self.status = "Choose an available manager and worker model.".into();
            self.failed = true;
            return;
        }
        let request = SwarmRequest {
            goal: goal.into(),
            manager_model_id: self.models[0].clone(),
            worker_model_ids: self.models[1..]
                .iter()
                .filter(|id| !id.is_empty())
                .cloned()
                .collect(),
        };
        let (progress_tx, progress) = mpsc::channel();
        let (result_tx, result) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let run = menu.run.clone();
        match thread::Builder::new()
            .name("swarm-project".into())
            .spawn(move || {
                let result =
                    run(request, progress_tx, worker_cancel).map_err(|error| format!("{error:#}"));
                let _ = result_tx.send(result);
            }) {
            Ok(_) => {
                self.running = Some(Running {
                    cancel,
                    progress,
                    result,
                });
                self.status = "Project running...".into();
                self.output.clear();
                self.lines.clear();
                self.dirty = true;
                self.failed = false;
                self.scroll = 0;
                self.focus = Focus::Output;
                self.notice = None;
            }
            Err(error) => {
                self.status = format!("Could not start project: {error}");
                self.failed = true;
            }
        }
    }

    fn busy(&self) -> bool {
        self.running.is_some()
            || self.applying_roster.is_some()
            || self.shared.as_ref().is_some_and(|project| project.running)
    }

    fn can_draft(&self) -> bool {
        self.displayed_project.is_some() && !self.busy()
    }

    fn begin_draft(&mut self) {
        self.viewing_project = false;
        self.focus = Focus::Goal;
        self.caret = self.goal.len();
        self.select_all = true;
    }

    pub(crate) fn reopen(&mut self, menu: &SwarmMenu) {
        self.poll_shared(menu);
        if self.displayed_project.is_some() {
            self.viewing_project = true;
            self.focus = Focus::Output;
        }
    }

    pub(crate) fn poll_shared(&mut self, menu: &SwarmMenu) {
        let Some(latest) = &menu.project else {
            return;
        };
        self.shared = latest();
        if self.running.is_some() || self.applying_roster.is_some() {
            return;
        }
        let Some(project) = &self.shared else {
            if self.displayed_project.take().is_some() {
                self.viewing_project = false;
                self.cancel_requested = None;
                self.status = "There is no shared project.".into();
                self.output.clear();
                self.dirty = true;
                self.scroll = 0;
                self.failed = false;
            }
            return;
        };
        if self
            .displayed_project
            .as_ref()
            .is_some_and(|displayed| Arc::ptr_eq(displayed, project))
        {
            return;
        }
        let new_project = self
            .displayed_project
            .as_ref()
            .is_none_or(|old| old.id != project.id);
        let finished = self
            .displayed_project
            .as_ref()
            .is_some_and(|old| old.running && !project.running);
        self.status.clone_from(&project.status);
        self.output.clone_from(&project.output);
        trim_end(&mut self.output, MAX_OUTPUT_BYTES);
        self.dirty = true;
        self.failed = !project.running && !project.succeeded;
        if new_project {
            self.viewing_project = true;
            self.scroll = 0;
            self.cancel_requested = None;
        } else if finished {
            self.scroll = 0;
            self.cancel_requested = None;
            self.notice = None;
        }
        self.displayed_project = Some(project.clone());
    }

    pub(crate) fn cancel_shared(&mut self, menu: &SwarmMenu, id: u64) {
        let canceled = menu
            .cancel_project
            .as_ref()
            .is_some_and(|cancel| cancel(id));
        if canceled {
            self.cancel_requested = Some(id);
            self.notice = Some("Cancellation requested.".into());
        } else {
            self.notice = Some("That project changed. No project was canceled.".into());
        }
        self.poll_shared(menu);
    }

    fn valid_models(&self) -> bool {
        self.models[..2]
            .iter()
            .all(|id| self.choices.iter().any(|choice| choice.id == *id))
            && (self.models[2].is_empty()
                || self
                    .choices
                    .iter()
                    .any(|choice| choice.id == self.models[2]))
    }

    pub(crate) fn apply_roster(&mut self, menu: &SwarmMenu) {
        if self.busy() {
            return;
        }
        let Some(apply) = menu.apply_roster.clone() else {
            return;
        };
        if !self.valid_models() {
            self.status = "Choose an available manager and worker model.".into();
            self.failed = true;
            return;
        }
        let requested = SwarmRoster {
            manager_model_id: self.models[0].clone(),
            worker_model_ids: self.models[1..]
                .iter()
                .filter(|id| !id.is_empty())
                .cloned()
                .collect(),
        };
        let (send, result) = mpsc::channel();
        let roster = requested.clone();
        match thread::Builder::new()
            .name("swarm-voice-roster".into())
            .spawn(move || {
                let _ = send.send(apply(roster).map_err(|error| format!("{error:#}")));
            }) {
            Ok(_) => {
                self.applying_roster = Some(PendingRoster { requested, result });
                self.status = "Applying voice swarm models. You can close this panel.".into();
                self.failed = false;
            }
            Err(error) => {
                self.status = format!("Could not apply voice roster: {error}");
                self.failed = true;
            }
        }
    }

    pub(crate) fn poll_roster(&mut self, menu: &mut SwarmMenu) {
        let Some(pending) = &self.applying_roster else {
            return;
        };
        let result = match pending.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                Err("Voice roster worker stopped before confirming application.".into())
            }
        };
        match result {
            Ok(()) => {
                menu.manager_model_id
                    .clone_from(&pending.requested.manager_model_id);
                menu.worker_model_ids
                    .clone_from(&pending.requested.worker_model_ids);
                self.status = "Voice swarm models applied.".into();
                self.failed = false;
            }
            Err(error) => {
                self.status = "Voice models were not applied. See the details below.".into();
                self.output = error;
                self.dirty = true;
                self.scroll = 0;
                self.failed = true;
            }
        }
        self.applying_roster = None;
    }

    /// Drains a bounded amount of progress each frame and never waits on a worker.
    pub(crate) fn poll(&mut self) {
        let Some(running) = &self.running else {
            return;
        };
        for message in running.progress.try_iter().take(32) {
            if !self.output.is_empty() {
                self.output.push('\n');
            }
            self.output.push_str(&message);
            trim_front(&mut self.output, MAX_OUTPUT_BYTES);
            self.dirty = true;
        }
        let result = match running.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Disconnected) => {
                Err("Project worker stopped before returning a result.".into())
            }
            Err(TryRecvError::Empty) => return,
        };
        let canceled = running.cancel.load(Ordering::Acquire);
        self.running = None;
        self.scroll = 0;
        if canceled {
            self.status = "Project canceled.".into();
            self.failed = false;
        } else {
            match result {
                Ok(text) => {
                    self.output = text;
                    trim_end(&mut self.output, MAX_OUTPUT_BYTES);
                    self.dirty = true;
                    self.status = "Project complete.".into();
                    self.failed = false;
                }
                Err(error) => {
                    if !self.output.is_empty() {
                        self.output.push_str("\n\n");
                    }
                    self.output.push_str(&error);
                    trim_end(&mut self.output, MAX_OUTPUT_BYTES);
                    self.dirty = true;
                    self.status = "Project failed. See the details below.".into();
                    self.failed = true;
                }
            }
        }
    }

    pub(crate) fn prepare(&mut self, canvas: &Canvas) {
        let columns = output_columns(canvas);
        if self.dirty || self.columns != columns {
            self.columns = columns;
            self.lines = wrapped_lines(&self.output, columns);
            self.dirty = false;
        }
    }
}

pub(crate) fn draw_button(canvas: &mut Canvas, theme: &Theme) {
    crate::settings::draw_key(canvas, BUTTON, "Swarm", "F3", theme);
}

pub(crate) fn draw_editor(canvas: &mut Canvas, editor: &Editor, seconds: f32, theme: &Theme) {
    canvas.fill(
        Rect::new(36.0, 34.0, 1208.0, 732.0),
        theme.background.alpha(0.91),
    );
    canvas.panel(PANEL, "Swarm project", 2.5, theme);
    if editor.can_draft() {
        draw_action(
            canvas,
            NEW_PROJECT,
            "New project",
            editor.focus == Focus::NewProject,
            theme,
        );
    }
    draw_goal(canvas, editor, seconds, theme);
    for (slot, label) in ["Project manager", "Worker 1", "Worker 2"]
        .into_iter()
        .enumerate()
    {
        draw_model(canvas, editor, slot, label, theme);
    }
    let status = if editor.failed {
        theme.alert
    } else {
        theme.phosphor
    };
    canvas.text_clipped(
        Rect::new(152.0, 370.0, 976.0, 19.0),
        &editor.status,
        1.8,
        status,
    );
    canvas.fill(OUTPUT, theme.background);
    canvas.frame(
        OUTPUT,
        1.0,
        if editor.focus == Focus::Output {
            theme.phosphor
        } else {
            theme.bezel
        },
    );
    let content = OUTPUT.inset(12.0);
    let scale = 1.8;
    let lines = &editor.lines;
    let rows = (content.h / (canvas.cell_size(scale)[1] + 2.0)) as usize;
    let max = lines.len().saturating_sub(rows);
    let offset = editor.scroll.min(max);
    for (index, line) in lines.iter().skip(offset).take(rows).enumerate() {
        canvas.text_clipped(
            Rect::new(
                content.x,
                content.y + index as f32 * (canvas.cell_size(scale)[1] + 2.0),
                content.w - 13.0,
                canvas.cell_size(scale)[1],
            ),
            line,
            scale,
            theme.bright,
        );
    }
    if lines.len() > rows {
        let track = Rect::new(OUTPUT.right() - 9.0, content.y, 3.0, content.h);
        canvas.fill(track, theme.bezel);
        let height = (track.h * rows as f32 / lines.len() as f32).max(8.0);
        let y = track.y + (track.h - height) * offset as f32 / max.max(1) as f32;
        canvas.fill(Rect::new(track.x, y, track.w, height), theme.phosphor);
    }
    canvas.text(
        [152.0, 657.0],
        "Tab move   Arrows choose models",
        1.5,
        theme.dim,
    );
    canvas.text(
        [152.0, 681.0],
        editor
            .notice
            .as_deref()
            .unwrap_or(if editor.shared_enabled {
                "Esc close   Wheel / PgUp / PgDn scroll"
            } else {
                "Ctrl+Enter run   Wheel / PgUp / PgDn scroll"
            }),
        1.5,
        theme.dim,
    );
    draw_action(
        canvas,
        RUN,
        if editor.running.is_some()
            || editor
                .shared
                .as_ref()
                .is_some_and(|project| project.running)
        {
            "Running"
        } else {
            "Run"
        },
        editor.focus == Focus::Run && !editor.busy() && !editor.viewing_project,
        theme,
    );
    if editor.roster_available {
        draw_action(
            canvas,
            APPLY_ROSTER,
            if editor.applying_roster.is_some() {
                "Applying"
            } else {
                "Use for voice"
            },
            editor.focus == Focus::ApplyRoster && !editor.busy(),
            theme,
        );
    }
    draw_action(
        canvas,
        CLOSE,
        if editor.cancel_requested.is_some() {
            "Canceling"
        } else if editor.running.is_some()
            || editor
                .displayed_project
                .as_ref()
                .is_some_and(|project| project.running)
        {
            "Cancel"
        } else {
            "Done"
        },
        editor.focus == Focus::Close,
        theme,
    );
}

fn draw_model(canvas: &mut Canvas, editor: &Editor, slot: usize, label: &str, theme: &Theme) {
    let rect = MODELS[slot];
    let active = editor.focus.model() == Some(slot);
    canvas.text(
        [rect.x, rect.y - 27.0],
        label,
        1.8,
        if active { theme.phosphor } else { theme.dim },
    );
    canvas.fill(rect, theme.background);
    canvas.frame(
        rect,
        if active { 2.0 } else { 1.0 },
        if active { theme.phosphor } else { theme.bezel },
    );
    let text = editor
        .choices
        .iter()
        .find(|choice| choice.id == editor.models[slot])
        .map_or(
            if slot == 2 && editor.models[slot].is_empty() {
                "Off"
            } else {
                "Unavailable"
            },
            |choice| choice.label.as_str(),
        );
    let available = rect.w - 84.0;
    let scale = (1.7 * available / canvas.text_width(text, 1.7).max(1.0)).clamp(1.15, 1.7);
    canvas.text_clipped(
        Rect::new(
            rect.x + 42.0,
            rect.center()[1] - canvas.cell_size(scale)[1] * 0.5,
            available,
            18.0,
        ),
        text,
        scale,
        if editor.busy() {
            theme.dim
        } else {
            theme.bright
        },
    );
    draw_action(
        canvas,
        Rect::new(rect.x + 4.0, rect.y + 4.0, 32.0, 35.0),
        "←",
        false,
        theme,
    );
    draw_action(
        canvas,
        Rect::new(rect.right() - 36.0, rect.y + 4.0, 32.0, 35.0),
        "→",
        false,
        theme,
    );
}

fn draw_goal(canvas: &mut Canvas, editor: &Editor, seconds: f32, theme: &Theme) {
    let active = editor.focus == Focus::Goal && editor.running.is_none() && !editor.viewing_project;
    let value = if editor.viewing_project {
        editor
            .displayed_project
            .as_ref()
            .map_or(editor.goal.as_str(), |project| project.goal.as_str())
    } else {
        &editor.goal
    };
    canvas.text(
        [GOAL.x, GOAL.y - 27.0],
        if editor.viewing_project {
            "Current project"
        } else {
            "Project goal"
        },
        2.0,
        if active { theme.phosphor } else { theme.dim },
    );
    canvas.fill(GOAL, theme.background);
    canvas.frame(
        GOAL,
        if active { 2.0 } else { 1.0 },
        if active { theme.phosphor } else { theme.bezel },
    );
    let scale = 1.9;
    let [cell_width, cell_height] = canvas.cell_size(scale);
    let available = ((GOAL.w - 24.0) / cell_width) as usize;
    let caret = if active {
        editor.goal[..editor.caret].chars().count()
    } else {
        0
    };
    let skip = if active {
        caret.saturating_sub(available.saturating_sub(1))
    } else {
        0
    };
    let start = value
        .char_indices()
        .nth(skip)
        .map_or(value.len(), |(index, _)| index);
    let rect = Rect::new(
        GOAL.x + 12.0,
        GOAL.center()[1] - cell_height * 0.5,
        GOAL.w - 24.0,
        cell_height,
    );
    let selected = active && editor.select_all;
    if selected {
        canvas.fill(
            Rect::new(
                rect.x,
                rect.y,
                canvas.text_width(&value[start..], scale).min(rect.w),
                rect.h,
            ),
            theme.phosphor,
        );
    }
    canvas.text_clipped(
        rect,
        &value[start..],
        scale,
        if selected {
            theme.background
        } else {
            theme.bright
        },
    );
    if active && !selected && ((seconds * 2.0) as u64).is_multiple_of(2) {
        canvas.fill(
            Rect::new(
                rect.x + caret.saturating_sub(skip) as f32 * cell_width,
                rect.y,
                2.0,
                cell_height,
            ),
            theme.bright,
        );
    }
}

fn previous_char(text: &str, at: usize) -> usize {
    text[..at]
        .char_indices()
        .next_back()
        .map_or(0, |(index, _)| index)
}
fn next_char(text: &str, at: usize) -> usize {
    at + text[at..].chars().next().map_or(0, char::len_utf8)
}

fn trim_front(text: &mut String, limit: usize) {
    if text.len() <= limit {
        return;
    }
    let mut start = text.len() - limit;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text.drain(..start);
}

fn trim_end(text: &mut String, limit: usize) {
    if text.len() <= limit {
        return;
    }
    let mut end = limit - 40;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str("\n[Display limit reached]");
}

fn wrapped_lines(input: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let width = width.max(1);
    for paragraph in input.lines() {
        let mut line = String::new();
        let mut length = 0;
        for word in paragraph.split_whitespace() {
            let word_len = word.chars().count();
            if length > 0 && length + 1 + word_len > width {
                lines.push(std::mem::take(&mut line));
                length = 0;
            }
            if length > 0 {
                line.push(' ');
                length += 1;
            }
            for character in word.chars() {
                if length == width {
                    lines.push(std::mem::take(&mut line));
                    length = 0;
                }
                line.push(character);
                length += 1;
            }
        }
        lines.push(line);
    }
    lines
}

fn output_columns(canvas: &Canvas) -> usize {
    ((OUTPUT.w - 24.0 - 13.0) / canvas.cell_size(1.8)[0]) as usize
}

#[cfg(test)]
mod tests {
    use std::{
        sync::Mutex,
        time::{Duration, Instant},
    };

    use super::*;

    fn menu(run: Arc<SwarmRunner>) -> SwarmMenu {
        SwarmMenu {
            model_choices: vec![
                ModelChoice {
                    id: "manager".into(),
                    label: "Manager".into(),
                },
                ModelChoice {
                    id: "worker".into(),
                    label: "Worker".into(),
                },
            ],
            manager_model_id: "manager".into(),
            worker_model_ids: vec!["worker".into()],
            run,
            apply_roster: None,
            project: None,
            cancel_project: None,
        }
    }

    fn finish(editor: &mut Editor) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while editor.running.is_some() && Instant::now() < deadline {
            editor.poll();
            thread::sleep(Duration::from_millis(1));
        }
        assert!(editor.running.is_none(), "worker should have completed");
    }

    #[test]
    fn optional_worker_can_be_enabled_and_disabled_and_final_result_replaces_progress() {
        let menu = menu(Arc::new(|request, progress, _| {
            assert_eq!(request.goal, "Draft a short plan for André.");
            assert_eq!(request.manager_model_id, "manager");
            assert_eq!(request.worker_model_ids, ["worker"]);
            progress
                .send("Manager preparing assignments".into())
                .unwrap();
            Ok("A completed project result.".into())
        }));
        let mut editor = Editor::new(&menu);
        editor.cycle_model(2, false);
        assert_eq!(editor.models[2], "manager");
        editor.cycle_model(2, true);
        assert!(editor.models[2].is_empty());
        editor.insert("  Draft a short plan for André.  ");
        editor.start(&menu);
        finish(&mut editor);
        assert_eq!(editor.output, "A completed project result.");
        assert_eq!(editor.status, "Project complete.");
        assert!(!editor.failed);
    }

    #[test]
    fn pending_worker_never_blocks_polling_and_cancellation_reaches_the_worker() {
        let (started_tx, started_rx) = mpsc::channel();
        let menu = menu(Arc::new(move |_, _, cancel| {
            started_tx.send(()).unwrap();
            while !cancel.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(1));
            }
            anyhow::bail!("Canceled worker");
        }));
        let mut editor = Editor::new(&menu);
        editor.insert("Write a test project");
        editor.start(&menu);
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        editor.poll();
        assert!(editor.running.is_some());
        assert!(matches!(editor.cancel_or_close(), EditAction::KeepOpen));
        finish(&mut editor);
        assert_eq!(editor.status, "Project canceled.");
        assert!(!editor.failed);
        assert!(matches!(editor.cancel_or_close(), EditAction::Close));
    }

    #[test]
    fn result_wrapping_preserves_paragraphs_and_splits_long_unicode_words() {
        assert_eq!(
            wrapped_lines("one two\n\nαβγδεζηθι", 4),
            ["one", "two", "", "αβγδ", "εζηθ", "ι"]
        );
    }

    #[test]
    fn inserting_pasted_text_keeps_the_unicode_caret_and_enforces_the_goal_limit() {
        let menu = menu(Arc::new(|_, _, _| Ok(String::new())));
        let mut editor = Editor::new(&menu);
        editor.insert("André plan");
        editor.caret = "André".len();
        editor.insert("'s");
        assert_eq!(editor.goal, "André's plan");
        assert_eq!(editor.caret, "André's".len());
        editor.select_all = true;
        editor.insert(&"é".repeat(MAX_GOAL_BYTES));
        assert_eq!(editor.goal.len(), MAX_GOAL_BYTES);
        assert!(editor.goal.is_char_boundary(editor.caret));
    }

    #[test]
    fn voice_roster_applies_without_a_goal_and_failure_keeps_the_confirmed_roster() {
        let gate = Arc::new(std::sync::Barrier::new(2));
        let worker_gate = gate.clone();
        let fail = Arc::new(AtomicBool::new(false));
        let worker_fail = fail.clone();
        let mut menu = menu(Arc::new(|_, _, _| {
            unreachable!("no project should be started")
        }));
        menu.apply_roster = Some(Arc::new(move |_| {
            worker_gate.wait();
            anyhow::ensure!(
                !worker_fail.load(Ordering::Acquire),
                "Selected model is unavailable."
            );
            Ok(())
        }));
        let mut editor = Editor::new(&menu);
        editor.cycle_model(0, false);
        assert!(editor.goal.is_empty());
        assert!(matches!(
            editor.click(APPLY_ROSTER.center()),
            EditAction::ApplyRoster
        ));
        editor.apply_roster(&menu);
        editor.poll_roster(&mut menu);
        assert_eq!(menu.manager_model_id, "manager");
        assert!(matches!(editor.cancel_or_close(), EditAction::Close));
        gate.wait();
        finish_roster(&mut editor, &mut menu);
        assert_eq!(menu.manager_model_id, "worker");
        assert!(!editor.failed);

        fail.store(true, Ordering::Release);
        editor.cycle_model(0, false);
        editor.apply_roster(&menu);
        gate.wait();
        finish_roster(&mut editor, &mut menu);
        assert_eq!(menu.manager_model_id, "worker");
        assert!(editor.failed);
        assert_eq!(editor.output, "Selected model is unavailable.");
    }

    fn finish_roster(editor: &mut Editor, menu: &mut SwarmMenu) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while editor.applying_roster.is_some() && Instant::now() < deadline {
            editor.poll_roster(menu);
            thread::sleep(Duration::from_millis(1));
        }
        assert!(
            editor.applying_roster.is_none(),
            "voice roster callback should have completed"
        );
    }

    fn project(id: u64, running: bool) -> Arc<SwarmProject> {
        Arc::new(SwarmProject {
            id,
            goal: format!("Shared project {id}"),
            status: if running {
                "Workers are running."
            } else {
                "Project complete."
            }
            .into(),
            output: format!("Authoritative output {id}"),
            running,
            succeeded: !running,
        })
    }

    #[test]
    fn shared_snapshots_preserve_the_draft_and_unchanged_arcs_do_not_rewrap_text() {
        let current = Arc::new(Mutex::new(Some(project(1, true))));
        let source = current.clone();
        let mut menu = menu(Arc::new(|_, _, _| {
            unreachable!("a shared project is running")
        }));
        menu.project = Some(Arc::new(move || source.lock().unwrap().clone()));
        let mut editor = Editor::new(&menu);
        editor.insert("My next project draft");
        editor.reopen(&menu);
        assert!(editor.viewing_project);
        assert!(editor.busy());
        assert_eq!(editor.goal, "My next project draft");
        assert_eq!(
            editor.displayed_project.as_ref().unwrap().goal,
            "Shared project 1"
        );
        assert!(matches!(editor.click(RUN.center()), EditAction::KeepOpen));
        editor.start(&menu);
        assert!(editor.running.is_none());
        editor.prepare(&Canvas::new(1280, 800));
        assert!(!editor.dirty);
        editor.poll_shared(&menu);
        assert!(!editor.dirty);

        *current.lock().unwrap() = Some(project(1, false));
        editor.poll_shared(&menu);
        assert!(!editor.busy());
        assert!(editor.can_draft());
        assert_eq!(editor.status, "Project complete.");
        editor.click(NEW_PROJECT.center());
        assert!(!editor.viewing_project);
        assert_eq!(editor.goal, "My next project draft");
        editor.reopen(&menu);
        assert!(editor.viewing_project);
        assert_eq!(editor.goal, "My next project draft");

        *current.lock().unwrap() = Some(project(2, true));
        editor.poll_shared(&menu);
        assert_eq!(editor.displayed_project.as_ref().unwrap().id, 2);
        *current.lock().unwrap() = None;
        editor.poll_shared(&menu);
        assert!(!editor.busy());
        assert!(editor.displayed_project.is_none());
        assert!(editor.output.is_empty());
        assert_eq!(editor.goal, "My next project draft");
    }

    #[test]
    fn stale_cancel_targets_the_displayed_id_and_never_cancels_a_newer_project() {
        let current = Arc::new(Mutex::new(Some(project(1, true))));
        let source = current.clone();
        let canceled = Arc::new(Mutex::new(Vec::new()));
        let cancel_ids = canceled.clone();
        let cancel_source = current.clone();
        let mut menu = menu(Arc::new(|_, _, _| unreachable!()));
        menu.project = Some(Arc::new(move || source.lock().unwrap().clone()));
        menu.cancel_project = Some(Arc::new(move |id| {
            cancel_ids.lock().unwrap().push(id);
            let mut current = cancel_source.lock().unwrap();
            if current
                .as_ref()
                .is_some_and(|project| project.id == id && project.running)
            {
                *current = Some(Arc::new(SwarmProject {
                    status: "Project canceled.".into(),
                    running: false,
                    succeeded: false,
                    ..(**current.as_ref().unwrap()).clone()
                }));
                true
            } else {
                false
            }
        }));
        let mut editor = Editor::new(&menu);
        editor.reopen(&menu);
        *current.lock().unwrap() = Some(project(2, true));
        let EditAction::CancelProject(id) = editor.click(CLOSE.center()) else {
            panic!("cancel should identify the displayed project")
        };
        assert_eq!(id, 1);
        editor.cancel_shared(&menu, id);
        assert_eq!(*canceled.lock().unwrap(), [1]);
        assert!(current.lock().unwrap().as_ref().unwrap().running);
        assert_eq!(editor.displayed_project.as_ref().unwrap().id, 2);
        assert!(editor
            .notice
            .as_ref()
            .unwrap()
            .contains("No project was canceled"));
        editor.cancel_shared(&menu, 2);
        assert_eq!(*canceled.lock().unwrap(), [1, 2]);
        assert_eq!(editor.status, "Project canceled.");
        assert!(!editor.busy());
        assert!(editor.failed);
    }

    #[test]
    fn local_worker_progress_is_not_duplicated_and_final_shared_output_is_authoritative() {
        let current = Arc::new(Mutex::new(None));
        let source = current.clone();
        let (started_send, started) = mpsc::channel();
        let gate = Arc::new(std::sync::Barrier::new(2));
        let worker_gate = gate.clone();
        let mut menu = menu(Arc::new(move |_, progress, _| {
            progress.send("Local worker progress".into()).unwrap();
            started_send.send(()).unwrap();
            worker_gate.wait();
            Ok("Local callback result".into())
        }));
        menu.project = Some(Arc::new(move || source.lock().unwrap().clone()));
        let mut editor = Editor::new(&menu);
        editor.insert("A typed project");
        editor.start(&menu);
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        *current.lock().unwrap() = Some(project(7, true));
        editor.poll();
        editor.poll_shared(&menu);
        assert_eq!(editor.output, "Local worker progress");
        assert!(editor.displayed_project.is_none());
        *current.lock().unwrap() = Some(project(7, false));
        gate.wait();
        finish(&mut editor);
        editor.poll_shared(&menu);
        assert_eq!(editor.output, "Authoritative output 7");
        assert_eq!(editor.goal, "A typed project");
        assert!(editor.viewing_project);
    }
}
