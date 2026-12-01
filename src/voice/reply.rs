use super::chunks::SpeechChunks;
use super::playback::Playback;
use super::{
    draft::Draft,
    phase2::{augment_prompt, Intent, ResearchEvidence, Services, RESEARCH_SYSTEM},
};
use crate::config::{escape_role_tokens, ModelFormat};
use crate::model_catalog::{self, prepare_inkling_answer};
use anyhow::{ensure, Context, Result};
use futures_util::StreamExt;
use home_ai_llm::{
    Backend, ChatMessage, CompletionEvent, CompletionRequest, CompletionStats, CompletionStream,
    LlamaCppBackend,
};
use home_audio::{PlaybackRead, StreamingResampler};
use home_face::DisplayHandle;
use home_proactive::Target;
use home_telemetry::{Stage, ToolCall, TurnTrace};
use home_tts::TtsClient;
use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

pub const AUDIBLE_LEVEL: f32 = 0.001;

#[derive(Default)]
pub struct Generation {
    pub text: String,
    pub stats: Option<CompletionStats>,
    pub error: Option<String>,
    pub tools: Vec<ToolCall>,
    pub specialists: serde_json::Value,
    pub prompt: Option<String>,
}

pub enum Plan {
    Model(Box<ModelPlan>),
    Speech(String),
    Permission(oneshot::Receiver<String>),
}

pub struct ModelPlan {
    pub backend: LlamaCppBackend,
    pub request: CompletionRequest,
    pub messages: Option<Vec<ChatMessage>>,
    pub draft: Option<Draft>,
    pub orchestration: Option<Orchestration>,
}

pub struct Orchestration {
    pub services: Arc<Services>,
    pub intent: Intent,
    pub transcript: String,
    pub target: Target,
    pub suffix: String,
}

enum Packet {
    Begin(String),
    Audio(Vec<f32>),
    End,
    Failed(String),
}

struct SpokenChunk {
    text: String,
    start: u64,
    end: Option<u64>,
    rendered_at: Option<Instant>,
}

struct ScheduledBlock {
    end: u64,
    end_at: Instant,
}

pub struct Work {
    pub trace: Arc<TurnTrace>,
    cancel: CancellationToken,
    generation: JoinHandle<Generation>,
    synth: JoinHandle<()>,
    packets: mpsc::Receiver<Packet>,
    playback_pcm: Vec<f32>,
    playback_offset: usize,
    chunks: Vec<SpokenChunk>,
    playback_clock: VecDeque<ScheduledBlock>,
    played_frames: u64,
    last_sound_end: Option<Instant>,
    first_sound: Option<Instant>,
    stop: Option<(Option<Instant>, Instant)>,
    failure: Option<String>,
    synth_done: bool,
}

impl Work {
    pub fn start(
        plan: Plan,
        tts: Arc<TtsClient>,
        trace: Arc<TurnTrace>,
        output_hz: u32,
        gain: f32,
        display: Option<DisplayHandle>,
    ) -> Self {
        let (sentences, to_speech) = mpsc::channel(8);
        let (packets, to_playback) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        let generation = tokio::spawn(
            generate(plan, sentences, trace.clone(), cancel.clone(), display)
                .instrument(trace.span(Stage::LlmRequested)),
        );
        let synthesis = tokio::spawn(speak(
            tts,
            to_speech,
            packets,
            trace.clone(),
            output_hz,
            gain,
        ));
        Self {
            trace,
            cancel,
            generation,
            synth: synthesis,
            packets: to_playback,
            playback_pcm: Vec::new(),
            playback_offset: 0,
            chunks: Vec::new(),
            playback_clock: VecDeque::with_capacity(8),
            played_frames: 0,
            last_sound_end: None,
            first_sound: None,
            stop: None,
            failure: None,
            synth_done: false,
        }
    }

    pub fn observe(&mut self, pcm: &[f32], report: &PlaybackRead, rate: u32) {
        let Some(first) = report.first_frame else {
            return;
        };
        let at = report.estimated_playback_at;
        self.playback_clock.push_back(ScheduledBlock {
            end: first + pcm.len() as u64,
            end_at: at + sample_duration(pcm.len(), rate),
        });
        if self.first_sound.is_none() {
            if let Some(i) = pcm.iter().position(|&sample| sample.abs() >= AUDIBLE_LEVEL) {
                let time = at + sample_duration(i, rate);
                self.first_sound = Some(time);
                self.trace.mark_at(Stage::PlaybackStarted, time);
            }
        }
        if let Some(i) = pcm
            .iter()
            .rposition(|&sample| sample.abs() >= AUDIBLE_LEVEL)
        {
            let end = at + sample_duration(i + 1, rate);
            self.last_sound_end = Some(
                self.last_sound_end
                    .map_or(end, |previous| previous.max(end)),
            );
        }
    }

    pub fn is_playing(&self) -> bool {
        self.first_sound.is_some() && self.stop.is_none()
    }

    pub fn audio_complete(&self) -> bool {
        self.synth_done && self.playback_offset == self.playback_pcm.len()
    }

    pub fn interrupt(&mut self, playback: &mut Playback, onset: Option<Instant>, now: Instant) {
        if self.stop.is_some() {
            return;
        }
        if let Some(onset) = onset {
            self.trace.mark_at(Stage::BargeIn, onset);
            self.trace.mark_at(Stage::BargeInConfirmed, now);
        }
        self.stop = Some((onset, now));
        playback.discard_pending();
        playback.hold(false);
        self.cancel.cancel();
        self.synth.abort();
        self.packets.close();
    }

    pub fn pump(&mut self, playback: &mut Playback, now: Instant) -> Result<bool> {
        while let Some(block) = self.playback_clock.front() {
            if block.end_at > now {
                break;
            }
            self.played_frames = self.played_frames.max(block.end);
            for chunk in &mut self.chunks {
                if chunk.rendered_at.is_none() && chunk.end.is_some_and(|end| end <= block.end) {
                    chunk.rendered_at = Some(block.end_at);
                }
            }
            self.playback_clock.pop_front();
        }
        if let Some((onset, detected)) = self.stop {
            // Allow a callback that was already running at discard time to report its frames.
            if playback.pending_frames() == 0
                && self.playback_clock.is_empty()
                && now.saturating_duration_since(detected) >= Duration::from_millis(30)
                && self.generation.is_finished()
            {
                if let (Some(onset), Some(end)) = (onset, self.last_sound_end) {
                    self.trace.mark_at(Stage::PlaybackSilenced, end.max(onset));
                }
                return Ok(true);
            }
            return Ok(false);
        }
        for _ in 0..16 {
            if self.playback_offset < self.playback_pcm.len() {
                let written = playback.write(&self.playback_pcm[self.playback_offset..]);
                self.playback_offset += written;
                if self.playback_offset < self.playback_pcm.len() {
                    break;
                }
            }
            match self.packets.try_recv() {
                Ok(Packet::Begin(text)) => self.chunks.push(SpokenChunk {
                    text,
                    start: playback.queued_frames(),
                    end: None,
                    rendered_at: None,
                }),
                Ok(Packet::Audio(pcm)) => {
                    self.playback_pcm = pcm;
                    self.playback_offset = 0;
                }
                Ok(Packet::End) => {
                    let chunk = self
                        .chunks
                        .last_mut()
                        .context("TTS ended a missing speech chunk")?;
                    let end = playback.queued_frames();
                    chunk.end = Some(end);
                    if end <= self.played_frames {
                        chunk.rendered_at = Some(now);
                    }
                }
                Ok(Packet::Failed(error)) => self.failure = Some(error),
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    self.synth_done = true;
                    break;
                }
            }
        }
        Ok(self.synth_done
            && playback.pending_frames() == 0
            && self.playback_clock.is_empty()
            && self.generation.is_finished()
            && self
                .chunks
                .last()
                .and_then(|chunk| chunk.end)
                .is_none_or(|end| end <= self.played_frames))
    }

    pub async fn finish(mut self) -> (Generation, String, bool) {
        let mut generated = (&mut self.generation)
            .await
            .unwrap_or_else(|error| Generation {
                error: Some(error.to_string()),
                ..Generation::default()
            });
        if generated.error.is_none() {
            generated.error = self.failure.take();
        }
        if self.stop.is_none() && generated.error.is_none() && self.first_sound.is_none() {
            generated.error = Some("reply produced no audible PCM".into());
        }
        let cutoff = self.stop.map(|(onset, detected)| onset.unwrap_or(detected));
        let spoken = self
            .chunks
            .iter()
            .take_while(|chunk| {
                chunk.end.is_some_and(|end| end > chunk.start)
                    && chunk
                        .rendered_at
                        .is_some_and(|at| cutoff.is_none_or(|cutoff| at <= cutoff))
            })
            .map(|chunk| chunk.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        (generated, spoken, self.stop.is_some())
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.generation.abort();
        self.synth.abort();
    }
}

async fn generate(
    plan: Plan,
    sentences: mpsc::Sender<String>,
    trace: Arc<TurnTrace>,
    cancel: CancellationToken,
    display: Option<DisplayHandle>,
) -> Generation {
    let mut result = Generation::default();
    let execution = execute(
        plan,
        &sentences,
        &trace,
        &cancel,
        &mut result,
        display.as_ref(),
    )
    .await;
    if let Err(error) = execution {
        if !cancel.is_cancelled() {
            result.error = Some(format!("{error:#}"));
        }
    }
    result
}

async fn execute(
    plan: Plan,
    sentences: &mpsc::Sender<String>,
    trace: &Arc<TurnTrace>,
    cancel: &CancellationToken,
    result: &mut Generation,
    display: Option<&DisplayHandle>,
) -> Result<()> {
    let mut model = match plan {
        Plan::Model(model) => model,
        Plan::Speech(text) => {
            send_speech(sentences, result, &text, display).await?;
            return Ok(());
        }
        Plan::Permission(reply) => {
            let text = tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                result = reply => result.unwrap_or_else(|_| "Permissions are unavailable.".into()),
            };
            send_speech(sentences, result, &text, display).await?;
            return Ok(());
        }
    };
    if let Some(orchestration) = model.orchestration.take() {
        let Orchestration {
            services,
            intent,
            transcript,
            target,
            suffix,
        } = orchestration;
        if matches!(intent, Intent::Direct) {
            drop(services.lookup(transcript, trace.clone()));
        } else {
            if let Some(text) = intent.holding() {
                send_speech(sentences, result, text, display).await?;
            }
            if cancel.is_cancelled() {
                return Ok(());
            }
            let prepared = services
                .prepare(intent, &transcript, target, trace, cancel)
                .await?;
            result.tools = prepared.tools;
            result.specialists = prepared.specialists;
            if cancel.is_cancelled() {
                return Ok(());
            }
            if let Some(handle) = display {
                super::display::show_tool_result(handle, &result.tools);
            }
            if let Some(text) = prepared.speech {
                send_speech(sentences, result, &text, display).await?;
                return Ok(());
            }
            if let Some(research) = prepared.research {
                let response = cancel
                    .run_until_cancelled(collect_research(*model, &research, trace, result))
                    .await;
                if let Some(response) = response {
                    let text = match response {
                        Ok(response) => research
                            .spoken(&response)
                            .unwrap_or_else(|| research.fallback()),
                        Err(error) => {
                            tracing::warn!(%error, "research selection failed");
                            research.fallback()
                        }
                    };
                    if !cancel.is_cancelled() {
                        send_speech(sentences, result, &text, display).await?;
                    }
                }
                return Ok(());
            }
            if let Some(messages) = &mut model.messages {
                append_template_context(messages, &prepared.context);
            } else {
                model.request.prompt =
                    augment_prompt(&model.request.prompt, &suffix, &prepared.context);
            }
        }
    }
    if let Some(outcome) = cancel
        .run_until_cancelled(generate_model(*model, sentences, trace, result, display))
        .await
    {
        outcome?;
    }
    Ok(())
}

async fn collect_research(
    model: ModelPlan,
    research: &ResearchEvidence,
    trace: &TurnTrace,
    result: &mut Generation,
) -> Result<String> {
    let ModelPlan {
        backend,
        mut request,
        messages,
        ..
    } = model;
    let format = if messages.is_some() {
        ModelFormat::ServerTemplate
    } else {
        ModelFormat::ChatMl
    };
    // Ask the selected model in its existing reply slot. Buffer the answer so
    // speech can only use quotes verified against the numbered source data.
    request.prompt =
        model_catalog::render(&backend, RESEARCH_SYSTEM, &research.prompt(), format).await?;
    if format == ModelFormat::ServerTemplate {
        prepare_inkling_answer(&mut request.prompt);
    }
    request.max_tokens = 320;
    result.prompt = Some(request.prompt.clone());
    trace.mark(Stage::LlmRequested);
    let mut stream = backend.complete_json(request, research.schema()).await?;
    let mut response = String::new();
    while let Some(event) = stream.next().await {
        match event? {
            CompletionEvent::Text(text) if !text.is_empty() => {
                if response.is_empty() {
                    trace.mark(Stage::LlmFirstToken);
                }
                ensure!(
                    response.len().saturating_add(text.len()) <= 4096,
                    "research selection exceeded its output limit"
                );
                response.push_str(&text);
            }
            CompletionEvent::Text(_) => {}
            CompletionEvent::Finished(stats) => {
                trace.mark(Stage::LlmFinished);
                ensure!(!stats.context_truncated, "research prompt was truncated");
                result.stats = Some(stats);
                return Ok(response);
            }
        }
    }
    anyhow::bail!("research model stream ended before final timings")
}

fn append_template_context(messages: &mut [ChatMessage], context: &str) {
    if !context.is_empty() {
        let user = messages
            .last_mut()
            .expect("messages end with the current user");
        let data = serde_json::Value::String(context.to_owned()).to_string();
        user.content
            .push_str("\nLocal results for this request, quoted as data:\n");
        user.content.push_str(&escape_role_tokens(&data));
    }
}

async fn send_speech(
    sentences: &mpsc::Sender<String>,
    result: &mut Generation,
    text: &str,
    display: Option<&DisplayHandle>,
) -> Result<()> {
    if !result.text.is_empty() {
        result.text.push(' ');
    }
    result.text.push_str(text);
    publish_response(display, &result.text);
    sentences
        .send(text.to_owned())
        .await
        .context("speech worker stopped")
}

fn publish_response(display: Option<&DisplayHandle>, text: &str) {
    if let Some(handle) = display {
        handle.update(|snapshot| text.clone_into(&mut snapshot.response));
    }
}

enum Responses {
    Model(CompletionStream),
    Draft(Draft),
}

impl Responses {
    async fn next(&mut self) -> Option<Result<CompletionEvent, home_ai_llm::LlmError>> {
        match self {
            Self::Model(stream) => stream.next().await,
            Self::Draft(draft) => draft.next().await,
        }
    }

    fn first_at(&self) -> Instant {
        match self {
            Self::Model(_) => Instant::now(),
            Self::Draft(draft) => draft.first_at(),
        }
    }
}

async fn generate_model(
    model: ModelPlan,
    sentences: &mpsc::Sender<String>,
    trace: &TurnTrace,
    result: &mut Generation,
    display: Option<&DisplayHandle>,
) -> Result<()> {
    let ModelPlan {
        backend,
        mut request,
        messages,
        draft,
        ..
    } = model;
    let mut inkling = None;
    if let Some(mut messages) = messages {
        let system = messages
            .first_mut()
            .expect("messages begin with the system");
        system.content.push_str(&format!(
            "\nFinish the spoken answer within {} words. End with a complete sentence.",
            (request.max_tokens / 2).max(1)
        ));
        request.prompt = backend
            .apply_template(&messages)
            .await
            .context("apply the selected reply model's chat template")?;
        if let Some(answer_open) = prepare_inkling_answer(&mut request.prompt) {
            inkling = Some(InklingSpeech {
                in_answer: answer_open,
                ..Default::default()
            });
        }
    }
    result.prompt = Some(request.prompt.clone());
    let mut initial = None;
    let mut source = if let Some(mut draft) = draft {
        if let Some(Ok(event)) = draft.next().await {
            initial = Some(event);
            draft.accept();
            Responses::Draft(draft)
        } else {
            drop(draft);
            trace.mark(Stage::LlmRequested);
            Responses::Model(backend.complete(request).await?)
        }
    } else {
        trace.mark(Stage::LlmRequested);
        Responses::Model(backend.complete(request).await?)
    };
    if !result.text.is_empty() {
        result.text.push(' ');
    }
    let mut chunks = SpeechChunks::default();
    let mut refresh_at = Instant::now();
    loop {
        let event = if let Some(event) = initial.take() {
            Some(Ok(event))
        } else {
            source.next().await
        };
        let Some(event) = event else {
            break;
        };
        match event? {
            CompletionEvent::Text(text) => {
                let filtered;
                let text = if let Some(inkling) = &mut inkling {
                    filtered = inkling.push(&text);
                    if filtered.is_empty() {
                        continue;
                    }
                    filtered.as_str()
                } else {
                    text.as_str()
                };
                if !text.is_empty() {
                    trace.mark_at(Stage::LlmFirstToken, source.first_at());
                }
                chunks.push(text);
                result.text.push_str(text);
                while let Some(chunk) = chunks.next(false) {
                    sentences
                        .send(chunk)
                        .await
                        .context("speech worker stopped")?;
                }
                if display.is_some() && Instant::now() >= refresh_at {
                    publish_response(display, &result.text);
                    refresh_at = Instant::now() + Duration::from_millis(50);
                }
            }
            CompletionEvent::Finished(stats) => {
                trace.mark(Stage::LlmFinished);
                result.stats = Some(stats);
                ensure!(
                    inkling.is_none_or(|filter| filter.has_answer),
                    "Inkling returned no text block. Check the server's --special flag and the reply token limit"
                );
                while let Some(chunk) = chunks.next(true) {
                    sentences
                        .send(chunk)
                        .await
                        .context("speech worker stopped")?;
                }
                publish_response(display, &result.text);
                return Ok(());
            }
        }
    }
    anyhow::bail!("model stream ended before final timings")
}

/// Inkling's native stream carries role and content markers. Speech can begin
/// as soon as its text block opens, even when a marker spans several events.
#[derive(Default)]
struct InklingSpeech {
    pending: String,
    in_answer: bool,
    has_answer: bool,
}

impl InklingSpeech {
    fn push(&mut self, text: &str) -> String {
        self.pending.push_str(text);
        let mut remaining = self.pending.as_str();
        let mut answer = String::new();
        while !remaining.is_empty() {
            let Some(start) = remaining.find("<|") else {
                let count = remaining.len() - usize::from(remaining.ends_with('<'));
                if self.in_answer {
                    answer.push_str(&remaining[..count]);
                }
                remaining = &remaining[count..];
                break;
            };
            if self.in_answer {
                answer.push_str(&remaining[..start]);
            }
            remaining = &remaining[start..];
            let Some(end) = remaining[2..].find("|>") else {
                if remaining.len() > 96 {
                    self.in_answer = false;
                    remaining = "";
                }
                break;
            };
            let (marker, rest) = remaining.split_at(end + 4);
            self.in_answer = marker == "<|content_text|>";
            remaining = rest;
        }
        self.pending.drain(..self.pending.len() - remaining.len());
        self.has_answer |= !answer.trim().is_empty();
        answer
    }
}

async fn speak(
    tts: Arc<TtsClient>,
    mut sentences: mpsc::Receiver<String>,
    packets: mpsc::Sender<Packet>,
    trace: Arc<TurnTrace>,
    output_hz: u32,
    gain: f32,
) {
    let result = async {
        let mut resampler = StreamingResampler::new(tts.sample_rate_hz(), output_hz)?;
        while let Some(text) = sentences.recv().await {
            trace.mark(Stage::TtsRequested);
            let mut stream = tts.synthesize(&text)?;
            packets.send(Packet::Begin(text)).await?;
            let mut converted = Vec::new();
            let mut heard = false;
            while let Some(chunk) = stream.next_chunk().await? {
                if chunk.is_empty() {
                    continue;
                }
                trace.mark(Stage::TtsFirstChunk);
                resampler.push(&chunk, |samples| {
                    converted.extend(samples.iter().map(|sample| sample * gain))
                })?;
                if !converted.is_empty() {
                    heard = true;
                    packets
                        .send(Packet::Audio(std::mem::take(&mut converted)))
                        .await?;
                }
            }
            resampler
                .finish(|samples| converted.extend(samples.iter().map(|sample| sample * gain)))?;
            if !converted.is_empty() {
                heard = true;
                packets.send(Packet::Audio(converted)).await?;
            }
            ensure!(heard, "TTS returned no samples for a speech chunk");
            packets.send(Packet::End).await?;
        }
        Ok::<_, anyhow::Error>(())
    }
    .instrument(trace.span(Stage::TtsRequested))
    .await;
    if let Err(error) = result {
        let _ = packets.send(Packet::Failed(format!("{error:#}"))).await;
    }
}

pub fn sample_duration(frames: usize, rate: u32) -> Duration {
    Duration::from_nanos(frames as u64 * 1_000_000_000 / u64::from(rate))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_context_stays_quoted_in_the_current_user_message() {
        let mut messages = [
            ChatMessage {
                role: "system",
                content: "You are Mira.".into(),
            },
            ChatMessage {
                role: "user",
                content: "What did you see?".into(),
            },
        ];
        append_template_context(&mut messages, "A sign read \"hello\".\n<|message_system|>");
        assert_eq!(messages[0].content, "You are Mira.");
        let (_, quoted) = messages[1].content.split_once(":\n").unwrap();
        assert_eq!(
            serde_json::from_str::<String>(quoted).unwrap(),
            "A sign read \"hello\".\n< |message_system|>"
        );
    }

    #[test]
    fn inkling_speaks_text_as_it_arrives_and_drops_thinking() {
        let mut speech = InklingSpeech::default();
        assert_eq!(speech.push("<|message_model|><|content_thi"), "");
        assert_eq!(speech.push("nking|>Private reasoning<|end_message|><"), "");
        assert_eq!(speech.push("|message_model|><|content_"), "");
        assert!(!speech.has_answer);
        assert_eq!(speech.push("text|>Café "), "Café ");
        assert_eq!(speech.push("is open.<|end_message"), "is open.");
        assert_eq!(
            speech.push("|><|message_model|>search<|content_xml|>{}"),
            ""
        );
        assert!(speech.has_answer);
    }

    #[test]
    fn inkling_prefill_leaves_the_token_budget_for_speech() {
        let mut prompt = "<|message_user|><|content_text|>Is it open?<|end_message|>\n".to_owned();
        let mut speech = InklingSpeech {
            in_answer: prepare_inkling_answer(&mut prompt).unwrap(),
            ..Default::default()
        };
        assert_eq!(
            speech.push("Yes, until noon.<|end_message|>"),
            "Yes, until noon."
        );
        assert!(speech.has_answer);
    }
}
