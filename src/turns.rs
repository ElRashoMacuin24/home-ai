use crate::config::LlmConfig;
use anyhow::{anyhow, ensure, Context, Result};
use futures_util::StreamExt;
use home_ai_llm::{Backend, CompletionEvent, CompletionRequest, CompletionStats};
use home_proto::TurnId;
use home_telemetry::{InteractionLog, InteractionRecord, Stage, TurnStatus, TurnTrace};
use std::{io, time::Instant};
use tracing::Instrument;
use uuid::Uuid;

pub struct TurnInput<'a> {
    pub transcript: &'a str,
    pub max_tokens: u32,
    pub cache_prompt: bool,
    pub kind: &'a str,
}

pub struct Sample {
    pub ttft_ms: f64,
    pub stats: CompletionStats,
}

pub async fn run(
    backend: &dyn Backend,
    config: &LlmConfig,
    log: &mut InteractionLog,
    input: TurnInput<'_>,
    mut output: impl FnMut(&str) -> io::Result<()>,
) -> Result<Option<Sample>> {
    ensure!(!input.transcript.trim().is_empty(), "transcript is empty");
    let turn_id = TurnId::new(Uuid::new_v4().to_string())?;
    let trace = TurnTrace::new(turn_id.clone());
    let mut record = InteractionRecord::new(turn_id, input.transcript);
    let prompt = config.render_prompt(input.transcript);
    record.context = serde_json::json!({
        "kind": input.kind,
        "model": config.model_label,
        "prompt": prompt,
        "max_tokens": input.max_tokens,
        "cache_prompt": input.cache_prompt,
        "slot": 0,
        "stop": config.stop,
    });
    let request = CompletionRequest {
        prompt,
        max_tokens: input.max_tokens,
        cache_prompt: input.cache_prompt,
        slot: Some(0),
        stop: config.stop.clone(),
    };

    let started = Instant::now();
    trace.mark_at(Stage::LlmRequested, started);
    let result = tokio::select! {
        result = async {
            let mut first_token_at = None;
            let mut stream = backend.complete(request).await?;
            while let Some(event) = stream.next().await {
                match event? {
                    CompletionEvent::Text(text) if !text.is_empty() => {
                        first_token_at.get_or_insert_with(|| {
                            let at = Instant::now();
                            trace.mark_at(Stage::LlmFirstToken, at);
                            at
                        });
                        record.response.push_str(&text);
                        output(&text)?;
                    }
                    CompletionEvent::Text(_) => {}
                    CompletionEvent::Finished(stats) => {
                        trace.mark(Stage::LlmFinished);
                        let first_token_at = first_token_at.context("model returned no text")?;
                        return Ok(Sample {
                            ttft_ms: first_token_at.duration_since(started).as_secs_f64() * 1000.0,
                            stats,
                        });
                    }
                }
            }
            Err(anyhow!("model stream ended without final metrics"))
        }.instrument(trace.span(Stage::LlmRequested)) => Some(result),
        signal = tokio::signal::ctrl_c() => match signal {
            Ok(()) => None,
            Err(error) => Some(Err(error.into())),
        },
    };

    record.timings = trace.snapshot();
    match &result {
        Some(Ok(sample)) => {
            record.status = TurnStatus::Completed;
            record.context["generation"] = serde_json::json!({
                "generated_tokens": sample.stats.generated_tokens,
                "generation_ms": sample.stats.generation_ms,
                "generation_tokens_per_second": sample.stats.generation_tokens_per_second,
                "prompt_tokens_processed": sample.stats.prompt_tokens_processed,
                "prompt_tokens_cached": sample.stats.prompt_tokens_cached,
                "prompt_ms": sample.stats.prompt_ms,
                "stop_reason": sample.stats.stop_reason,
                "context_truncated": sample.stats.context_truncated,
            });
        }
        Some(Err(error)) => {
            record.status = TurnStatus::Failed;
            record.error = Some(format!("{error:#}"));
        }
        None => record.status = TurnStatus::Interrupted,
    }
    log.append(&record).context("append turn to local log")?;
    result.transpose()
}
