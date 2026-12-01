use std::time::{SystemTime, UNIX_EPOCH};

use home_ui::{Canvas, Color, Effects, Rect, Theme, ThemePreset};

use crate::{agents, permissions, settings, swarm, DisplaySnapshot, FaceState};

pub(crate) const WIDTH: u32 = 1280;
pub(crate) const HEIGHT: u32 = 800;
pub(crate) const STATES: [FaceState; 7] = [
    FaceState::Idle,
    FaceState::Attentive,
    FaceState::Listening,
    FaceState::Thinking,
    FaceState::Speaking,
    FaceState::Alert,
    FaceState::Sleeping,
];

pub(crate) const fn state_name(state: FaceState) -> &'static str {
    match state {
        FaceState::Idle => "IDLE",
        FaceState::Attentive => "ATTENTIVE",
        FaceState::Listening => "LISTENING",
        FaceState::Thinking => "THINKING",
        FaceState::Speaking => "SPEAKING",
        FaceState::Alert => "ALERT",
        FaceState::Sleeping => "SLEEPING",
    }
}

pub(crate) struct Frame<'a> {
    pub state: FaceState,
    pub snapshot: &'a DisplaySnapshot,
    pub room: Option<&'a str>,
    pub seconds: f32,
    pub since_state: f32,
    pub amplitude: f32,
    pub scope: &'a [f32],
    pub wake: f32,
    pub gaze: f32,
    pub static_strength: f32,
    pub gallery: Option<Gallery>,
    pub boot: Option<f32>,
    pub settings_available: bool,
    pub settings_editor: Option<&'a settings::Editor>,
    pub swarm_available: bool,
    pub swarm_editor: Option<&'a swarm::Editor>,
    pub permissions_available: bool,
    pub permissions_editor: Option<&'a permissions::Editor>,
    pub agents_available: bool,
    pub agents_editor: Option<&'a agents::Editor>,
}

#[derive(Clone, Copy)]
pub(crate) struct Gallery {
    pub preset: usize,
    pub effect: usize,
}

pub(crate) const fn effect_rect(index: usize) -> Rect {
    Rect::new(892.0, 211.0 + index as f32 * 30.0, 306.0, 28.0)
}

pub(crate) fn draw(canvas: &mut Canvas, frame: Frame<'_>, theme: &Theme) {
    canvas.reset(WIDTH, HEIGHT);
    canvas.set_font(theme.font);
    canvas.set_signal_loss(frame.static_strength * 0.38);

    draw_chassis(canvas, theme);
    let title = if frame.gallery.is_some() {
        "STYLE GALLERY".into()
    } else {
        let title_end = if frame.agents_available {
            agents::BUTTON.x
        } else if frame.permissions_available {
            permissions::BUTTON.x
        } else if frame.swarm_available {
            swarm::BUTTON.x
        } else if frame.settings_available {
            settings::BUTTON.x
        } else {
            1012.0
        };
        let max_name = ((title_end - 103.0) / canvas.cell_size(4.0)[0]) as usize;
        truncate(
            frame.snapshot.assistant.as_deref().unwrap_or("HOME SIGNAL"),
            max_name,
        )
    };
    canvas.text([82.0, 62.0], &title, 4.0, Color::hex(0x26241f));

    let accent = match frame.state {
        FaceState::Alert => theme.alert,
        FaceState::Attentive | FaceState::Listening | FaceState::Speaking => theme.phosphor,
        _ => theme.bright,
    };
    let indicator = Rect::new(1012.0, 59.0, 209.0, 37.0);
    canvas.rounded_rect(indicator, 7.0, Color::hex(0x777162));
    canvas.rounded_rect(indicator.inset(2.0), 5.0, theme.background);
    canvas.rounded_rect(Rect::new(1029.0, 71.0, 13.0, 13.0), 6.5, theme.bezel);
    let lamp = if frame.wake > 0.0 {
        theme.bright
    } else if frame.state == FaceState::Sleeping {
        accent.scale(0.24)
    } else {
        accent
    };
    canvas.rounded_rect(Rect::new(1031.0, 73.0, 9.0, 9.0), 4.5, lamp);
    let label = if frame.wake > 0.0 {
        "WAKE DETECTED"
    } else {
        state_name(frame.state)
    };
    let label_x = 1057.0;
    let scale = 1.8_f32.min((indicator.right() - label_x - 12.0) / canvas.text_width(label, 1.0));
    canvas.text(
        [
            label_x,
            indicator.center()[1] - canvas.cell_size(scale)[1] / 2.0,
        ],
        label,
        scale,
        theme.bright,
    );

    draw_face(canvas, &frame, theme, accent);
    if let Some(gallery) = frame.gallery {
        draw_controls(canvas, gallery, theme);
        draw_gallery_widgets(canvas, &frame, theme);
    } else {
        draw_telemetry(canvas, frame.snapshot, frame.state, theme);
        draw_terminal(canvas, &frame, theme);
    }
    if let Some(progress) = frame.boot {
        draw_boot(canvas, progress, theme);
    }
    if frame.settings_available {
        settings::draw_button(canvas, theme);
    }
    if frame.swarm_available {
        swarm::draw_button(canvas, theme);
    }
    if frame.permissions_available {
        permissions::draw_button(canvas, theme);
    }
    if frame.agents_available {
        agents::draw_button(canvas, theme);
    }
    if let Some(editor) = frame.settings_editor {
        settings::draw_editor(canvas, editor, frame.seconds, theme);
    }
    if let Some(editor) = frame.swarm_editor {
        swarm::draw_editor(canvas, editor, frame.seconds, theme);
    }
    if let Some(editor) = frame.permissions_editor {
        permissions::draw_editor(canvas, editor, frame.seconds, theme);
    }
    if let Some(editor) = frame.agents_editor {
        agents::draw_editor(canvas, editor, frame.seconds, theme);
    }
}

fn draw_chassis(canvas: &mut Canvas, theme: &Theme) {
    canvas.rounded_rect(
        Rect::new(24.0, 22.0, 1232.0, 756.0),
        21.0,
        Color::hex(0x36261d),
    );
    canvas.rounded_rect(
        Rect::new(29.0, 26.0, 1222.0, 744.0),
        17.0,
        Color::hex(0x76543c),
    );
    for (y, wood) in [
        (35.0, 0x967051),
        (40.0, 0x503624),
        (748.0, 0x503827),
        (758.0, 0x906b4b),
        (765.0, 0x60402d),
    ] {
        canvas.line([45.0, y], [1235.0, y], 1.0, Color::hex(wood));
    }
    canvas.rounded_rect(Rect::new(41.0, 120.0, 1198.0, 630.0), 9.0, theme.background);
    canvas.rounded_rect(
        Rect::new(41.0, 41.0, 1198.0, 86.0),
        9.0,
        Color::hex(0xad9c7f),
    );
    canvas.rounded_rect(
        Rect::new(43.0, 43.0, 1194.0, 80.0),
        7.0,
        Color::hex(0xe2d4b7),
    );
    canvas.line([62.0, 113.0], [1217.0, 113.0], 1.0, Color::hex(0xb0a081));

    // Small printed stripes on the nameplate, away from the displays.
    for (index, ink) in [0xb6563e, 0xd48c47, 0xb89b50, 0x56766d]
        .into_iter()
        .enumerate()
    {
        let y = 64.0 + index as f32 * 7.0;
        canvas.polygon(
            &[[58.0, y], [72.0, y], [69.0, y + 5.0], [55.0, y + 5.0]],
            Color::hex(ink),
        );
    }
}

fn draw_face(canvas: &mut Canvas, frame: &Frame<'_>, theme: &Theme, accent: Color) {
    let face = Rect::new(58.0, 140.0, 790.0, 415.0);
    let screen = Rect::new(73.0, 184.0, 760.0, 264.0);
    canvas.panel(face, "VOICE SIGNAL", 1.7, theme);
    canvas.rounded_rect(screen, 8.0, theme.bezel);
    canvas.rounded_rect(screen.inset(2.0), 6.0, theme.background.scale(0.58));
    let divider = theme.bezel.scale(0.57);
    let right = screen.right() - 19.0;
    canvas.line([92.0, 304.0], [right, 304.0], 1.0, divider);
    for (index, x) in (101..810).step_by(22).enumerate() {
        let h = if index.is_multiple_of(2) { 12.0 } else { 6.0 };
        canvas.line([x as f32, 429.0 - h], [x as f32, 429.0], 1.0, divider);
    }

    let t = frame.seconds;
    let natural_gaze = if matches!(frame.state, FaceState::Thinking | FaceState::Idle) {
        ((t / 1.7).floor() * 2.13).sin() * 14.0
    } else {
        0.0
    };
    let state_age = frame.since_state;
    let blink_phase = (t + 2.1).rem_euclid(4.6);
    let blink = ((blink_phase - 4.44).abs() / 0.085).clamp(0.0, 1.0);
    let (height, width, lift, tilt, energy) = match frame.state {
        FaceState::Idle => (95.0, 90.0, 0.0, 4.0, 0.73 + (t * 1.3).sin() * 0.07),
        FaceState::Attentive => (142.0 - state_age.min(0.30) * 64.0, 111.0, -7.0, 0.0, 1.0),
        FaceState::Listening => (116.0 + frame.amplitude * 18.0, 108.0, -5.0, -11.0, 0.91),
        FaceState::Thinking => (70.0, 106.0, -14.0, 13.0, 0.65 + (t * 4.2).sin() * 0.12),
        FaceState::Speaking => (
            94.0 + frame.amplitude * 47.0,
            98.0 + frame.amplitude * 15.0,
            0.0,
            4.0,
            0.78 + frame.amplitude * 0.22,
        ),
        FaceState::Alert => (120.0, 120.0, -3.0, -26.0, 1.0),
        FaceState::Sleeping => (
            5.0 + (t * 1.7).sin() * 1.5,
            83.0,
            30.0,
            0.0,
            0.26 + (t * 1.2).sin() * 0.08,
        ),
    };
    let blink = if matches!(
        frame.state,
        FaceState::Attentive | FaceState::Alert | FaceState::Sleeping
    ) {
        1.0
    } else {
        blink
    };
    let center = 453.0 + natural_gaze + frame.gaze;
    let opening = 7.0 + (height - 7.0) * blink;
    let eye_color = accent.scale(energy + frame.wake * 0.18);
    for (offset, sign) in [(-109.0, -1.0), (109.0, 1.0)] {
        let x = center + offset;
        let y = 304.0 + lift;
        for column in -4..=4 {
            let dx = column as f32 * 13.0;
            let cell_x = x + dx;
            if !(90.0..816.0).contains(&cell_x) {
                continue;
            }
            let horizontal = dx.abs() / (width / 2.0);
            let skew = tilt * sign * blink * dx / 110.0;
            for row in -4..=4 {
                let dy = row as f32 * 13.0;
                let vertical = (dy + skew).abs() / (opening / 2.0);
                let shape = horizontal.max(vertical) + horizontal.min(vertical) * 0.24;
                let intensity = ((1.09 - shape) * 4.0).clamp(0.0, 1.0);
                canvas.fill(
                    Rect::new(cell_x - 4.0, y + dy - 4.0, 8.0, 8.0),
                    divider.mix(eye_color, intensity),
                );
            }
        }
    }

    let bars = match frame.state {
        FaceState::Speaking => 11,
        FaceState::Thinking | FaceState::Listening => 7,
        _ => 3,
    };
    for i in 0..bars {
        let index = i as f32 - (bars - 1) as f32 / 2.0;
        let x = center + index * 14.0;
        if !(100.0..800.0).contains(&x) {
            continue;
        }
        let h = if frame.state == FaceState::Speaking {
            4.0 + (1.0 - index.abs() / 7.0)
                * frame.amplitude
                * (23.0 + (t * 18.0 + index).sin() * 12.0)
        } else {
            4.0
        };
        let c = if frame.state == FaceState::Thinking && i == (t * 5.0) as usize % bars {
            eye_color
        } else {
            eye_color.scale(0.37)
        };
        canvas.fill(Rect::new(x - 4.0, 403.0 - h / 2.0, 8.0, h), c);
    }

    canvas.text([77.0, 473.0], "LEVEL", 1.55, theme.dim);
    canvas.gauge(
        Rect::new(79.0, 500.0, 225.0, 25.0),
        frame.amplitude,
        16,
        theme,
    );
    canvas.scope(Rect::new(331.0, 472.0, 493.0, 60.0), frame.scope, theme);
}

fn draw_telemetry(
    canvas: &mut Canvas,
    snapshot: &DisplaySnapshot,
    state: FaceState,
    theme: &Theme,
) {
    canvas.panel(
        Rect::new(871.0, 140.0, 351.0, 221.0),
        "LATENCY / MS",
        1.7,
        theme,
    );
    for (x, label) in [(1023.0, "LAST"), (1089.0, "P50"), (1152.0, "P95")] {
        canvas.text([x, 188.0], label, 1.5, theme.dim);
    }
    canvas.line([886.0, 209.0], [1207.0, 209.0], 1.0, theme.bezel);
    for (index, row) in snapshot.latencies.iter().take(6).enumerate() {
        let y = 221.0 + index as f32 * 22.0;
        canvas.text([888.0, y], &truncate(&row.label, 15), 1.5, theme.phosphor);
        for (x, value) in [
            (1070.0, row.last_us),
            (1134.0, row.p50_us),
            (1200.0, row.p95_us),
        ] {
            let number =
                value.map_or_else(|| "--".into(), |us| format!("{:.1}", us as f64 / 1000.0));
            canvas.text(
                [x - canvas.text_width(&number, 1.5), y],
                &number,
                1.5,
                theme.bright,
            );
        }
    }
    if snapshot.latencies.is_empty() {
        canvas.text([888.0, 223.0], "AWAITING TIMING EVENTS", 1.5, theme.dim);
    }

    let card = snapshot.card.as_ref().filter(|_| {
        snapshot.activity.is_empty() || !matches!(state, FaceState::Thinking | FaceState::Alert)
    });
    if let Some(card) = card {
        canvas.panel(
            Rect::new(871.0, 379.0, 351.0, 176.0),
            &truncate(&card.label, 28),
            1.7,
            theme,
        );
        let value = card.due_unix_ms.map_or_else(
            || card.value.clone(),
            |deadline| {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64;
                let seconds = deadline.saturating_sub(now).div_ceil(1000);
                format!("{:02}:{:02}", seconds / 60, seconds % 60)
            },
        );
        for (i, line) in wrap(&value, 19, 2).iter().enumerate() {
            canvas.text([888.0, 426.0 + 27.0 * i as f32], line, 2.6, theme.bright);
        }
        for (i, line) in wrap(&card.detail, 35, 2).iter().enumerate() {
            canvas.text([888.0, 506.0 + 17.0 * i as f32], line, 1.4, theme.dim);
        }
    } else {
        canvas.panel(
            Rect::new(871.0, 379.0, 351.0, 176.0),
            "ACTIVITY",
            1.7,
            theme,
        );
        let entries: Vec<_> = snapshot
            .activity
            .iter()
            .rev()
            .take(5)
            .rev()
            .map(|entry| truncate(entry, 33))
            .collect();
        let entries: Vec<_> = entries.iter().map(String::as_str).collect();
        canvas.log(Rect::new(885.0, 419.0, 321.0, 119.0), &entries, 1.45, theme);
    }
}

fn draw_controls(canvas: &mut Canvas, gallery: Gallery, theme: &Theme) {
    canvas.panel(
        Rect::new(871.0, 140.0, 351.0, 415.0),
        "CRT EFFECTS",
        1.7,
        theme,
    );
    let preset = ThemePreset::ALL[gallery.preset].name();
    canvas.text(
        [890.0, 185.0],
        &preset.to_ascii_uppercase(),
        1.6,
        theme.bright,
    );
    canvas.text([1066.0, 185.0], "[ ] PRESET", 1.4, theme.dim);
    for (index, &effect) in Effects::controls().iter().enumerate() {
        let y = 211.0 + index as f32 * 30.0;
        if index == gallery.effect {
            canvas.fill(Rect::new(883.0, y + 4.0, 3.0, 18.0), theme.bright);
        }
        canvas.slider(
            effect_rect(index),
            effect.label(),
            theme.effects.get(effect),
            1.45,
            theme,
        );
    }
    canvas.text([889.0, 527.0], "ARROWS ADJUST   R RESET", 1.4, theme.dim);
}

fn draw_terminal(canvas: &mut Canvas, frame: &Frame<'_>, theme: &Theme) {
    canvas.panel(
        Rect::new(58.0, 577.0, 1164.0, 164.0),
        "CONVERSATION",
        1.7,
        theme,
    );
    let room = truncate(frame.room.unwrap_or(&frame.snapshot.room), 24);
    canvas.text(
        [1204.0 - canvas.text_width(&room, 1.5), 591.0],
        &room,
        1.5,
        theme.dim,
    );
    canvas.line([74.0, 610.0], [1206.0, 610.0], 1.0, theme.bezel);
    let transcript = frame.snapshot.transcript.as_str();
    let response = frame.snapshot.response.as_str();
    let width = (1035.0 / canvas.cell_size(1.75)[0]) as usize;
    for (label, message, y, color) in [
        ("YOU", transcript, 623.0, theme.dim),
        ("HOME", response, 664.0, theme.phosphor),
    ] {
        if message.is_empty() {
            continue;
        }
        canvas.text([79.0, y], label, 1.6, color);
        for (line, value) in tail_lines(message, width).iter().enumerate() {
            canvas.text([156.0, y + line as f32 * 19.0], value, 1.75, theme.bright);
        }
    }
}

fn draw_gallery_widgets(canvas: &mut Canvas, frame: &Frame<'_>, theme: &Theme) {
    canvas.panel(
        Rect::new(58.0, 577.0, 277.0, 164.0),
        "FACE STATES 1-7",
        1.7,
        theme,
    );
    let entries = STATES.map(state_name);
    canvas.list(
        Rect::new(69.0, 619.0, 254.0, 114.0),
        &entries,
        STATES.iter().position(|&state| state == frame.state),
        1.45,
        theme,
    );
    canvas.panel(
        Rect::new(355.0, 577.0, 867.0, 164.0),
        "TERMINAL PREVIEW",
        1.7,
        theme,
    );
    canvas.log(
        Rect::new(372.0, 621.0, 802.0, 64.0),
        &[
            "Wake word detected",
            "Kitchen timer requested",
            "Kitchen timer 03:42 remaining",
        ],
        1.55,
        theme,
    );
    let keys = "W WAKE   H HANDOFF   ESC CLOSE";
    canvas.input(
        Rect::new(371.0, 701.0, 833.0, 28.0),
        ">",
        keys,
        keys.len(),
        ((frame.seconds * 2.0) as u32).is_multiple_of(2),
        1.4,
        theme,
    );
}

fn draw_boot(canvas: &mut Canvas, progress: f32, theme: &Theme) {
    canvas.fill(
        Rect::new(36.0, 34.0, 1208.0, 732.0),
        theme.background.alpha(0.85),
    );
    canvas.panel(
        Rect::new(379.0, 306.0, 522.0, 178.0),
        "DISPLAY STARTING",
        2.1,
        theme,
    );
    canvas.gauge(Rect::new(408.0, 375.0, 462.0, 35.0), progress, 26, theme);
    canvas.text([409.0, 435.0], "SPACE SKIP", 1.6, theme.dim);
}

fn truncate(input: &str, limit: usize) -> String {
    let mut chars = input.chars();
    let mut output: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() && limit >= 3 {
        for _ in 0..3 {
            output.pop();
        }
        output.push_str("...");
    }
    output
}

fn tail_lines(input: &str, width: usize) -> Vec<String> {
    let mut tail = input
        .char_indices()
        .rev()
        .nth(width * 2)
        .map_or(input, |(index, ch)| &input[index + ch.len_utf8()..]);
    let trimmed = tail.len() < input.len();
    if trimmed {
        tail = tail
            .find(char::is_whitespace)
            .map_or(tail, |index| tail[index..].trim_start());
    }
    let mut lines = wrap(tail, width, 3);
    if lines.len() > 2 {
        lines.remove(0);
    }
    if trimmed {
        if let Some(first) = lines.first_mut() {
            *first = truncate(&format!("... {first}"), width);
        }
    }
    lines
}

pub(crate) fn wrap(input: &str, width: usize, rows: usize) -> Vec<String> {
    let mut lines = Vec::<String>::new();
    let mut line = String::new();
    let mut length = 0;
    for word in input.split_whitespace() {
        let word = truncate(word, width);
        let word_len = word.chars().count();
        if length > 0 && length + word_len + 1 > width {
            lines.push(std::mem::take(&mut line));
            length = 0;
            if lines.len() == rows {
                let last = lines.last_mut().expect("line was just appended");
                *last = truncate(&format!("{last} ..."), width);
                return lines;
            }
        }
        if length > 0 {
            line.push(' ');
            length += 1;
        }
        line.push_str(&word);
        length += word_len;
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}
