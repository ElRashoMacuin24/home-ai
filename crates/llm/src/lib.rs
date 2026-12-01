//! Streaming local model inference. Callers own prompt formatting and session history.

pub mod hardware;
mod llama_cpp;

use std::{future::Future, pin::Pin};

use futures_util::Stream;
use thiserror::Error;

pub use llama_cpp::LlamaCppBackend;

#[derive(Clone, Debug, serde::Serialize)]
pub struct ChatMessage {
    pub role: &'static str,
    pub content: String,
}

/// A session's model-ready prompt and generation controls.
#[derive(Clone, Debug)]
pub struct CompletionRequest {
    pub prompt: String,
    pub max_tokens: u32,
    pub cache_prompt: bool,
    /// Reuse this slot for subsequent prompts in the same session.
    pub slot: Option<u32>,
    pub stop: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum CompletionEvent {
    /// Newly generated text in order. A chunk can contain multiple tokens.
    Text(String),
    Finished(CompletionStats),
}

#[derive(Clone, Debug, PartialEq)]
pub struct CompletionStats {
    pub generated_tokens: u64,
    pub prompt_tokens_processed: u64,
    pub prompt_tokens_cached: Option<u64>,
    pub prompt_ms: f64,
    pub generation_ms: f64,
    pub generation_tokens_per_second: f64,
    pub slot: Option<u32>,
    pub stop_reason: Option<String>,
    pub context_truncated: bool,
}

/// Drop this stream to release the request and cancel further delivery.
pub type CompletionStream = Pin<Box<dyn Stream<Item = Result<CompletionEvent, LlmError>> + Send>>;

pub type CompletionFuture<'a> =
    Pin<Box<dyn Future<Output = Result<CompletionStream, LlmError>> + Send + 'a>>;

/// Model inference independent of the accelerator and the engine's transport.
pub trait Backend: Send + Sync {
    fn complete(&self, request: CompletionRequest) -> CompletionFuture<'_>;

    /// Request constrained JSON generation when the backend supports it.
    /// The default preserves compatibility with backends that only complete
    /// text; callers still own validation of the returned JSON document.
    fn complete_json(
        &self,
        request: CompletionRequest,
        _schema: serde_json::Value,
    ) -> CompletionFuture<'_> {
        self.complete(request)
    }
}

#[derive(Debug, Error)]
pub enum LlmError {
    #[error("expected a loopback HTTP server URL, such as http://127.0.0.1:8080")]
    InvalidEndpoint,
    #[error("invalid completion request: {0}")]
    InvalidRequest(&'static str),
    #[error("local model connection failed: {0}")]
    Transport(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("local model server returned HTTP {0}")]
    HttpStatus(u16),
    #[error("local model returned an invalid completion event: {0}")]
    InvalidEvent(#[source] serde_json::Error),
    #[error("local model rejected completion: {0}")]
    Server(String),
    #[error("local model protocol error: {0}")]
    Protocol(&'static str),
}
