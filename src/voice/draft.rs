use futures_util::StreamExt;
use home_ai_llm::{Backend, CompletionEvent, CompletionRequest, LlmError};
use home_proto::TurnId;
use home_telemetry::{Stage, TurnTrace};
use std::{
    sync::{Arc, OnceLock},
    time::Instant,
};
use tokio::{sync::mpsc, task::JoinHandle};

/// Speculative inference owns its connection and buffered tokens. Dropping it
/// closes the request, and only a matching final transcript can consume it.
pub struct Draft {
    turn: TurnId,
    prompt: String,
    trace: Arc<TurnTrace>,
    started: Instant,
    first: Arc<OnceLock<Instant>>,
    events: mpsc::Receiver<Result<CompletionEvent, LlmError>>,
    task: JoinHandle<()>,
    accepted: bool,
}

impl Draft {
    pub fn launch(
        turn: TurnId,
        trace: Arc<TurnTrace>,
        backend: impl Backend + 'static,
        request: CompletionRequest,
    ) -> Self {
        let (send, events) = mpsc::channel(32);
        let started = Instant::now();
        trace.mark_at(Stage::SpeculationStarted, started);
        let prompt = request.prompt.clone();
        let first = Arc::new(OnceLock::new());
        let first_for_task = first.clone();
        let task = tokio::spawn(async move {
            match backend.complete(request).await {
                Ok(mut stream) => {
                    while let Some(event) = stream.next().await {
                        if matches!(&event, Ok(CompletionEvent::Text(text)) if !text.is_empty()) {
                            let _ = first_for_task.set(Instant::now());
                        }
                        if send.send(event).await.is_err() {
                            return;
                        }
                    }
                }
                Err(error) => {
                    let _ = send.send(Err(error)).await;
                }
            }
        });
        Self {
            turn,
            prompt,
            trace,
            started,
            first,
            events,
            task,
            accepted: false,
        }
    }

    pub fn matches(&self, turn: &TurnId, prompt: &str) -> bool {
        &self.turn == turn && self.prompt == prompt
    }

    pub fn accept(&mut self) {
        self.accepted = true;
        self.trace.mark(Stage::SpeculationAccepted);
        self.trace.mark_at(Stage::LlmRequested, self.started);
    }

    pub async fn next(&mut self) -> Option<Result<CompletionEvent, LlmError>> {
        self.events.recv().await
    }

    pub fn first_at(&self) -> Instant {
        self.first.get().copied().unwrap_or_else(Instant::now)
    }
}

impl Drop for Draft {
    fn drop(&mut self) {
        self.task.abort();
        if !self.accepted {
            self.trace.mark(Stage::SpeculationCancelled);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use home_ai_llm::{CompletionFuture, CompletionStream};
    use std::{
        pin::Pin,
        sync::atomic::{AtomicBool, Ordering},
        task::{Context, Poll},
    };

    struct Waiting {
        dropped: Arc<AtomicBool>,
    }
    struct WaitingStream {
        dropped: Arc<AtomicBool>,
        first: bool,
    }

    impl futures_util::Stream for WaitingStream {
        type Item = Result<CompletionEvent, LlmError>;
        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            if self.first {
                self.first = false;
                Poll::Ready(Some(Ok(CompletionEvent::Text("Buffered reply".into()))))
            } else {
                Poll::Pending
            }
        }
    }
    impl Drop for WaitingStream {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }
    impl Backend for Waiting {
        fn complete(&self, _request: CompletionRequest) -> CompletionFuture<'_> {
            Box::pin(async move {
                Ok(Box::pin(WaitingStream {
                    dropped: self.dropped.clone(),
                    first: true,
                }) as CompletionStream)
            })
        }
    }

    #[tokio::test]
    async fn rejected_draft_closes_the_generation_stream_and_marks_cancellation() {
        let turn = TurnId::new("draft-test").unwrap();
        let trace = Arc::new(TurnTrace::new(turn.clone()));
        let dropped = Arc::new(AtomicBool::new(false));
        let request = CompletionRequest {
            prompt: "complete question".into(),
            max_tokens: 16,
            cache_prompt: true,
            slot: Some(0),
            stop: Vec::new(),
        };
        let mut draft = Draft::launch(
            turn.clone(),
            trace.clone(),
            Waiting {
                dropped: dropped.clone(),
            },
            request,
        );
        assert!(matches!(
            draft.next().await,
            Some(Ok(CompletionEvent::Text(_)))
        ));
        assert!(draft.matches(&turn, "complete question"));
        assert!(!draft.matches(&turn, "complete question and something else"));
        drop(draft);
        tokio::task::yield_now().await;
        assert!(dropped.load(Ordering::SeqCst));
        assert!(trace
            .snapshot()
            .offsets_us
            .contains_key(&Stage::SpeculationCancelled));
        assert!(!trace
            .snapshot()
            .offsets_us
            .contains_key(&Stage::SpeculationAccepted));
    }
}
