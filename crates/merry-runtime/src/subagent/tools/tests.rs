mod execution;
mod schema;
mod wait_and_projection;

use crate::subagent::test_support::{
    ChildAgentFactory, ChildAgentInput, FakeModelProvider, GatedStep, GatedStepProvider,
    ProviderChildFactory, SubagentConfig, SubagentManager, child_factory, text_event,
    tool_call_event, wrap_child_agent,
};
use crate::{Agent, Runtime, RuntimeError};
use merry_core::{PendingToolCall, SessionId, ToolCallArguments, ToolCallId, ToolName, ToolOutput};
use serde_json::Value;
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::Notify;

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
        self.inputs.lock().expect("inputs lock").clone()
    }
}

impl ChildAgentFactory for CapturingChildFactory {
    fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
        self.inputs.lock().expect("inputs lock").push(input.clone());
        let runtime = Runtime::builder(input.session_id)
            .task_anchor(input.task_anchor)
            .build()?;
        Ok(wrap_child_agent(runtime))
    }

    fn is_read_only_role(&self, role: Option<&str>) -> bool {
        role.is_some_and(|name| self.read_only_roles.iter().any(|ro| ro == name))
    }
}

fn gated_text_factory(
    entered: Option<Arc<Notify>>,
    release: Arc<Notify>,
    replies: &[&str],
) -> Arc<dyn ChildAgentFactory> {
    Arc::new(ProviderChildFactory::new(Arc::new(
        GatedStepProvider::gated_texts(entered, release, replies),
    )))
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

const ALWAYS_NOISY_STATUS_KEYS: [&str; 14] = [
    "display_name",
    "task_id",
    "task_anchor",
    "read_scope",
    "write_scope",
    "summary",
    "turns_used",
    "tool_calls",
    "elapsed_ms",
    "raw_output_bytes",
    "usage",
    "last_output_rate",
    "reasoning_effort",
    "context_window_tokens",
];

fn assert_no_noisy_keys(payload: &Value) {
    match payload {
        Value::Object(map) => {
            let allows_diagnostic_model = matches!(
                map.get("status").and_then(Value::as_str),
                Some("blocked" | "failed")
            );
            for (key, value) in map {
                assert!(
                    !ALWAYS_NOISY_STATUS_KEYS.contains(&key.as_str()),
                    "slim LLM tool output must not serialize key {key:?}: {payload}"
                );
                if key == "model" {
                    assert!(
                        allows_diagnostic_model,
                        "slim LLM tool output may include `model` only on blocked/failed statuses: {payload}"
                    );
                }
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
