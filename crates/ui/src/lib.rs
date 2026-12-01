//! Immediate-mode monochrome terminal primitives and a native CRT renderer.

mod canvas;
mod font;
mod render;
mod theme;
mod widgets;

pub use canvas::{Canvas, Rect};
pub use render::Renderer;
pub use theme::{
    Color, Effect, Effects, SoundTheme, TerminalFont, Theme, ThemeError, ThemeLoader, ThemePreset,
};
