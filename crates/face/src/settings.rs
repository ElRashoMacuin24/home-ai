use std::{
    fmt,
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

/// Values edited by the native assistant settings menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssistantSettings {
    pub name: String,
    pub wake_phrase: String,
    pub model_id: String,
    pub internet_access: bool,
}

/// A model configuration selectable in the settings menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelChoice {
    pub id: String,
    pub label: String,
}

/// Optional settings menu. The callback runs on a worker thread and returns
/// after the application has validated, persisted, and applied the values.
#[derive(Clone)]
pub struct SettingsMenu {
    pub initial: AssistantSettings,
    pub model_choices: Vec<ModelChoice>,
    pub save: Arc<dyn Fn(AssistantSettings) -> anyhow::Result<()> + Send + Sync>,
    /// Applies the Internet switch independently of the staged settings.
    pub set_internet_access: Arc<dyn Fn(bool) -> anyhow::Result<()> + Send + Sync>,
}

impl fmt::Debug for SettingsMenu {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SettingsMenu")
            .field("initial", &self.initial)
            .field("model_choices", &self.model_choices)
            .finish_non_exhaustive()
    }
}

pub(crate) const BUTTON: Rect = Rect::new(837.0, 59.0, 157.0, 37.0);
const PANEL: Rect = Rect::new(239.0, 156.0, 802.0, 532.0);
const NAME: Rect = Rect::new(269.0, 243.0, 742.0, 43.0);
const WAKE: Rect = Rect::new(269.0, 321.0, 742.0, 43.0);
const MODEL: Rect = Rect::new(269.0, 399.0, 742.0, 43.0);
const MODEL_PREVIOUS: Rect = Rect::new(275.0, 403.0, 43.0, 35.0);
const MODEL_NEXT: Rect = Rect::new(962.0, 403.0, 43.0, 35.0);
const INTERNET: Rect = Rect::new(269.0, 455.0, 742.0, 43.0);
const INTERNET_TRACK: Rect = Rect::new(922.0, 465.0, 77.0, 23.0);
const SAVE: Rect = Rect::new(737.0, 590.0, 128.0, 44.0);
const CANCEL: Rect = Rect::new(879.0, 590.0, 132.0, 44.0);
const MAX_INPUT_BYTES: usize = 96;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Name,
    Wake,
    Model,
    Internet,
    Save,
    Cancel,
}

impl Focus {
    const ALL: [Self; 6] = [
        Self::Name,
        Self::Wake,
        Self::Model,
        Self::Internet,
        Self::Save,
        Self::Cancel,
    ];

    fn next(self, reverse: bool) -> Self {
        let offset = if reverse { Self::ALL.len() - 1 } else { 1 };
        Self::ALL[(self as usize + offset) % Self::ALL.len()]
    }
}

pub(crate) struct Editor {
    draft: AssistantSettings,
    model_choices: Vec<ModelChoice>,
    focus: Focus,
    caret: usize,
    selected_all: bool,
    feedback: Option<Result<(), String>>,
    applying: Option<PendingApply<AssistantSettings>>,
    set_internet_access: Arc<dyn Fn(bool) -> anyhow::Result<()> + Send + Sync>,
    internet_feedback: Option<Result<(), String>>,
    switching_internet: Option<PendingApply<bool>>,
}

struct PendingApply<T> {
    requested: T,
    result: Receiver<Result<(), String>>,
}

impl<T> PendingApply<T> {
    fn poll(&self) -> Option<Result<(), String>> {
        match self.result.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(
                "Settings worker stopped before confirming application.".into(),
            )),
        }
    }
}

pub(crate) enum EditAction {
    KeepOpen,
    Save,
    Close,
}

impl Editor {
    pub(crate) fn new(menu: &SettingsMenu) -> Self {
        Self {
            draft: menu.initial.clone(),
            model_choices: menu.model_choices.clone(),
            focus: Focus::Name,
            caret: menu.initial.name.len(),
            selected_all: true,
            feedback: None,
            applying: None,
            set_internet_access: menu.set_internet_access.clone(),
            internet_feedback: None,
            switching_internet: None,
        }
    }

    fn field(&self) -> Option<&str> {
        match self.focus {
            Focus::Name => Some(&self.draft.name),
            Focus::Wake => Some(&self.draft.wake_phrase),
            _ => None,
        }
    }

    fn field_mut(&mut self) -> Option<&mut String> {
        match self.focus {
            Focus::Name => Some(&mut self.draft.name),
            Focus::Wake => Some(&mut self.draft.wake_phrase),
            _ => None,
        }
    }

    fn focus(&mut self, focus: Focus, select_all: bool) {
        self.focus = focus;
        self.caret = self.field().map_or(0, str::len);
        self.selected_all = select_all && self.field().is_some();
    }

    fn current_model(&self) -> Option<usize> {
        self.model_choices
            .iter()
            .position(|model| model.id == self.draft.model_id)
    }

    fn cycle_model(&mut self, reverse: bool) {
        if self.is_saving() {
            return;
        }
        let count = self.model_choices.len();
        if count == 0 {
            return;
        }
        let next = self
            .current_model()
            .map_or(if reverse { count - 1 } else { 0 }, |index| {
                (index + if reverse { count - 1 } else { 1 }) % count
            });
        self.draft.model_id.clone_from(&self.model_choices[next].id);
        self.feedback = None;
    }

    pub(crate) fn click(&mut self, cursor: [f32; 2]) -> EditAction {
        if INTERNET.contains(cursor) {
            self.focus(Focus::Internet, false);
            self.toggle_internet();
            return EditAction::KeepOpen;
        }
        if self.is_saving() {
            return if CANCEL.contains(cursor) {
                EditAction::Close
            } else {
                EditAction::KeepOpen
            };
        }
        if SAVE.contains(cursor) {
            return EditAction::Save;
        }
        if CANCEL.contains(cursor) {
            return EditAction::Close;
        }
        if NAME.contains(cursor) {
            self.focus(Focus::Name, true);
        } else if WAKE.contains(cursor) {
            self.focus(Focus::Wake, true);
        } else if MODEL.contains(cursor) {
            self.focus(Focus::Model, false);
            if MODEL_PREVIOUS.contains(cursor) {
                self.cycle_model(true);
            } else if MODEL_NEXT.contains(cursor) {
                self.cycle_model(false);
            }
        }
        EditAction::KeepOpen
    }

    pub(crate) fn key(&mut self, event: &KeyEvent, modifiers: ModifiersState) -> EditAction {
        if !event.repeat
            && self.focus == Focus::Internet
            && matches!(
                event.physical_key,
                PhysicalKey::Code(KeyCode::Space | KeyCode::Enter | KeyCode::NumpadEnter)
            )
        {
            self.toggle_internet();
            return EditAction::KeepOpen;
        }
        if self.is_saving() {
            if event.physical_key == PhysicalKey::Code(KeyCode::Tab) && !event.repeat {
                self.focus(
                    if self.focus == Focus::Internet {
                        Focus::Cancel
                    } else {
                        Focus::Internet
                    },
                    false,
                );
                return EditAction::KeepOpen;
            }
            return if !event.repeat
                && matches!(
                    event.physical_key,
                    PhysicalKey::Code(
                        KeyCode::Escape | KeyCode::F2 | KeyCode::Enter | KeyCode::NumpadEnter
                    )
                ) {
                EditAction::Close
            } else {
                EditAction::KeepOpen
            };
        }
        match event.physical_key {
            PhysicalKey::Code(KeyCode::Escape | KeyCode::F2) if !event.repeat => {
                return EditAction::Close;
            }
            PhysicalKey::Code(KeyCode::Enter | KeyCode::NumpadEnter) if !event.repeat => {
                return if self.focus == Focus::Cancel {
                    EditAction::Close
                } else {
                    EditAction::Save
                };
            }
            PhysicalKey::Code(KeyCode::Space) if !event.repeat && self.focus == Focus::Save => {
                return EditAction::Save;
            }
            PhysicalKey::Code(KeyCode::Space) if !event.repeat && self.focus == Focus::Cancel => {
                return EditAction::Close;
            }
            PhysicalKey::Code(KeyCode::Tab) => {
                self.focus(self.focus.next(modifiers.shift_key()), true);
            }
            PhysicalKey::Code(
                KeyCode::ArrowLeft | KeyCode::ArrowUp | KeyCode::ArrowRight | KeyCode::ArrowDown,
            ) if self.focus == Focus::Model => {
                self.cycle_model(matches!(
                    event.physical_key,
                    PhysicalKey::Code(KeyCode::ArrowLeft | KeyCode::ArrowUp)
                ));
            }
            PhysicalKey::Code(KeyCode::KeyA)
                if modifiers.control_key() || modifiers.super_key() =>
            {
                self.selected_all = self.field().is_some();
            }
            PhysicalKey::Code(KeyCode::KeyV)
                if !event.repeat && (modifiers.control_key() || modifiers.super_key()) =>
            {
                self.paste();
            }
            PhysicalKey::Code(KeyCode::Insert) if !event.repeat && modifiers.shift_key() => {
                self.paste();
            }
            PhysicalKey::Code(
                KeyCode::ArrowLeft | KeyCode::ArrowRight | KeyCode::Home | KeyCode::End,
            ) => {
                self.move_caret(event.physical_key);
            }
            PhysicalKey::Code(KeyCode::Backspace | KeyCode::Delete) => {
                self.backspace(event.physical_key == PhysicalKey::Code(KeyCode::Backspace));
            }
            _ if !modifiers.control_key() && !modifiers.super_key() => {
                if let Some(text) = &event.text {
                    self.insert(text);
                }
            }
            _ => {}
        }
        EditAction::KeepOpen
    }

    fn paste(&mut self) {
        if self.field().is_none() {
            return;
        }
        match crate::clipboard::read_text() {
            Ok(Some(text)) => self.insert(&text),
            Ok(None) => {}
            Err(error) => self.feedback = Some(Err(error.to_string())),
        }
    }

    fn move_caret(&mut self, key: PhysicalKey) {
        let Some(field) = self.field() else { return };
        self.caret = match key {
            PhysicalKey::Code(KeyCode::Home) => 0,
            PhysicalKey::Code(KeyCode::End) => field.len(),
            PhysicalKey::Code(KeyCode::ArrowLeft) if self.selected_all => 0,
            PhysicalKey::Code(KeyCode::ArrowRight) if self.selected_all => field.len(),
            PhysicalKey::Code(KeyCode::ArrowLeft) => previous_char(field, self.caret),
            PhysicalKey::Code(KeyCode::ArrowRight) => next_char(field, self.caret),
            _ => self.caret,
        };
        self.selected_all = false;
    }

    fn backspace(&mut self, backwards: bool) {
        let Some(field) = self.field() else { return };
        let range = if self.selected_all {
            0..field.len()
        } else if backwards {
            previous_char(field, self.caret)..self.caret
        } else {
            self.caret..next_char(field, self.caret)
        };
        self.caret = range.start;
        self.selected_all = false;
        if !range.is_empty() {
            self.field_mut()
                .expect("text field focused")
                .replace_range(range, "");
            self.feedback = None;
        }
    }

    pub(crate) fn insert(&mut self, text: &str) {
        if self.field().is_none() || self.is_saving() {
            return;
        }
        let mut typed = text
            .chars()
            .filter(|character| !character.is_control())
            .peekable();
        if typed.peek().is_none() {
            return;
        }
        if self.selected_all {
            self.field_mut().expect("text field focused").clear();
            self.caret = 0;
            self.selected_all = false;
        }
        for character in typed {
            let caret = self.caret;
            let field = self.field_mut().expect("text field focused");
            if field.len() + character.len_utf8() > MAX_INPUT_BYTES {
                break;
            }
            field.insert(caret, character);
            self.caret += character.len_utf8();
            self.feedback = None;
        }
    }

    pub(crate) fn save(&mut self, menu: &mut SettingsMenu) {
        if self.is_saving() {
            return;
        }
        let requested = AssistantSettings {
            name: self.draft.name.trim().to_owned(),
            wake_phrase: self.draft.wake_phrase.trim().to_owned(),
            model_id: self.draft.model_id.clone(),
            internet_access: self.draft.internet_access,
        };
        if requested.name.is_empty() || requested.wake_phrase.is_empty() {
            self.feedback = Some(Err("Enter an assistant name and wake phrase.".into()));
            return;
        }
        let (send, result) = mpsc::channel();
        let save = menu.save.clone();
        let values = requested.clone();
        match thread::Builder::new()
            .name("assistant-settings".into())
            .spawn(move || {
                let _ = send.send(save(values).map_err(|error| format!("{error:#}")));
            }) {
            Ok(_) => {
                self.applying = Some(PendingApply { requested, result });
                self.feedback = None;
                self.focus(Focus::Cancel, false);
            }
            Err(error) => self.feedback = Some(Err(format!("Could not apply settings: {error}"))),
        }
    }

    pub(crate) fn is_applying(&self) -> bool {
        self.is_saving() || self.switching_internet.is_some()
    }

    fn is_saving(&self) -> bool {
        self.applying.is_some()
    }

    fn toggle_internet(&mut self) {
        if self.switching_internet.is_some() {
            return;
        }
        let requested = !self.draft.internet_access;
        let apply = self.set_internet_access.clone();
        let (send, result) = mpsc::channel();
        match thread::Builder::new()
            .name("assistant-internet-settings".into())
            .spawn(move || {
                let _ = send.send(apply(requested).map_err(|error| format!("{error:#}")));
            }) {
            Ok(_) => {
                self.switching_internet = Some(PendingApply { requested, result });
                self.internet_feedback = None;
            }
            Err(error) => {
                self.internet_feedback =
                    Some(Err(format!("Could not switch Internet access: {error}")));
            }
        }
    }

    pub(crate) fn poll(&mut self, menu: &mut SettingsMenu) {
        if let Some((pending, result)) = self
            .applying
            .as_ref()
            .and_then(|pending| pending.poll().map(|result| (pending, result)))
        {
            if result.is_ok() {
                // The Internet switch might have changed during this save.
                let saved = AssistantSettings {
                    internet_access: self.draft.internet_access,
                    ..pending.requested.clone()
                };
                self.draft.clone_from(&saved);
                menu.initial = saved;
            }
            self.applying = None;
            self.feedback = Some(result);
        }
        if let Some((pending, result)) = self
            .switching_internet
            .as_ref()
            .and_then(|pending| pending.poll().map(|result| (pending, result)))
        {
            // Turning Off closes the runtime gate before the persisted edit.
            if result.is_ok() || !pending.requested {
                self.draft.internet_access = pending.requested;
                menu.initial.internet_access = pending.requested;
            }
            self.switching_internet = None;
            self.internet_feedback = Some(result);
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
    draw_key(canvas, BUTTON, "Settings", "F2", theme);
}

pub(crate) fn draw_editor(canvas: &mut Canvas, editor: &Editor, seconds: f32, theme: &Theme) {
    canvas.fill(
        Rect::new(36.0, 34.0, 1208.0, 732.0),
        theme.background.alpha(0.83),
    );
    canvas.panel(PANEL, "Assistant settings", 2.55, theme);
    draw_field(
        canvas,
        NAME,
        "Assistant name",
        Focus::Name,
        editor,
        seconds,
        theme,
    );
    draw_model(canvas, editor, theme);
    draw_field(
        canvas,
        WAKE,
        "Wake phrase",
        Focus::Wake,
        editor,
        seconds,
        theme,
    );
    draw_internet(canvas, editor, theme);

    let (message, color) = if let Some(Err(message)) = &editor.internet_feedback {
        (message.as_str(), theme.alert)
    } else if editor.is_saving() {
        ("Applying settings. Model or wake phrase changes may take a moment. You can close this panel.", theme.phosphor)
    } else {
        match &editor.feedback {
            Some(Ok(())) => ("Settings saved and applied.", theme.bright),
            Some(Err(message)) => (message.as_str(), theme.alert),
            None => (
                "Save to apply these settings to the running assistant.",
                theme.dim,
            ),
        }
    };
    let width = (WAKE.w / canvas.cell_size(1.8)[0]) as usize;
    for (line, text) in crate::scene::wrap(message, width, 3).iter().enumerate() {
        canvas.text([269.0, 519.0 + line as f32 * 20.0], text, 1.8, color);
    }
    draw_action(
        canvas,
        SAVE,
        if editor.is_saving() {
            "Applying"
        } else {
            "Save"
        },
        editor.focus == Focus::Save && !editor.is_saving(),
        theme,
    );
    let cancel = if editor.is_applying() || matches!(editor.feedback, Some(Ok(()))) {
        "Close"
    } else {
        "Cancel"
    };
    draw_action(canvas, CANCEL, cancel, editor.focus == Focus::Cancel, theme);
    canvas.text(
        [269.0, 656.0],
        "Tab to move   Arrows to pick a model   Space to switch   Esc to close",
        1.55,
        theme.dim,
    );
}

fn draw_internet(canvas: &mut Canvas, editor: &Editor, theme: &Theme) {
    let active = editor.focus == Focus::Internet;
    let enabled = editor.draft.internet_access;
    let switching = editor.switching_internet.is_some();
    canvas.fill(INTERNET, theme.background);
    canvas.frame(
        INTERNET,
        if active { 2.0 } else { 1.0 },
        if active { theme.phosphor } else { theme.bezel },
    );
    let text_y = INTERNET.center()[1] - canvas.cell_size(2.0)[1] / 2.0;
    canvas.text(
        [INTERNET.x + 12.0, text_y],
        "Internet access",
        2.0,
        if active { theme.phosphor } else { theme.bright },
    );
    let state = if switching {
        "Switching"
    } else if enabled {
        "On"
    } else {
        "Off"
    };
    canvas.text(
        [
            INTERNET_TRACK.x - 12.0 - canvas.text_width(state, 2.0),
            text_y,
        ],
        state,
        2.0,
        if enabled && !switching {
            theme.bright
        } else {
            theme.dim
        },
    );
    canvas.rounded_rect(INTERNET_TRACK, 5.0, theme.bezel);
    canvas.rounded_rect(INTERNET_TRACK.inset(2.0), 3.0, theme.panel);
    let knob_x = if enabled {
        INTERNET_TRACK.right() - 35.0
    } else {
        INTERNET_TRACK.x + 4.0
    };
    canvas.rounded_rect(
        Rect::new(knob_x, INTERNET_TRACK.y + 4.0, 31.0, INTERNET_TRACK.h - 8.0),
        3.0,
        if enabled { theme.phosphor } else { theme.dim },
    );
}

fn draw_model(canvas: &mut Canvas, editor: &Editor, theme: &Theme) {
    let active = editor.focus == Focus::Model;
    canvas.text(
        [MODEL.x, MODEL.y - 28.0],
        "Deep reply model",
        2.0,
        if active { theme.phosphor } else { theme.dim },
    );
    canvas.fill(MODEL, theme.background);
    canvas.frame(
        MODEL,
        if active { 2.0 } else { 1.0 },
        if active { theme.phosphor } else { theme.bezel },
    );
    let label = editor
        .current_model()
        .map(|index| editor.model_choices[index].label.as_str())
        .unwrap_or(if editor.draft.model_id.is_empty() {
            "Configured model"
        } else {
            &editor.draft.model_id
        });
    if editor.model_choices.len() > 1
        || (editor.current_model().is_none() && !editor.model_choices.is_empty())
    {
        draw_action(canvas, MODEL_PREVIOUS, "←", false, theme);
        draw_action(canvas, MODEL_NEXT, "→", false, theme);
    }
    let scale = 2.0;
    let text_y = MODEL.center()[1] - canvas.cell_size(scale)[1] / 2.0;
    let max_width = MODEL_NEXT.x - MODEL_PREVIOUS.right() - 24.0;
    let width = canvas.text_width(label, scale).min(max_width);
    canvas.text_clipped(
        Rect::new(
            MODEL.center()[0] - width / 2.0,
            text_y,
            width,
            canvas.cell_size(scale)[1],
        ),
        label,
        scale,
        theme.bright,
    );
}

fn draw_field(
    canvas: &mut Canvas,
    rect: Rect,
    label: &str,
    field: Focus,
    editor: &Editor,
    seconds: f32,
    theme: &Theme,
) {
    let value = if field == Focus::Name {
        &editor.draft.name
    } else {
        &editor.draft.wake_phrase
    };
    let active = editor.focus == field;
    let scale = 2.0;
    let [cell_width, cell_height] = canvas.cell_size(scale);
    let available = (rect.w - 20.0) / cell_width;
    let caret = if active {
        value[..editor.caret].chars().count()
    } else {
        0
    };
    let skip = caret.saturating_sub((available as usize).saturating_sub(2));
    let offset = if skip == 0 {
        0
    } else {
        value
            .char_indices()
            .nth(skip)
            .map_or(value.len(), |(at, _)| at)
    };
    let visible = &value[offset..];
    canvas.text(
        [rect.x, rect.y - 28.0],
        label,
        2.0,
        if active { theme.phosphor } else { theme.dim },
    );
    canvas.fill(rect, theme.background);
    canvas.frame(
        rect,
        if active { 2.0 } else { 1.0 },
        if active { theme.phosphor } else { theme.bezel },
    );
    let x = rect.x + 10.0;
    let y = rect.y + (rect.h - cell_height) / 2.0;
    let text = Rect::new(x, y, rect.w - 20.0, cell_height);
    let selected = active && editor.selected_all;
    if selected {
        canvas.fill(
            Rect::new(
                x,
                y,
                canvas.text_width(visible, scale).min(text.w),
                cell_height,
            ),
            theme.phosphor,
        );
    }
    canvas.text_clipped(
        text,
        visible,
        scale,
        if selected {
            theme.background
        } else {
            theme.bright
        },
    );
    if active && !selected && ((seconds * 2.0) as u64).is_multiple_of(2) {
        let caret_x = x + caret.saturating_sub(skip) as f32 * cell_width;
        canvas.fill(Rect::new(caret_x, y, 2.0, cell_height), theme.bright);
    }
}

pub(crate) fn draw_action(
    canvas: &mut Canvas,
    rect: Rect,
    label: &str,
    active: bool,
    theme: &Theme,
) {
    let ink = if active {
        theme.background
    } else {
        theme.bright
    };
    let rim = if active { theme.phosphor } else { theme.bezel };
    let cap = if active {
        theme.phosphor
    } else {
        theme.panel.mix(theme.bezel, 0.34)
    };
    canvas.rounded_rect(rect, 5.0, rim);
    canvas.rounded_rect(rect.inset(1.0), 4.0, cap);
    canvas.line(
        [rect.x + 6.0, rect.y + 2.0],
        [rect.right() - 6.0, rect.y + 2.0],
        1.0,
        rim.mix(theme.bright, 0.12),
    );
    let scale = 1.8_f32.min((rect.w - 12.0) / canvas.text_width(label, 1.0).max(1.0));
    let center = rect.center();
    canvas.text(
        [
            center[0] - canvas.text_width(label, scale) / 2.0,
            center[1] - canvas.cell_size(scale)[1] / 2.0,
        ],
        label,
        scale,
        ink,
    );
}

pub(crate) fn draw_key(
    canvas: &mut Canvas,
    rect: Rect,
    label: &str,
    shortcut: &str,
    theme: &Theme,
) {
    canvas.rounded_rect(
        Rect::new(rect.x, rect.y + 3.0, rect.w, rect.h),
        6.0,
        home_ui::Color::hex(0x9b8d75),
    );
    canvas.rounded_rect(rect, 6.0, home_ui::Color::hex(0x34312a));
    canvas.line(
        [rect.x + 8.0, rect.y + 2.0],
        [rect.right() - 8.0, rect.y + 2.0],
        1.0,
        theme.dim.scale(0.46),
    );
    let key_text = rect.right() - 11.0 - canvas.text_width(shortcut, 1.3);
    let label_x = rect.x + 12.0;
    let scale = 1.75_f32.min((key_text - label_x - 14.0) / canvas.text_width(label, 1.0));
    canvas.text(
        [label_x, rect.center()[1] - canvas.cell_size(scale)[1] / 2.0],
        label,
        scale,
        theme.bright,
    );
    canvas.line(
        [key_text - 7.0, rect.y + 10.0],
        [key_text - 7.0, rect.bottom() - 10.0],
        1.0,
        theme.dim.scale(0.54),
    );
    canvas.text([key_text, rect.y + 14.0], shortcut, 1.3, theme.dim);
}

#[cfg(test)]
mod tests {
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::{Duration, Instant},
    };

    use super::*;

    fn finish(editor: &mut Editor, menu: &mut SettingsMenu) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while editor.is_applying() && Instant::now() < deadline {
            editor.poll(menu);
            thread::sleep(Duration::from_millis(1));
        }
        assert!(
            !editor.is_applying(),
            "settings callback should have completed"
        );
    }

    #[test]
    fn editing_saves_only_explicitly_and_a_failed_save_preserves_the_current_settings() {
        let writes = Arc::new(AtomicUsize::new(0));
        let count = writes.clone();
        let mut menu = SettingsMenu {
            initial: AssistantSettings {
                name: "Home AI".into(),
                wake_phrase: "Hello Home".into(),
                model_id: "fast".into(),
                internet_access: false,
            },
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
            save: Arc::new(move |values| {
                anyhow::ensure!(
                    values.wake_phrase != "unsupported",
                    "Choose another wake phrase."
                );
                anyhow::ensure!(values.model_id == "deep", "Select the Deep model.");
                count.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }),
            set_internet_access: Arc::new(|_| Ok(())),
        };
        let mut editor = Editor::new(&menu);
        editor.insert("  André  ");
        editor.click(WAKE.center());
        editor.insert("unsupported");
        editor.save(&mut menu);
        finish(&mut editor, &mut menu);
        assert!(matches!(editor.feedback, Some(Err(_))));
        assert_eq!(menu.initial.name, "Home AI");
        assert_eq!(writes.load(Ordering::Relaxed), 0);
        editor.click(WAKE.center());
        editor.insert("Hey André");
        assert!(matches!(
            editor.click(MODEL_PREVIOUS.center()),
            EditAction::KeepOpen
        ));
        assert_eq!(editor.draft.model_id, "deep");
        assert_eq!(writes.load(Ordering::Relaxed), 0);
        assert!(matches!(editor.click(SAVE.center()), EditAction::Save));
        editor.save(&mut menu);
        finish(&mut editor, &mut menu);
        assert!(matches!(editor.feedback, Some(Ok(()))));
        assert_eq!(writes.load(Ordering::Relaxed), 1);
        let reopened = Editor::new(&menu);
        assert_eq!(reopened.draft.name, "André");
        assert_eq!(reopened.draft.model_id, "deep");
    }

    #[test]
    fn applying_settings_keeps_previous_values_until_ack_and_can_be_closed_while_pending() {
        let gate = Arc::new(std::sync::Barrier::new(2));
        let worker_gate = gate.clone();
        let mut menu = SettingsMenu {
            initial: AssistantSettings {
                name: "Home AI".into(),
                wake_phrase: "Hello Home".into(),
                model_id: "fast".into(),
                internet_access: false,
            },
            model_choices: Vec::new(),
            save: Arc::new(move |_| {
                worker_gate.wait();
                Ok(())
            }),
            set_internet_access: Arc::new(|_| Ok(())),
        };
        let mut editor = Editor::new(&menu);
        editor.insert("Mira");
        editor.save(&mut menu);
        assert!(editor.is_applying());
        editor.poll(&mut menu);
        assert_eq!(menu.initial.name, "Home AI");
        assert!(matches!(editor.click(CANCEL.center()), EditAction::Close));
        editor.insert("another name");
        assert_eq!(editor.draft.name, "Mira");
        assert!(matches!(
            editor.click(INTERNET_TRACK.center()),
            EditAction::KeepOpen
        ));
        let deadline = Instant::now() + Duration::from_secs(2);
        while editor.switching_internet.is_some() && Instant::now() < deadline {
            editor.poll(&mut menu);
            thread::sleep(Duration::from_millis(1));
        }
        assert!(menu.initial.internet_access);
        assert_eq!(menu.initial.name, "Home AI");
        assert_eq!(editor.draft.name, "Mira");
        gate.wait();
        finish(&mut editor, &mut menu);
        assert_eq!(menu.initial.name, "Mira");
        assert!(menu.initial.internet_access);
        assert!(matches!(editor.feedback, Some(Ok(()))));
    }
}
