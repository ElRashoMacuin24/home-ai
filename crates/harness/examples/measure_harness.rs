use futures_util::StreamExt;
use home_ai_llm::{Backend, CompletionEvent, CompletionRequest, LlamaCppBackend};
use home_harness::{route, Action, Harness, PreparedTurn, PromptFormat, Route};
use serde::Serialize;
use std::{error::Error, hint::black_box, sync::Arc, time::Instant};
use tokio_util::sync::CancellationToken;

const ROUTE_FIXTURES: &[(&str, Route)] = &[
    ("Hello there", Route::Direct),
    ("Good morning how are you", Route::Direct),
    ("Tell me a short joke about a cat", Route::Direct),
    ("How do I set a timer on my oven", Route::Direct),
    ("What does compare mean", Route::Direct),
    ("Is planning a hobby", Route::Direct),
    ("What is the capital of France", Route::Direct),
    ("Why do onions make us cry", Route::Direct),
    ("Describe three ways to save water at home", Route::Direct),
    ("Set a twenty-five-second timer for tea", Route::Tools),
    ("Remind me in two minutes to check the stove", Route::Tools),
    ("What time is it and calculate nine plus six", Route::Tools),
    ("Calculate two plus two for me", Route::Tools),
    ("Can you tell me the time", Route::Tools),
    ("What is five times seven", Route::Tools),
    ("What day is it", Route::Tools),
    ("Start the timer for thirty seconds", Route::Tools),
    (
        "Compare repair and replacement for a leaking water heater",
        Route::Deep,
    ),
    (
        "Explain the pros and cons of a tankless water heater",
        Route::Deep,
    ),
    (
        "Help me plan a small garden using only containers",
        Route::Deep,
    ),
    (
        "Can you troubleshoot an intermittent network connection",
        Route::Deep,
    ),
    (
        "Analyze whether we can paint two rooms this weekend",
        Route::Deep,
    ),
    ("Break this down step by step for a beginner", Route::Deep),
    (
        "Which option would be easier to maintain over the next year",
        Route::Deep,
    ),
];

#[derive(Serialize)]
struct Probe {
    transcript: &'static str,
    route: Route,
    elapsed_ms: f64,
    exact: bool,
    prepared: PreparedTurn,
}

#[derive(Serialize)]
struct GenerationProbe {
    ttft_ms: f64,
    decode_tokens_per_second: f64,
    generated_tokens: u64,
    cached_prompt_tokens: Option<u64>,
}

enum Expectation {
    Calculate(&'static [f64]),
    Clock,
    CalculateAndClock(f64),
    Timer,
    Reminder,
    DivisionByZero,
}

impl Expectation {
    fn matches(&self, result: &PreparedTurn) -> bool {
        let mut values = result
            .tools
            .iter()
            .filter(|tool| tool.name == "calculate")
            .filter_map(|tool| tool.result.as_ref()?.get("value")?.as_f64())
            .collect::<Vec<_>>();
        values.sort_by(f64::total_cmp);
        let clock = result
            .tools
            .iter()
            .any(|tool| tool.name == "local_time" && tool.result.is_some());
        let clean = result.tools.iter().all(|tool| tool.error.is_none());
        match self {
            Self::Calculate(expected) => clean && values == *expected,
            Self::Clock => clean && clock,
            Self::CalculateAndClock(expected) => clean && clock && values == [*expected],
            Self::Timer => {
                clean
                    && result.tools.iter().any(|tool| {
                        tool.action
                            == Some(Action::Timer {
                                seconds: 25,
                                label: "tea".into(),
                            })
                    })
            }
            Self::Reminder => {
                clean
                    && result.tools.iter().any(|tool| {
                        tool.action
                            == Some(Action::Reminder {
                                seconds: 60,
                                message: "check the soup".into(),
                            })
                    })
            }
            Self::DivisionByZero => {
                result.tools.len() == 1
                    && result.tools[0].error.as_deref() == Some("Division by zero.")
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let endpoint = args
        .next()
        .unwrap_or_else(|| "http://127.0.0.1:8080".into());
    let slot = args
        .next()
        .map(|arg| arg.parse::<u32>())
        .transpose()?
        .unwrap_or(1);
    let include_specialists = args.next().as_deref() == Some("specialists");
    let client = Arc::new(LlamaCppBackend::new(&endpoint)?);
    client.health().await?;
    let format = PromptFormat {
        prefix: "<|im_start|>system\nYou are a precise local voice assistant.<|im_end|>\n<|im_start|>user\n".into(),
        suffix: "<|im_end|>\n<|im_start|>assistant\n<think>\n\n</think>\n\n".into(),
        stop: vec!["<|im_end|>".into()],
    };
    let harness = Harness::new(client.clone(), format.clone()).with_tool_slot(slot);

    let route_correct = ROUTE_FIXTURES
        .iter()
        .filter(|(input, expected)| route(input) == *expected)
        .count();
    let mut route_samples = Vec::new();
    for &(input, _) in ROUTE_FIXTURES.iter().cycle().take(24_000) {
        let start = Instant::now();
        black_box(route(black_box(input)));
        route_samples.push(start.elapsed().as_nanos());
    }
    route_samples.sort_unstable();

    let cases = [
        ("Calculate two plus two", Expectation::Calculate(&[4.0])),
        (
            "Calculate twelve times six",
            Expectation::Calculate(&[72.0]),
        ),
        (
            "Calculate one hundred divided by eight",
            Expectation::Calculate(&[12.5]),
        ),
        ("What time is it", Expectation::Clock),
        (
            "Calculate three plus seven and what time is it",
            Expectation::CalculateAndClock(10.0),
        ),
        (
            "Calculate seven times eight and calculate nine plus one",
            Expectation::Calculate(&[10.0, 56.0]),
        ),
        ("Calculate one divided by zero", Expectation::DivisionByZero),
        ("Set a twenty-five-second timer for tea", Expectation::Timer),
        (
            "Remind me in a minute to check the soup",
            Expectation::Reminder,
        ),
    ];
    let cancel = CancellationToken::new();
    let mut probes = Vec::new();
    for (transcript, expected) in cases {
        let route = route(transcript);
        let start = Instant::now();
        let prepared = harness.prepare(route, transcript, &cancel).await;
        probes.push(Probe {
            transcript,
            route,
            elapsed_ms: start.elapsed().as_secs_f64() * 1_000.0,
            exact: expected.matches(&prepared),
            prepared,
        });
    }
    let specialists = if include_specialists {
        let transcript =
            "Compare two ways to prepare a garden for a freeze when I only have an hour tonight.";
        let start = Instant::now();
        let prepared = harness.prepare(Route::Deep, transcript, &cancel).await;
        Some(Probe {
            transcript,
            route: Route::Deep,
            elapsed_ms: start.elapsed().as_secs_f64() * 1_000.0,
            exact: prepared.specialists.len() == 2
                && prepared
                    .specialists
                    .iter()
                    .all(|item| !item.text.is_empty() && item.error.is_none()),
            prepared,
        })
    } else {
        None
    };
    let exact = probes.iter().filter(|probe| probe.exact).count();
    let model_exact = probes.iter().take(7).filter(|probe| probe.exact).count();
    let scenarios = [
        "Compare drip irrigation and hand watering in a small garden. Give trade-offs in about 80 words.",
        "Plan a 90 minute cleanup for two people with only basic equipment. Explain the order of steps.",
        "Explain how to troubleshoot intermittent Wi-Fi upstairs using practical tests in about 80 words.",
    ];
    for prompt in scenarios {
        generation_probe(client.as_ref(), &format, prompt, slot).await?;
    }
    let mut generation = Vec::new();
    for prompt in scenarios.into_iter().cycle().take(12) {
        generation.push(generation_probe(client.as_ref(), &format, prompt, slot).await?);
    }
    let mut ttft = generation.iter().map(|row| row.ttft_ms).collect::<Vec<_>>();
    ttft.sort_by(f64::total_cmp);
    let mut rates = generation
        .iter()
        .map(|row| row.decode_tokens_per_second)
        .collect::<Vec<_>>();
    rates.sort_by(f64::total_cmp);
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "endpoint": endpoint,
            "router_correct": route_correct,
            "router_cases": ROUTE_FIXTURES.len(),
            "router_p50_ns": route_samples[route_samples.len() / 2 - 1],
            "router_p95_ns": route_samples[(route_samples.len() * 95).div_ceil(100) - 1],
            "model_tool_exact": model_exact,
            "model_tool_cases": 7,
            "tool_and_action_exact": exact,
            "tool_and_action_cases": probes.len(),
            "probes": probes,
            "specialists": specialists,
            "generation_ttft_p50_ms": ttft[ttft.len() / 2 - 1],
            "generation_ttft_p95_ms": ttft[(ttft.len() * 95).div_ceil(100) - 1],
            "generation_decode_p50_tokens_per_second": rates[rates.len() / 2 - 1],
            "generation": generation,
        }))?
    );
    Ok(())
}

async fn generation_probe(
    client: &dyn Backend,
    format: &PromptFormat,
    input: &str,
    slot: u32,
) -> Result<GenerationProbe, Box<dyn Error>> {
    let request = CompletionRequest {
        prompt: format!("{}{}{}", format.prefix, input, format.suffix),
        max_tokens: 128,
        cache_prompt: true,
        slot: Some(slot),
        stop: format.stop.clone(),
    };
    let started = Instant::now();
    let mut stream = client.complete(request).await?;
    let mut first_token_ms = None;
    while let Some(event) = stream.next().await {
        match event? {
            CompletionEvent::Text(text) if !text.trim().is_empty() => {
                first_token_ms.get_or_insert_with(|| started.elapsed().as_secs_f64() * 1_000.0);
            }
            CompletionEvent::Finished(stats) => {
                return Ok(GenerationProbe {
                    ttft_ms: first_token_ms.ok_or("the model returned no text")?,
                    decode_tokens_per_second: stats.generation_tokens_per_second,
                    generated_tokens: stats.generated_tokens,
                    cached_prompt_tokens: stats.prompt_tokens_cached,
                })
            }
            CompletionEvent::Text(_) => {}
        }
    }
    Err("the generation stream ended before reporting timings".into())
}
