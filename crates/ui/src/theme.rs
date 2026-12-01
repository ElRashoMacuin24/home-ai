use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Color(pub [f32; 4]);

impl Color {
    /// Linear color components for GPU rendering.
    pub const fn rgb(r: f32, g: f32, b: f32) -> Self {
        Self([r, g, b, 1.0])
    }

    pub fn hex(rgb: u32) -> Self {
        let [_, r, g, b] = rgb.to_be_bytes();
        let linear = |channel: u8| {
            let srgb = f32::from(channel) / 255.0;
            if srgb <= 0.04045 {
                srgb / 12.92
            } else {
                ((srgb + 0.055) / 1.055).powf(2.4)
            }
        };
        Self::rgb(linear(r), linear(g), linear(b))
    }

    pub fn alpha(mut self, opacity: f32) -> Self {
        self.0[3] = unit(opacity);
        self
    }

    pub fn scale(mut self, amount: f32) -> Self {
        for value in &mut self.0[..3] {
            *value = unit(*value * amount);
        }
        self
    }

    pub fn mix(self, other: Self, amount: f32) -> Self {
        let amount = unit(amount);
        Self(std::array::from_fn(|i| {
            self.0[i] + (other.0[i] - self.0[i]) * amount
        }))
    }

    pub(crate) fn clear(self) -> wgpu::Color {
        let [r, g, b, _] = self.0.map(f64::from);
        wgpu::Color { r, g, b, a: 1.0 }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalFont {
    #[default]
    Grid,
    Wide,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    Scanlines,
    Glow,
    Bloom,
    Curvature,
    Vignette,
    Flicker,
    Persistence,
    Grain,
    Fringing,
    Roll,
}

impl Effect {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Scanlines => "SCANLINES",
            Self::Glow => "GLOW",
            Self::Bloom => "BLOOM",
            Self::Curvature => "CURVATURE",
            Self::Vignette => "VIGNETTE",
            Self::Flicker => "FLICKER",
            Self::Persistence => "PERSISTENCE",
            Self::Grain => "NOISE",
            Self::Fringing => "FRINGING",
            Self::Roll => "SIGNAL ROLL",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Effects {
    pub scanlines: f32,
    pub glow: f32,
    pub bloom: f32,
    pub curvature: f32,
    pub vignette: f32,
    pub flicker: f32,
    pub persistence: f32,
    pub grain: f32,
    pub fringing: f32,
    pub roll: f32,
}

impl Default for Effects {
    fn default() -> Self {
        Self {
            scanlines: 0.54,
            glow: 0.42,
            bloom: 0.26,
            curvature: 0.07,
            vignette: 0.30,
            flicker: 0.12,
            persistence: 0.37,
            grain: 0.20,
            fringing: 0.12,
            roll: 0.12,
        }
    }
}

impl Effects {
    pub const fn clean() -> Self {
        Self {
            scanlines: 0.0,
            glow: 0.0,
            bloom: 0.0,
            curvature: 0.0,
            vignette: 0.0,
            flicker: 0.0,
            persistence: 0.0,
            grain: 0.0,
            fringing: 0.0,
            roll: 0.0,
        }
    }

    pub const fn controls() -> &'static [Effect] {
        use Effect::*;
        &[
            Scanlines,
            Glow,
            Bloom,
            Curvature,
            Vignette,
            Flicker,
            Persistence,
            Grain,
            Fringing,
            Roll,
        ]
    }

    pub fn get(&self, effect: Effect) -> f32 {
        match effect {
            Effect::Scanlines => self.scanlines,
            Effect::Glow => self.glow,
            Effect::Bloom => self.bloom,
            Effect::Curvature => self.curvature,
            Effect::Vignette => self.vignette,
            Effect::Flicker => self.flicker,
            Effect::Persistence => self.persistence,
            Effect::Grain => self.grain,
            Effect::Fringing => self.fringing,
            Effect::Roll => self.roll,
        }
    }

    pub fn set(&mut self, effect: Effect, value: f32) {
        let field = match effect {
            Effect::Scanlines => &mut self.scanlines,
            Effect::Glow => &mut self.glow,
            Effect::Bloom => &mut self.bloom,
            Effect::Curvature => &mut self.curvature,
            Effect::Vignette => &mut self.vignette,
            Effect::Flicker => &mut self.flicker,
            Effect::Persistence => &mut self.persistence,
            Effect::Grain => &mut self.grain,
            Effect::Fringing => &mut self.fringing,
            Effect::Roll => &mut self.roll,
        };
        *field = unit(value);
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SoundTheme {
    pub palette: String,
    pub gain: f32,
}

impl Default for SoundTheme {
    fn default() -> Self {
        Self {
            palette: "amber".into(),
            gain: 0.12,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Theme {
    pub name: String,
    pub background: Color,
    pub panel: Color,
    pub phosphor: Color,
    pub bright: Color,
    pub dim: Color,
    pub bezel: Color,
    pub alert: Color,
    pub effects: Effects,
    pub font: TerminalFont,
    pub sound: SoundTheme,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemePreset {
    #[default]
    Amber,
    Green,
    Cyan,
    Clean,
    LowPower,
}

impl ThemePreset {
    pub const ALL: [Self; 5] = [
        Self::Amber,
        Self::Green,
        Self::Cyan,
        Self::Clean,
        Self::LowPower,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Amber => "Amber",
            Self::Green => "Green",
            Self::Cyan => "Cyan",
            Self::Clean => "Clean",
            Self::LowPower => "Low power",
        }
    }
}

impl Default for Theme {
    fn default() -> Self {
        Self::preset(ThemePreset::Amber)
    }
}

impl Theme {
    pub fn preset(preset: ThemePreset) -> Self {
        let (background, panel, phosphor, bright, dim, bezel, palette) = match preset {
            ThemePreset::Green => (
                0x080e0a, 0x0d1810, 0x98e5a5, 0xe1ffe3, 0x5b9b6f, 0x273b2c, "green",
            ),
            ThemePreset::Cyan => (
                0x080e10, 0x0d171b, 0x99dfe9, 0xe6fdff, 0x619ca4, 0x263a40, "cyan",
            ),
            _ => (
                0x171918, 0x232623, 0xeeb26d, 0xf1e4c8, 0xb6a78f, 0x474743, "amber",
            ),
        };
        let effects = match preset {
            ThemePreset::Clean => Effects::clean(),
            ThemePreset::LowPower => Effects {
                scanlines: 0.33,
                vignette: 0.15,
                ..Effects::clean()
            },
            _ => Effects {
                scanlines: 0.17,
                glow: 0.14,
                vignette: 0.10,
                persistence: 0.10,
                ..Effects::clean()
            },
        };
        Self {
            name: preset.name().into(),
            background: Color::hex(background),
            panel: Color::hex(panel),
            phosphor: Color::hex(phosphor),
            bright: Color::hex(bright),
            dim: Color::hex(dim),
            bezel: Color::hex(bezel),
            alert: Color::hex(0xff6958),
            effects,
            font: TerminalFont::Grid,
            sound: SoundTheme {
                palette: palette.into(),
                gain: if matches!(preset, ThemePreset::Clean | ThemePreset::LowPower) {
                    0.08
                } else {
                    0.12
                },
            },
        }
    }

    /// Reduce optical effects while retaining the selected phosphor palette.
    pub fn for_alert(mut self) -> Self {
        self.effects = Effects {
            scanlines: self.effects.scanlines * 0.25,
            ..Effects::clean()
        };
        self
    }

    pub fn load(path: &Path) -> Result<Self, ThemeError> {
        const MAX_THEME_BYTES: u64 = 32 * 1024;
        let mut data = Vec::new();
        fs::File::open(path)?
            .take(MAX_THEME_BYTES + 1)
            .read_to_end(&mut data)?;
        if data.len() as u64 > MAX_THEME_BYTES {
            return Err(ThemeError::TooLarge);
        }
        let theme: Theme = serde_json::from_slice(&data)?;
        theme.validate()?;
        Ok(theme)
    }

    fn validate(&self) -> Result<(), ThemeError> {
        let color_channels = [
            self.background,
            self.panel,
            self.phosphor,
            self.bright,
            self.dim,
            self.bezel,
            self.alert,
        ]
        .into_iter()
        .flat_map(|color| color.0);
        let strengths = Effects::controls()
            .iter()
            .map(|effect| self.effects.get(*effect));
        if !color_channels
            .chain(strengths)
            .chain([self.sound.gain])
            .all(|value| (0.0..=1.0).contains(&value))
        {
            return Err(ThemeError::Range);
        }
        if self.name.trim().is_empty()
            || self.name.len() > 48
            || self.sound.palette.trim().is_empty()
            || self.sound.palette.len() > 48
        {
            return Err(ThemeError::Name);
        }
        Ok(())
    }
}

#[derive(Debug, Error)]
pub enum ThemeError {
    #[error("could not read theme: {0}")]
    Io(#[from] io::Error),
    #[error("could not parse theme: {0}")]
    Json(#[from] serde_json::Error),
    #[error("theme must be at most 32 KiB")]
    TooLarge,
    #[error("theme color, sound gain, and effect values must be in 0–1")]
    Range,
    #[error("theme and sound palette names must contain 1–48 bytes")]
    Name,
}

/// Keeps the most recent valid theme if the file is edited mid-write or removed.
pub struct ThemeLoader {
    path: PathBuf,
    theme: Theme,
    checked_at: Option<Instant>,
    stamp: Option<(SystemTime, u64)>,
    unavailable: bool,
}

impl ThemeLoader {
    pub fn new(path: PathBuf, fallback: Theme) -> Self {
        Self {
            path,
            theme: fallback,
            checked_at: None,
            stamp: None,
            unavailable: false,
        }
    }

    pub fn theme(&self) -> &Theme {
        &self.theme
    }

    pub fn poll(&mut self, now: Instant) -> Result<bool, ThemeError> {
        if self
            .checked_at
            .is_some_and(|then| now.saturating_duration_since(then) < Duration::from_millis(500))
        {
            return Ok(false);
        }
        self.checked_at = Some(now);
        let metadata = match fs::metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(_) if self.unavailable => return Ok(false),
            Err(error) => {
                self.unavailable = true;
                self.stamp = None;
                return Err(error.into());
            }
        };
        self.unavailable = false;
        let stamp = (metadata.modified()?, metadata.len());
        if self.stamp == Some(stamp) {
            return Ok(false);
        }
        self.stamp = Some(stamp);
        self.theme = Theme::load(&self.path)?;
        Ok(true)
    }
}

pub(crate) fn unit(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}
