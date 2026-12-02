//! Deterministic model provider utilities for tests.

use crate::{
    ModelCapabilities, ModelError, ModelEvent, ModelEventStream, ModelProvider,
    ModelProviderFuture, ModelRequest, ModelStreamContext, ProviderErrorKind,
};
use futures_core::Stream;
use merry_core::ProviderName;
use std::{
    collections::VecDeque,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

/// Deterministic fake provider that replays scripted stream items.
#[derive(Debug, Clone)]
pub struct FakeModelProvider {
    name: ProviderName,
    capabilities: ModelCapabilities,
    script: FakeProviderScript,
    recorded_requests: Arc<Mutex<Vec<ModelRequest>>>,
    recorded_contexts: Arc<Mutex<Vec<ModelStreamContext>>>,
}

impl FakeModelProvider {
    /// Creates a fake provider from scripted stream items.
    pub fn new(script: Vec<Result<ModelEvent, ModelError>>) -> Self {
        Self::with_capabilities(
            script,
            ModelCapabilities::new(true, true, false, true, None, None)
                .expect("static capabilities are valid"),
        )
    }

    /// Creates a fake provider from scripted stream items and explicit capabilities.
    pub fn with_capabilities(
        script: Vec<Result<ModelEvent, ModelError>>,
        capabilities: ModelCapabilities,
    ) -> Self {
        Self::from_script(
            FakeProviderScript::Repeat(Arc::new(
                script.into_iter().map(FakeStreamItem::from).collect(),
            )),
            capabilities,
        )
    }

    /// Creates a fake provider that consumes one scripted stream per model turn.
    ///
    /// This is useful for deterministic multi-turn tests where a tool result or
    /// another continuation causes the runtime to open a new provider stream.
    pub fn new_turns(turns: Vec<Vec<Result<ModelEvent, ModelError>>>) -> Self {
        Self::with_turns_and_capabilities(
            turns,
            ModelCapabilities::new(true, true, false, true, None, None)
                .expect("static capabilities are valid"),
        )
    }

    /// Creates a per-turn fake provider with explicit capabilities.
    pub fn with_turns_and_capabilities(
        turns: Vec<Vec<Result<ModelEvent, ModelError>>>,
        capabilities: ModelCapabilities,
    ) -> Self {
        let turns = turns
            .into_iter()
            .map(|turn| {
                Arc::new(
                    turn.into_iter()
                        .map(FakeStreamItem::from)
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        Self::from_script(
            FakeProviderScript::Turns(Arc::new(Mutex::new(turns))),
            capabilities,
        )
    }

    fn from_script(script: FakeProviderScript, capabilities: ModelCapabilities) -> Self {
        Self {
            name: ProviderName::new("fake-model-provider").expect("static provider name is valid"),
            capabilities,
            script,
            recorded_requests: Arc::new(Mutex::new(Vec::new())),
            recorded_contexts: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Returns the requests recorded after non-cancelled setup.
    #[must_use]
    pub fn recorded_requests(&self) -> Vec<ModelRequest> {
        self.recorded_requests
            .lock()
            .expect("fake provider request mutex should not be poisoned")
            .clone()
    }

    /// Returns the stream contexts recorded after non-cancelled setup.
    #[must_use]
    pub fn recorded_contexts(&self) -> Vec<ModelStreamContext> {
        self.recorded_contexts
            .lock()
            .expect("fake provider context mutex should not be poisoned")
            .clone()
    }

    fn next_script(&self) -> Result<Arc<Vec<FakeStreamItem>>, ModelError> {
        match &self.script {
            FakeProviderScript::Repeat(script) => Ok(Arc::clone(script)),
            FakeProviderScript::Turns(turns) => {
                let mut turns = turns.lock().map_err(|_| {
                    ModelError::provider(
                        ProviderErrorKind::Other,
                        "fake provider turn script mutex was poisoned",
                    )
                })?;
                turns.pop_front().ok_or_else(|| {
                    ModelError::invalid_request("fake provider turn script was exhausted")
                })
            }
        }
    }
}

impl ModelProvider for FakeModelProvider {
    fn name(&self) -> &ProviderName {
        &self.name
    }

    fn capabilities(&self) -> &ModelCapabilities {
        &self.capabilities
    }

    fn stream_model<'a>(
        &'a self,
        request: ModelRequest,
        context: ModelStreamContext,
    ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
        Box::pin(async move {
            if context.cancellation_token().is_cancelled() {
                return Err(ModelError::Cancelled);
            }

            let script = self.next_script()?;

            self.recorded_requests
                .lock()
                .expect("fake provider request mutex should not be poisoned")
                .push(request);
            self.recorded_contexts
                .lock()
                .expect("fake provider context mutex should not be poisoned")
                .push(context.clone());

            let stream = FakeEventStream {
                script,
                index: 0,
                completed: false,
                cancellation_token: context.cancellation_token().clone(),
            };

            let stream: ModelEventStream = Box::pin(stream);
            Ok(stream)
        })
    }
}

#[derive(Debug, Clone)]
enum FakeProviderScript {
    Repeat(Arc<Vec<FakeStreamItem>>),
    Turns(Arc<Mutex<VecDeque<Arc<Vec<FakeStreamItem>>>>>),
}

#[derive(Debug, Clone)]
enum FakeStreamItem {
    Event(ModelEvent),
    Error(FakeErrorItem),
}

#[derive(Debug, Clone)]
enum FakeErrorItem {
    InvalidRequest(String),
    Cancelled,
    Provider(ProviderErrorKind, String),
}

impl From<Result<ModelEvent, ModelError>> for FakeStreamItem {
    fn from(item: Result<ModelEvent, ModelError>) -> Self {
        match item {
            Ok(event) => Self::Event(event),
            Err(ModelError::InvalidRequest { reason }) => {
                Self::Error(FakeErrorItem::InvalidRequest(reason))
            }
            Err(ModelError::Cancelled) => Self::Error(FakeErrorItem::Cancelled),
            Err(ModelError::Provider { kind, message, .. }) => {
                Self::Error(FakeErrorItem::Provider(kind, message))
            }
        }
    }
}

impl FakeErrorItem {
    fn into_model_error(self) -> ModelError {
        match self {
            Self::InvalidRequest(reason) => ModelError::invalid_request(reason),
            Self::Cancelled => ModelError::Cancelled,
            Self::Provider(kind, message) => ModelError::provider(kind, message),
        }
    }
}

struct FakeEventStream {
    script: Arc<Vec<FakeStreamItem>>,
    index: usize,
    completed: bool,
    cancellation_token: tokio_util::sync::CancellationToken,
}

impl Stream for FakeEventStream {
    type Item = Result<ModelEvent, ModelError>;

    fn poll_next(mut self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.completed {
            return Poll::Ready(None);
        }

        if self.cancellation_token.is_cancelled() {
            self.completed = true;
            return Poll::Ready(Some(Err(ModelError::Cancelled)));
        }

        let item = match self.script.get(self.index).cloned() {
            Some(item) => item,
            None => {
                self.completed = true;
                return Poll::Ready(None);
            }
        };
        self.index += 1;

        match item {
            FakeStreamItem::Event(event) => {
                if matches!(event, ModelEvent::Completed { .. }) {
                    self.completed = true;
                }
                Poll::Ready(Some(Ok(event)))
            }
            FakeStreamItem::Error(error) => {
                self.completed = true;
                Poll::Ready(Some(Err(error.into_model_error())))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::FakeModelProvider;
    use crate::{
        FinishReason, GenerationConfig, ModelContent, ModelError, ModelEvent, ModelMessage,
        ModelMessageRole, ModelName, ModelOutput, ModelProvider, ModelRequest, ModelResponse,
        ModelStreamContext, ProviderErrorKind, Usage,
    };
    use futures_executor::block_on;
    use futures_util::TryStreamExt;
    use merry_core::{ToolInputSchema, ToolName, ToolSpec};
    use schemars::Schema;
    use serde_json::json;

    fn weather_tool() -> ToolSpec {
        let schema = Schema::try_from(json!({
            "type": "object",
            "properties": {
                "city": { "type": "string" }
            },
            "required": ["city"]
        }))
        .expect("test schema should be a JSON schema");

        ToolSpec::new(
            ToolName::new("lookup_weather").expect("valid tool name"),
            "Look up weather for a city",
            ToolInputSchema::new(schema).expect("valid object schema"),
        )
        .expect("valid tool spec")
    }

    fn request_with_tools(tools: Vec<ToolSpec>) -> ModelRequest {
        ModelRequest::new(
            ModelName::new("fake/model").expect("valid model name"),
            vec![
                ModelMessage::new(
                    ModelMessageRole::User,
                    ModelContent::text("hello").expect("valid content"),
                )
                .expect("valid message"),
            ],
            tools,
            GenerationConfig::default(),
        )
        .expect("valid request")
    }

    fn request() -> ModelRequest {
        request_with_tools(Vec::new())
    }

    #[test]
    fn fake_provider_replays_scripted_events_in_order() {
        let response = ModelResponse::new(
            vec![ModelOutput::text("hello")],
            FinishReason::Stop,
            Some(Usage::new(3, 1)),
        );
        let provider = FakeModelProvider::new(vec![
            Ok(ModelEvent::Started),
            Ok(ModelEvent::OutputTextDelta {
                delta: "hel".to_owned(),
            }),
            Ok(ModelEvent::OutputTextDelta {
                delta: "lo".to_owned(),
            }),
            Ok(ModelEvent::Completed {
                response: response.clone(),
            }),
            Ok(ModelEvent::OutputTextDelta {
                delta: "must not emit".to_owned(),
            }),
        ]);

        let stream = block_on(provider.stream_model(request(), ModelStreamContext::default()))
            .expect("fake setup should succeed");
        let events: Vec<ModelEvent> =
            block_on(stream.try_collect()).expect("fake stream should succeed");

        assert_eq!(
            events,
            vec![
                ModelEvent::Started,
                ModelEvent::OutputTextDelta {
                    delta: "hel".to_owned()
                },
                ModelEvent::OutputTextDelta {
                    delta: "lo".to_owned()
                },
                ModelEvent::Completed { response },
            ]
        );
        assert_eq!(provider.recorded_requests().len(), 1);
    }

    #[test]
    fn fake_provider_records_requests_with_tool_specs_unchanged() {
        let provider = FakeModelProvider::new(vec![Ok(ModelEvent::Started)]);
        let tool = weather_tool();

        let stream = block_on(provider.stream_model(
            request_with_tools(vec![tool.clone()]),
            ModelStreamContext::default(),
        ))
        .expect("fake setup should succeed");
        let events: Vec<ModelEvent> =
            block_on(stream.try_collect()).expect("fake stream should succeed");

        assert_eq!(events, vec![ModelEvent::Started]);
        let recorded_requests = provider.recorded_requests();
        assert_eq!(recorded_requests.len(), 1);
        assert_eq!(recorded_requests[0].tools(), &[tool]);
    }

    #[test]
    fn fake_provider_consumes_one_turn_script_per_request() {
        let first = ModelResponse::new(vec![ModelOutput::text("first")], FinishReason::Stop, None);
        let second =
            ModelResponse::new(vec![ModelOutput::text("second")], FinishReason::Stop, None);
        let provider = FakeModelProvider::new_turns(vec![
            vec![Ok(ModelEvent::Completed { response: first })],
            vec![Ok(ModelEvent::Completed { response: second })],
        ]);

        let first_stream =
            block_on(provider.stream_model(request(), ModelStreamContext::default()))
                .expect("first fake setup should succeed");
        let first_events: Vec<ModelEvent> =
            block_on(first_stream.try_collect()).expect("first fake stream should succeed");
        let second_stream =
            block_on(provider.stream_model(request(), ModelStreamContext::default()))
                .expect("second fake setup should succeed");
        let second_events: Vec<ModelEvent> =
            block_on(second_stream.try_collect()).expect("second fake stream should succeed");

        assert!(matches!(
            first_events.as_slice(),
            [ModelEvent::Completed { response }] if response.outputs() == [ModelOutput::text("first")]
        ));
        assert!(matches!(
            second_events.as_slice(),
            [ModelEvent::Completed { response }] if response.outputs() == [ModelOutput::text("second")]
        ));
        assert_eq!(provider.recorded_requests().len(), 2);
    }

    #[test]
    fn fake_provider_can_emit_deterministic_stream_error() {
        let provider = FakeModelProvider::new(vec![Err(ModelError::provider(
            ProviderErrorKind::Protocol,
            "fixture protocol failure",
        ))]);

        let stream = block_on(provider.stream_model(request(), ModelStreamContext::default()))
            .expect("fake setup should succeed");
        let error = block_on(stream.try_collect::<Vec<_>>()).expect_err("stream should fail");

        assert_eq!(error.kind(), ProviderErrorKind::Protocol);
        assert!(error.to_string().contains("fixture protocol failure"));
        assert_eq!(provider.recorded_requests().len(), 1);
    }

    #[test]
    fn fake_provider_cancellation_before_setup_records_no_side_effects() {
        let provider = FakeModelProvider::new(vec![Ok(ModelEvent::Started)]);
        let context = ModelStreamContext::default();
        context.cancellation_token().cancel();

        let result = block_on(provider.stream_model(request(), context));
        let error = match result {
            Ok(_) => panic!("cancelled setup should fail deterministically"),
            Err(error) => error,
        };

        assert!(matches!(error, ModelError::Cancelled));
        assert!(provider.recorded_requests().is_empty());
    }
}
