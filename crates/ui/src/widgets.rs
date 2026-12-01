use crate::{theme::unit, Canvas, Rect, Theme};

impl Canvas {
    pub fn panel(&mut self, rect: Rect, label: &str, scale: f32, theme: &Theme) {
        self.rounded_rect(rect, 4.0, theme.bezel);
        self.rounded_rect(rect.inset(1.0), 3.0, theme.panel);
        let heading = Rect::new(rect.x + 15.0, rect.y + 14.0, rect.w - 30.0, rect.h - 14.0);
        self.text_clipped(heading, label, scale, theme.phosphor);
    }

    pub fn gauge(&mut self, rect: Rect, value: f32, segments: usize, theme: &Theme) {
        self.fill(rect, theme.background);
        self.frame(rect, 1.0, theme.bezel);
        let track = rect.inset(4.0);
        let segments = segments.min((track.w / 3.0) as usize).clamp(1, 128);
        let stride = track.w / segments as f32;
        let active = unit(value) * segments as f32;
        for index in 0..segments {
            let amount = unit(active - index as f32);
            let slot = Rect::new(
                track.x + index as f32 * stride,
                track.y,
                stride - 2.0,
                track.h,
            );
            self.fill(slot, theme.bezel.mix(theme.phosphor, amount));
        }
    }

    pub fn scope(&mut self, rect: Rect, samples: &[f32], theme: &Theme) {
        self.fill(rect, theme.background);
        self.frame(rect, 1.0, theme.bezel);
        let plot = rect.inset(5.0);
        let grid = theme.bezel.scale(0.62);
        for index in 1..12 {
            let x = plot.x + plot.w * index as f32 / 12.0;
            self.line([x, plot.y], [x, plot.bottom()], 1.0, grid);
        }
        let center = plot.center()[1];
        self.line([plot.x, center], [plot.right(), center], 1.0, theme.bezel);
        if samples.len() < 2 || plot.w < 1.0 {
            return;
        }
        let length = samples.len().min(512).min(plot.w.ceil() as usize + 1);
        let point = |index: usize| {
            let sample = samples[index * (samples.len() - 1) / (length - 1)];
            let amplitude = if sample.is_finite() {
                sample.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            let x = plot.x + plot.w * index as f32 / (length - 1) as f32;
            [x, center - amplitude * plot.h * 0.48]
        };
        let mut previous = point(0);
        for index in 1..length {
            let current = point(index);
            self.line(previous, current, 1.45, theme.phosphor);
            previous = current;
        }
    }

    pub fn list(
        &mut self,
        rect: Rect,
        entries: &[&str],
        selected: Option<usize>,
        scale: f32,
        theme: &Theme,
    ) {
        let body = rect.inset(3.0);
        let row_height = self.cell_size(scale)[1] + 7.0;
        let rows = (body.h / row_height) as usize;
        let first = selected.map_or(0, |index| {
            index
                .min(entries.len().saturating_sub(1))
                .saturating_sub(rows.saturating_sub(1))
        });
        for (index, entry) in entries.iter().enumerate().skip(first).take(rows) {
            let row = Rect::new(
                body.x,
                body.y + (index - first) as f32 * row_height,
                body.w,
                row_height,
            );
            let highlighted = Some(index) == selected;
            if highlighted {
                self.fill(row, theme.bezel);
                self.fill(Rect::new(row.x, row.y, 2.0, row.h), theme.phosphor);
            }
            let ink = if highlighted { theme.bright } else { theme.dim };
            self.text_clipped(
                Rect::new(row.x + 9.0, row.y + 3.0, row.w - 17.0, row.h - 3.0),
                entry,
                scale,
                ink,
            );
        }
    }

    pub fn log(&mut self, rect: Rect, entries: &[&str], scale: f32, theme: &Theme) {
        let line_height = self.cell_size(scale)[1] + 8.0;
        let rows = (rect.h / line_height) as usize;
        let offset = entries.len().saturating_sub(rows);
        for (index, entry) in entries[offset..].iter().enumerate() {
            let y = rect.y + index as f32 * line_height;
            self.fill(Rect::new(rect.x + 4.0, y + 6.0, 3.0, 3.0), theme.dim);
            let row = Rect::new(rect.x + 14.0, y, rect.w - 14.0, line_height);
            self.text_clipped(row, entry, scale, theme.phosphor);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn input(
        &mut self,
        rect: Rect,
        prompt: &str,
        value: &str,
        caret: usize,
        blink: bool,
        scale: f32,
        theme: &Theme,
    ) {
        self.fill(rect, theme.background);
        self.frame(rect, 1.0, theme.bezel);
        let [cell_width, cell_height] = self.cell_size(scale);
        if cell_width <= 0.0 || cell_height > rect.h {
            return;
        }
        let y = rect.y + (rect.h - cell_height) * 0.5;
        self.text_clipped(
            Rect::new(rect.x + 8.0, y, rect.w - 16.0, cell_height),
            prompt,
            scale,
            theme.dim,
        );
        let x = rect.x + 8.0 + self.text_width(prompt, scale) + cell_width;
        let text = Rect::new(x, y, rect.right() - 8.0 - x, cell_height);
        self.text_clipped(text, value, scale, theme.phosphor);
        let caret = caret.min(value.chars().count());
        let caret_width: usize = value
            .chars()
            .take(caret)
            .map(|ch| if ch == '\t' { 4 } else { 1 })
            .sum();
        let cursor = Rect::new(
            x + caret_width as f32 * cell_width,
            y,
            cell_width,
            cell_height,
        );
        if blink && cursor.right() <= text.right() {
            self.fill(cursor, theme.bright);
            if let Some(character) = value.chars().nth(caret) {
                let mut bytes = [0; 4];
                self.text_clipped(
                    cursor,
                    character.encode_utf8(&mut bytes),
                    scale,
                    theme.background,
                );
            }
        }
    }

    pub fn slider_track(rect: Rect) -> Rect {
        let x = rect.x + rect.w * 0.48;
        Rect::new(
            x,
            rect.y + rect.h * 0.5 - 4.0,
            (rect.right() - x - 42.0).max(0.0),
            8.0,
        )
    }

    pub fn slider(&mut self, rect: Rect, label: &str, value: f32, scale: f32, theme: &Theme) {
        let value = unit(value);
        let track = Self::slider_track(rect);
        let cell_height = self.cell_size(scale)[1];
        let text_y = rect.y + (rect.h - cell_height) * 0.5;
        self.text_clipped(
            Rect::new(rect.x, text_y, track.x - rect.x - 8.0, cell_height),
            label,
            scale,
            theme.dim,
        );
        self.fill(track, theme.background);
        self.frame(track, 1.0, theme.bezel);
        let filled = track.inset(1.0);
        self.fill(
            Rect::new(filled.x, filled.y, filled.w * value, filled.h),
            theme.phosphor,
        );
        let percentage = format!("{:>3}%", (value * 100.0).round() as u32);
        self.text(
            [rect.right() - self.text_width(&percentage, scale), text_y],
            &percentage,
            scale,
            theme.bright,
        );
    }
}
