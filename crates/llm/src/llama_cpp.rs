use std::{net::IpAddr, time::Duration};

use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use reqwest::{header, redirect, Client, Response, Url};
use serde::{Deserialize, Serialize};

use crate::{
    Backend, ChatMessage, CompletionEvent, CompletionFuture, CompletionRequest, CompletionStats,
    LlmError,
};

const RESPONSE_FIELDS: &[&str] = &[
    "content",
    "stop",
    "timings",
    "id_slot",
    "stop_type",
    "truncated",
];

/// A direct, loopback-only client for the native llama.cpp server API.
#[derive(Clone)]
pub struct LlamaCppBackend {
    client: Client,
    completion_url: Url,
    health_url: Url,
    template_url: Url,
}

impl LlamaCppBackend {
    pub fn new(base_url: &str) -> Result<Self, LlmError> {
        let endpoint = Url::parse(base_url).map_err(|_| LlmError::InvalidEndpoint)?;
        let is_loopback = endpoint.host_str().is_some_and(|host| {
            host.trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<IpAddr>()
                .is_ok_and(|address| address.is_loopback())
        });
        if endpoint.scheme() != "http"
            || !is_loopback
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.path() != "/"
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(LlmError::InvalidEndpoint);
        }

        let completion_url = endpoint
            .join("completion")
            .map_err(|_| LlmError::InvalidEndpoint)?;
        let health_url = endpoint
            .join("health")
            .map_err(|_| LlmError::InvalidEndpoint)?;
        let template_url = endpoint
            .join("apply-template")
            .map_err(|_| LlmError::InvalidEndpoint)?;
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .read_timeout(Duration::from_secs(120))
            .pool_max_idle_per_host(0)
            .no_proxy()
            .redirect(redirect::Policy::none())
            .build()
            .map_err(transport_error)?;
        Ok(Self {
            client,
            completion_url,
            health_url,
            template_url,
        })
    }

    /// Ask llama.cpp whether its model is ready to accept work.
    pub async fn health(&self) -> Result<(), LlmError> {
        let response = self
            .client
            .get(self.health_url.clone())
            .timeout(Duration::from_secs(3))
            .send()
            .await
            .map_err(transport_error)?;
        let health: Health = check_status(response)?
            .json()
            .await
            .map_err(transport_error)?;
        if health.status != "ok" {
            return Err(LlmError::Protocol("health did not report ready"));
        }
        Ok(())
    }

    /// Render roles with the chat template belonging to the served model.
    pub async fn apply_template(&self, messages: &[ChatMessage]) -> Result<String, LlmError> {
        #[derive(Deserialize)]
        struct Template {
            prompt: String,
        }
        let response = self
            .client
            .post(self.template_url.clone())
            .timeout(Duration::from_secs(5))
            .json(&serde_json::json!({
                "messages": messages,
                "add_generation_prompt": true,
                "chat_template_kwargs": {"enable_thinking": false, "reasoning_effort": "none"}
            }))
            .send()
            .await
            .map_err(transport_error)?;
        let template: Template = check_status(response)?
            .json()
            .await
            .map_err(transport_error)?;
        if template.prompt.is_empty() || template.prompt.len() > 256 * 1024 {
            return Err(LlmError::Protocol(
                "model returned an invalid chat template result",
            ));
        }
        Ok(template.prompt)
    }
}

impl LlamaCppBackend {
    fn complete_native(
        &self,
        request: CompletionRequest,
        schema: Option<serde_json::Value>,
    ) -> CompletionFuture<'_> {
        Box::pin(async move {
            let mut request = NativeRequest::try_from(&request)?;
            request.json_schema = schema;
            let response = self
                .client
                .post(self.completion_url.clone())
                .header(header::ACCEPT, "text/event-stream")
                .json(&request)
                .send()
                .await
                .map_err(transport_error)?;
            let response = check_status(response)?;
            let mime = response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok());
            if !mime.is_some_and(|mime| {
                mime.split(';')
                    .next()
                    .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("text/event-stream"))
            }) {
                return Err(LlmError::Protocol("expected text/event-stream"));
            }

            let stream = async_stream::try_stream! {
                let mut events = response.bytes_stream().eventsource();
                while let Some(event) = events.next().await {
                    let event = event.map_err(transport_error)?;
                    if event.data == "[DONE]" {
                        break;
                    }
                    let message: NativeEvent = serde_json::from_str(&event.data).map_err(LlmError::InvalidEvent)?;
                    if let Some(error) = message.error {
                        Err(LlmError::Server(error.message))?;
                    }
                    let stop = message.stop.ok_or(LlmError::Protocol("completion event omitted stop flag"))?;
                    if !message.content.is_empty() {
                        yield CompletionEvent::Text(message.content);
                    }
                    if stop {
                        let timings = message.timings.ok_or(LlmError::Protocol("final event omitted model timings"))?;
                        yield CompletionEvent::Finished(CompletionStats {
                            generated_tokens: timings.predicted_n,
                            prompt_tokens_processed: timings.prompt_n,
                            // `tokens_cached` is the slot size at the end of generation.
                            prompt_tokens_cached: timings.cache_n,
                            prompt_ms: timings.prompt_ms,
                            generation_ms: timings.predicted_ms,
                            generation_tokens_per_second: timings.predicted_per_second,
                            // Streaming responses can report -1 when no slot is attached.
                            slot: message.id_slot.and_then(|slot| u32::try_from(slot).ok()),
                            stop_reason: message.stop_type,
                            context_truncated: message.truncated,
                        });
                        return;
                    }
                }
                Err(LlmError::Protocol("stream ended before final completion event"))?;
            };
            Ok(Box::pin(stream) as _)
        })
    }
}

impl Backend for LlamaCppBackend {
    fn complete(&self, request: CompletionRequest) -> CompletionFuture<'_> {
        self.complete_native(request, None)
    }

    fn complete_json(
        &self,
        request: CompletionRequest,
        schema: serde_json::Value,
    ) -> CompletionFuture<'_> {
        self.complete_native(request, Some(schema))
    }
}

fn check_status(response: Response) -> Result<Response, LlmError> {
    if response.status().is_success() {
        Ok(response)
    } else {
        Err(LlmError::HttpStatus(response.status().as_u16()))
    }
}

fn transport_error(error: impl std::error::Error + Send + Sync + 'static) -> LlmError {
    LlmError::Transport(Box::new(error))
}

#[derive(Deserialize)]
struct Health {
    status: String,
}

#[derive(Serialize)]
struct NativeRequest<'a> {
    prompt: &'a str,
    n_predict: i32,
    stream: bool,
    cache_prompt: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    id_slot: Option<i32>,
    stop: &'a [String],
    response_fields: &'static [&'static str],
    #[serde(skip_serializing_if = "Option::is_none")]
    json_schema: Option<serde_json::Value>,
}

impl<'a> TryFrom<&'a CompletionRequest> for NativeRequest<'a> {
    type Error = LlmError;

    fn try_from(request: &'a CompletionRequest) -> Result<Self, LlmError> {
        let n_predict = i32::try_from(request.max_tokens)
            .ok()
            .filter(|count| *count > 0)
            .ok_or(LlmError::InvalidRequest(
                "max_tokens must be between 1 and 2147483647",
            ))?;
        let id_slot = request
            .slot
            .map(i32::try_from)
            .transpose()
            .map_err(|_| LlmError::InvalidRequest("slot exceeds llama.cpp's integer range"))?;

        Ok(Self {
            prompt: &request.prompt,
            n_predict,
            stream: true,
            cache_prompt: request.cache_prompt,
            id_slot,
            stop: &request.stop,
            response_fields: RESPONSE_FIELDS,
            json_schema: None,
        })
    }
}

#[derive(Deserialize)]
struct NativeEvent {
    #[serde(default)]
    content: String,
    stop: Option<bool>,
    id_slot: Option<i32>,
    stop_type: Option<String>,
    #[serde(default)]
    truncated: bool,
    timings: Option<NativeTimings>,
    error: Option<NativeError>,
}

#[derive(Deserialize)]
struct NativeError {
    message: String,
}

#[derive(Deserialize)]
struct NativeTimings {
    prompt_n: u64,
    cache_n: Option<u64>,
    prompt_ms: f64,
    predicted_n: u64,
    predicted_ms: f64,
    predicted_per_second: f64,
}
