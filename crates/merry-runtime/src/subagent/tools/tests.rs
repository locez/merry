mod execution;
mod schema;
mod wait_and_projection;

use crate::{
    Agent, ChildAgentFactory, ChildAgentInput, Runtime, RuntimeError, SubagentConfig,
    SubagentManager, child_agent_config,
};
use futures_util::stream;
use merry_core::{
    PendingToolCall, ProviderName, SessionId, ToolCallArguments, ToolCallId, ToolName, ToolOutput,
};
use merry_llm::{
    FinishReason, ModelCapabilities, ModelError, ModelEvent, ModelEventStream, ModelName,
    ModelOutput, ModelProvider, ModelProviderFuture, ModelRequest, ModelResponse,
    ModelStreamContext,
};
use serde_json::Value;
use std::sync::{Arc, Mutex as StdMutex};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Default)]
struct CapturingChildFactory {
    inputs: Arc<StdMutex<Vec<ChildAgentInput>>>,
    read_only_roles: Vec<String>,
}

impl CapturingChildFactory {
    fn with_read_only_roles(roles: &[&str]) -> Self {
        Self {
            inputs: Arc::new(StdMutex::new(Vec::new())),
            read_only_roles: roles.iter().map(|role| (*role).to_owned()).collect(),
        }
    }

    fn inputs(&self) -> Vec<ChildAgentInput> {
        self.inputs
            .lock()
            .expect("inputs mutex is not poisoned")
            .clone()
    }
}

impl ChildAgentFactory for CapturingChildFactory {
    fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
        self.inputs
            .lock()
            .expect("inputs mutex is not poisoned")
            .push(input.clone());

        let runtime = Runtime::builder(input.session_id)
            .task_anchor(input.task_anchor)
            .build()?;
        Ok(Agent::new(runtime, child_agent_config()))
    }

    fn is_read_only_role(&self, role: Option<&str>) -> bool {
        role.is_some_and(|name| self.read_only_roles.iter().any(|ro| ro == name))
    }
}

#[derive(Clone)]
struct GatedTextProvider {
    release: CancellationToken,
    replies: Arc<StdMutex<Vec<String>>>,
}

impl ModelProvider for GatedTextProvider {
    fn name(&self) -> &ProviderName {
        static NAME: std::sync::OnceLock<ProviderName> = std::sync::OnceLock::new();
        NAME.get_or_init(|| ProviderName::new("gated-test").expect("valid"))
    }

    fn capabilities(&self) -> &ModelCapabilities {
        static CAPS: std::sync::OnceLock<ModelCapabilities> = std::sync::OnceLock::new();
        CAPS.get_or_init(|| {
            ModelCapabilities::new(true, true, false, true, None, None).expect("valid")
        })
    }

    fn stream_model<'a>(
        &'a self,
        _request: ModelRequest,
        context: ModelStreamContext,
    ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
        let release = self.release.clone();
        let reply = self.replies.lock().expect("replies lock").remove(0);
        Box::pin(async move {
            let event_stream = stream::once(async move {
                tokio::select! {
                    () = context.cancellation_token().cancelled() => Err(ModelError::Cancelled),
                    () = release.cancelled() => Ok(ModelEvent::Completed {
                        response: ModelResponse::new(
                            vec![ModelOutput::text(&reply)],
                            FinishReason::Stop,
                            None,
                        ),
                    }),
                }
            });
            Ok(Box::pin(event_stream) as ModelEventStream)
        })
    }
}

struct GatedTextFactory {
    release: CancellationToken,
    replies: Arc<StdMutex<Vec<String>>>,
}

impl GatedTextFactory {
    fn new(release: CancellationToken, replies: Vec<&str>) -> Self {
        Self {
            release,
            replies: Arc::new(StdMutex::new(
                replies.into_iter().map(str::to_owned).collect(),
            )),
        }
    }
}

impl ChildAgentFactory for GatedTextFactory {
    fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
        let runtime = Runtime::builder(input.session_id)
            .model_provider(
                Arc::new(GatedTextProvider {
                    release: self.release.clone(),
                    replies: Arc::clone(&self.replies),
                }),
                ModelName::new("fake/child").expect("valid"),
            )
            .build()?;
        Ok(Agent::new(runtime, child_agent_config()))
    }
}

fn manager(factory: Arc<dyn ChildAgentFactory>) -> SubagentManager {
    SubagentManager::new(
        SessionId::new("parent").expect("valid session id"),
        SubagentConfig::default(),
        factory,
    )
}

fn pending_call(name: &str, arguments: Value) -> PendingToolCall {
    PendingToolCall::new(
        ToolCallId::new("call-1").expect("valid call id"),
        ToolName::new(name).expect("valid tool name"),
        ToolCallArguments::try_from(arguments).expect("object arguments"),
    )
}

const NOISY_STATUS_KEYS: [&str; 11] = [
    "display_name",
    "task_id",
    "task_anchor",
    "read_scope",
    "output_paths",
    "summary",
    "turns_used",
    "tool_calls",
    "elapsed_ms",
    "raw_output_bytes",
    "usage",
];

fn assert_no_noisy_keys(payload: &Value) {
    match payload {
        Value::Object(map) => {
            for (key, value) in map {
                assert!(
                    !NOISY_STATUS_KEYS.contains(&key.as_str()),
                    "slim LLM tool output must not serialize key {key:?}: {payload}"
                );
                assert_no_noisy_keys(value);
            }
        }
        Value::Array(items) => {
            for item in items {
                assert_no_noisy_keys(item);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

fn outcome_json(outcome: &crate::ToolExecutionOutcome) -> Value {
    let ToolOutput::Json { json } = outcome.content() else {
        panic!("expected JSON tool outcome");
    };
    serde_json::from_str(json).expect("outcome contains valid JSON")
}
