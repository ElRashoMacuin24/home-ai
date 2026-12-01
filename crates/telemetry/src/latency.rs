use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use home_proto::TurnId;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[repr(usize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    WakeDetected,
    WakeAcknowledged,
    SpeechStarted,
    SpeechAcknowledged,
    SttFirstPartial,
    SpeechEnded,
    TurnCommitted,
    TranscriptFinal,
    LlmRequested,
    LlmFirstToken,
    LlmFinished,
    TtsRequested,
    TtsFirstChunk,
    PlaybackStarted,
    BargeIn,
    PlaybackSilenced,
    PlaybackHeld,
    BargeInConfirmed,
    SemanticRequested,
    SemanticDecision,
    SpeculationStarted,
    SpeculationAccepted,
    SpeculationCancelled,
    RouteSelected,
    MemoryRequested,
    MemoryReady,
    ToolsStarted,
    ToolsReady,
}

const STAGE_COUNT: usize = Stage::ToolsReady as usize + 1;

impl Stage {
    pub const ALL: [Self; STAGE_COUNT] = [
        Self::WakeDetected,
        Self::WakeAcknowledged,
        Self::SpeechStarted,
        Self::SpeechAcknowledged,
        Self::SttFirstPartial,
        Self::SpeechEnded,
        Self::TurnCommitted,
        Self::TranscriptFinal,
        Self::LlmRequested,
        Self::LlmFirstToken,
        Self::LlmFinished,
        Self::TtsRequested,
        Self::TtsFirstChunk,
        Self::PlaybackStarted,
        Self::BargeIn,
        Self::PlaybackSilenced,
        Self::PlaybackHeld,
        Self::BargeInConfirmed,
        Self::SemanticRequested,
        Self::SemanticDecision,
        Self::SpeculationStarted,
        Self::SpeculationAccepted,
        Self::SpeculationCancelled,
        Self::RouteSelected,
        Self::MemoryRequested,
        Self::MemoryReady,
        Self::ToolsStarted,
        Self::ToolsReady,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WakeDetected => "wake_detected",
            Self::WakeAcknowledged => "wake_acknowledged",
            Self::SpeechStarted => "speech_started",
            Self::SpeechAcknowledged => "speech_acknowledged",
            Self::SttFirstPartial => "stt_first_partial",
            Self::SpeechEnded => "speech_ended",
            Self::TurnCommitted => "turn_committed",
            Self::TranscriptFinal => "transcript_final",
            Self::LlmRequested => "llm_requested",
            Self::LlmFirstToken => "llm_first_token",
            Self::LlmFinished => "llm_finished",
            Self::TtsRequested => "tts_requested",
            Self::TtsFirstChunk => "tts_first_chunk",
            Self::PlaybackStarted => "playback_started",
            Self::BargeIn => "barge_in",
            Self::PlaybackSilenced => "playback_silenced",
            Self::PlaybackHeld => "playback_held",
            Self::BargeInConfirmed => "barge_in_confirmed",
            Self::SemanticRequested => "semantic_requested",
            Self::SemanticDecision => "semantic_decision",
            Self::SpeculationStarted => "speculation_started",
            Self::SpeculationAccepted => "speculation_accepted",
            Self::SpeculationCancelled => "speculation_cancelled",
            Self::RouteSelected => "route_selected",
            Self::MemoryRequested => "memory_requested",
            Self::MemoryReady => "memory_ready",
            Self::ToolsStarted => "tools_started",
            Self::ToolsReady => "tools_ready",
        }
    }
}

/// A single monotonic clock for capture, inference, and playback milestones.
/// Share the trace between workers to correlate their stage timings.
pub struct TurnTrace {
    turn_id: TurnId,
    origin: Instant,
    marks: [AtomicU64; STAGE_COUNT],
}

impl TurnTrace {
    pub fn new(turn_id: TurnId) -> Self {
        Self::with_origin(turn_id, Instant::now())
    }

    pub fn with_origin(turn_id: TurnId, origin: Instant) -> Self {
        Self {
            turn_id,
            origin,
            marks: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    /// Records the first reported instant for the stage. Safe to call from a
    /// callback. Tracing subscribers are invoked only when a worker creates a span.
    pub fn mark(&self, stage: Stage) -> bool {
        self.mark_at(stage, Instant::now())
    }

    /// Returns `false` for a duplicate mark or a timestamp before the origin.
    pub fn mark_at(&self, stage: Stage, instant: Instant) -> bool {
        let Some(duration) = instant.checked_duration_since(self.origin) else {
            return false;
        };
        let Ok(micros) = u64::try_from(duration.as_micros()) else {
            return false;
        };
        let Some(encoded) = micros.checked_add(1) else {
            return false;
        };
        self.marks[stage as usize]
            .compare_exchange(0, encoded, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }

    /// Create a correlated span on the worker or attach it to a future using
    /// `tracing::Instrument`.
    pub fn span(&self, stage: Stage) -> tracing::Span {
        tracing::info_span!("turn.stage", turn_id = %self.turn_id, stage = stage.as_str())
    }

    pub fn snapshot(&self) -> Timings {
        let offsets_us = Stage::ALL
            .into_iter()
            .filter_map(|stage| {
                let encoded = self.marks[stage as usize].load(Ordering::Relaxed);
                Some((stage, encoded.checked_sub(1)?))
            })
            .collect();
        Timings { offsets_us }
    }
}

/// Monotonic offsets in microseconds relative to one turn's origin.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timings {
    pub offsets_us: BTreeMap<Stage, u64>,
}

impl Timings {
    /// Returns `None` when either mark is missing or the marks are out of order.
    /// A final transcript available before turn commitment adds zero delay.
    pub fn latency_us(&self, metric: Metric) -> Option<u64> {
        let (from, to) = metric.stages();
        let start = self.offsets_us.get(&from).copied()?;
        let end = self.offsets_us.get(&to).copied()?;
        match metric {
            Metric::FinalTranscriptDelay => Some(end.saturating_sub(start)),
            _ => end.checked_sub(start),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Metric {
    WakeToAcknowledgement,
    SpeechToAcknowledgement,
    SttFirstPartial,
    EndOfTurn,
    FinalTranscriptDelay,
    LlmTtft,
    LlmGeneration,
    TtsFirstChunk,
    PlaybackStartDelay,
    Ttfa,
    BargeInToSilence,
    SemanticInference,
    MemoryLookup,
    ToolPreparation,
}

impl Metric {
    pub const ALL: [Self; 14] = [
        Self::WakeToAcknowledgement,
        Self::SpeechToAcknowledgement,
        Self::SttFirstPartial,
        Self::EndOfTurn,
        Self::FinalTranscriptDelay,
        Self::LlmTtft,
        Self::LlmGeneration,
        Self::TtsFirstChunk,
        Self::PlaybackStartDelay,
        Self::Ttfa,
        Self::BargeInToSilence,
        Self::SemanticInference,
        Self::MemoryLookup,
        Self::ToolPreparation,
    ];

    fn stages(self) -> (Stage, Stage) {
        match self {
            Self::WakeToAcknowledgement => (Stage::WakeDetected, Stage::WakeAcknowledged),
            Self::SpeechToAcknowledgement => (Stage::SpeechStarted, Stage::SpeechAcknowledged),
            Self::SttFirstPartial => (Stage::SpeechStarted, Stage::SttFirstPartial),
            Self::EndOfTurn => (Stage::SpeechEnded, Stage::TurnCommitted),
            Self::FinalTranscriptDelay => (Stage::TurnCommitted, Stage::TranscriptFinal),
            Self::LlmTtft => (Stage::LlmRequested, Stage::LlmFirstToken),
            Self::LlmGeneration => (Stage::LlmFirstToken, Stage::LlmFinished),
            Self::TtsFirstChunk => (Stage::TtsRequested, Stage::TtsFirstChunk),
            Self::PlaybackStartDelay => (Stage::TtsFirstChunk, Stage::PlaybackStarted),
            Self::Ttfa => (Stage::SpeechEnded, Stage::PlaybackStarted),
            Self::BargeInToSilence => (Stage::BargeIn, Stage::PlaybackSilenced),
            Self::SemanticInference => (Stage::SemanticRequested, Stage::SemanticDecision),
            Self::MemoryLookup => (Stage::MemoryRequested, Stage::MemoryReady),
            Self::ToolPreparation => (Stage::ToolsStarted, Stage::ToolsReady),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatencySummary {
    pub samples: usize,
    /// Most recent measured sample among the turns in the window.
    pub last_us: u64,
    pub p50_us: u64,
    pub p95_us: u64,
}

const HUD_WINDOW: usize = 100;
const HISTOGRAM_BOUNDS_US: [u64; 13] = [
    1_000, 5_000, 10_000, 25_000, 50_000, 100_000, 200_000, 300_000, 500_000, 700_000, 1_000_000,
    2_000_000, 5_000_000,
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LatencyHistogram {
    pub samples: usize,
    pub upper_bounds_us: [u64; HISTOGRAM_BOUNDS_US.len()],
    /// Counts per interval with inclusive upper bounds. The final bucket is overflow.
    pub counts: [usize; HISTOGRAM_BOUNDS_US.len() + 1],
}

/// Per-stage nearest-rank percentiles across the last 100 recorded turns.
pub struct LatencyHud {
    turns: VecDeque<Timings>,
}

impl Default for LatencyHud {
    fn default() -> Self {
        Self {
            turns: VecDeque::with_capacity(HUD_WINDOW),
        }
    }
}

impl LatencyHud {
    pub fn record(&mut self, timings: Timings) {
        if self.turns.len() == HUD_WINDOW {
            self.turns.pop_front();
        }
        self.turns.push_back(timings);
    }

    pub fn latest(&self) -> Option<&Timings> {
        self.turns.back()
    }

    pub fn summary(&self, metric: Metric) -> Option<LatencySummary> {
        let mut window = [0; HUD_WINDOW];
        let mut samples = 0;
        for value in self.samples(metric) {
            window[samples] = value;
            samples += 1;
        }
        let values = &mut window[..samples];
        let last_us = *values.last()?;
        values.sort_unstable();
        Some(LatencySummary {
            samples,
            last_us,
            p50_us: values[(samples * 50).div_ceil(100) - 1],
            p95_us: values[(samples * 95).div_ceil(100) - 1],
        })
    }

    pub fn histogram(&self, metric: Metric) -> Option<LatencyHistogram> {
        let mut counts = [0; HISTOGRAM_BOUNDS_US.len() + 1];
        let mut samples = 0;
        for value in self.samples(metric) {
            let bucket = HISTOGRAM_BOUNDS_US.partition_point(|upper| *upper < value);
            counts[bucket] += 1;
            samples += 1;
        }
        (samples > 0).then_some(LatencyHistogram {
            samples,
            upper_bounds_us: HISTOGRAM_BOUNDS_US,
            counts,
        })
    }

    fn samples(&self, metric: Metric) -> impl Iterator<Item = u64> + '_ {
        self.turns
            .iter()
            .filter_map(move |turn| turn.latency_us(metric))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn milestones_use_first_timestamp_and_missing_measurements_stay_missing() {
        let origin = Instant::now();
        let trace = TurnTrace::with_origin(TurnId::new("test-turn").unwrap(), origin);
        assert!(trace.mark_at(Stage::SpeechEnded, origin));
        assert!(trace.mark_at(Stage::PlaybackStarted, origin + Duration::from_millis(150)));
        assert!(!trace.mark_at(Stage::PlaybackStarted, origin + Duration::from_millis(300)));
        assert!(trace.mark_at(Stage::TranscriptFinal, origin + Duration::from_millis(75)));
        assert!(trace.mark_at(Stage::TurnCommitted, origin + Duration::from_millis(90)));

        let timing = trace.snapshot();
        assert_eq!(timing.latency_us(Metric::Ttfa), Some(150_000));
        assert_eq!(timing.latency_us(Metric::EndOfTurn), Some(90_000));
        assert_eq!(timing.latency_us(Metric::FinalTranscriptDelay), Some(0));
        assert_eq!(timing.latency_us(Metric::LlmTtft), None);
    }

    #[test]
    fn hud_percentiles_use_only_last_hundred_turns_and_actual_samples() {
        let mut hud = LatencyHud::default();
        hud.record(Timings {
            offsets_us: BTreeMap::from([(Stage::SpeechEnded, 0), (Stage::PlaybackStarted, 10_000)]),
        });
        for playback in 1..=99 {
            hud.record(Timings {
                offsets_us: BTreeMap::from([
                    (Stage::SpeechEnded, 0),
                    (Stage::PlaybackStarted, playback),
                ]),
            });
        }
        hud.record(Timings::default());
        assert_eq!(
            hud.summary(Metric::Ttfa),
            Some(LatencySummary {
                samples: 99,
                last_us: 99,
                p50_us: 50,
                p95_us: 95,
            })
        );
        assert_eq!(hud.latest().unwrap().latency_us(Metric::Ttfa), None);
    }

    #[test]
    fn histogram_counts_boundaries_once_and_keeps_overflow() {
        let mut hud = LatencyHud::default();
        assert!(hud.histogram(Metric::Ttfa).is_none());
        for playback in [0, 700_000, 700_001, 5_000_001] {
            hud.record(Timings {
                offsets_us: BTreeMap::from([
                    (Stage::SpeechEnded, 0),
                    (Stage::PlaybackStarted, playback),
                ]),
            });
        }
        let histogram = hud.histogram(Metric::Ttfa).unwrap();
        assert_eq!(histogram.samples, 4);
        assert_eq!(histogram.counts.iter().sum::<usize>(), 4);
        assert_eq!(histogram.counts[0], 1);
        assert_eq!(histogram.counts[9], 1);
        assert_eq!(histogram.counts[10], 1);
        assert_eq!(histogram.counts[13], 1);
    }
}
