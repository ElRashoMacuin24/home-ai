use std::f32::consts::FRAC_PI_2;

use bytemuck::{Pod, Zeroable};

use crate::{font, theme::unit, Color, TerminalFont};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
    pub fn right(self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(self) -> f32 {
        self.y + self.h
    }
    pub fn center(self) -> [f32; 2] {
        [self.x + self.w * 0.5, self.y + self.h * 0.5]
    }
    pub fn inset(self, margin: f32) -> Self {
        Self::new(
            self.x + margin,
            self.y + margin,
            (self.w - 2.0 * margin).max(0.0),
            (self.h - 2.0 * margin).max(0.0),
        )
    }
    pub fn contains(self, [x, y]: [f32; 2]) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct Vertex {
    pub position: [f32; 2],
    pub uv: [f32; 2],
    pub color: [f32; 4],
}

/// Reusable, immediate-mode geometry and glyphs in a fixed logical coordinate space.
pub struct Canvas {
    pub(crate) extent: [u32; 2],
    pub(crate) vertices: Vec<Vertex>,
    pub(crate) signal_loss: f32,
    font: TerminalFont,
}

const SOLID_UV: [f32; 2] = [-1.0, -1.0];

impl Canvas {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            extent: [width.max(1), height.max(1)],
            vertices: Vec::with_capacity(8192),
            font: TerminalFont::Grid,
            signal_loss: 0.0,
        }
    }

    pub fn reset(&mut self, width: u32, height: u32) {
        self.extent = [width.max(1), height.max(1)];
        self.vertices.clear();
        self.signal_loss = 0.0;
    }

    pub fn extent(&self) -> [u32; 2] {
        self.extent
    }
    pub fn vertex_count(&self) -> usize {
        self.vertices.len()
    }
    pub fn set_font(&mut self, font: TerminalFont) {
        self.font = font;
    }
    pub fn set_signal_loss(&mut self, amount: f32) {
        self.signal_loss = unit(amount);
    }

    pub fn fill(&mut self, rect: Rect, color: Color) {
        if rect.w <= 0.0 || rect.h <= 0.0 {
            return;
        }
        self.quad(
            [
                [rect.x, rect.y],
                [rect.right(), rect.y],
                [rect.right(), rect.bottom()],
                [rect.x, rect.bottom()],
            ],
            [SOLID_UV; 4],
            color,
        );
    }

    pub fn frame(&mut self, rect: Rect, thickness: f32, color: Color) {
        let t = thickness.max(0.0).min(rect.w * 0.5).min(rect.h * 0.5);
        self.fill(Rect::new(rect.x, rect.y, rect.w, t), color);
        self.fill(Rect::new(rect.x, rect.bottom() - t, rect.w, t), color);
        self.fill(Rect::new(rect.x, rect.y + t, t, rect.h - 2.0 * t), color);
        self.fill(
            Rect::new(rect.right() - t, rect.y + t, t, rect.h - 2.0 * t),
            color,
        );
    }

    pub fn line(&mut self, from: [f32; 2], to: [f32; 2], thickness: f32, color: Color) {
        let delta = [to[0] - from[0], to[1] - from[1]];
        let length_squared = delta[0] * delta[0] + delta[1] * delta[1];
        if length_squared <= f32::EPSILON || thickness <= 0.0 {
            return;
        }
        let factor = thickness * 0.5 / length_squared.sqrt();
        let normal = [-delta[1] * factor, delta[0] * factor];
        self.quad(
            [
                [from[0] + normal[0], from[1] + normal[1]],
                [to[0] + normal[0], to[1] + normal[1]],
                [to[0] - normal[0], to[1] - normal[1]],
                [from[0] - normal[0], from[1] - normal[1]],
            ],
            [SOLID_UV; 4],
            color,
        );
    }

    pub fn polyline(&mut self, points: &[[f32; 2]], thickness: f32, color: Color) {
        for segment in points.windows(2) {
            self.line(segment[0], segment[1], thickness, color);
        }
    }

    /// Fill a convex polygon. The points follow the perimeter in order.
    pub fn polygon(&mut self, points: &[[f32; 2]], color: Color) {
        let Some((first, rest)) = points.split_first() else {
            return;
        };
        for pair in rest.windows(2) {
            for position in [*first, pair[0], pair[1]] {
                self.vertices.push(Vertex {
                    position,
                    uv: SOLID_UV,
                    color: color.0,
                });
            }
        }
    }

    pub fn rounded_rect(&mut self, rect: Rect, radius: f32, color: Color) {
        let radius = radius.max(0.0).min(rect.w * 0.5).min(rect.h * 0.5);
        if radius <= 0.0 {
            self.fill(rect, color);
            return;
        }
        const ARC_POINTS: usize = 7;
        let centers = [
            [rect.x + radius, rect.y + radius],
            [rect.right() - radius, rect.y + radius],
            [rect.right() - radius, rect.bottom() - radius],
            [rect.x + radius, rect.bottom() - radius],
        ];
        let points: [[f32; 2]; ARC_POINTS * 4] = std::array::from_fn(|i| {
            let center = centers[i / ARC_POINTS];
            let angle = FRAC_PI_2
                * (2.0
                    + (i / ARC_POINTS) as f32
                    + (i % ARC_POINTS) as f32 / (ARC_POINTS - 1) as f32);
            let (sin, cos) = angle.sin_cos();
            [center[0] + cos * radius, center[1] + sin * radius]
        });
        self.polygon(&points, color);
    }

    pub fn cell_size(&self, scale: f32) -> [f32; 2] {
        let stretch = match self.font {
            TerminalFont::Grid => 1.0,
            TerminalFont::Wide => 1.25,
        };
        [
            font::CELL_WIDTH as f32 * stretch * scale,
            font::CELL_HEIGHT as f32 * scale,
        ]
    }

    pub fn text_width(&self, text: &str, scale: f32) -> f32 {
        let columns = text
            .lines()
            .map(|line| {
                line.chars()
                    .map(|ch| if ch == '\t' { 4 } else { 1 })
                    .sum::<usize>()
            })
            .max()
            .unwrap_or(0);
        columns as f32 * self.cell_size(scale)[0]
    }

    pub fn text(&mut self, origin: [f32; 2], text: &str, scale: f32, color: Color) {
        self.draw_text(origin, text, scale, color, None);
    }

    /// Draw as many whole characters as fit in the supplied rectangle.
    pub fn text_clipped(&mut self, rect: Rect, text: &str, scale: f32, color: Color) {
        self.draw_text([rect.x, rect.y], text, scale, color, Some(rect));
    }

    fn draw_text(
        &mut self,
        origin: [f32; 2],
        text: &str,
        scale: f32,
        color: Color,
        clip: Option<Rect>,
    ) {
        if !scale.is_finite() || scale <= 0.0 {
            return;
        }
        let [width, height] = self.cell_size(scale);
        let [mut x, mut y] = origin;
        for character in text.chars() {
            if clip.is_some_and(|rect| y + height > rect.bottom() + 0.01) {
                break;
            }
            match character {
                '\n' => {
                    x = origin[0];
                    y += height;
                }
                '\t' => {
                    x += width * 4.0;
                }
                '\r' => {}
                ' ' => {
                    x += width;
                }
                character => {
                    if clip.is_none_or(|rect| x + width <= rect.right() + 0.01) {
                        let [[u0, v0], [u1, v1]] = font::uv(character);
                        self.quad(
                            [
                                [x, y],
                                [x + width, y],
                                [x + width, y + height],
                                [x, y + height],
                            ],
                            [[u0, v0], [u1, v0], [u1, v1], [u0, v1]],
                            color,
                        );
                    }
                    x += width;
                }
            }
        }
    }

    fn quad(&mut self, points: [[f32; 2]; 4], uvs: [[f32; 2]; 4], color: Color) {
        self.vertices.extend([0, 1, 2, 0, 2, 3].map(|i| Vertex {
            position: points[i],
            uv: uvs[i],
            color: color.0,
        }));
    }
}
