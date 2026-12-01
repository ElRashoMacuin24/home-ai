//! Per-turn timing and replayable local interaction records.

mod interaction;
mod latency;

pub use interaction::{InteractionLog, InteractionRecord, LogError, Replay, ToolCall, TurnStatus};
pub use latency::{
    LatencyHistogram, LatencyHud, LatencySummary, Metric, Stage, Timings, TurnTrace,
};
