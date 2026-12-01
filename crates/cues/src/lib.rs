//! Precomputed, original sounds for a local terminal. PCM is mono f32 at the
//! output device rate. Cue selection does not allocate or call the system clock.

use serde::{Deserialize, Serialize};
use std::{f32::consts::TAU, str::FromStr};
use thiserror::Error;

const MINUTES_PER_DAY: u16 = 24 * 60;
const AUDIBLE_LEVEL: f32 = 0.001;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Palette {
    #[default]
    Amber,
    Green,
    Cyan,
}

impl FromStr for Palette {
    type Err = CueError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.trim().to_ascii_lowercase().as_str() {
            "amber" => Ok(Self::Amber),
            "green" => Ok(Self::Green),
            "cyan" => Ok(Self::Cyan),
            _ => Err(CueError::Palette(text.to_owned())),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QuietHours {
    #[serde(rename = "start", with = "clock_text")]
    pub start_minute: u16,
    #[serde(rename = "end", with = "clock_text")]
    pub end_minute: u16,
}

impl QuietHours {
    pub fn contains(self, minute: u16) -> bool {
        if self.start_minute < self.end_minute {
            (self.start_minute..self.end_minute).contains(&minute)
        } else {
            minute >= self.start_minute || minute < self.end_minute
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct CueConfig {
    pub palette: Palette,
    pub volume: f32,
    pub quiet_hours: Option<QuietHours>,
}

impl Default for CueConfig {
    fn default() -> Self {
        Self {
            palette: Palette::Amber,
            volume: 0.16,
            quiet_hours: Some(QuietHours {
                start_minute: 22 * 60,
                end_minute: 7 * 60,
            }),
        }
    }
}

#[derive(Debug, Error)]
pub enum CueError {
    #[error("cue sample rate {0} Hz is outside 8,000–384,000 Hz")]
    SampleRate(u32),
    #[error("cue volume must be finite and in the range 0–1")]
    Volume,
    #[error("quiet hours need two distinct times in a 24-hour day")]
    QuietHours,
    #[error("unknown sound palette {0:?}; use amber, green, or cyan")]
    Palette(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(usize)]
pub enum Cue {
    Wake,
    Alert,
    Handoff,
    Relay,
    Key,
    Seek,
    Teletype,
}

impl Cue {
    const ALL: [Self; 7] = [
        Self::Wake,
        Self::Alert,
        Self::Handoff,
        Self::Relay,
        Self::Key,
        Self::Seek,
        Self::Teletype,
    ];

    fn duration_ms(self) -> u32 {
        match self {
            Self::Wake => 31,
            Self::Alert => 104,
            Self::Handoff => 49,
            Self::Relay => 16,
            Self::Key => 12,
            Self::Seek => 46,
            Self::Teletype => 54,
        }
    }

    fn peak(self) -> f32 {
        match self {
            Self::Wake => 0.22,
            Self::Alert => 0.20,
            Self::Handoff => 0.15,
            Self::Relay | Self::Seek => 0.13,
            Self::Key | Self::Teletype => 0.10,
        }
    }
}

pub struct CueBank {
    config: CueConfig,
    pcm: [Box<[f32]>; Cue::ALL.len()],
    wake_ack_frame: Option<usize>,
}

impl CueBank {
    pub fn new(sample_rate_hz: u32, config: &CueConfig) -> Result<Self, CueError> {
        if !(8_000..=384_000).contains(&sample_rate_hz) {
            return Err(CueError::SampleRate(sample_rate_hz));
        }
        if !(0.0..=1.0).contains(&config.volume) {
            return Err(CueError::Volume);
        }
        if config.quiet_hours.is_some_and(|hours| {
            hours.start_minute >= MINUTES_PER_DAY
                || hours.end_minute >= MINUTES_PER_DAY
                || hours.start_minute == hours.end_minute
        }) {
            return Err(CueError::QuietHours);
        }

        let pcm = std::array::from_fn(|index| synthesize(Cue::ALL[index], sample_rate_hz, *config));
        let wake_ack_frame = pcm[Cue::Wake as usize]
            .iter()
            .position(|sample| sample.abs() >= AUDIBLE_LEVEL);
        Ok(Self {
            config: *config,
            pcm,
            wake_ack_frame,
        })
    }

    /// Return a borrowed cue only if playback can start now. `speech_busy`
    /// includes speech queued to the renderer. A configured quiet period
    /// suppresses cues when the local time is unavailable.
    pub fn samples(
        &self,
        cue: Cue,
        local_minute: Option<u16>,
        speech_busy: bool,
    ) -> Option<&[f32]> {
        if speech_busy || self.config.volume == 0.0 {
            return None;
        }
        if let Some(hours) = self.config.quiet_hours {
            let minute = local_minute.filter(|&minute| minute < MINUTES_PER_DAY)?;
            if hours.contains(minute) {
                return None;
            }
        }
        Some(&self.pcm[cue as usize])
    }

    /// Frame offset of the first wake sample at or above −60 dBFS.
    pub fn wake_ack_frame(&self) -> Option<usize> {
        self.wake_ack_frame
    }

    pub fn first_audible_frame(&self, cue: Cue, threshold: f32) -> Option<usize> {
        if !threshold.is_finite() || threshold <= 0.0 {
            return None;
        }
        self.pcm[cue as usize]
            .iter()
            .position(|sample| sample.abs() >= threshold)
    }
}

/// Use from a voice worker or a periodic clock task. The audio callback only
/// needs the selected PCM slice.
pub fn local_minute() -> Option<u16> {
    let clock = time::OffsetDateTime::now_local().ok()?;
    Some(u16::from(clock.hour()) * 60 + u16::from(clock.minute()))
}

fn synthesize(cue: Cue, sample_rate: u32, config: CueConfig) -> Box<[f32]> {
    if config.volume == 0.0 {
        return Box::new([]);
    }
    let count = (sample_rate * cue.duration_ms()).div_ceil(1000) as usize;
    let rate = sample_rate as f32;
    let duration = (count - 1) as f32 / rate;
    let (pitch, grain): (f32, f32) = match config.palette {
        Palette::Amber => (1.0, 1.0),
        Palette::Green => (0.82, 1.24),
        Palette::Cyan => (1.19, 0.72),
    };
    let mut noise_state = 0x137a_51d3_u32 ^ (cue as u32 * 0x3d29) ^ (config.palette as u32 * 19);
    let noise_filter = 1.0 - (-TAU * 1_600.0 / rate).exp();
    let mut filtered_noise = 0.0;
    let mut signal = Vec::with_capacity(count);
    for frame in 0..count {
        let t = frame as f32 / rate;
        noise_state ^= noise_state << 13;
        noise_state ^= noise_state >> 17;
        noise_state ^= noise_state << 5;
        let noise = ((noise_state >> 8) as f32 / 8_388_608.0) - 1.0;
        filtered_noise += noise_filter * (noise - filtered_noise);
        let pulse =
            |offset, len, from: f32, to: f32| chirp(t - offset, len, from * pitch, to * pitch);
        let click = |offset, len| grain * filtered_noise * decay(t - offset, len);
        let mixed = match cue {
            Cue::Wake => {
                0.62 * click(0.0, 0.008)
                    + 0.82 * pulse(0.001, 0.017, 1_060.0, 800.0)
                    + 0.42 * pulse(0.015, 0.015, 750.0, 640.0)
            }
            Cue::Alert => {
                0.20 * click(0.0, 0.013)
                    + 0.74 * pulse(0.002, 0.039, 690.0, 870.0)
                    + 0.57 * pulse(0.053, 0.050, 880.0, 730.0)
            }
            Cue::Handoff => {
                0.72 * click(0.0, 0.044)
                    + 0.36 * pulse(0.005, 0.031, 1_450.0, 530.0)
                    + 0.25 * click(0.027, 0.021)
            }
            Cue::Relay => 0.88 * click(0.0, 0.015) + 0.23 * pulse(0.0, 0.013, 510.0, 320.0),
            Cue::Key => 0.63 * click(0.0, 0.009) + 0.41 * pulse(0.0, 0.011, 1_280.0, 720.0),
            Cue::Seek => {
                0.67 * click(0.0, 0.017)
                    + 0.51 * pulse(0.002, 0.031, 310.0, 660.0)
                    + 0.34 * click(0.024, 0.021)
            }
            Cue::Teletype => {
                0.76 * click(0.0, 0.009)
                    + 0.64 * click(0.012, 0.010)
                    + 0.76 * click(0.030, 0.010)
                    + 0.56 * click(0.043, 0.010)
                    + 0.28 * pulse(0.043, 0.010, 1_010.0, 680.0)
            }
        };
        let edge = smooth(t / 0.000_8) * smooth((duration - t) / 0.001_6);
        signal.push(mixed * edge);
    }
    let peak = signal.iter().map(|sample| sample.abs()).fold(0.0, f32::max);
    if peak > 0.0 {
        let gain = config.volume * cue.peak() / peak;
        for sample in &mut signal {
            *sample *= gain;
        }
    }
    signal[0] = 0.0;
    signal[count - 1] = 0.0;
    signal.into_boxed_slice()
}

fn smooth(value: f32) -> f32 {
    let t = value.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn decay(t: f32, duration: f32) -> f32 {
    if !(0.0..duration).contains(&t) {
        return 0.0;
    }
    let remainder = 1.0 - t / duration;
    smooth(t / 0.000_65) * remainder * remainder
}

fn chirp(t: f32, duration: f32, from: f32, to: f32) -> f32 {
    if !(0.0..duration).contains(&t) {
        return 0.0;
    }
    let phase = TAU * (from * t + 0.5 * (to - from) * t * t / duration);
    phase.sin() * decay(t, duration)
}

mod clock_text {
    use serde::{de::Error, Deserialize, Deserializer, Serializer};

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u16, D::Error> {
        let text = String::deserialize(deserializer)?;
        let parsed = text.split_once(':').and_then(|(hour, minute)| {
            if hour.len() != 2
                || minute.len() != 2
                || !text
                    .bytes()
                    .all(|byte| byte == b':' || byte.is_ascii_digit())
            {
                return None;
            }
            let hour: u16 = hour.parse().ok()?;
            let minute: u16 = minute.parse().ok()?;
            (hour < 24 && minute < 60).then_some(hour * 60 + minute)
        });
        parsed.ok_or_else(|| D::Error::custom("use a local time in 24-hour HH:MM format"))
    }

    pub fn serialize<S: Serializer>(minute: &u16, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&format_args!("{:02}:{:02}", minute / 60, minute % 60))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_mutes_at_night_and_during_speech() {
        let bank = CueBank::new(48_000, &CueConfig::default()).unwrap();
        for minute in [0, 6 * 60 + 59, 22 * 60, 23 * 60 + 59] {
            assert!(bank.samples(Cue::Wake, Some(minute), false).is_none());
        }
        for minute in [7 * 60, 12 * 60, 22 * 60 - 1] {
            assert!(bank.samples(Cue::Wake, Some(minute), false).is_some());
            assert!(bank.samples(Cue::Alert, Some(minute), true).is_none());
        }
        assert!(bank.samples(Cue::Wake, None, false).is_none());
        assert!(bank
            .samples(Cue::Wake, Some(MINUTES_PER_DAY), false)
            .is_none());
    }

    #[test]
    fn configurable_policy_round_trips_and_can_mute_all_day() {
        let value =
            r#"{"palette":"cyan","volume":0.2,"quiet_hours":{"start":"13:30","end":"15:00"}}"#;
        let config: CueConfig = serde_json::from_str(value).unwrap();
        assert_eq!(config.palette, Palette::Cyan);
        let encoded = serde_json::to_value(config).unwrap();
        assert_eq!(encoded["quiet_hours"]["start"], "13:30");
        let bank = CueBank::new(48_000, &config).unwrap();
        assert!(bank.samples(Cue::Key, Some(13 * 60 + 30), false).is_none());
        assert!(bank.samples(Cue::Key, Some(15 * 60), false).is_some());
        let no_hours = CueConfig {
            quiet_hours: None,
            ..config
        };
        assert!(CueBank::new(48_000, &no_hours)
            .unwrap()
            .samples(Cue::Wake, None, false)
            .is_some());
        let muted = CueConfig {
            volume: 0.0,
            ..no_hours
        };
        assert!(CueBank::new(48_000, &muted)
            .unwrap()
            .samples(Cue::Wake, None, false)
            .is_none());
    }

    #[test]
    fn wake_leads_in_under_two_ms_at_device_rates() {
        for rate in [8_000, 16_000, 44_100, 48_000, 96_000] {
            for palette in [Palette::Amber, Palette::Green, Palette::Cyan] {
                let bank = CueBank::new(
                    rate,
                    &CueConfig {
                        palette,
                        ..CueConfig::default()
                    },
                )
                .unwrap();
                let offset = bank.wake_ack_frame().unwrap();
                assert!(
                    offset * 1000 < rate as usize * 2,
                    "{palette:?} at {rate} Hz"
                );
                assert_eq!(
                    bank.first_audible_frame(Cue::Wake, AUDIBLE_LEVEL),
                    Some(offset)
                );
            }
        }
    }

    #[test]
    fn samples_are_bounded_and_click_free_at_endpoints() {
        let config = CueConfig {
            volume: 1.0,
            quiet_hours: None,
            ..CueConfig::default()
        };
        let bank = CueBank::new(48_000, &config).unwrap();
        let repeated = CueBank::new(48_000, &config).unwrap();
        for cue in Cue::ALL {
            let samples = bank.samples(cue, None, false).unwrap();
            assert_eq!(samples, repeated.samples(cue, None, false).unwrap());
            assert_eq!(samples.len(), (cue.duration_ms() * 48) as usize);
            assert_eq!(samples.first(), Some(&0.0));
            assert_eq!(samples.last(), Some(&0.0));
            assert!(samples
                .iter()
                .all(|sample| sample.is_finite() && sample.abs() <= cue.peak() + 0.0001));
        }
    }

    #[test]
    fn invalid_configuration_fails_before_allocating() {
        assert!(matches!(
            CueBank::new(0, &CueConfig::default()),
            Err(CueError::SampleRate(0))
        ));
        let config = CueConfig {
            volume: f32::NAN,
            ..CueConfig::default()
        };
        assert!(matches!(
            CueBank::new(48_000, &config),
            Err(CueError::Volume)
        ));
        let config = CueConfig {
            quiet_hours: Some(QuietHours {
                start_minute: 0,
                end_minute: 0,
            }),
            ..CueConfig::default()
        };
        assert!(matches!(
            CueBank::new(48_000, &config),
            Err(CueError::QuietHours)
        ));
        assert!(serde_json::from_str::<CueConfig>(
            r#"{"quiet_hours":{"start":"24:00","end":"07:00"}}"#
        )
        .is_err());
    }
}
