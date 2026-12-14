use super::{ModelRetryPolicy, RetryModelStreamContext, RetryingModelProvider};
use crate::{
    FinishReason, GenerationConfig, ModelCapabilities, ModelContent, ModelError, ModelEvent,
    ModelEventStream, ModelMessage, ModelMessageRole, ModelName, ModelOutput, ModelProvider,
    ModelProviderFuture, ModelRequest, ModelResponse, ModelStreamContext, ProviderErrorKind,
};
use futures_core::Stream;
use futures_util::{StreamExt, stream};
use merry_core::ProviderName;
use std::{
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    sync::{Notify, mpsc, oneshot},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

pub(super) type AttemptScript = Vec<Result<ModelEvent, ModelError>>;
pub(super) type AttemptScripts = Vec<AttemptScript>;
type GatedReceiver = mpsc::Receiver<Result<ModelEvent, ModelError>>;

pub(super) fn request() -> ModelRequest {
    ModelRequest::new(
        ModelName::new("debug-model").expect("valid model name"),
        vec![
            ModelMessage::new(
                ModelMessageRole::User,
                ModelContent::text("hello").expect("valid text"),
            )
            .expect("valid message"),
        ],
        Vec::new(),
        GenerationConfig::default(),
    )
    .expect("valid request")
}

pub(super) fn completed(text: &str) -> ModelEvent {
    ModelEvent::Completed {
        response: ModelResponse::new(vec![ModelOutput::text(text)], FinishReason::Stop, None),
    }
}

fn expect_ok_event(item: Option<Result<ModelEvent, ModelError>>) -> ModelEvent {
    item.expect("model event stream should remain open")
        .expect("model event should succeed")
}

#[derive(Clone)]
pub(super) struct AttemptScriptProvider {
    name: ProviderName,
    capabilities: ModelCapabilities,
    attempts: Arc<Mutex<AttemptScripts>>,
}

impl AttemptScriptProvider {
    pub(super) fn new(attempts: AttemptScripts) -> Self {
        Self {
            name: ProviderName::new("attempt-script").expect("valid provider name"),
            capabilities: ModelCapabilities::new(true, true, false, true, None, None)
                .expect("valid capabilities"),
            attempts: Arc::new(Mutex::new(attempts)),
        }
    }

    pub(super) fn attempts_remaining(&self) -> usize {
        self.attempts
            .lock()
            .expect("attempts lock should not be poisoned")
            .len()
    }
}

impl ModelProvider for AttemptScriptProvider {
    fn name(&self) -> &ProviderName {
        &self.name
    }

    fn capabilities(&self) -> &ModelCapabilities {
        &self.capabilities
    }

    fn stream_model<'a>(
        &'a self,
        _request: ModelRequest,
        _context: ModelStreamContext,
    ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
        Box::pin(async move {
            let attempt = self
                .attempts
                .lock()
                .expect("attempts lock should not be poisoned")
                .remove(0);
            let stream: ModelEventStream = Box::pin(stream::iter(attempt));
            Ok(stream)
        })
    }
}

#[tokio::test]
async fn retrying_provider_retries_after_visible_output_before_completion() {
    let inner = AttemptScriptProvider::new(vec![
        vec![
            Ok(ModelEvent::Started),
            Ok(ModelEvent::OutputTextDelta {
                delta: "partial".to_owned(),
            }),
            Err(ModelError::provider(
                ProviderErrorKind::Unavailable,
                "stream broke",
            )),
        ],
        vec![
            Ok(ModelEvent::Started),
            Ok(ModelEvent::OutputTextDelta {
                delta: "final".to_owned(),
            }),
            Ok(completed("final")),
        ],
    ]);
    let retrying = RetryingModelProvider::new(
        Arc::new(inner.clone()),
        ModelRetryPolicy::new(
            true,
            3,
            Duration::from_millis(1),
            Duration::from_millis(1),
            Duration::from_millis(100),
            false,
        )
        .expect("valid policy"),
    );
    let (sender, mut receiver) = tokio::sync::mpsc::channel(8);

    let events = retrying
        .stream_model_with_retry_events(
            request(),
            RetryModelStreamContext::new(ModelStreamContext::default()).with_retry_events(sender),
        )
        .await
        .expect("retrying setup should succeed")
        .collect::<Vec<_>>()
        .await;

    let events = events
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .expect("mid-stream unavailable error should retry and recover");
    assert_eq!(
        events,
        vec![
            ModelEvent::Started,
            ModelEvent::OutputTextDelta {
                delta: "partial".to_owned(),
            },
            ModelEvent::OutputTextDelta {
                delta: "final".to_owned(),
            },
            completed("final"),
        ]
    );
    assert_eq!(inner.attempts_remaining(), 0);

    let mut retry_events = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        retry_events.push(event);
    }
    assert_eq!(retry_events.len(), 3);
    assert!(matches!(
        retry_events[0],
        super::ModelRetryEvent::AttemptStarted {
            attempt: 1,
            max_attempts: 3
        }
    ));
    assert!(matches!(
        retry_events[1],
        super::ModelRetryEvent::RetryScheduled {
            attempt: 1,
            next_attempt: 2,
            max_attempts: 3,
            error_kind: ProviderErrorKind::Unavailable,
            ..
        }
    ));
    assert!(matches!(
        retry_events[2],
        super::ModelRetryEvent::AttemptStarted {
            attempt: 2,
            max_attempts: 3
        }
    ));
}

#[tokio::test]
async fn telemetry_preserves_retry_policy_and_clears_failed_attempt_progress_in_stream_order() {
    let progress = ModelEvent::OutputProgress {
        progress: Some(crate::ModelOutputProgress::new(4, Duration::ZERO)),
    };
    let inner = AttemptScriptProvider::new(vec![
        vec![
            Ok(progress.clone()),
            Err(ModelError::provider(
                ProviderErrorKind::Unavailable,
                "stream broke",
            )),
        ],
        vec![Ok(completed("recovered"))],
    ]);
    let retrying = RetryingModelProvider::new(
        Arc::new(inner.clone()),
        ModelRetryPolicy::new(
            true,
            2,
            Duration::from_millis(1),
            Duration::from_millis(1),
            Duration::from_secs(10),
            false,
        )
        .unwrap(),
    );
    let events = retrying
        .stream_model(request(), ModelStreamContext::default())
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await;
    assert!(
        events
            .iter()
            .any(|event| event.as_ref().is_ok_and(|event| event == &progress))
    );
    assert_eq!(
        events.into_iter().collect::<Result<Vec<_>, _>>().unwrap(),
        vec![
            ModelEvent::Started,
            progress,
            ModelEvent::OutputProgress { progress: None },
            completed("recovered"),
        ]
    );
    assert_eq!(inner.attempts_remaining(), 0);
}

#[tokio::test]
async fn retrying_provider_retries_before_visible_output_with_one_started_event() {
    let inner = AttemptScriptProvider::new(vec![
        vec![Err(ModelError::provider(
            ProviderErrorKind::Unavailable,
            "setup stream failed",
        ))],
        vec![
            Ok(ModelEvent::Started),
            Ok(ModelEvent::OutputTextDelta {
                delta: "recovered".to_owned(),
            }),
            Ok(completed("recovered")),
        ],
    ]);
    let retrying = RetryingModelProvider::new(
        Arc::new(inner.clone()),
        ModelRetryPolicy::new(
            true,
            3,
            Duration::from_millis(1),
            Duration::from_millis(1),
            Duration::from_millis(100),
            false,
        )
        .expect("valid retry policy"),
    );

    let events = retrying
        .stream_model(request(), ModelStreamContext::default())
        .await
        .expect("retry stream setup should succeed")
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .expect("pre-output retry should recover");

    assert_eq!(
        events,
        vec![
            ModelEvent::Started,
            ModelEvent::OutputTextDelta {
                delta: "recovered".to_owned(),
            },
            completed("recovered"),
        ]
    );
    assert_eq!(inner.attempts_remaining(), 0);
}

#[tokio::test]
async fn retrying_provider_retries_invalid_tool_call_before_visible_output() {
    let inner = AttemptScriptProvider::new(vec![
        vec![Err(ModelError::provider(
            ProviderErrorKind::InvalidToolCall,
            "tool arguments were not valid JSON",
        ))],
        vec![
            Ok(ModelEvent::Started),
            Ok(ModelEvent::OutputTextDelta {
                delta: "recovered".to_owned(),
            }),
            Ok(completed("recovered")),
        ],
    ]);
    let retrying = RetryingModelProvider::new(
        Arc::new(inner.clone()),
        ModelRetryPolicy::new(
            true,
            3,
            Duration::from_millis(1),
            Duration::from_millis(1),
            Duration::from_millis(100),
            false,
        )
        .expect("valid policy"),
    );

    let events = retrying
        .stream_model(request(), ModelStreamContext::default())
        .await
        .expect("retry stream setup should succeed")
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .expect("invalid tool call retry should recover");

    assert_eq!(events.len(), 3);
    assert_eq!(inner.attempts_remaining(), 0);
}

#[tokio::test]
async fn retrying_provider_retries_invalid_tool_call_after_commentary_and_tool_call() {
    let call_one = crate::ModelToolCall::new(
        crate::ModelToolCallId::new("call_1").expect("valid call id"),
        merry_core::ToolName::new("run_process").expect("valid tool name"),
        crate::ToolArguments::try_from(serde_json::json!({ "command": "echo one" }))
            .expect("valid arguments"),
    );
    let call_two = crate::ModelToolCall::new(
        crate::ModelToolCallId::new("call_2").expect("valid call id"),
        merry_core::ToolName::new("run_process").expect("valid tool name"),
        crate::ToolArguments::try_from(serde_json::json!({ "command": "echo two" }))
            .expect("valid arguments"),
    );
    let inner = AttemptScriptProvider::new(vec![
        vec![
            Ok(ModelEvent::Started),
            Ok(ModelEvent::OutputTextDelta {
                delta: "commentary before truncated tool call".to_owned(),
            }),
            Ok(ModelEvent::ToolCallRequested {
                call: call_one.clone(),
            }),
            Err(ModelError::provider(
                ProviderErrorKind::InvalidToolCall,
                "function call arguments must be valid JSON: EOF while parsing an object",
            )),
        ],
        vec![
            Ok(ModelEvent::Started),
            Ok(ModelEvent::OutputTextDelta {
                delta: "retried commentary".to_owned(),
            }),
            Ok(ModelEvent::ToolCallRequested {
                call: call_two.clone(),
            }),
            Ok(ModelEvent::Completed {
                response: ModelResponse::new(
                    vec![
                        ModelOutput::text("retried commentary"),
                        ModelOutput::tool_call(call_two.clone()),
                    ],
                    FinishReason::ToolCalls,
                    None,
                ),
            }),
        ],
    ]);
    let retrying = RetryingModelProvider::new(
        Arc::new(inner.clone()),
        ModelRetryPolicy::new(
            true,
            3,
            Duration::from_millis(1),
            Duration::from_millis(1),
            Duration::from_millis(200),
            false,
        )
        .expect("valid policy"),
    );
    let (sender, mut receiver) = tokio::sync::mpsc::channel(8);

    let events = retrying
        .stream_model_with_retry_events(
            request(),
            RetryModelStreamContext::new(ModelStreamContext::default()).with_retry_events(sender),
        )
        .await
        .expect("retry stream setup should succeed")
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .expect("post-commentary invalid tool call should retry and recover");

    assert_eq!(inner.attempts_remaining(), 0);
    assert!(matches!(
        events.last(),
        Some(ModelEvent::Completed { response })
            if response.finish_reason() == FinishReason::ToolCalls
                && response.outputs()
                    == [
                        ModelOutput::text("retried commentary"),
                        ModelOutput::tool_call(call_two),
                    ]
    ));
    let mut retry_events = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        retry_events.push(event);
    }
    assert!(retry_events.iter().any(|event| matches!(
        event,
        super::ModelRetryEvent::RetryScheduled {
            attempt: 1,
            next_attempt: 2,
            error_kind: ProviderErrorKind::InvalidToolCall,
            ..
        }
    )));
}

#[derive(Clone)]
struct GatedProvider {
    name: ProviderName,
    capabilities: ModelCapabilities,
    receiver: Arc<Mutex<Option<GatedReceiver>>>,
}

impl GatedProvider {
    fn new(receiver: GatedReceiver) -> Self {
        Self {
            name: ProviderName::new("gated-provider").expect("valid provider name"),
            capabilities: ModelCapabilities::new(true, true, false, true, None, None)
                .expect("valid capabilities"),
            receiver: Arc::new(Mutex::new(Some(receiver))),
        }
    }
}

impl ModelProvider for GatedProvider {
    fn name(&self) -> &ProviderName {
        &self.name
    }

    fn capabilities(&self) -> &ModelCapabilities {
        &self.capabilities
    }

    fn stream_model<'a>(
        &'a self,
        _request: ModelRequest,
        _context: ModelStreamContext,
    ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
        Box::pin(async move {
            let receiver = self
                .receiver
                .lock()
                .expect("gated provider lock should not be poisoned")
                .take()
                .expect("gated provider supports one attempt");
            let stream = stream::unfold(receiver, |mut receiver| async move {
                receiver.recv().await.map(|item| (item, receiver))
            });
            let stream: ModelEventStream = Box::pin(stream);
            Ok(stream)
        })
    }
}

#[tokio::test]
async fn retrying_provider_yields_delta_before_attempt_completes() {
    let (sender, receiver) = mpsc::channel(8);
    let retrying = RetryingModelProvider::new(
        Arc::new(GatedProvider::new(receiver)),
        ModelRetryPolicy::new(
            true,
            2,
            Duration::from_millis(1),
            Duration::from_millis(1),
            Duration::from_secs(5),
            false,
        )
        .expect("valid retry policy"),
    );

    sender
        .send(Ok(ModelEvent::Started))
        .await
        .expect("provider receiver should be open");
    sender
        .send(Ok(ModelEvent::OutputTextDelta {
            delta: "live".to_owned(),
        }))
        .await
        .expect("provider receiver should be open");

    let mut stream = timeout(
        Duration::from_millis(100),
        retrying.stream_model(request(), ModelStreamContext::default()),
    )
    .await
    .expect("retry stream setup should not wait for completion")
    .expect("retry stream setup should succeed");

    assert_eq!(
        expect_ok_event(
            timeout(Duration::from_millis(100), stream.next())
                .await
                .expect("outer started event should arrive"),
        ),
        ModelEvent::Started
    );
    assert_eq!(
        expect_ok_event(
            timeout(Duration::from_millis(100), stream.next())
                .await
                .expect("live delta should arrive"),
        ),
        ModelEvent::OutputTextDelta {
            delta: "live".to_owned(),
        }
    );

    sender
        .send(Ok(completed("live")))
        .await
        .expect("provider receiver should be open");
    assert_eq!(
        expect_ok_event(
            timeout(Duration::from_millis(100), stream.next())
                .await
                .expect("completion should arrive"),
        ),
        completed("live")
    );
}

#[derive(Clone)]
struct FloodProvider {
    name: ProviderName,
    capabilities: ModelCapabilities,
    buffer_filled: Arc<Notify>,
    dropped_sender: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

impl FloodProvider {
    fn new() -> (Self, oneshot::Receiver<()>) {
        let (dropped_sender, dropped_receiver) = oneshot::channel();
        (
            Self {
                name: ProviderName::new("flood-provider").expect("valid provider name"),
                capabilities: ModelCapabilities::new(true, true, false, true, None, None)
                    .expect("valid capabilities"),
                buffer_filled: Arc::new(Notify::new()),
                dropped_sender: Arc::new(Mutex::new(Some(dropped_sender))),
            },
            dropped_receiver,
        )
    }
}

impl ModelProvider for FloodProvider {
    fn name(&self) -> &ProviderName {
        &self.name
    }

    fn capabilities(&self) -> &ModelCapabilities {
        &self.capabilities
    }

    fn stream_model<'a>(
        &'a self,
        _request: ModelRequest,
        _context: ModelStreamContext,
    ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
        let buffer_filled = Arc::clone(&self.buffer_filled);
        let dropped_sender = self
            .dropped_sender
            .lock()
            .expect("flood provider lock should not be poisoned")
            .take()
            .expect("flood provider supports one attempt");
        Box::pin(async move {
            let stream: ModelEventStream = Box::pin(FloodStream {
                poll_count: 0,
                buffer_filled,
                dropped_sender: Some(dropped_sender),
            });
            Ok(stream)
        })
    }
}

struct FloodStream {
    poll_count: usize,
    buffer_filled: Arc<Notify>,
    dropped_sender: Option<oneshot::Sender<()>>,
}

impl Stream for FloodStream {
    type Item = Result<ModelEvent, ModelError>;

    fn poll_next(mut self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.poll_count += 1;
        if self.poll_count >= super::RETRY_STREAM_BUFFER {
            self.buffer_filled.notify_one();
        }
        Poll::Ready(Some(Ok(ModelEvent::OutputTextDelta {
            delta: "x".to_owned(),
        })))
    }
}

impl Drop for FloodStream {
    fn drop(&mut self) {
        if let Some(sender) = self.dropped_sender.take() {
            let _ = sender.send(());
        }
    }
}

#[tokio::test]
async fn cancellation_drops_provider_stream_while_output_buffer_is_full() {
    let (inner, dropped_receiver) = FloodProvider::new();
    let buffer_filled = Arc::clone(&inner.buffer_filled);
    let token = CancellationToken::new();
    let _stream =
        RetryingModelProvider::new(Arc::new(inner), ModelRetryPolicy::coding_agent_default())
            .stream_model(request(), ModelStreamContext::new(token.clone()))
            .await
            .expect("retry stream setup should succeed");

    timeout(Duration::from_millis(100), buffer_filled.notified())
        .await
        .expect("provider should fill the outer buffer");
    token.cancel();

    timeout(Duration::from_millis(100), dropped_receiver)
        .await
        .expect("cancellation should drop the blocked provider stream")
        .expect("drop notification sender should remain valid");
}

#[tokio::test]
async fn dropping_outer_stream_drops_blocked_provider_stream() {
    let (inner, dropped_receiver) = FloodProvider::new();
    let buffer_filled = Arc::clone(&inner.buffer_filled);
    let stream =
        RetryingModelProvider::new(Arc::new(inner), ModelRetryPolicy::coding_agent_default())
            .stream_model(request(), ModelStreamContext::default())
            .await
            .expect("retry stream setup should succeed");

    timeout(Duration::from_millis(100), buffer_filled.notified())
        .await
        .expect("provider should fill the outer buffer");
    drop(stream);

    timeout(Duration::from_millis(100), dropped_receiver)
        .await
        .expect("dropping the consumer should drop the provider stream")
        .expect("drop notification sender should remain valid");
}

fn fast_retry_policy(max_attempts: usize) -> ModelRetryPolicy {
    ModelRetryPolicy::new(
        true,
        max_attempts,
        Duration::from_millis(1),
        Duration::from_millis(1),
        Duration::from_millis(200),
        false,
    )
    .expect("valid retry policy")
}

async fn collect_retrying_with_events(
    inner: AttemptScriptProvider,
    policy: ModelRetryPolicy,
) -> (
    Vec<Result<ModelEvent, ModelError>>,
    Vec<super::ModelRetryEvent>,
) {
    let retrying = RetryingModelProvider::new(Arc::new(inner), policy);
    let (sender, mut receiver) = mpsc::channel(16);
    let events = retrying
        .stream_model_with_retry_events(
            request(),
            RetryModelStreamContext::new(ModelStreamContext::default()).with_retry_events(sender),
        )
        .await
        .expect("retry stream setup should succeed")
        .collect::<Vec<_>>()
        .await;
    let mut retry_events = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        retry_events.push(event);
    }
    (events, retry_events)
}

#[tokio::test]
async fn retrying_provider_retries_empty_stop_after_reasoning_and_recovers() {
    let progress = ModelEvent::OutputProgress {
        progress: Some(crate::ModelOutputProgress::new(6, Duration::ZERO)),
    };
    let inner = AttemptScriptProvider::new(vec![
        vec![
            Ok(ModelEvent::Started),
            Ok(ModelEvent::ReasoningTextDelta {
                delta: "thinking before empty stop".to_owned(),
            }),
            Ok(progress.clone()),
            Ok(ModelEvent::Completed {
                response: ModelResponse::new(Vec::new(), FinishReason::Stop, None)
                    .with_reasoning(Some("thinking before empty stop".to_owned())),
            }),
        ],
        vec![
            Ok(ModelEvent::Started),
            Ok(ModelEvent::OutputTextDelta {
                delta: "recovered".to_owned(),
            }),
            Ok(completed("recovered")),
        ],
    ]);

    let (events, retry_events) =
        collect_retrying_with_events(inner.clone(), fast_retry_policy(3)).await;
    let events = events
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .expect("empty stop retry should recover");

    assert_eq!(inner.attempts_remaining(), 0);
    assert_eq!(
        events,
        vec![
            ModelEvent::Started,
            ModelEvent::ReasoningTextDelta {
                delta: "thinking before empty stop".to_owned(),
            },
            progress,
            ModelEvent::OutputProgress { progress: None },
            ModelEvent::OutputTextDelta {
                delta: "recovered".to_owned(),
            },
            completed("recovered"),
        ]
    );
    assert!(retry_events.iter().any(|event| matches!(
        event,
        super::ModelRetryEvent::RetryScheduled {
            attempt: 1,
            next_attempt: 2,
            error_kind: ProviderErrorKind::Unavailable,
            ..
        }
    )));
}

#[tokio::test]
async fn retrying_provider_retries_blank_text_stop_and_recovers() {
    let inner = AttemptScriptProvider::new(vec![
        vec![
            Ok(ModelEvent::Started),
            Ok(ModelEvent::OutputTextDelta {
                delta: " \n\t".to_owned(),
            }),
            Ok(completed(" \n\t")),
        ],
        vec![
            Ok(ModelEvent::Started),
            Ok(ModelEvent::OutputTextDelta {
                delta: "answer".to_owned(),
            }),
            Ok(completed("answer")),
        ],
    ]);

    let (events, retry_events) =
        collect_retrying_with_events(inner.clone(), fast_retry_policy(2)).await;
    let events = events
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .expect("blank stop retry should recover");

    assert_eq!(inner.attempts_remaining(), 0);
    assert_eq!(events.last(), Some(&completed("answer")));
    assert!(retry_events.iter().any(|event| matches!(
        event,
        super::ModelRetryEvent::RetryScheduled {
            attempt: 1,
            next_attempt: 2,
            error_kind: ProviderErrorKind::Unavailable,
            ..
        }
    )));
}

#[tokio::test]
async fn retrying_provider_forwards_empty_stop_when_retries_exhausted() {
    let empty_with_usage = ModelResponse::new(
        Vec::new(),
        FinishReason::Stop,
        Some(crate::Usage::new(10, 4)),
    )
    .with_reasoning(Some("only thinking".to_owned()));
    let inner = AttemptScriptProvider::new(vec![
        vec![
            Ok(ModelEvent::Started),
            Ok(ModelEvent::Completed {
                response: empty_with_usage.clone(),
            }),
        ],
        vec![
            Ok(ModelEvent::Started),
            Ok(ModelEvent::Completed {
                response: empty_with_usage.clone(),
            }),
        ],
    ]);

    let (events, retry_events) =
        collect_retrying_with_events(inner.clone(), fast_retry_policy(2)).await;
    let events = events
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .expect("exhausted empty stop should forward final completion");

    assert_eq!(inner.attempts_remaining(), 0);
    assert_eq!(
        events,
        vec![
            ModelEvent::Started,
            ModelEvent::Completed {
                response: empty_with_usage,
            },
        ]
    );
    assert!(retry_events.iter().any(|event| matches!(
        event,
        super::ModelRetryEvent::RetryExhausted {
            attempts_run: 2,
            max_attempts: 2,
            error_kind: ProviderErrorKind::Unavailable,
        }
    )));
}

#[tokio::test]
async fn retrying_provider_does_not_retry_empty_stop_after_streamed_tool_call() {
    let call = crate::ModelToolCall::new(
        crate::ModelToolCallId::new("call_mixed").expect("valid call id"),
        merry_core::ToolName::new("lookup").expect("valid tool name"),
        crate::ToolArguments::try_from(serde_json::json!({})).expect("valid arguments"),
    );
    let inner = AttemptScriptProvider::new(vec![
        vec![
            Ok(ModelEvent::Started),
            Ok(ModelEvent::ToolCallRequested { call: call.clone() }),
            Ok(ModelEvent::Completed {
                response: ModelResponse::new(Vec::new(), FinishReason::Stop, None),
            }),
        ],
        vec![Ok(completed("must not run"))],
    ]);

    let (events, retry_events) =
        collect_retrying_with_events(inner.clone(), fast_retry_policy(2)).await;
    let events = events
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .expect("mixed stop should forward directly for runtime rejection");

    assert_eq!(inner.attempts_remaining(), 1);
    assert_eq!(
        events.last(),
        Some(&ModelEvent::Completed {
            response: ModelResponse::new(Vec::new(), FinishReason::Stop, None),
        })
    );
    assert!(!retry_events.iter().any(|event| matches!(
        event,
        super::ModelRetryEvent::RetryScheduled { .. }
            | super::ModelRetryEvent::RetryExhausted { .. }
    )));
}

#[tokio::test]
async fn retrying_provider_does_not_retry_empty_stop_after_visible_text_delta() {
    let empty_stop = ModelEvent::Completed {
        response: ModelResponse::new(Vec::new(), FinishReason::Stop, None),
    };
    let inner = AttemptScriptProvider::new(vec![
        vec![
            Ok(ModelEvent::Started),
            Ok(ModelEvent::OutputTextDelta {
                delta: "already visible".to_owned(),
            }),
            Ok(empty_stop.clone()),
        ],
        vec![Ok(completed("must not replay"))],
    ]);

    let (events, retry_events) =
        collect_retrying_with_events(inner.clone(), fast_retry_policy(2)).await;
    let events = events
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .expect("empty stop after visible text should forward directly");

    assert_eq!(inner.attempts_remaining(), 1);
    assert_eq!(events.last(), Some(&empty_stop));
    assert!(!retry_events.iter().any(|event| matches!(
        event,
        super::ModelRetryEvent::RetryScheduled { .. }
            | super::ModelRetryEvent::RetryExhausted { .. }
    )));
}

#[tokio::test]
async fn retrying_provider_fails_fast_on_quota_exceeded() {
    let inner = AttemptScriptProvider::new(vec![
        vec![Err(ModelError::provider(
            ProviderErrorKind::QuotaExceeded,
            "ChatGPT usage limit reached",
        ))],
        vec![Ok(completed("must not retry quota exhaustion"))],
    ]);

    let (events, retry_events) =
        collect_retrying_with_events(inner.clone(), ModelRetryPolicy::coding_agent_default()).await;

    assert_eq!(inner.attempts_remaining(), 1);
    assert!(matches!(
        events.last(),
        Some(Err(error)) if error.kind() == ProviderErrorKind::QuotaExceeded
    ));
    assert!(!retry_events.iter().any(|event| matches!(
        event,
        super::ModelRetryEvent::RetryScheduled { .. }
            | super::ModelRetryEvent::RetryExhausted { .. }
    )));
}
