use std::{
    fmt,
    path::PathBuf,
    sync::{
        mpsc::{self, Receiver, TryRecvError},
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

/// An agent identity edited by the native Agents panel.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentProfile {
    /// An empty ID creates an agent. A saved ID keeps edits on the same agent.
    pub id: String,
    pub name: String,
    pub personality: String,
    pub model_id: String,
    pub voice_reference: Option<PathBuf>,
}

#[derive(Clone)]
pub struct AgentMenu {
    /// Returns a current in-memory snapshot. Called when the panel opens.
    pub view: Arc<dyn Fn() -> Vec<AgentProfile> + Send + Sync>,
    /// Saves one agent on a worker thread, then refreshes the list.
    pub save: Arc<dyn Fn(AgentProfile) -> anyhow::Result<()> + Send + Sync>,
    pub model_choices: Vec<ModelChoice>,
}

impl fmt::Debug for AgentMenu {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AgentMenu")
            .field("model_choices", &self.model_choices)
            .finish_non_exhaustive()
    }
}

pub(crate) const BUTTON: Rect = Rect::new(365.0, 59.0, 128.0, 37.0);
const PANEL: Rect = Rect::new(106.0, 128.0, 1068.0, 618.0);
const LIST: Rect = Rect::new(132.0, 223.0, 309.0, 389.0);
const NEW: Rect = Rect::new(132.0, 650.0, 309.0, 44.0);
const NAME: Rect = Rect::new(467.0, 223.0, 681.0, 43.0);
const PERSONALITY: Rect = Rect::new(467.0, 306.0, 681.0, 100.0);
const MODEL: Rect = Rect::new(467.0, 445.0, 681.0, 43.0);
const MODEL_PREVIOUS: Rect = Rect::new(471.0, 449.0, 41.0, 35.0);
const MODEL_NEXT: Rect = Rect::new(1103.0, 449.0, 41.0, 35.0);
const VOICE: Rect = Rect::new(467.0, 526.0, 681.0, 43.0);
const SAVE: Rect = Rect::new(850.0, 650.0, 140.0, 44.0);
const CLOSE: Rect = Rect::new(1004.0, 650.0, 144.0, 44.0);
const LIST_ROWS: usize = 10;
const ROW_HEIGHT: f32 = 38.0;
const MAX_NAME_BYTES: usize = 64;
const MAX_PERSONALITY_BYTES: usize = 1024;
const MAX_PATH_BYTES: usize = 32768;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    List,
    New,
    Name,
    Personality,
    Model,
    Voice,
    Save,
    Close,
}

impl Focus {
    const ALL: [Self; 8] = [
        Self::List,
        Self::New,
        Self::Name,
        Self::Personality,
        Self::Model,
        Self::Voice,
        Self::Save,
        Self::Close,
    ];

    fn next(self, reverse: bool) -> Self {
        let count = Self::ALL.len();
        Self::ALL[(self as usize + if reverse { count - 1 } else { 1 }) % count]
    }
}

pub(crate) struct Editor {
    menu: AgentMenu,
    agents: Vec<AgentProfile>,
    draft: AgentProfile,
    voice_path: String,
    focus: Focus,
    caret: usize,
    select_all: bool,
    scroll: usize,
    pending: Option<Receiver<Result<Vec<AgentProfile>, String>>>,
    status: Option<Result<(), String>>,
}

impl Editor {
    pub(crate) fn new(menu: &AgentMenu) -> Self {
        let mut editor = Self {
            menu: menu.clone(),
            agents: Vec::new(),
            draft: AgentProfile::default(),
            voice_path: String::new(),
            focus: Focus::List,
            caret: 0,
            select_all: false,
            scroll: 0,
            pending: None,
            status: None,
        };
        editor.reopen();
        editor
    }

    pub(crate) fn reopen(&mut self) {
        if self.pending.is_some() {
            return;
        }
        self.agents = (self.menu.view)();
        self.scroll = 0;
        if self.agents.is_empty() {
            self.new_agent();
        } else {
            self.select(0);
            self.focus(Focus::List);
        }
    }

    fn new_agent(&mut self) {
        self.draft = AgentProfile {
            model_id: self
                .menu
                .model_choices
                .first()
                .map(|model| model.id.clone())
                .unwrap_or_default(),
            ..AgentProfile::default()
        };
        self.voice_path.clear();
        self.status = None;
        self.focus(Focus::Name);
    }

    fn selected(&self) -> Option<usize> {
        self.agents
            .iter()
            .position(|agent| agent.id == self.draft.id)
    }

    fn select(&mut self, index: usize) {
        if let Some(agent) = self.agents.get(index) {
            self.draft.clone_from(agent);
            self.voice_path = agent
                .voice_reference
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default();
            self.scroll = self
                .scroll
                .clamp((index + 1).saturating_sub(LIST_ROWS), index);
            self.status = None;
        }
    }

    fn field(&self) -> Option<&str> {
        self.field_for(self.focus)
    }

    fn field_for(&self, focus: Focus) -> Option<&str> {
        match focus {
            Focus::Name => Some(&self.draft.name),
            Focus::Personality => Some(&self.draft.personality),
            Focus::Voice => Some(&self.voice_path),
            _ => None,
        }
    }

    fn field_mut(&mut self) -> Option<&mut String> {
        match self.focus {
            Focus::Name => Some(&mut self.draft.name),
            Focus::Personality => Some(&mut self.draft.personality),
            Focus::Voice => Some(&mut self.voice_path),
            _ => None,
        }
    }

    fn focus(&mut self, focus: Focus) {
        self.focus = focus;
        self.caret = self.field().map_or(0, str::len);
        self.select_all = self.field().is_some();
    }

    fn model_index(&self) -> Option<usize> {
        self.menu
            .model_choices
            .iter()
            .position(|model| model.id == self.draft.model_id)
    }

    fn cycle_model(&mut self, reverse: bool) {
        let count = self.menu.model_choices.len();
        if count != 0 {
            let step = if reverse { count - 1 } else { 1 };
            let index = self
                .model_index()
                .map_or(if reverse { count - 1 } else { 0 }, |index| {
                    (index + step) % count
                });
            self.draft
                .model_id
                .clone_from(&self.menu.model_choices[index].id);
            self.status = None;
        }
    }

    /// Returns true when the panel should close.
    pub(crate) fn click(&mut self, cursor: [f32; 2]) -> bool {
        if CLOSE.contains(cursor) {
            return true;
        }
        if self.pending.is_some() {
            return false;
        }
        if LIST.contains(cursor) {
            let row = ((cursor[1] - LIST.y) / ROW_HEIGHT) as usize;
            if row < LIST_ROWS {
                self.select(self.scroll + row);
            }
            self.focus(Focus::List);
        } else if NEW.contains(cursor) {
            self.new_agent();
        } else if NAME.contains(cursor) {
            self.focus(Focus::Name);
        } else if PERSONALITY.contains(cursor) {
            self.focus(Focus::Personality);
        } else if MODEL.contains(cursor) {
            self.focus(Focus::Model);
            if MODEL_PREVIOUS.contains(cursor) || MODEL_NEXT.contains(cursor) {
                self.cycle_model(MODEL_PREVIOUS.contains(cursor));
            }
        } else if VOICE.contains(cursor) {
            self.focus(Focus::Voice);
        } else if SAVE.contains(cursor) {
            self.focus(Focus::Save);
            self.save();
        }
        false
    }

    pub(crate) fn scroll(&mut self, cursor: [f32; 2], rows: isize) {
        if LIST.contains(cursor) {
            self.scroll = self
                .scroll
                .saturating_add_signed(rows)
                .min(self.agents.len().saturating_sub(LIST_ROWS));
        }
    }

    pub(crate) fn key(&mut self, event: &KeyEvent, modifiers: ModifiersState) -> bool {
        let PhysicalKey::Code(key) = event.physical_key else {
            return false;
        };
        if matches!(key, KeyCode::Escape | KeyCode::F5) && !event.repeat {
            return true;
        }
        if self.pending.is_some() {
            return false;
        }
        if key == KeyCode::Tab {
            self.focus(self.focus.next(modifiers.shift_key()));
            return false;
        }
        let shortcut = modifiers.control_key() || modifiers.super_key();
        if matches!(key, KeyCode::Enter | KeyCode::NumpadEnter) && !event.repeat {
            match self.focus {
                Focus::List => self.focus(Focus::Name),
                Focus::New => self.new_agent(),
                Focus::Close => return true,
                _ => self.save(),
            }
            return false;
        }
        if key == KeyCode::Space && !event.repeat && self.field().is_none() {
            match self.focus {
                Focus::New => self.new_agent(),
                Focus::Save => self.save(),
                Focus::Close => return true,
                _ => {}
            }
            return false;
        }
        match key {
            KeyCode::ArrowUp | KeyCode::ArrowDown if self.focus == Focus::List => {
                let index = self.selected().map_or(0, |index| {
                    if key == KeyCode::ArrowUp {
                        index.saturating_sub(1)
                    } else {
                        (index + 1).min(self.agents.len().saturating_sub(1))
                    }
                });
                self.select(index);
            }
            KeyCode::ArrowLeft | KeyCode::ArrowRight if self.focus == Focus::Model => {
                self.cycle_model(key == KeyCode::ArrowLeft);
            }
            KeyCode::KeyA if shortcut => self.select_all = self.field().is_some(),
            KeyCode::KeyV if shortcut && !event.repeat && self.field().is_some() => {
                match crate::clipboard::read_text() {
                    Ok(Some(text)) => self.insert(&text),
                    Ok(None) => {}
                    Err(error) => self.status = Some(Err(error.to_string())),
                }
            }
            KeyCode::Home | KeyCode::End | KeyCode::ArrowLeft | KeyCode::ArrowRight => {
                self.move_caret(key)
            }
            KeyCode::Backspace | KeyCode::Delete => self.remove(key == KeyCode::Backspace),
            _ if !shortcut => {
                if let Some(text) = &event.text {
                    self.insert(text);
                }
            }
            _ => {}
        }
        false
    }

    fn move_caret(&mut self, key: KeyCode) {
        let Some(field) = self.field() else { return };
        self.caret = match key {
            KeyCode::Home => 0,
            KeyCode::End => field.len(),
            KeyCode::ArrowLeft => previous_char(field, self.caret),
            KeyCode::ArrowRight => next_char(field, self.caret),
            _ => self.caret,
        };
        self.select_all = false;
    }

    fn remove(&mut self, backwards: bool) {
        let Some(field) = self.field() else { return };
        let range = if self.select_all {
            0..field.len()
        } else if backwards {
            previous_char(field, self.caret)..self.caret
        } else {
            self.caret..next_char(field, self.caret)
        };
        self.caret = range.start;
        self.select_all = false;
        self.field_mut()
            .expect("text field focused")
            .replace_range(range, "");
        self.status = None;
    }

    pub(crate) fn insert(&mut self, text: &str) {
        if self.pending.is_some() {
            return;
        }
        let limit = match self.focus {
            Focus::Name => MAX_NAME_BYTES,
            Focus::Personality => MAX_PERSONALITY_BYTES,
            Focus::Voice => MAX_PATH_BYTES,
            _ => return,
        };
        let mut input = text
            .chars()
            .filter_map(|character| match character {
                '\n' | '\r' | '\t' => Some(' '),
                character if !character.is_control() => Some(character),
                _ => None,
            })
            .peekable();
        if input.peek().is_none() {
            return;
        }
        if self.select_all {
            self.field_mut().expect("text field focused").clear();
            self.caret = 0;
            self.select_all = false;
        }
        for character in input {
            let at = self.caret;
            let field = self.field_mut().expect("text field focused");
            if field.len() + character.len_utf8() > limit {
                break;
            }
            field.insert(at, character);
            self.caret += character.len_utf8();
        }
        self.status = None;
    }

    fn save(&mut self) {
        let mut profile = self.draft.clone();
        profile.name = profile.name.trim().to_owned();
        profile.personality = profile.personality.trim().to_owned();
        if profile
            .voice_reference
            .as_ref()
            .is_none_or(|existing| existing.to_string_lossy() != self.voice_path)
        {
            let path = self.voice_path.trim();
            let path = path
                .strip_prefix('"')
                .and_then(|path| path.strip_suffix('"'))
                .unwrap_or(path);
            profile.voice_reference = (!path.is_empty()).then(|| PathBuf::from(path));
        }
        if profile.name.is_empty() || profile.personality.is_empty() || self.model_index().is_none()
        {
            self.status = Some(Err(
                "Enter a name and personality, and choose a model.".into()
            ));
            return;
        }
        let menu = self.menu.clone();
        let (send, result) = mpsc::channel();
        match thread::Builder::new()
            .name("assistant-agent-settings".into())
            .spawn(move || {
                let saved = (menu.save)(profile)
                    .map(|()| (menu.view)())
                    .map_err(|error| format!("{error:#}"));
                let _ = send.send(saved);
            }) {
            Ok(_) => {
                self.pending = Some(result);
                self.status = None;
            }
            Err(error) => self.status = Some(Err(format!("Could not save agent: {error}"))),
        }
    }

    pub(crate) fn poll(&mut self) {
        let Some(result) = &self.pending else { return };
        let result = match result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("The agent settings worker stopped.".into()),
        };
        self.pending = None;
        match result {
            Ok(agents) => {
                self.agents = agents;
                let selected = if self.draft.id.is_empty() {
                    self.agents
                        .iter()
                        .position(|agent| agent.name.eq_ignore_ascii_case(self.draft.name.trim()))
                } else {
                    self.selected()
                };
                if let Some(index) = selected {
                    self.select(index);
                    self.focus(Focus::List);
                }
                self.status = Some(Ok(()));
            }
            Err(error) => self.status = Some(Err(error)),
        }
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

pub(crate) fn draw_button(canvas: &mut Canvas, theme: &Theme) {
    crate::settings::draw_key(canvas, BUTTON, "Agents", "F5", theme);
}

pub(crate) fn draw_editor(canvas: &mut Canvas, editor: &Editor, seconds: f32, theme: &Theme) {
    canvas.fill(
        Rect::new(36.0, 34.0, 1208.0, 732.0),
        theme.background.alpha(0.83),
    );
    canvas.panel(PANEL, "Agents", 2.55, theme);
    label(
        canvas,
        LIST,
        "Saved agents",
        editor.focus == Focus::List,
        theme,
    );
    field_box(canvas, LIST, editor.focus == Focus::List, theme);
    let selected = editor.selected();
    for (row, agent) in editor
        .agents
        .iter()
        .skip(editor.scroll)
        .take(LIST_ROWS)
        .enumerate()
    {
        let y = LIST.y + row as f32 * ROW_HEIGHT + 4.0;
        let active = selected == Some(row + editor.scroll);
        if active {
            canvas.fill(
                Rect::new(LIST.x + 4.0, y, LIST.w - 8.0, ROW_HEIGHT - 3.0),
                theme.phosphor.scale(0.22),
            );
        }
        canvas.text_clipped(
            Rect::new(LIST.x + 13.0, y + 8.0, LIST.w - 26.0, 22.0),
            &agent.name,
            1.9,
            if active { theme.bright } else { theme.dim },
        );
    }
    if editor.agents.is_empty() {
        canvas.text(
            [LIST.x + 13.0, LIST.y + 14.0],
            "No agents yet",
            1.8,
            theme.dim,
        );
    }
    draw_text(canvas, editor, Focus::Name, NAME, "Name", seconds, theme);
    draw_text(
        canvas,
        editor,
        Focus::Personality,
        PERSONALITY,
        "Personality",
        seconds,
        theme,
    );
    label(canvas, MODEL, "Model", editor.focus == Focus::Model, theme);
    field_box(canvas, MODEL, editor.focus == Focus::Model, theme);
    if editor.menu.model_choices.len() > 1 {
        draw_action(canvas, MODEL_PREVIOUS, "←", false, theme);
        draw_action(canvas, MODEL_NEXT, "→", false, theme);
    }
    let model = editor
        .model_index()
        .map(|index| editor.menu.model_choices[index].label.as_str())
        .unwrap_or(if editor.draft.model_id.is_empty() {
            "Choose a model"
        } else {
            &editor.draft.model_id
        });
    let width = canvas.text_width(model, 1.9).min(570.0);
    canvas.text_clipped(
        Rect::new(MODEL.center()[0] - width / 2.0, MODEL.y + 10.0, width, 25.0),
        model,
        1.9,
        theme.bright,
    );
    draw_text(
        canvas,
        editor,
        Focus::Voice,
        VOICE,
        "Voice WAV",
        seconds,
        theme,
    );
    let (status, ink) = if editor.pending.is_some() {
        ("Saving agent", theme.dim)
    } else {
        match &editor.status {
            Some(Ok(())) => ("Agent saved", theme.bright),
            Some(Err(error)) => (error.as_str(), theme.alert),
            None => ("", theme.dim),
        }
    };
    let columns = (MODEL.w / canvas.cell_size(1.7)[0]) as usize;
    for (row, line) in crate::scene::wrap(status, columns, 2).iter().enumerate() {
        canvas.text([MODEL.x, 586.0 + row as f32 * 18.0], line, 1.7, ink);
    }
    for (rect, caption, focus) in [
        (NEW, "New agent", Focus::New),
        (SAVE, "Save", Focus::Save),
        (CLOSE, "Close", Focus::Close),
    ] {
        draw_action(canvas, rect, caption, editor.focus == focus, theme);
    }
    canvas.text(
        [132.0, 713.0],
        "Tab to move   Arrows to select   Enter to save   Esc to close",
        1.6,
        theme.dim,
    );
}

fn field_box(canvas: &mut Canvas, rect: Rect, active: bool, theme: &Theme) {
    canvas.fill(rect, theme.background);
    canvas.frame(
        rect,
        if active { 2.0 } else { 1.0 },
        if active { theme.phosphor } else { theme.bezel },
    );
}

fn label(canvas: &mut Canvas, rect: Rect, text: &str, active: bool, theme: &Theme) {
    canvas.text(
        [rect.x, rect.y - 27.0],
        text,
        2.0,
        if active { theme.phosphor } else { theme.dim },
    );
}

fn draw_text(
    canvas: &mut Canvas,
    editor: &Editor,
    focus: Focus,
    rect: Rect,
    caption: &str,
    seconds: f32,
    theme: &Theme,
) {
    let active = editor.focus == focus;
    let field = editor.field_for(focus).expect("text field drawn");
    label(canvas, rect, caption, active, theme);
    field_box(canvas, rect, active, theme);
    let scale = 1.9;
    let [cell_w, cell_h] = canvas.cell_size(scale);
    let columns = ((rect.w - 20.0) / cell_w) as usize;
    let multiline = focus == Focus::Personality;
    let rows = if multiline {
        ((rect.h - 12.0) / cell_h) as usize
    } else {
        1
    };
    let caret = if active {
        field[..editor.caret].chars().count()
    } else {
        0
    };
    let first = if multiline {
        (caret / columns).saturating_sub(rows - 1) * columns
    } else {
        caret.saturating_sub(columns - 1)
    };
    if focus == Focus::Voice && field.is_empty() {
        canvas.text(
            [rect.x + 10.0, rect.y + 8.0],
            "Default voice (paste a WAV path)",
            scale,
            theme.dim,
        );
    }
    let visible: Vec<_> = field.chars().skip(first).take(columns * rows).collect();
    for (row, line) in visible.chunks(columns).enumerate() {
        let text = line.iter().collect::<String>();
        let line_rect = Rect::new(
            rect.x + 10.0,
            rect.y + 8.0 + row as f32 * cell_h,
            rect.w - 20.0,
            cell_h,
        );
        let selected = active && editor.select_all;
        if selected {
            canvas.fill(
                Rect::new(line_rect.x, line_rect.y, line.len() as f32 * cell_w, cell_h),
                theme.phosphor,
            );
        }
        canvas.text_clipped(
            line_rect,
            &text,
            scale,
            if selected {
                theme.background
            } else {
                theme.bright
            },
        );
    }
    if active && !editor.select_all && ((seconds * 2.0) as u64).is_multiple_of(2) {
        let caret = caret - first;
        let x = rect.x + 10.0 + (caret % columns) as f32 * cell_w;
        let y = rect.y + 8.0 + (caret / columns) as f32 * cell_h;
        canvas.fill(Rect::new(x, y, 2.0, cell_h), theme.bright);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::Mutex,
        time::{Duration, Instant},
    };

    use super::*;

    #[test]
    fn saving_and_editing_use_the_same_agent_id() {
        let voice = PathBuf::from(r"C:\Voice Samples\Mira.wav");
        let records = Arc::new(Mutex::new(Vec::<AgentProfile>::new()));
        let reader = records.clone();
        let writer = records.clone();
        let menu = AgentMenu {
            view: Arc::new(move || reader.lock().unwrap().clone()),
            save: Arc::new(move |mut profile| {
                let mut records = writer.lock().unwrap();
                if profile.id.is_empty() {
                    profile.id = "agent-1".into();
                    records.push(profile);
                } else {
                    anyhow::ensure!(records[0].id == profile.id);
                    records[0] = profile;
                }
                Ok(())
            }),
            model_choices: vec![
                ModelChoice {
                    id: "fast".into(),
                    label: "Fast".into(),
                },
                ModelChoice {
                    id: "deep".into(),
                    label: "Deep".into(),
                },
            ],
        };
        let save = |editor: &mut Editor| {
            editor.click(SAVE.center());
            let until = Instant::now() + Duration::from_secs(2);
            while editor.pending.is_some() && Instant::now() < until {
                editor.poll();
                thread::sleep(Duration::from_millis(1));
            }
            assert!(matches!(editor.status, Some(Ok(()))));
        };
        let mut editor = Editor::new(&menu);
        editor.insert("Mira");
        editor.click(PERSONALITY.center());
        editor.insert("Patient and precise");
        editor.click(MODEL_NEXT.center());
        editor.focus(editor.focus.next(false));
        assert!(editor.focus == Focus::Voice);
        editor.insert(&format!("\"{}\"", voice.display()));
        save(&mut editor);
        assert_eq!(editor.draft.id, "agent-1");
        assert_eq!(editor.draft.model_id, "deep");
        assert_eq!(editor.draft.voice_reference.as_ref(), Some(&voice));

        editor.click(NAME.center());
        editor.insert("Mira Desk");
        save(&mut editor);
        assert_eq!(editor.draft.voice_reference.as_ref(), Some(&voice));

        editor.click(VOICE.center());
        editor.remove(true);
        save(&mut editor);
        let stored = records.lock().unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].id, "agent-1");
        assert_eq!(stored[0].name, "Mira Desk");
        assert_eq!(stored[0].personality, "Patient and precise");
        assert_eq!(stored[0].voice_reference, None);
    }
}
