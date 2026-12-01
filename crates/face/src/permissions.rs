use std::{
    fmt,
    sync::{
        mpsc::{self, Receiver, TryRecvError},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

use home_ui::{Canvas, Rect, Theme};
use winit::{
    event::KeyEvent,
    keyboard::{KeyCode, ModifiersState, PhysicalKey},
};

use crate::settings::draw_action;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalView {
    pub id: u64,
    pub instruction: String,
    pub code: String,
    pub voice_only: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PermissionsView {
    pub selected: Option<String>,
    /// Trusted workspace names and their actual canonical paths.
    pub folders: Vec<(String, String)>,
    pub pending: Option<ApprovalView>,
    pub search_results: Option<String>,
    pub status: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionAction {
    Trust { name: String, path: String },
    Select(String),
    Revoke(String),
    Approve(u64),
    Deny(u64),
    Lock,
}

#[derive(Clone)]
pub struct PermissionsMenu {
    /// Returns current in-memory state promptly. Disk work belongs in submit.
    pub view: Arc<dyn Fn() -> PermissionsView + Send + Sync>,
    /// Invoked on a dedicated worker. Approval decisions carry the displayed ID.
    pub submit: Arc<dyn Fn(PermissionAction) -> anyhow::Result<()> + Send + Sync>,
}

impl fmt::Debug for PermissionsMenu {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PermissionsMenu")
            .finish_non_exhaustive()
    }
}

pub(crate) const BUTTON: Rect = Rect::new(510.0, 59.0, 172.0, 37.0);
const PANEL: Rect = Rect::new(94.0, 129.0, 1092.0, 622.0);
const CURRENT_PATH: Rect = Rect::new(122.0, 211.0, 1036.0, 62.0);
const ROOTS: Rect = Rect::new(122.0, 308.0, 334.0, 120.0);
const NAME: Rect = Rect::new(493.0, 308.0, 665.0, 39.0);
const PATH: Rect = Rect::new(493.0, 383.0, 545.0, 39.0);
const BROWSE: Rect = Rect::new(1054.0, 383.0, 104.0, 39.0);
const SELECT: Rect = Rect::new(122.0, 444.0, 154.0, 38.0);
const REVOKE: Rect = Rect::new(290.0, 444.0, 108.0, 38.0);
const LOCK: Rect = Rect::new(412.0, 444.0, 113.0, 38.0);
const TRUST: Rect = Rect::new(976.0, 444.0, 182.0, 38.0);
const PENDING: Rect = Rect::new(122.0, 498.0, 1036.0, 133.0);
const INSTRUCTION: Rect = Rect::new(137.0, 534.0, 1006.0, 82.0);
const APPROVE: Rect = Rect::new(774.0, 651.0, 180.0, 40.0);
const DENY: Rect = Rect::new(970.0, 651.0, 80.0, 40.0);
const CLOSE: Rect = Rect::new(1066.0, 651.0, 92.0, 40.0);
const ROW_HEIGHT: f32 = 36.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Roots,
    Name,
    Path,
    Browse,
    Trust,
    Select,
    Revoke,
    Lock,
    Instruction,
    Approve,
    Deny,
    Close,
}

impl Focus {
    const ALL: [Self; 12] = [
        Self::Roots,
        Self::Name,
        Self::Path,
        Self::Browse,
        Self::Trust,
        Self::Select,
        Self::Revoke,
        Self::Lock,
        Self::Instruction,
        Self::Approve,
        Self::Deny,
        Self::Close,
    ];
    fn next(self, reverse: bool) -> Self {
        let count = Self::ALL.len();
        Self::ALL[(self as usize + if reverse { count - 1 } else { 1 }) % count]
    }
}

pub(crate) enum EditAction {
    KeepOpen,
    Close,
    Submit(PermissionAction),
}

pub(crate) struct Editor {
    view: PermissionsView,
    choice: Option<String>,
    name: String,
    path: String,
    caret: usize,
    selected_all: bool,
    focus: Focus,
    pending_action: Option<Receiver<Result<(), String>>>,
    folder_dialog: Option<Receiver<Result<Option<String>, String>>>,
    feedback: Option<Result<(), String>>,
    checked: Option<Instant>,
    instruction_lines: Vec<String>,
    instruction_columns: usize,
    instruction_scroll: usize,
    path_lines: Vec<String>,
    path_columns: usize,
    path_scroll: usize,
    dirty: bool,
    open_requested: bool,
}

impl Editor {
    pub(crate) fn new(menu: &PermissionsMenu) -> Self {
        let mut editor = Self {
            view: PermissionsView::default(),
            choice: None,
            name: String::new(),
            path: String::new(),
            caret: 0,
            selected_all: false,
            focus: Focus::Roots,
            pending_action: None,
            folder_dialog: None,
            feedback: None,
            checked: None,
            instruction_lines: Vec::new(),
            instruction_columns: 0,
            instruction_scroll: 0,
            path_lines: Vec::new(),
            path_columns: 0,
            path_scroll: 0,
            dirty: true,
            open_requested: false,
        };
        editor.refresh(menu);
        editor
    }

    fn refresh(&mut self, menu: &PermissionsMenu) {
        self.checked = Some(Instant::now());
        let view = (menu.view)();
        if view == self.view {
            return;
        }
        if view.pending.as_ref().map(|request| request.id)
            != self.view.pending.as_ref().map(|request| request.id)
            || view.search_results != self.view.search_results
        {
            self.instruction_scroll = 0;
            self.open_requested = view.pending.is_some();
        }
        if view.selected != self.view.selected {
            self.path_scroll = 0;
            if view.selected.is_some() {
                self.choice.clone_from(&view.selected);
            }
        }
        if !self
            .choice
            .as_ref()
            .is_some_and(|name| view.folders.iter().any(|folder| &folder.0 == name))
        {
            self.choice = view
                .selected
                .clone()
                .or_else(|| view.folders.first().map(|folder| folder.0.clone()));
        }
        self.view = view;
        self.dirty = true;
    }

    pub(crate) fn reopen(&mut self, menu: &PermissionsMenu) {
        self.refresh(menu);
    }
    pub(crate) fn take_open_request(&mut self) -> bool {
        std::mem::take(&mut self.open_requested)
    }

    pub(crate) fn poll(&mut self, menu: &PermissionsMenu) {
        if let Some(result) = &self.folder_dialog {
            let outcome = match result.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Err(
                    "Folder dialog closed before returning its selection.".into(),
                )),
            };
            if let Some(result) = outcome {
                self.folder_dialog = None;
                match result {
                    Ok(Some(path)) => {
                        if self.name.trim().is_empty() {
                            self.name = std::path::Path::new(&path)
                                .file_name()
                                .map_or(String::new(), |name| name.to_string_lossy().into_owned());
                        }
                        self.path = path;
                        self.set_focus(Focus::Path);
                        self.feedback = None;
                    }
                    Ok(None) => {}
                    Err(error) => self.feedback = Some(Err(error)),
                }
            }
        }
        if let Some(result) = &self.pending_action {
            let outcome = match result.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Err(
                    "Permission worker stopped before confirming the action.".into(),
                )),
            };
            if let Some(result) = outcome {
                self.pending_action = None;
                self.feedback = Some(result);
                self.checked = None;
            }
        }
        if self
            .checked
            .is_none_or(|checked| checked.elapsed() >= Duration::from_millis(150))
        {
            self.refresh(menu);
        }
    }

    pub(crate) fn prepare(&mut self, canvas: &Canvas) {
        let instruction_columns = (INSTRUCTION.w / canvas.cell_size(1.6)[0]) as usize;
        let path_columns = ((CURRENT_PATH.w - 20.0) / canvas.cell_size(1.55)[0]) as usize;
        if self.dirty
            || self.instruction_columns != instruction_columns
            || self.path_columns != path_columns
        {
            self.instruction_columns = instruction_columns;
            self.path_columns = path_columns;
            self.instruction_lines = wrap_exact(
                self.view
                    .pending
                    .as_ref()
                    .map(|request| request.instruction.as_str())
                    .or(self.view.search_results.as_deref())
                    .unwrap_or_default(),
                instruction_columns,
            );
            let path = self
                .choice
                .as_ref()
                .and_then(|name| self.view.folders.iter().find(|folder| &folder.0 == name))
                .map_or("No trusted workspace", |folder| folder.1.as_str());
            self.path_lines = wrap_exact(path, path_columns);
            self.dirty = false;
        }
    }

    pub(crate) fn submit(&mut self, menu: &PermissionsMenu, action: PermissionAction) {
        if self.busy() {
            return;
        }
        if matches!(&action, PermissionAction::Trust {name, path} if name.trim().is_empty() || path.trim().is_empty())
        {
            self.feedback = Some(Err(
                "Enter a workspace name and its full folder path.".into()
            ));
            return;
        }
        let submit = menu.submit.clone();
        let (send, result) = mpsc::channel();
        match thread::Builder::new()
            .name("workspace-permissions".into())
            .spawn(move || {
                let _ = send.send(submit(action).map_err(|error| format!("{error:#}")));
            }) {
            Ok(_) => {
                self.pending_action = Some(result);
                self.feedback = None;
            }
            Err(error) => {
                self.feedback = Some(Err(format!("Could not apply permission action: {error}")))
            }
        }
    }

    fn activate(&mut self, focus: Focus) -> EditAction {
        if focus == Focus::Close {
            return EditAction::Close;
        }
        if self.busy() {
            return EditAction::KeepOpen;
        }
        if focus == Focus::Browse {
            self.browse();
            return EditAction::KeepOpen;
        }
        let action = match focus {
            Focus::Trust => PermissionAction::Trust {
                name: self.name.trim().into(),
                path: self.path.trim().into(),
            },
            Focus::Select => match &self.choice {
                Some(name) => PermissionAction::Select(name.clone()),
                None => return EditAction::KeepOpen,
            },
            Focus::Revoke => match &self.choice {
                Some(name) => PermissionAction::Revoke(name.clone()),
                None => return EditAction::KeepOpen,
            },
            Focus::Lock => PermissionAction::Lock,
            Focus::Approve => match &self.view.pending {
                Some(request) if !request.voice_only => PermissionAction::Approve(request.id),
                _ => return EditAction::KeepOpen,
            },
            Focus::Deny => match &self.view.pending {
                Some(request) => PermissionAction::Deny(request.id),
                None => return EditAction::KeepOpen,
            },
            _ => return EditAction::KeepOpen,
        };
        EditAction::Submit(action)
    }

    pub(crate) fn click(&mut self, cursor: [f32; 2]) -> EditAction {
        for (rect, focus) in [
            (BROWSE, Focus::Browse),
            (TRUST, Focus::Trust),
            (SELECT, Focus::Select),
            (REVOKE, Focus::Revoke),
            (LOCK, Focus::Lock),
            (APPROVE, Focus::Approve),
            (DENY, Focus::Deny),
            (CLOSE, Focus::Close),
        ] {
            if rect.contains(cursor) {
                self.focus = focus;
                return self.activate(focus);
            }
        }
        if NAME.contains(cursor) {
            self.set_focus(Focus::Name);
        } else if PATH.contains(cursor) {
            self.set_focus(Focus::Path);
        } else if ROOTS.contains(cursor) {
            self.focus = Focus::Roots;
            let row = ((cursor[1] - ROOTS.y - 6.0) / ROW_HEIGHT).max(0.0) as usize;
            if let Some(folder) = self.view.folders.get(self.first_root() + row) {
                self.choice = Some(folder.0.clone());
                self.dirty = true;
                self.path_scroll = 0;
            }
        } else if PENDING.contains(cursor) {
            self.focus = Focus::Instruction;
        }
        EditAction::KeepOpen
    }

    fn first_root(&self) -> usize {
        self.choice_index().saturating_sub(2)
    }
    fn choice_index(&self) -> usize {
        self.choice
            .as_ref()
            .and_then(|name| {
                self.view
                    .folders
                    .iter()
                    .position(|folder| &folder.0 == name)
            })
            .unwrap_or(0)
    }
    fn cycle_root(&mut self, reverse: bool) {
        let count = self.view.folders.len();
        if count > 0 {
            self.choice = Some(
                self.view.folders
                    [(self.choice_index() + if reverse { count - 1 } else { 1 }) % count]
                    .0
                    .clone(),
            );
            self.dirty = true;
            self.path_scroll = 0;
        }
    }

    pub(crate) fn scroll(&mut self, cursor: [f32; 2], rows: isize) {
        if CURRENT_PATH.contains(cursor) {
            self.path_scroll = self
                .path_scroll
                .saturating_add_signed(rows)
                .min(self.path_lines.len().saturating_sub(3));
        } else if ROOTS.contains(cursor) {
            self.cycle_root(rows < 0);
        } else {
            self.instruction_scroll = self
                .instruction_scroll
                .saturating_add_signed(rows)
                .min(self.instruction_lines.len().saturating_sub(5));
        }
    }

    pub(crate) fn key(&mut self, event: &KeyEvent, modifiers: ModifiersState) -> EditAction {
        let command = modifiers.control_key() || modifiers.super_key();
        match event.physical_key {
            PhysicalKey::Code(KeyCode::Escape | KeyCode::F4) if !event.repeat => {
                return EditAction::Close
            }
            PhysicalKey::Code(KeyCode::Tab) => {
                self.set_focus(self.focus.next(modifiers.shift_key()))
            }
            PhysicalKey::Code(KeyCode::Enter | KeyCode::NumpadEnter) if !event.repeat => {
                return self.activate(self.focus)
            }
            PhysicalKey::Code(KeyCode::Space)
                if !event.repeat && !matches!(self.focus, Focus::Name | Focus::Path) =>
            {
                return self.activate(self.focus)
            }
            PhysicalKey::Code(KeyCode::ArrowUp | KeyCode::ArrowDown)
                if self.focus == Focus::Roots =>
            {
                self.cycle_root(event.physical_key == PhysicalKey::Code(KeyCode::ArrowUp))
            }
            PhysicalKey::Code(KeyCode::PageUp | KeyCode::PageDown) => {
                let rows = if event.physical_key == PhysicalKey::Code(KeyCode::PageUp) {
                    -5
                } else {
                    5
                };
                self.scroll(INSTRUCTION.center(), rows);
            }
            _ if matches!(self.focus, Focus::Name | Focus::Path) && !self.busy() => {
                self.edit(event, command, modifiers.shift_key())
            }
            _ => {}
        }
        EditAction::KeepOpen
    }

    fn value(&self) -> &str {
        if self.focus == Focus::Name {
            &self.name
        } else {
            &self.path
        }
    }
    fn value_mut(&mut self) -> &mut String {
        if self.focus == Focus::Name {
            &mut self.name
        } else {
            &mut self.path
        }
    }
    fn set_focus(&mut self, focus: Focus) {
        self.focus = focus;
        self.caret = self.value().len();
        self.selected_all = matches!(focus, Focus::Name | Focus::Path);
    }

    pub(crate) fn insert(&mut self, text: &str) {
        if !matches!(self.focus, Focus::Name | Focus::Path) || self.busy() {
            return;
        }
        let text: String = text.chars().filter(|ch| !ch.is_control()).collect();
        if text.is_empty() {
            return;
        }
        if self.selected_all {
            self.value_mut().clear();
            self.caret = 0;
            self.selected_all = false;
        }
        let limit = if self.focus == Focus::Name { 96 } else { 4096 };
        for character in text.chars() {
            if self.value().len() + character.len_utf8() > limit {
                break;
            }
            let caret = self.caret;
            self.value_mut().insert(caret, character);
            self.caret += character.len_utf8();
        }
    }

    fn edit(&mut self, event: &KeyEvent, command: bool, shift: bool) {
        match event.physical_key {
            PhysicalKey::Code(KeyCode::KeyA) if command => self.selected_all = true,
            PhysicalKey::Code(KeyCode::KeyV) if command && !event.repeat => self.paste(),
            PhysicalKey::Code(KeyCode::Insert) if shift && !event.repeat => self.paste(),
            PhysicalKey::Code(KeyCode::Home) => {
                self.caret = 0;
                self.selected_all = false;
            }
            PhysicalKey::Code(KeyCode::End) => {
                self.caret = self.value().len();
                self.selected_all = false;
            }
            PhysicalKey::Code(KeyCode::ArrowLeft | KeyCode::ArrowRight) => {
                let left = event.physical_key == PhysicalKey::Code(KeyCode::ArrowLeft);
                self.caret = if self.selected_all {
                    if left {
                        0
                    } else {
                        self.value().len()
                    }
                } else if left {
                    previous_char(self.value(), self.caret)
                } else {
                    next_char(self.value(), self.caret)
                };
                self.selected_all = false;
            }
            PhysicalKey::Code(KeyCode::Backspace | KeyCode::Delete) => {
                let range = if self.selected_all {
                    0..self.value().len()
                } else if event.physical_key == PhysicalKey::Code(KeyCode::Backspace) {
                    previous_char(self.value(), self.caret)..self.caret
                } else {
                    self.caret..next_char(self.value(), self.caret)
                };
                self.caret = range.start;
                self.selected_all = false;
                self.value_mut().replace_range(range, "");
            }
            _ if !command => {
                if let Some(text) = &event.text {
                    self.insert(text);
                }
            }
            _ => {}
        }
    }

    fn paste(&mut self) {
        match crate::clipboard::read_text() {
            Ok(Some(text)) => self.insert(&text),
            Ok(None) => {}
            Err(error) => self.feedback = Some(Err(error.to_string())),
        }
    }

    fn busy(&self) -> bool {
        self.pending_action.is_some() || self.folder_dialog.is_some()
    }

    fn browse(&mut self) {
        let (send, result) = mpsc::channel();
        match thread::Builder::new()
            .name("workspace-folder-dialog".into())
            .spawn(move || {
                let _ = send.send(crate::folder::pick().map_err(|error| format!("{error:#}")));
            }) {
            Ok(_) => {
                self.folder_dialog = Some(result);
                self.feedback = None;
            }
            Err(error) => {
                self.feedback = Some(Err(format!("Could not open folder dialog: {error}")))
            }
        }
    }
}

pub(crate) fn draw_button(canvas: &mut Canvas, theme: &Theme) {
    crate::settings::draw_key(canvas, BUTTON, "Permissions", "F4", theme);
}

pub(crate) fn draw_editor(canvas: &mut Canvas, editor: &Editor, seconds: f32, theme: &Theme) {
    canvas.fill(
        Rect::new(36.0, 34.0, 1208.0, 732.0),
        theme.background.alpha(0.95),
    );
    canvas.panel(PANEL, "Permissions", 2.4, theme);
    canvas.text([122.0, 186.0], "Selected workspace", 1.7, theme.dim);
    canvas.text_clipped(
        Rect::new(312.0, 183.0, 402.0, 19.0),
        editor.choice.as_deref().unwrap_or("None"),
        2.0,
        theme.bright,
    );
    canvas.text_clipped(
        Rect::new(734.0, 187.0, 424.0, 15.0),
        &format!(
            "Active  {}",
            editor.view.selected.as_deref().unwrap_or("Locked")
        ),
        1.4,
        theme.phosphor,
    );
    canvas.fill(CURRENT_PATH, theme.background);
    canvas.frame(CURRENT_PATH, 1.0, theme.bezel);
    for (row, line) in editor
        .path_lines
        .iter()
        .skip(editor.path_scroll)
        .take(3)
        .enumerate()
    {
        canvas.text_clipped(
            Rect::new(132.0, 219.0 + row as f32 * 16.0, 1016.0, 14.0),
            line,
            1.55,
            theme.bright,
        );
    }
    canvas.text([122.0, 284.0], "Available workspaces", 1.7, theme.dim);
    canvas.fill(ROOTS, theme.background);
    canvas.frame(
        ROOTS,
        1.0,
        if editor.focus == Focus::Roots {
            theme.phosphor
        } else {
            theme.bezel
        },
    );
    for (row, (name, path)) in editor
        .view
        .folders
        .iter()
        .skip(editor.first_root())
        .take(3)
        .enumerate()
    {
        let y = ROOTS.y + 6.0 + row as f32 * ROW_HEIGHT;
        let chosen = editor.choice.as_ref() == Some(name);
        if chosen {
            canvas.fill(
                Rect::new(ROOTS.x + 3.0, y, ROOTS.w - 6.0, 33.0),
                theme.bezel,
            );
        }
        canvas.text_clipped(
            Rect::new(ROOTS.x + 11.0, y + 2.0, ROOTS.w - 21.0, 15.0),
            name,
            1.65,
            if chosen { theme.bright } else { theme.phosphor },
        );
        canvas.text_clipped(
            Rect::new(ROOTS.x + 11.0, y + 20.0, ROOTS.w - 21.0, 11.0),
            path,
            1.15,
            theme.dim,
        );
    }
    draw_field(
        canvas,
        editor,
        Focus::Name,
        NAME,
        "New workspace name",
        seconds,
        theme,
    );
    draw_field(
        canvas,
        editor,
        Focus::Path,
        PATH,
        "Full folder path",
        seconds,
        theme,
    );
    draw_action(
        canvas,
        BROWSE,
        "Browse",
        editor.focus == Focus::Browse && !editor.busy(),
        theme,
    );
    for (rect, label, focus) in [
        (SELECT, "Use workspace", Focus::Select),
        (REVOKE, "Revoke", Focus::Revoke),
        (LOCK, "Lock", Focus::Lock),
        (TRUST, "Trust folder", Focus::Trust),
    ] {
        draw_action(
            canvas,
            rect,
            label,
            editor.focus == focus && !editor.busy(),
            theme,
        );
    }
    canvas.text([548.0, 446.0], "Say Project folders", 1.4, theme.dim);
    canvas.text([548.0, 467.0], "or Lock project access", 1.4, theme.dim);
    canvas.fill(PENDING, theme.background);
    canvas.frame(
        PENDING,
        if editor.view.pending.is_some() {
            2.0
        } else {
            1.0
        },
        if editor.view.pending.is_some() {
            theme.alert
        } else {
            theme.bezel
        },
    );
    canvas.text(
        [137.0, 512.0],
        if editor.view.pending.is_some() {
            "Pending action / approval required"
        } else if editor.view.search_results.is_some() {
            "Source search results"
        } else {
            "No approval waiting"
        },
        1.8,
        if editor.view.pending.is_some() {
            theme.alert
        } else {
            theme.dim
        },
    );
    for (row, line) in editor
        .instruction_lines
        .iter()
        .skip(editor.instruction_scroll)
        .take(5)
        .enumerate()
    {
        canvas.text_clipped(
            Rect::new(
                INSTRUCTION.x,
                INSTRUCTION.y + row as f32 * 16.0,
                INSTRUCTION.w,
                14.0,
            ),
            line,
            1.6,
            theme.bright,
        );
    }
    if editor.instruction_lines.len() > 5 {
        let first = editor.instruction_scroll + 1;
        let last = (editor.instruction_scroll + 5).min(editor.instruction_lines.len());
        canvas.text(
            [755.0, 514.0],
            &format!(
                "Scroll / PgDn   {first}-{last} of {}",
                editor.instruction_lines.len()
            ),
            1.4,
            theme.dim,
        );
    }
    if let Some(request) = &editor.view.pending {
        let digits = request
            .code
            .chars()
            .map(|digit| digit.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        canvas.text_clipped(
            Rect::new(122.0, 653.0, 628.0, 20.0),
            &format!("Say Approve request {digits}"),
            1.9,
            theme.bright,
        );
        canvas.text_clipped(
            Rect::new(122.0, 679.0, 628.0, 15.0),
            "or say Deny request",
            1.5,
            theme.dim,
        );
        if !request.voice_only {
            draw_action(
                canvas,
                APPROVE,
                "Approve once",
                editor.focus == Focus::Approve && !editor.busy(),
                theme,
            );
        }
        draw_action(
            canvas,
            DENY,
            "Deny",
            editor.focus == Focus::Deny && !editor.busy(),
            theme,
        );
    }
    draw_action(canvas, CLOSE, "Close", editor.focus == Focus::Close, theme);
    let (status, ink) = if editor.folder_dialog.is_some() {
        (
            "Choose a folder in the Windows dialog. Trust folder applies your selection.",
            theme.phosphor,
        )
    } else if editor.pending_action.is_some() {
        ("Applying permission action...", theme.phosphor)
    } else {
        match &editor.feedback {
            Some(Err(error)) => (error.as_str(), theme.alert),
            _ => (editor.view.status.as_str(), theme.dim),
        }
    };
    let columns = (1036.0 / canvas.cell_size(1.4)[0]) as usize;
    for (row, line) in crate::scene::wrap(status, columns, 3).iter().enumerate() {
        canvas.text([122.0, 707.0 + row as f32 * 14.0], line, 1.4, ink);
    }
}

fn draw_field(
    canvas: &mut Canvas,
    editor: &Editor,
    focus: Focus,
    rect: Rect,
    label: &str,
    seconds: f32,
    theme: &Theme,
) {
    let active = editor.focus == focus && !editor.busy();
    let value = if focus == Focus::Name {
        &editor.name
    } else {
        &editor.path
    };
    canvas.text(
        [rect.x, rect.y - 24.0],
        label,
        1.7,
        if active { theme.phosphor } else { theme.dim },
    );
    canvas.fill(rect, theme.background);
    canvas.frame(
        rect,
        if active { 2.0 } else { 1.0 },
        if active { theme.phosphor } else { theme.bezel },
    );
    let scale = 1.75;
    let [cw, ch] = canvas.cell_size(scale);
    let caret = if active {
        value[..editor.caret].chars().count()
    } else {
        0
    };
    let skip = caret.saturating_sub(((rect.w - 24.0) / cw) as usize - 1);
    let at = value
        .char_indices()
        .nth(skip)
        .map_or(value.len(), |(at, _)| at);
    let text = Rect::new(
        rect.x + 11.0,
        rect.center()[1] - ch * 0.5,
        rect.w - 22.0,
        ch,
    );
    let selected = active && editor.selected_all;
    if selected {
        canvas.fill(
            Rect::new(
                text.x,
                text.y,
                canvas.text_width(&value[at..], scale).min(text.w),
                ch,
            ),
            theme.phosphor,
        );
    }
    canvas.text_clipped(
        text,
        &value[at..],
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
                text.x + caret.saturating_sub(skip) as f32 * cw,
                text.y,
                2.0,
                ch,
            ),
            theme.bright,
        );
    }
}

fn previous_char(text: &str, at: usize) -> usize {
    text[..at]
        .char_indices()
        .next_back()
        .map_or(0, |(at, _)| at)
}
fn next_char(text: &str, at: usize) -> usize {
    at + text[at..].chars().next().map_or(0, char::len_utf8)
}

fn wrap_exact(text: &str, columns: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let columns = columns.max(1);
    for paragraph in text.split('\n') {
        let mut line = String::new();
        let mut length = 0;
        for ch in paragraph.trim_end_matches('\r').chars() {
            if length == columns {
                lines.push(std::mem::take(&mut line));
                length = 0;
            }
            line.push(ch);
            length += 1;
        }
        lines.push(line);
    }
    lines
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    fn finish(editor: &mut Editor, menu: &PermissionsMenu) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while editor.pending_action.is_some() && Instant::now() < deadline {
            editor.poll(menu);
            thread::sleep(Duration::from_millis(1));
        }
        assert!(
            editor.pending_action.is_none(),
            "permission worker should finish"
        );
    }

    #[test]
    fn decisions_keep_the_displayed_id_when_a_new_request_arrives_before_submission() {
        let state = Arc::new(Mutex::new(PermissionsView {
            pending: Some(ApprovalView {
                id: 11,
                instruction: "Write the draft file".into(),
                code: "1234".into(),
                voice_only: false,
            }),
            ..PermissionsView::default()
        }));
        let view = state.clone();
        let authority = state.clone();
        let menu = PermissionsMenu {
            view: Arc::new(move || view.lock().unwrap().clone()),
            submit: Arc::new(move |action| {
                let mut state = authority.lock().unwrap();
                let id = match action {
                    PermissionAction::Approve(id) | PermissionAction::Deny(id) => id,
                    _ => unreachable!(),
                };
                anyhow::ensure!(
                    state
                        .pending
                        .as_ref()
                        .is_some_and(|request| request.id == id),
                    "The approval request changed."
                );
                state.pending = None;
                Ok(())
            }),
        };
        let mut editor = Editor::new(&menu);
        assert!(editor.take_open_request());
        assert!(!editor.take_open_request());
        let EditAction::Submit(action) = editor.click(APPROVE.center()) else {
            panic!("approval should submit a decision")
        };
        assert_eq!(action, PermissionAction::Approve(11));
        state.lock().unwrap().pending = Some(ApprovalView {
            id: 12,
            instruction: "Commit the reviewed draft".into(),
            code: "5678".into(),
            voice_only: true,
        });
        editor.submit(&menu, action);
        finish(&mut editor, &menu);
        assert!(matches!(editor.feedback, Some(Err(_))));
        assert_eq!(state.lock().unwrap().pending.as_ref().unwrap().id, 12);
        assert_eq!(editor.view.pending.as_ref().unwrap().code, "5678");
        assert!(editor.take_open_request());
        assert!(matches!(
            editor.click(APPROVE.center()),
            EditAction::KeepOpen
        ));
        let EditAction::Submit(action) = editor.click(DENY.center()) else {
            panic!("denial should submit a decision")
        };
        assert_eq!(action, PermissionAction::Deny(12));
        editor.submit(&menu, action);
        finish(&mut editor, &menu);
        assert!(editor.view.pending.is_none());
        assert!(matches!(editor.feedback, Some(Ok(()))));
    }

    #[test]
    fn trust_runs_off_thread_and_pending_work_can_be_closed_without_double_submission() {
        let state = Arc::new(Mutex::new(PermissionsView::default()));
        let view = state.clone();
        let authority = state.clone();
        let gate = Arc::new(std::sync::Barrier::new(2));
        let worker_gate = gate.clone();
        let menu = PermissionsMenu {
            view: Arc::new(move || view.lock().unwrap().clone()),
            submit: Arc::new(move |action| {
                let PermissionAction::Trust { name, path } = action else {
                    unreachable!()
                };
                assert_eq!(name, "André project");
                assert_eq!(path, r"C:\Projects\André seeds");
                worker_gate.wait();
                let mut state = authority.lock().unwrap();
                state.selected = Some(name.clone());
                state.folders.push((name, path));
                Ok(())
            }),
        };
        let mut editor = Editor::new(&menu);
        editor.click(NAME.center());
        editor.insert(" André project ");
        editor.click(PATH.center());
        editor.insert(r"C:\Projects\André seeds");
        let EditAction::Submit(action) = editor.click(TRUST.center()) else {
            panic!("trust should submit")
        };
        editor.submit(&menu, action);
        editor.poll(&menu);
        assert!(editor.pending_action.is_some());
        assert!(matches!(editor.click(TRUST.center()), EditAction::KeepOpen));
        assert!(matches!(editor.click(CLOSE.center()), EditAction::Close));
        gate.wait();
        finish(&mut editor, &menu);
        assert_eq!(editor.view.selected.as_deref(), Some("André project"));
        assert!(matches!(editor.feedback, Some(Ok(()))));
    }

    #[test]
    fn wide_workspace_paths_keep_every_character_and_preview_does_not_select_the_root() {
        let path = format!(
            r"C:\Users\André\Documents\{}\seed garden",
            "a long folder ".repeat(40)
        );
        assert_eq!(wrap_exact(&path, 45).concat(), path);
        let menu = PermissionsMenu {
            view: Arc::new(move || PermissionsView {
                selected: Some("first".into()),
                folders: vec![
                    ("first".into(), r"C:\First".into()),
                    ("second".into(), path.clone()),
                ],
                ..PermissionsView::default()
            }),
            submit: Arc::new(|_| unreachable!("preview must not change permissions")),
        };
        let mut editor = Editor::new(&menu);
        editor.cycle_root(false);
        editor.prepare(&Canvas::new(1280, 800));
        assert_eq!(editor.choice.as_deref(), Some("second"));
        assert_eq!(editor.view.selected.as_deref(), Some("first"));
        assert!(editor.path_lines.len() > 3);
        editor.scroll(CURRENT_PATH.center(), 3);
        assert_eq!(editor.path_scroll, 3);
        let EditAction::Submit(action) = editor.click(SELECT.center()) else {
            panic!("use workspace should submit")
        };
        assert_eq!(action, PermissionAction::Select("second".into()));
    }

    #[test]
    fn approved_search_results_scroll_in_the_existing_review_pane() {
        let first = format!("{}config.rs:2", "nested-source-folder/".repeat(20));
        let last = "src/value.rs:84";
        let menu = PermissionsMenu {
            view: Arc::new(move || PermissionsView {
                search_results: Some(format!("{first}\n{last}")),
                ..PermissionsView::default()
            }),
            submit: Arc::new(|_| unreachable!("viewing results does not need approval")),
        };
        let mut editor = Editor::new(&menu);
        editor.prepare(&Canvas::new(1280, 800));
        assert!(editor.view.pending.is_none());
        assert_eq!(
            editor.instruction_lines.last().map(String::as_str),
            Some(last)
        );
        assert!(editor.instruction_lines.len() > 5);
        editor.scroll(INSTRUCTION.center(), isize::MAX);
        assert_eq!(
            editor.instruction_scroll + 5,
            editor.instruction_lines.len()
        );
    }
}
