//! Local routing, validated tools, and bounded specialist preparation.

mod router;
mod tools;

use futures_util::StreamExt;
use home_ai_llm::{Backend, CompletionEvent, CompletionRequest};
use router::ReadOnly;
use serde::Serialize;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{task::JoinSet, time::timeout};
use tokio_util::sync::CancellationToken;
use tools::{ToolRequest, MAX_TOOL_CALLS};

pub use router::{route, Route};
pub use tools::{Action, ToolOutcome};

const TOOL_SLOT: u32 = 1;
const STEPS_SLOT: u32 = 2;
const REVIEW_SLOT: u32 = 3;
const TASK_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_TRANSCRIPT_BYTES: usize = 2_048;
const MAX_LINE_BYTES: usize = 1_024;
const MAX_NOTE_BYTES: usize = 700;

#[derive(Clone, Debug)]
pub struct PromptFormat {
    pub prefix: String,
    pub suffix: String,
    pub stop: Vec<String>,
}

impl PromptFormat {
    fn request(&self, body: &str, slot: u32, max_tokens: u32) -> CompletionRequest {
        let body = body.replace("<|", "< |");
        CompletionRequest {
            prompt: format!("{}{}{}", self.prefix, body, self.suffix),
            max_tokens,
            cache_prompt: true,
            slot: Some(slot),
            stop: self.stop.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct SpecialistOutcome {
    pub role: &'static str,
    pub text: String,
    pub tools: Vec<ToolOutcome>,
    pub elapsed_us: u64,
    pub error: Option<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct PreparedTurn {
    pub tools: Vec<ToolOutcome>,
    pub specialists: Vec<SpecialistOutcome>,
}

impl PreparedTurn {
    /// Includes tool data and specialist notes in a bounded prompt attachment.
    /// Set scheduler results before rendering context for the answer model.
    pub fn context(&self) -> String {
        let mut lines = Vec::new();
        for tool in &self.tools {
            if tool.name == "tool_plan" {
                continue;
            }
            if let Some(result) = &tool.result {
                lines.push(format!("Tool {} returned {}", tool.name, result));
            } else if let Some(error) = &tool.error {
                lines.push(format!("Tool {} failed. {}", tool.name, error));
            }
        }
        for specialist in &self.specialists {
            if !specialist.text.trim().is_empty() {
                lines.push(format!(
                    "{} specialist notes. {}",
                    specialist.role,
                    specialist.text.trim()
                ));
            }
            for tool in &specialist.tools {
                if let Some(result) = &tool.result {
                    lines.push(format!(
                        "{} specialist tool {} returned {}",
                        specialist.role, tool.name, result
                    ));
                }
            }
        }
        lines.join("\n")
    }
}

#[derive(Clone)]
pub struct Harness {
    fast: Arc<dyn Backend>,
    format: PromptFormat,
    tool_slot: u32,
    specialist_slots: [u32; 2],
}

impl Harness {
    pub fn new(fast: Arc<dyn Backend>, format: PromptFormat) -> Self {
        Self {
            fast,
            format,
            tool_slot: TOOL_SLOT,
            specialist_slots: [STEPS_SLOT, REVIEW_SLOT],
        }
    }

    /// Select an isolated planner slot when evaluating another local model.
    pub fn with_tool_slot(mut self, slot: u32) -> Self {
        self.tool_slot = slot;
        self
    }

    pub fn set_prompt_prefix(&mut self, prefix: &str) {
        prefix.clone_into(&mut self.format.prefix);
    }

    /// Use the planner and specialist slots following the user's reply slot.
    pub fn with_slot_group(mut self, reply_slot: u32) -> Self {
        self.tool_slot = reply_slot + TOOL_SLOT;
        self.specialist_slots = [reply_slot + STEPS_SLOT, reply_slot + REVIEW_SLOT];
        self
    }

    /// Begin after queueing the audible holding phrase. Drop this future or
    /// cancel its token to release active model streams and pending tool work.
    /// The caller owns applying typed schedule actions after checking cancellation.
    pub async fn prepare(
        &self,
        route: Route,
        transcript: &str,
        cancel: &CancellationToken,
    ) -> PreparedTurn {
        if route == Route::Direct || cancel.is_cancelled() {
            return PreparedTurn::default();
        }
        let prep = async {
            let mut tools = tools::scheduled(transcript);
            let transcript = truncate(transcript, MAX_TRANSCRIPT_BYTES);
            let permissions = router::read_only(&transcript.to_ascii_lowercase());
            let plan = self.plan_tools(transcript, permissions);
            let (mut planned, specialists) = if route == Route::Deep {
                let (planned, steps, review) = tokio::join!(
                    plan,
                    self.specialist(transcript, Specialist::Steps),
                    self.specialist(transcript, Specialist::Review),
                );
                (planned, vec![steps, review])
            } else {
                (plan.await, Vec::new())
            };
            tools.append(&mut planned);
            PreparedTurn { tools, specialists }
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => PreparedTurn::default(),
            result = prep => result,
        }
    }

    async fn plan_tools(&self, transcript: &str, permissions: ReadOnly) -> Vec<ToolOutcome> {
        if !permissions.any() {
            return Vec::new();
        }
        let mut outcomes =
            match timeout(TASK_TIMEOUT, self.read_tool_calls(transcript, permissions)).await {
                Ok(outcomes) => outcomes,
                Err(_) => vec![ToolOutcome::failed(
                    "tool_plan",
                    "The local tool planner timed out.",
                )],
            };
        if permissions.local_time
            && !outcomes
                .iter()
                .any(|tool| tool.name == "local_time" && tool.result.is_some())
        {
            // This request is unambiguous and can still be served if JSON generation fails.
            outcomes.push(ToolOutcome::failed(
                "tool_plan",
                "The local planner omitted a requested clock call.",
            ));
            outcomes.push(ToolRequest::LocalTime {}.run());
        }
        if permissions.calculate && !outcomes.iter().any(|tool| tool.name == "calculate") {
            outcomes.push(ToolOutcome::failed(
                "calculate",
                "The local planner could not identify an arithmetic expression.",
            ));
        }
        if permissions.calculate {
            tools::verify_calculations(transcript, &mut outcomes);
        }
        outcomes
    }

    async fn read_tool_calls(&self, transcript: &str, permissions: ReadOnly) -> Vec<ToolOutcome> {
        let mut prompt = String::from(
            "Translate every requested operation into a tool call. Output exactly one compact JSON object per requested operation, one per line. Use the exact keys below. Do not echo the request or add any keys or prose. If there are several operations, output all the calls.\n",
        );
        if permissions.calculate {
            prompt.push_str("{\"tool\":\"calculate\",\"expression\":\"2 + 2\"}\nUse numeric digits and + - * / % parentheses. Translate spoken numbers and operators. Include one calculate object for each requested expression.\n");
        }
        if permissions.local_time {
            prompt.push_str("{\"tool\":\"local_time\"}\n");
        }
        prompt.push_str("Utterance as a JSON string\n");
        prompt.push_str(&serde_json::to_string(transcript).unwrap_or_default());
        let request = self.format.request(&prompt, self.tool_slot, 160);
        let mut stream = match self.fast.complete(request).await {
            Ok(stream) => stream,
            Err(error) => return vec![ToolOutcome::failed("tool_plan", error.to_string())],
        };
        let mut objects = Objects::default();
        let mut jobs = ToolJobs::new(permissions);
        while let Some(event) = stream.next().await {
            match event {
                Ok(CompletionEvent::Text(chunk)) => {
                    if let Err(error) = objects.push(&chunk, |object| jobs.accept(object)) {
                        jobs.errors.push(ToolOutcome::failed("tool_plan", error));
                        break;
                    }
                    if jobs.full() {
                        break;
                    }
                }
                Ok(CompletionEvent::Finished(_)) => {
                    if let Err(error) = objects.finish() {
                        jobs.errors.push(ToolOutcome::failed("tool_plan", error));
                    }
                    break;
                }
                Err(error) => {
                    jobs.errors
                        .push(ToolOutcome::failed("tool_plan", error.to_string()));
                    break;
                }
            }
        }
        drop(stream);
        jobs.finish().await
    }

    async fn specialist(&self, transcript: &str, specialist: Specialist) -> SpecialistOutcome {
        let started = Instant::now();
        let mut outcome = SpecialistOutcome {
            role: specialist.role(),
            text: String::new(),
            tools: Vec::new(),
            elapsed_us: 0,
            error: None,
        };
        match timeout(TASK_TIMEOUT, self.specialist_notes(transcript, specialist)).await {
            Ok(Ok((text, tools))) => {
                outcome.text = text;
                outcome.tools = tools;
            }
            Ok(Err(error)) => outcome.error = Some(error),
            Err(_) => outcome.error = Some("The specialist timed out.".into()),
        }
        outcome.elapsed_us = started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
        outcome
    }

    async fn specialist_notes(
        &self,
        transcript: &str,
        specialist: Specialist,
    ) -> Result<(String, Vec<ToolOutcome>), String> {
        let requested = router::read_only(&transcript.to_ascii_lowercase());
        let permissions = ReadOnly {
            calculate: requested.calculate && matches!(specialist, Specialist::Steps),
            local_time: requested.local_time && matches!(specialist, Specialist::Review),
        };
        let schema = if permissions.any() {
            specialist.schema()
        } else {
            "Write plain text notes."
        };
        let prompt = format!(
            "You are the {} specialist for a local voice assistant. {} Write at most 45 words of useful notes first. {}\nUser request\n{}\nYour advisory notes in plain text\n",
            specialist.role(), specialist.instruction(), schema, transcript
        );
        let request = self
            .format
            .request(&prompt, self.specialist_slots[specialist as usize], 100);
        let mut stream = self
            .fast
            .complete(request)
            .await
            .map_err(|error| error.to_string())?;
        let mut lines = Lines::default();
        let mut text = String::new();
        let mut jobs = ToolJobs::new(permissions);
        let mut read_line = |line: &str| {
            if line.starts_with('{') && line.contains("\"tool\"") {
                jobs.accept(line);
            } else {
                if !text.is_empty() && text.len() < MAX_NOTE_BYTES {
                    text.push(' ');
                }
                text.push_str(truncate(line, MAX_NOTE_BYTES.saturating_sub(text.len())));
            }
        };
        while let Some(event) = stream.next().await {
            match event.map_err(|error| error.to_string())? {
                CompletionEvent::Text(chunk) => lines.push(&chunk, &mut read_line)?,
                CompletionEvent::Finished(_) => {
                    lines.finish(&mut read_line);
                    break;
                }
            }
        }
        Ok((text, jobs.finish().await))
    }
}

#[derive(Clone, Copy)]
enum Specialist {
    Steps,
    Review,
}

impl Specialist {
    fn role(self) -> &'static str {
        match self {
            Self::Steps => "planning",
            Self::Review => "review",
        }
    }

    fn instruction(self) -> &'static str {
        match self {
            Self::Steps => "Identify the most actionable steps, priorities, and dependencies.",
            Self::Review => "Identify trade-offs, missing facts, and practical risks. Treat guesses as uncertain.",
        }
    }

    fn schema(self) -> &'static str {
        match self {
            Self::Steps => "If essential, add an arithmetic call after your notes on its own line, using {\"tool\":\"calculate\",\"expression\":\"2 + 2\"}.",
            Self::Review => "If essential, add a clock call after your notes on its own line, using {\"tool\":\"local_time\"}.",
        }
    }
}

struct ToolJobs {
    permissions: ReadOnly,
    pending: JoinSet<(usize, ToolOutcome)>,
    seen: Vec<ToolRequest>,
    errors: Vec<ToolOutcome>,
}

impl ToolJobs {
    fn new(permissions: ReadOnly) -> Self {
        Self {
            permissions,
            pending: JoinSet::new(),
            seen: Vec::new(),
            errors: Vec::new(),
        }
    }

    fn full(&self) -> bool {
        self.seen.len() + self.errors.len() >= MAX_TOOL_CALLS
    }

    fn accept(&mut self, line: &str) {
        if self.full() {
            return;
        }
        let call = match serde_json::from_str::<ToolRequest>(line) {
            Ok(call) => call,
            Err(_) => {
                let mut error =
                    ToolOutcome::failed("tool_plan", "The model emitted an invalid tool object.");
                error.arguments = serde_json::json!({"model_output": truncate(line, 512)});
                self.errors.push(error);
                return;
            }
        };
        if !call.allowed(self.permissions) {
            self.errors.push(ToolOutcome::failed(
                call.name(),
                "The tool is outside the current request's allowlist.",
            ));
            return;
        }
        if self.seen.contains(&call) {
            return;
        }
        let index = self.seen.len();
        self.seen.push(call.clone());
        self.pending.spawn(async move { (index, call.run()) });
    }

    async fn finish(mut self) -> Vec<ToolOutcome> {
        let mut completed = Vec::with_capacity(self.seen.len());
        while let Some(result) = self.pending.join_next().await {
            match result {
                Ok(outcome) => completed.push(outcome),
                Err(error) => self
                    .errors
                    .push(ToolOutcome::failed("tool_plan", error.to_string())),
            }
        }
        completed.sort_by_key(|(index, _)| *index);
        completed
            .into_iter()
            .map(|(_, outcome)| outcome)
            .chain(self.errors)
            .collect()
    }
}

#[derive(Default, PartialEq, Eq)]
enum ArrayPosition {
    #[default]
    Outside,
    FirstOrEnd,
    Value,
    CommaOrEnd,
}

/// Frame JSON objects independently of token, newline, or array boundaries.
/// Each emitted object still has to pass the typed tool schema and scope check.
#[derive(Default)]
struct Objects {
    pending: String,
    depth: usize,
    quoted: bool,
    escaped: bool,
    array: ArrayPosition,
}

impl Objects {
    fn push(&mut self, text: &str, mut object: impl FnMut(&str)) -> Result<(), &'static str> {
        for ch in text.chars() {
            if self.depth == 0 {
                if ch.is_whitespace() {
                    continue;
                }
                match (&self.array, ch) {
                    (ArrayPosition::Outside, '[') => self.array = ArrayPosition::FirstOrEnd,
                    (ArrayPosition::FirstOrEnd | ArrayPosition::CommaOrEnd, ']') => {
                        self.array = ArrayPosition::Outside
                    }
                    (ArrayPosition::CommaOrEnd, ',') => self.array = ArrayPosition::Value,
                    (
                        ArrayPosition::Outside | ArrayPosition::FirstOrEnd | ArrayPosition::Value,
                        '{',
                    ) => {
                        self.pending.push(ch);
                        self.depth = 1;
                    }
                    _ => {
                        return Err("The local planner output contains text outside a tool object.")
                    }
                }
                continue;
            }
            if self.pending.len() + ch.len_utf8() > MAX_LINE_BYTES {
                return Err("A planner tool object exceeded the byte limit.");
            }
            self.pending.push(ch);
            if self.quoted {
                if self.escaped {
                    self.escaped = false;
                } else if ch == '\\' {
                    self.escaped = true;
                } else if ch == '"' {
                    self.quoted = false;
                }
            } else {
                match ch {
                    '"' => self.quoted = true,
                    '{' => self.depth += 1,
                    '}' => self.depth -= 1,
                    _ => {}
                }
            }
            if self.depth == 0 {
                object(&self.pending);
                self.pending.clear();
                if self.array != ArrayPosition::Outside {
                    self.array = ArrayPosition::CommaOrEnd;
                }
            }
        }
        Ok(())
    }

    fn finish(&self) -> Result<(), &'static str> {
        if self.depth == 0 && self.array == ArrayPosition::Outside {
            Ok(())
        } else {
            Err("The local planner ended with an incomplete tool object or array.")
        }
    }
}

#[derive(Default)]
struct Lines {
    pending: String,
}

impl Lines {
    fn push(&mut self, text: &str, mut line: impl FnMut(&str)) -> Result<(), String> {
        for part in text.split_inclusive('\n') {
            if self.pending.len() + part.len() > MAX_LINE_BYTES {
                return Err("A planner output line exceeded the byte limit.".into());
            }
            self.pending.push_str(part);
            if part.ends_with('\n') {
                self.finish(&mut line);
            }
        }
        Ok(())
    }

    fn finish(&mut self, mut line: impl FnMut(&str)) {
        let value = self.pending.trim();
        if !value.is_empty() {
            line(value);
        }
        self.pending.clear();
    }
}

fn truncate(text: &str, byte_limit: usize) -> &str {
    &text[..text.floor_char_boundary(byte_limit.min(text.len()))]
}

#[cfg(test)]
mod tests {
    use super::*;
    use home_ai_llm::{CompletionFuture, CompletionStats};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::{Barrier, Notify};

    fn format() -> PromptFormat {
        PromptFormat {
            prefix: String::new(),
            suffix: String::new(),
            stop: Vec::new(),
        }
    }

    fn done(slot: u32) -> CompletionEvent {
        CompletionEvent::Finished(CompletionStats {
            generated_tokens: 1,
            prompt_tokens_processed: 1,
            prompt_tokens_cached: None,
            prompt_ms: 0.0,
            generation_ms: 0.0,
            generation_tokens_per_second: 0.0,
            slot: Some(slot),
            stop_reason: None,
            context_truncated: false,
        })
    }

    #[test]
    fn routes_spoken_control_and_complexity_without_obvious_false_triggers() {
        for (utterance, expected) in [
            ("HEY THERE", Route::Direct),
            ("How do I set a timer for ten seconds?", Route::Direct),
            ("What does the word compare mean?", Route::Direct),
            ("Calculate two plus two for me.", Route::Tools),
            ("Please set a five second timer for tea.", Route::Tools),
            (
                "Can you remind me in ten minutes to call back?",
                Route::Tools,
            ),
            (
                "What time is it and calculate forty two divided by seven?",
                Route::Tools,
            ),
            (
                "Compare insulating a shed with foam or mineral wool.",
                Route::Deep,
            ),
            (
                "Could you help me plan a weekend cleanup with limited time?",
                Route::Deep,
            ),
        ] {
            assert_eq!(route(utterance), expected, "{utterance}");
        }
    }

    #[tokio::test]
    async fn tool_objects_are_dispatched_as_they_arrive_and_are_strictly_validated() {
        let mut parser = Objects::default();
        let mut jobs = ToolJobs::new(ReadOnly {
            calculate: true,
            local_time: false,
        });
        parser
            .push("{\"tool\":\"calculate\",", |line| jobs.accept(line))
            .unwrap();
        assert!(jobs.pending.is_empty());
        parser
            .push("\"expression\":\"7*6\"}", |line| jobs.accept(line))
            .unwrap();
        assert_eq!(jobs.pending.len(), 1);
        let (index, outcome) = jobs.pending.join_next().await.unwrap().unwrap();
        assert_eq!(index, 0);
        assert_eq!(outcome.result, Some(serde_json::json!({"value": 42.0})));
        parser.push("{\"tool\":\"local_time\"}[{\"tool\":\"calculate\",\"expression\":\"1+1\",\"extra\":0},{\"tool\":\"timer\",\"seconds\":1}]", |line| jobs.accept(line)).unwrap();
        parser.finish().unwrap();
        let failures = jobs.finish().await;
        assert_eq!(failures.len(), 3);
        assert!(failures
            .iter()
            .all(|failure| failure.error.is_some() && failure.action.is_none()));
    }

    struct ParallelBackend {
        started: Arc<Barrier>,
    }

    impl Backend for ParallelBackend {
        fn complete(&self, request: CompletionRequest) -> CompletionFuture<'_> {
            Box::pin(async move {
                let slot = request.slot.unwrap();
                self.started.wait().await;
                let output = match slot {
                    TOOL_SLOT => "{\"tool\":\"calculate\",\"expression\":\"2 + 2\"}\n{\"tool\":\"local_time\"}",
                    STEPS_SLOT => "Create a timeline.\n{\"tool\":\"calculate\",\"expression\":\"8 / 2\"}",
                    REVIEW_SLOT => "Check the handoff.\n{\"tool\":\"calculate\",\"expression\":\"8 / 2\"}",
                    _ => panic!("unexpected slot {slot}"),
                };
                let stream = futures_util::stream::iter([
                    Ok(CompletionEvent::Text(output.into())),
                    Ok(done(slot)),
                ]);
                Ok(Box::pin(stream) as _)
            })
        }
    }

    #[tokio::test]
    async fn specialist_and_tool_inference_start_concurrently_with_separate_scopes() {
        let harness = Harness::new(
            Arc::new(ParallelBackend {
                started: Arc::new(Barrier::new(3)),
            }),
            format(),
        );
        let prepared = timeout(Duration::from_secs(2), harness.prepare(
            Route::Deep, "Plan the work step by step and calculate two plus two and tell me the current time", &CancellationToken::new(),
        )).await.expect("all three local slots must start concurrently");
        assert!(prepared
            .tools
            .iter()
            .any(|tool| tool.name == "calculate" && tool.result.is_some()));
        assert!(prepared
            .tools
            .iter()
            .any(|tool| tool.name == "local_time" && tool.result.is_some()));
        assert_eq!(prepared.specialists.len(), 2);
        assert_eq!(prepared.specialists[0].tools.len(), 1);
        assert!(prepared.specialists[0].tools[0].result.is_some());
        assert!(prepared.specialists[1].tools[0].error.is_some());
        assert!(prepared.context().contains("Create a timeline."));
        assert!(prepared.context().contains("Check the handoff."));
    }

    struct CancelBackend {
        active: AtomicUsize,
        opened: Notify,
    }

    struct ActiveRequest<'a>(&'a AtomicUsize);

    impl Drop for ActiveRequest<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::Relaxed);
        }
    }

    impl Backend for CancelBackend {
        fn complete(&self, _: CompletionRequest) -> CompletionFuture<'_> {
            Box::pin(async move {
                let _active = ActiveRequest(&self.active);
                self.active.fetch_add(1, Ordering::Relaxed);
                self.opened.notify_one();
                std::future::pending().await
            })
        }
    }

    #[tokio::test]
    async fn cancel_releases_active_models_and_does_not_return_schedule_actions() {
        let backend = Arc::new(CancelBackend {
            active: AtomicUsize::new(0),
            opened: Notify::new(),
        });
        let harness = Harness::new(backend.clone(), format());
        let cancel = CancellationToken::new();
        let work = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                harness
                    .prepare(
                        Route::Deep,
                        "Plan a recipe and set a timer for ten seconds",
                        &cancel,
                    )
                    .await
            }
        });
        timeout(Duration::from_secs(2), backend.opened.notified())
            .await
            .unwrap();
        assert!(backend.active.load(Ordering::Relaxed) > 0);
        cancel.cancel();
        let outcome = timeout(Duration::from_secs(2), work)
            .await
            .unwrap()
            .unwrap();
        assert!(outcome.tools.is_empty());
        assert!(outcome.specialists.is_empty());
        assert_eq!(backend.active.load(Ordering::Relaxed), 0);
    }
}
