//! Deterministic native factories used by Python parity tests.

mod session_store;

use crate::{
    agent::PyAgent,
    error,
    session_store::{self as store_bridge, ConfiguredStore},
};
use merry::events::{ModelUsage, ProviderName, SessionId, ToolInputSchema, ToolName, ToolSpec};
use merry::{
    AgentBuilder, GenerationConfig, ModelName, ParallelToolCalls, ReasoningEffort,
    binding::config as binding_config,
};
use merry_llm::testing::FakeModelProvider;
use merry_llm::{
    FinishReason, ModelCapabilities, ModelError, ModelEvent, ModelEventStream, ModelOutput,
    ModelProvider, ModelProviderFuture, ModelRequest, ModelResponse, ModelStreamContext,
    ModelToolCall, ModelToolCallId, ToolArguments,
};
use pyo3::{prelude::*, types::PyModule};
use schemars::Schema;
use serde::Deserialize;
use serde_json::Value;
use std::sync::{Arc, Mutex};

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<PyRecordedRequests>()?;
    module.add_function(wrap_pyfunction!(test_agent_with_fake_response, module)?)?;
    module.add_function(wrap_pyfunction!(
        test_agent_with_streamed_text_delta,
        module
    )?)?;
    module.add_function(wrap_pyfunction!(
        test_agent_with_scripted_tool_call,
        module
    )?)?;
    module.add_function(wrap_pyfunction!(
        test_agent_with_parallel_tool_calls,
        module
    )?)?;
    module.add_function(wrap_pyfunction!(test_agent_with_final_output, module)?)?;
    module.add_function(wrap_pyfunction!(test_agent_with_pending_response, module)?)?;
    module.add_function(wrap_pyfunction!(test_agent_with_scripted_turns, module)?)?;
    module.add_function(wrap_pyfunction!(test_agent_echoing_request, module)?)?;
    module.add_function(wrap_pyfunction!(test_agent_with_context_and_hooks, module)?)?;
    module.add_function(wrap_pyfunction!(test_agent_for_compaction, module)?)?;
    session_store::register(module)?;
    Ok(())
}

#[pyfunction]
fn test_agent_with_fake_response(session_id: String, final_text: String) -> PyResult<PyAgent> {
    let provider = Arc::new(FakeModelProvider::new(vec![Ok(ModelEvent::Completed {
        response: ModelResponse::new(
            vec![ModelOutput::text(&final_text)],
            FinishReason::Stop,
            None,
        ),
    })]));
    build_agent(session_id, provider)
}

#[pyfunction]
fn test_agent_with_streamed_text_delta(
    session_id: String,
    delta: String,
    final_text: String,
) -> PyResult<PyAgent> {
    let provider = Arc::new(FakeModelProvider::new(vec![
        Ok(ModelEvent::OutputTextDelta { delta }),
        Ok(ModelEvent::Completed {
            response: ModelResponse::new(
                vec![ModelOutput::text(&final_text)],
                FinishReason::Stop,
                None,
            ),
        }),
    ]));
    build_agent(session_id, provider)
}

#[pyfunction]
fn test_agent_with_scripted_tool_call(
    session_id: String,
    tool_name: String,
    arguments_json: String,
    final_text: String,
) -> PyResult<PyAgent> {
    let session_id = SessionId::new(&session_id)
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    let model_name = ModelName::new("fake-model")
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    let tool_name = ToolName::new(&tool_name)
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    let arguments = parse_tool_arguments(&arguments_json)?;
    let call_id = ModelToolCallId::new("test-call")
        .map_err(|error| error::protocol_message_to_py(error.to_string()))?;
    let call = ModelToolCall::new(call_id, tool_name.clone(), arguments);
    let first_turn = vec![Ok(ModelEvent::Completed {
        response: ModelResponse::new(
            vec![ModelOutput::tool_call(call)],
            FinishReason::ToolCalls,
            None,
        ),
    })];
    let second_turn = vec![Ok(ModelEvent::Completed {
        response: ModelResponse::new(
            vec![ModelOutput::text(&final_text)],
            FinishReason::Stop,
            None,
        ),
    })];
    let provider = Arc::new(FakeModelProvider::new_turns(vec![first_turn, second_turn]));
    let spec = permissive_bridge_tool(tool_name)?;
    let agent = AgentBuilder::new(session_id)
        .model_provider(provider, model_name)
        .bridge_tool(
            spec.name().clone(),
            spec.description(),
            spec.input_schema().clone(),
        )
        .map_err(error::agent_build_error_to_py)?
        .build()
        .map_err(error::agent_build_error_to_py)?;
    Ok(PyAgent::new(agent, None))
}

#[derive(Deserialize)]
struct ScriptedCallSpec {
    id: String,
    name: String,
    arguments: Value,
}

#[pyfunction]
fn test_agent_with_parallel_tool_calls(
    session_id: String,
    calls_json: String,
    final_text: String,
) -> PyResult<PyAgent> {
    let session_id = SessionId::new(&session_id)
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    let model_name = ModelName::new("fake-model")
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    let specs = serde_json::from_str::<Vec<ScriptedCallSpec>>(&calls_json)
        .map_err(|error| error::protocol_message_to_py(error.to_string()))?;

    let mut outputs = Vec::with_capacity(specs.len());
    let mut registered_names = std::collections::BTreeSet::new();
    let mut builder = AgentBuilder::new(session_id);

    for item in specs {
        let tool_name = ToolName::new(&item.name)
            .map_err(|error| error::config_message_to_py(error.to_string()))?;
        let call_id = ModelToolCallId::new(&item.id)
            .map_err(|error| error::protocol_message_to_py(error.to_string()))?;
        let arguments = ToolArguments::try_from(item.arguments)
            .map_err(|error| error::protocol_message_to_py(error.to_string()))?;
        if registered_names.insert(tool_name.clone()) {
            let spec = permissive_bridge_tool(tool_name.clone())?;
            builder = builder
                .bridge_tool(
                    spec.name().clone(),
                    spec.description(),
                    spec.input_schema().clone(),
                )
                .map_err(error::agent_build_error_to_py)?;
        }
        outputs.push(ModelOutput::tool_call(ModelToolCall::new(
            call_id, tool_name, arguments,
        )));
    }

    let first_turn = vec![Ok(ModelEvent::Completed {
        response: ModelResponse::new(outputs, FinishReason::ToolCalls, None),
    })];
    let second_turn = vec![Ok(ModelEvent::Completed {
        response: ModelResponse::new(
            vec![ModelOutput::text(&final_text)],
            FinishReason::Stop,
            None,
        ),
    })];
    let provider = Arc::new(FakeModelProvider::new_turns(vec![first_turn, second_turn]));
    let agent = builder
        .model_provider(provider, model_name)
        .build()
        .map_err(error::agent_build_error_to_py)?;
    Ok(PyAgent::new(agent, None))
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ScriptedTurnSpec {
    Text { text: String },
    ToolCalls { calls: Vec<ScriptedCallSpec> },
}

pub(super) fn build_scripted_turns_builder(
    py: Python<'_>,
    session_id: String,
    turns_json: String,
    tool_names: Vec<String>,
    session_store: Option<Bound<'_, PyAny>>,
    session_lock: bool,
) -> PyResult<(AgentBuilder, Option<ConfiguredStore>)> {
    let session_id = SessionId::new(&session_id)
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    let model_name = ModelName::new("fake-model")
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    let turn_specs = serde_json::from_str::<Vec<ScriptedTurnSpec>>(&turns_json)
        .map_err(|error| error::protocol_message_to_py(error.to_string()))?;

    let mut turns = Vec::with_capacity(turn_specs.len());
    for spec in turn_specs {
        let turn = match spec {
            ScriptedTurnSpec::Text { text } => vec![Ok(ModelEvent::Completed {
                response: ModelResponse::new(
                    vec![ModelOutput::text(&text)],
                    FinishReason::Stop,
                    None,
                ),
            })],
            ScriptedTurnSpec::ToolCalls { calls } => {
                let mut outputs = Vec::with_capacity(calls.len());
                for item in calls {
                    let tool_name = ToolName::new(&item.name)
                        .map_err(|error| error::config_message_to_py(error.to_string()))?;
                    let call_id = ModelToolCallId::new(&item.id)
                        .map_err(|error| error::protocol_message_to_py(error.to_string()))?;
                    let arguments = ToolArguments::try_from(item.arguments)
                        .map_err(|error| error::protocol_message_to_py(error.to_string()))?;
                    outputs.push(ModelOutput::tool_call(ModelToolCall::new(
                        call_id, tool_name, arguments,
                    )));
                }
                vec![Ok(ModelEvent::Completed {
                    response: ModelResponse::new(outputs, FinishReason::ToolCalls, None),
                })]
            }
        };
        turns.push(turn);
    }

    let provider = Arc::new(FakeModelProvider::new_turns(turns));
    let mut builder = AgentBuilder::new(session_id)
        .model_provider(provider, model_name)
        .session_lock(session_lock);
    for raw_name in tool_names {
        let tool_name = ToolName::new(&raw_name)
            .map_err(|error| error::config_message_to_py(error.to_string()))?;
        let spec = permissive_bridge_tool(tool_name)?;
        builder = builder
            .bridge_tool(
                spec.name().clone(),
                spec.description(),
                spec.input_schema().clone(),
            )
            .map_err(error::agent_build_error_to_py)?;
    }
    let configured_store = session_store
        .as_ref()
        .map(|obj| store_bridge::resolve_configured_store(py, obj, None))
        .transpose()?;
    if let Some(store) = &configured_store {
        builder = builder.session_store(store.store());
    }
    Ok((builder, configured_store))
}

#[pyfunction]
#[pyo3(signature = (session_id, turns_json, tool_names, session_store=None, session_lock=true))]
fn test_agent_with_scripted_turns(
    py: Python<'_>,
    session_id: String,
    turns_json: String,
    tool_names: Vec<String>,
    session_store: Option<Bound<'_, PyAny>>,
    session_lock: bool,
) -> PyResult<PyAgent> {
    let (builder, configured_store) = build_scripted_turns_builder(
        py,
        session_id,
        turns_json,
        tool_names,
        session_store,
        session_lock,
    )?;
    let agent = py
        .detach(move || builder.build())
        .map_err(error::agent_build_error_to_py)?;
    Ok(PyAgent::new(agent, configured_store))
}

// Keep test-only PyO3 factory scalar-only to mirror PyAgentBuilder's ABI.
#[allow(clippy::too_many_arguments)]
#[pyfunction]
#[pyo3(signature = (
    session_id,
    turns_json,
    tool_names,
    provider_context_window_tokens=None,
    explicit_context_window_tokens=None,
    hook_subscriptions_json=None,
    max_model_turns=None,
))]
fn test_agent_with_context_and_hooks(
    session_id: String,
    turns_json: String,
    tool_names: Vec<String>,
    provider_context_window_tokens: Option<u64>,
    explicit_context_window_tokens: Option<u64>,
    hook_subscriptions_json: Option<String>,
    max_model_turns: Option<usize>,
) -> PyResult<PyAgent> {
    let session_id = SessionId::new(&session_id)
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    let model_name = ModelName::new("fake-model")
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    let turn_specs = serde_json::from_str::<Vec<ScriptedTurnSpec>>(&turns_json)
        .map_err(|error| error::protocol_message_to_py(error.to_string()))?;

    let mut turns = Vec::with_capacity(turn_specs.len());
    for spec in turn_specs {
        let usage = Some(ModelUsage::new(100, 25));
        let turn = match spec {
            ScriptedTurnSpec::Text { text } => vec![Ok(ModelEvent::Completed {
                response: ModelResponse::new(
                    vec![ModelOutput::text(&text)],
                    FinishReason::Stop,
                    usage,
                ),
            })],
            ScriptedTurnSpec::ToolCalls { calls } => {
                let mut outputs = Vec::with_capacity(calls.len());
                for item in calls {
                    let tool_name = ToolName::new(&item.name)
                        .map_err(|error| error::config_message_to_py(error.to_string()))?;
                    let call_id = ModelToolCallId::new(&item.id)
                        .map_err(|error| error::protocol_message_to_py(error.to_string()))?;
                    let arguments = ToolArguments::try_from(item.arguments)
                        .map_err(|error| error::protocol_message_to_py(error.to_string()))?;
                    outputs.push(ModelOutput::tool_call(ModelToolCall::new(
                        call_id, tool_name, arguments,
                    )));
                }
                vec![Ok(ModelEvent::Completed {
                    response: ModelResponse::new(outputs, FinishReason::ToolCalls, usage),
                })]
            }
        };
        turns.push(turn);
    }

    let mut capabilities = ModelCapabilities::new(true, true, true, true, None, None)
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    if let Some(tokens) = provider_context_window_tokens {
        let tokens = std::num::NonZeroU64::new(tokens).ok_or_else(|| {
            error::config_message_to_py("provider_context_window_tokens must be greater than zero")
        })?;
        capabilities = capabilities.with_max_input_tokens(tokens);
    }
    let provider = Arc::new(FakeModelProvider::with_turns_and_capabilities(
        turns,
        capabilities,
    ));
    let mut builder = AgentBuilder::new(session_id).model_provider(provider, model_name);
    if let Some(tokens) = explicit_context_window_tokens {
        let tokens = std::num::NonZeroU64::new(tokens).ok_or_else(|| {
            error::config_message_to_py("explicit_context_window_tokens must be greater than zero")
        })?;
        builder = builder.context_window_tokens(tokens);
    }
    if let Some(turns_limit) = max_model_turns {
        let loop_cfg = merry::AgentLoopConfig::new(turns_limit)
            .map_err(|error| error::config_message_to_py(error.to_string()))?;
        builder = builder.loop_config(loop_cfg);
    }
    if let Some(subs_json) = hook_subscriptions_json {
        let subs = crate::protocol::parse_hook_subscriptions(&subs_json)
            .map_err(error::config_message_to_py)?;
        if !subs.is_empty() {
            builder = builder.bridge_hook_subscriptions(subs);
        }
    }
    for raw_name in tool_names {
        let tool_name = ToolName::new(&raw_name)
            .map_err(|error| error::config_message_to_py(error.to_string()))?;
        let spec = permissive_bridge_tool(tool_name)?;
        builder = builder
            .bridge_tool(
                spec.name().clone(),
                spec.description(),
                spec.input_schema().clone(),
            )
            .map_err(error::agent_build_error_to_py)?;
    }
    let agent = builder.build().map_err(error::agent_build_error_to_py)?;
    Ok(PyAgent::new(agent, None))
}

// Keep the test-only PyO3 factory scalar-only to mirror PyAgentBuilder's ABI.
#[allow(clippy::too_many_arguments)]
#[pyfunction]
#[pyo3(signature = (session_id, base_instructions, progress_commentary, progress_commentary_instructions, stable_blocks, max_output_tokens, parallel_tool_calls, reasoning_effort, reasoning_visibility=None))]
fn test_agent_echoing_request(
    session_id: String,
    base_instructions: Option<String>,
    progress_commentary: Option<bool>,
    progress_commentary_instructions: Option<String>,
    stable_blocks: Vec<(String, String)>,
    max_output_tokens: Option<u64>,
    parallel_tool_calls: Option<String>,
    reasoning_effort: Option<String>,
    reasoning_visibility: Option<String>,
) -> PyResult<PyAgent> {
    let session_id = SessionId::new(&session_id)
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    let model_name = ModelName::new("echo-model")
        .map_err(|error| error::config_message_to_py(error.to_string()))?;

    let profile = merry::binding::config::build_prompt_profile(
        base_instructions,
        progress_commentary_instructions,
        stable_blocks,
        reasoning_visibility.as_deref(),
    )
    .map_err(error::config_message_to_py)?;

    let parallel = match parallel_tool_calls.as_deref() {
        None | Some("auto") => ParallelToolCalls::Auto,
        Some("enabled") => ParallelToolCalls::Enabled,
        Some("disabled") => ParallelToolCalls::Disabled,
        Some(other) => {
            return Err(error::config_message_to_py(format!(
                "unsupported parallel_tool_calls mode: {other}"
            )));
        }
    };
    let reasoning = reasoning_effort
        .as_deref()
        .map(ReasoningEffort::new)
        .transpose()
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    let generation = GenerationConfig::new(max_output_tokens, false)
        .map_err(|error| error::config_message_to_py(error.to_string()))?
        .with_parallel_tool_calls(parallel)
        .with_reasoning_effort(reasoning);

    let mut builder = AgentBuilder::new(session_id)
        .model_provider(Arc::new(EchoRequestProvider::new()), model_name)
        .prompt_profile(profile)
        .generation_config(generation);
    if let Some(enabled) = progress_commentary {
        builder = builder.progress_commentary(enabled);
    }
    let agent = builder.build().map_err(error::agent_build_error_to_py)?;
    Ok(PyAgent::new(agent, None))
}

#[pyfunction]
fn test_agent_with_final_output(
    session_id: String,
    arguments_json: String,
    final_text: String,
) -> PyResult<PyAgent> {
    let session_id = SessionId::new(&session_id)
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    let model_name = ModelName::new("fake-model")
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    let tool_name = ToolName::new(merry::FINAL_OUTPUT_TOOL_NAME)
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    let arguments = parse_tool_arguments(&arguments_json)?;
    let call_id = ModelToolCallId::new("test-final-output-call")
        .map_err(|error| error::protocol_message_to_py(error.to_string()))?;
    let call = ModelToolCall::new(call_id, tool_name, arguments);
    let provider = Arc::new(FakeModelProvider::new(vec![Ok(ModelEvent::Completed {
        response: ModelResponse::new(
            vec![ModelOutput::tool_call(call)],
            FinishReason::ToolCalls,
            None,
        ),
    })]));
    let agent = AgentBuilder::new(session_id)
        .model_provider(provider, model_name)
        .build()
        .map_err(error::agent_build_error_to_py)?;
    let _ = final_text;
    Ok(PyAgent::new(agent, None))
}

#[pyfunction]
fn test_agent_with_pending_response(session_id: String) -> PyResult<PyAgent> {
    let session_id = SessionId::new(&session_id)
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    let model_name = ModelName::new("pending-model")
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    let agent = AgentBuilder::new(session_id)
        .model_provider(Arc::new(PendingProvider::new()), model_name)
        .build()
        .map_err(error::agent_build_error_to_py)?;
    Ok(PyAgent::new(agent, None))
}

fn build_agent(session_id: String, provider: Arc<FakeModelProvider>) -> PyResult<PyAgent> {
    let session_id = SessionId::new(&session_id)
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    let model_name = ModelName::new("fake-model")
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    let agent = AgentBuilder::new(session_id)
        .model_provider(provider, model_name)
        .build()
        .map_err(error::agent_build_error_to_py)?;
    Ok(PyAgent::new(agent, None))
}

fn parse_tool_arguments(arguments_json: &str) -> PyResult<ToolArguments> {
    let arguments = serde_json::from_str::<Value>(arguments_json)
        .map_err(|error| error::protocol_message_to_py(error.to_string()))?;
    ToolArguments::try_from(arguments)
        .map_err(|error| error::protocol_message_to_py(error.to_string()))
}

fn permissive_bridge_tool(tool_name: ToolName) -> PyResult<ToolSpec> {
    let schema = Schema::try_from(serde_json::json!({
        "type": "object",
        "additionalProperties": true
    }))
    .map_err(|error| error::protocol_message_to_py(error.to_string()))?;
    let schema = ToolInputSchema::new(schema)
        .map_err(|error| error::protocol_message_to_py(error.to_string()))?;
    ToolSpec::new(tool_name, "Test bridge tool.", schema)
        .map_err(|error| error::protocol_message_to_py(error.to_string()))
}

struct PendingProvider {
    name: ProviderName,
    capabilities: ModelCapabilities,
}

impl PendingProvider {
    fn new() -> Self {
        Self {
            name: ProviderName::new("pending-test-provider")
                .expect("static provider name should be valid"),
            capabilities: ModelCapabilities::new(true, true, false, false, None, None)
                .expect("static provider capabilities should be valid"),
        }
    }
}

impl ModelProvider for PendingProvider {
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
        Box::pin(async {
            let stream: ModelEventStream = Box::pin(futures_util::stream::pending());
            Ok(stream)
        })
    }
}

struct EchoRequestProvider {
    name: ProviderName,
    capabilities: ModelCapabilities,
}

impl EchoRequestProvider {
    fn new() -> Self {
        Self {
            name: ProviderName::new("echo-test-provider")
                .expect("static provider name should be valid"),
            capabilities: ModelCapabilities::new(true, true, false, false, None, None)
                .expect("static provider capabilities should be valid"),
        }
    }
}

impl ModelProvider for EchoRequestProvider {
    fn name(&self) -> &ProviderName {
        &self.name
    }

    fn capabilities(&self) -> &ModelCapabilities {
        &self.capabilities
    }

    fn stream_model<'a>(
        &'a self,
        request: ModelRequest,
        _context: ModelStreamContext,
    ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
        Box::pin(async move {
            let stable_prefix: Vec<&str> = request
                .stable_prefix_messages()
                .iter()
                .map(|message| message.content().as_text())
                .collect();
            let payload = serde_json::json!({
                "stable_prefix": stable_prefix,
                "generation": request.generation(),
            });
            let text = payload.to_string();
            let stream: ModelEventStream = Box::pin(futures_util::stream::iter(vec![Ok(
                ModelEvent::Completed {
                    response: ModelResponse::new(
                        vec![ModelOutput::text(&text)],
                        FinishReason::Stop,
                        None,
                    ),
                },
            )]));
            Ok(stream)
        })
    }
}

#[pyclass(name = "RecordedRequests")]
pub(super) struct PyRecordedRequests {
    records: Arc<Mutex<Vec<Value>>>,
}

#[pymethods]
impl PyRecordedRequests {
    fn requests_json(&self) -> PyResult<String> {
        let guard = self
            .records
            .lock()
            .map_err(|_| error::run_state_message_to_py("recorded requests lock poisoned"))?;
        serde_json::to_string(&*guard).map_err(error::serialization_error_to_py)
    }
}

struct RecordingScriptedProvider {
    name: ProviderName,
    role_tag: &'static str,
    capabilities: ModelCapabilities,
    responses: Mutex<std::collections::VecDeque<String>>,
    records: Arc<Mutex<Vec<Value>>>,
}

impl RecordingScriptedProvider {
    fn new(
        provider_name: &str,
        role_tag: &'static str,
        context_window_tokens: Option<u64>,
        responses: Vec<String>,
        records: Arc<Mutex<Vec<Value>>>,
    ) -> PyResult<Self> {
        let mut capabilities = ModelCapabilities::new(true, true, true, true, None, None)
            .map_err(|error| error::config_message_to_py(error.to_string()))?;
        if let Some(tokens) = context_window_tokens {
            let tokens = std::num::NonZeroU64::new(tokens).ok_or_else(|| {
                error::config_message_to_py("context_window_tokens must be greater than zero")
            })?;
            capabilities = capabilities.with_max_input_tokens(tokens);
        }
        Ok(Self {
            name: ProviderName::new(provider_name)
                .map_err(|error| error::config_message_to_py(error.to_string()))?,
            role_tag,
            capabilities,
            responses: Mutex::new(responses.into()),
            records,
        })
    }
}

impl ModelProvider for RecordingScriptedProvider {
    fn name(&self) -> &ProviderName {
        &self.name
    }

    fn capabilities(&self) -> &ModelCapabilities {
        &self.capabilities
    }

    fn stream_model<'a>(
        &'a self,
        request: ModelRequest,
        _context: ModelStreamContext,
    ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
        let role_tag = self.role_tag;
        let model = request.model().as_str().to_owned();
        let reasoning_effort = request
            .generation()
            .reasoning_effort()
            .map(|effort| effort.as_str().to_owned());
        let max_output_tokens = request.generation().max_output_tokens();
        let last_user_message = request
            .messages()
            .iter()
            .rev()
            .find(|message| message.role() == merry_llm::ModelMessageRole::User)
            .map(|message| message.content().as_text().to_owned());
        let image_count: usize = request
            .messages()
            .iter()
            .map(|message| message.content().images().count())
            .sum();
        let record = serde_json::json!({
            "role": role_tag,
            "model": model,
            "reasoning_effort": reasoning_effort,
            "max_output_tokens": max_output_tokens,
            "last_user_message": last_user_message,
            "image_count": image_count,
        });
        if let Ok(mut guard) = self.records.lock() {
            guard.push(record);
        }
        let input_bytes: usize = request
            .messages()
            .iter()
            .map(|message| message.content().as_text().len())
            .sum();
        let estimated_input_tokens = ((input_bytes / 4) as u64).max(100);
        let next_text = self
            .responses
            .lock()
            .ok()
            .and_then(|mut queue| queue.pop_front())
            .unwrap_or_else(|| "<summary>\ndefault summary\n</summary>".to_owned());
        Box::pin(async move {
            let stream: ModelEventStream = Box::pin(futures_util::stream::iter(vec![Ok(
                ModelEvent::Completed {
                    response: ModelResponse::new(
                        vec![ModelOutput::text(&next_text)],
                        FinishReason::Stop,
                        Some(ModelUsage::new(estimated_input_tokens, 25)),
                    ),
                },
            )]));
            Ok(stream)
        })
    }
}

// Keep test-only PyO3 compaction builder scalar-only to mirror PyAgentBuilder's ABI.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_compaction_builder(
    py: Python<'_>,
    session_id: String,
    primary_responses: Vec<String>,
    compaction_responses: Option<Vec<String>>,
    compaction_context_window_tokens: Option<u64>,
    explicit_context_window_tokens: Option<u64>,
    compaction_config_json: Option<String>,
    session_store: Option<Bound<'_, PyAny>>,
    session_lock: bool,
    history_retention_mode: Option<String>,
    history_retention_max_segments: Option<usize>,
    history_retention_max_bytes: Option<u64>,
    history_retention_export_markdown: Option<bool>,
) -> PyResult<(AgentBuilder, PyRecordedRequests, Option<ConfiguredStore>)> {
    let session_id = SessionId::new(&session_id)
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    let primary_model = ModelName::new("primary-test-model")
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    let records = Arc::new(Mutex::new(Vec::new()));
    let primary_provider = Arc::new(RecordingScriptedProvider::new(
        "primary-test-provider",
        "primary",
        None,
        primary_responses,
        Arc::clone(&records),
    )?);
    let mut builder = AgentBuilder::new(session_id)
        .model_provider(primary_provider, primary_model)
        .session_lock(session_lock);
    if let Some(compaction_replies) = compaction_responses {
        let compaction_model = ModelName::new("compaction-test-model")
            .map_err(|error| error::config_message_to_py(error.to_string()))?;
        let compaction_provider = Arc::new(RecordingScriptedProvider::new(
            "compaction-test-provider",
            "compaction",
            compaction_context_window_tokens,
            compaction_replies,
            Arc::clone(&records),
        )?);
        builder = builder.compaction_model_provider(compaction_provider, compaction_model);
    }
    if let Some(tokens) = explicit_context_window_tokens {
        let tokens = std::num::NonZeroU64::new(tokens).ok_or_else(|| {
            error::config_message_to_py("explicit_context_window_tokens must be greater than zero")
        })?;
        builder = builder.context_window_tokens(tokens);
    }
    if let Some(config_json) = compaction_config_json {
        let config = crate::config::parse_compaction_config(&config_json)
            .map_err(error::config_message_to_py)?;
        builder = builder.compaction(config);
    }
    if let Some(mode) = history_retention_mode.as_deref() {
        let retention = binding_config::build_history_retention(
            mode,
            history_retention_max_segments,
            history_retention_max_bytes,
            history_retention_export_markdown,
        )
        .map_err(error::config_message_to_py)?;
        builder = builder.history_retention(retention);
    }
    let configured_store = session_store
        .as_ref()
        .map(|obj| store_bridge::resolve_configured_store(py, obj, None))
        .transpose()?;
    if let Some(store) = &configured_store {
        builder = builder.session_store(store.store());
    }
    Ok((builder, PyRecordedRequests { records }, configured_store))
}

// Keep test-only PyO3 factory scalar-only to mirror PyAgentBuilder's ABI.
#[allow(clippy::too_many_arguments)]
#[pyfunction]
#[pyo3(signature = (session_id, primary_responses, compaction_responses=None, compaction_context_window_tokens=None, explicit_context_window_tokens=None, compaction_config_json=None, session_store=None, session_lock=true, history_retention_mode=None, history_retention_max_segments=None, history_retention_max_bytes=None, history_retention_export_markdown=None))]
fn test_agent_for_compaction(
    py: Python<'_>,
    session_id: String,
    primary_responses: Vec<String>,
    compaction_responses: Option<Vec<String>>,
    compaction_context_window_tokens: Option<u64>,
    explicit_context_window_tokens: Option<u64>,
    compaction_config_json: Option<String>,
    session_store: Option<Bound<'_, PyAny>>,
    session_lock: bool,
    history_retention_mode: Option<String>,
    history_retention_max_segments: Option<usize>,
    history_retention_max_bytes: Option<u64>,
    history_retention_export_markdown: Option<bool>,
) -> PyResult<(PyAgent, PyRecordedRequests)> {
    let (builder, recorder, configured_store) = build_compaction_builder(
        py,
        session_id,
        primary_responses,
        compaction_responses,
        compaction_context_window_tokens,
        explicit_context_window_tokens,
        compaction_config_json,
        session_store,
        session_lock,
        history_retention_mode,
        history_retention_max_segments,
        history_retention_max_bytes,
        history_retention_export_markdown,
    )?;
    let agent = py
        .detach(move || builder.build())
        .map_err(error::agent_build_error_to_py)?;
    Ok((PyAgent::new(agent, configured_store), recorder))
}
