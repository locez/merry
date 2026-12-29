//! Deterministic native factories used by Python parity tests.

use crate::{agent::PyAgent, builder::PyAgentBuilder, error, session_store as store_bridge};
use merry::events::{ModelUsage, ProviderName, SessionId, ToolInputSchema, ToolName, ToolSpec};
use merry::{AgentBuilder, ModelName};
use merry_llm::testing::FakeModelProvider;
use merry_llm::{
    FinishReason, ModelCapabilities, ModelError, ModelEvent, ModelEventStream, ModelOutput,
    ModelProvider, ModelProviderFuture, ModelRequest, ModelResponse, ModelStreamContext,
    ModelToolCall, ModelToolCallId, ToolArguments,
};
use pyo3::{prelude::*, types::PyModule};
use pyo3_async_runtimes::tokio::{future_into_py_with_locals, get_current_locals};
use schemars::Schema;
use serde::Deserialize;
use serde_json::Value;
use std::sync::{Arc, Mutex};

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    macro_rules! add { ($($f:ident),+ $(,)?) => { $(module.add_function(wrap_pyfunction!($f, module)?)?;)+ }; }
    module.add_class::<PyRecordedRequests>()?;
    add!(
        test_agent_with_fake_response,
        test_agent_with_streamed_text_delta,
        test_agent_with_scripted_tool_call,
        test_agent_with_parallel_tool_calls,
        test_agent_with_final_output,
        test_agent_with_pending_response,
        test_agent_with_scripted_turns,
        test_agent_echoing_request,
        test_agent_with_context_and_hooks,
        test_agent_for_compaction,
        test_fake_builder,
        test_save_via_subagents_store,
        test_seed_image_session,
        test_multimodal_agent,
    );
    Ok(())
}

fn nz_u64(v: u64, name: &str) -> PyResult<std::num::NonZeroU64> {
    std::num::NonZeroU64::new(v)
        .ok_or_else(|| error::config_message_to_py(format!("{name} must be greater than zero")))
}

fn completed(
    outputs: Vec<ModelOutput>,
    reason: FinishReason,
    usage: Option<ModelUsage>,
) -> Result<ModelEvent, ModelError> {
    Ok(ModelEvent::Completed {
        response: ModelResponse::new(outputs, reason, usage),
    })
}

#[pyfunction]
fn test_agent_with_fake_response(session_id: String, final_text: String) -> PyResult<PyAgent> {
    let ev = completed(
        vec![ModelOutput::text(&final_text)],
        FinishReason::Stop,
        None,
    );
    build_agent(session_id, Arc::new(FakeModelProvider::new(vec![ev])))
}

#[pyfunction]
fn test_agent_with_streamed_text_delta(
    session_id: String,
    delta: String,
    final_text: String,
) -> PyResult<PyAgent> {
    let evs = vec![
        Ok(ModelEvent::OutputTextDelta { delta }),
        completed(
            vec![ModelOutput::text(&final_text)],
            FinishReason::Stop,
            None,
        ),
    ];
    build_agent(session_id, Arc::new(FakeModelProvider::new(evs)))
}

#[pyfunction]
fn test_agent_with_scripted_tool_call(
    session_id: String,
    tool_name: String,
    arguments_json: String,
    final_text: String,
) -> PyResult<PyAgent> {
    let call = ModelToolCall::new(
        ModelToolCallId::new("test-call")
            .map_err(|e| error::protocol_message_to_py(e.to_string()))?,
        ToolName::new(&tool_name).map_err(|e| error::config_message_to_py(e.to_string()))?,
        parse_tool_arguments(&arguments_json)?,
    );
    build_scripted_tool_agent(
        session_id,
        vec![ModelOutput::tool_call(call)],
        vec![tool_name],
        final_text,
    )
}

#[derive(Deserialize)]
struct ScriptedCallSpec {
    id: String,
    name: String,
    arguments: Value,
}

fn parse_calls(specs: Vec<ScriptedCallSpec>) -> PyResult<(Vec<ModelOutput>, Vec<String>)> {
    let mut names = std::collections::BTreeSet::new();
    let mut outputs = Vec::with_capacity(specs.len());
    for item in specs {
        let tn =
            ToolName::new(&item.name).map_err(|e| error::config_message_to_py(e.to_string()))?;
        let cid = ModelToolCallId::new(&item.id)
            .map_err(|e| error::protocol_message_to_py(e.to_string()))?;
        let args = ToolArguments::try_from(item.arguments)
            .map_err(|e| error::protocol_message_to_py(e.to_string()))?;
        names.insert(item.name);
        outputs.push(ModelOutput::tool_call(ModelToolCall::new(cid, tn, args)));
    }
    Ok((outputs, names.into_iter().collect()))
}

#[pyfunction]
fn test_agent_with_parallel_tool_calls(
    session_id: String,
    calls_json: String,
    final_text: String,
) -> PyResult<PyAgent> {
    let specs = serde_json::from_str::<Vec<ScriptedCallSpec>>(&calls_json)
        .map_err(|e| error::protocol_message_to_py(e.to_string()))?;
    let (outputs, names) = parse_calls(specs)?;
    build_scripted_tool_agent(session_id, outputs, names, final_text)
}

fn build_scripted_tool_agent(
    session_id: String,
    outputs: Vec<ModelOutput>,
    tool_names: Vec<String>,
    final_text: String,
) -> PyResult<PyAgent> {
    let t1 = vec![completed(outputs, FinishReason::ToolCalls, None)];
    let t2 = vec![completed(
        vec![ModelOutput::text(&final_text)],
        FinishReason::Stop,
        None,
    )];
    let provider = Arc::new(FakeModelProvider::new_turns(vec![t1, t2]));
    let agent = register_bridge_tools(
        AgentBuilder::new(parse_sid(&session_id)?).model_provider(provider, model("fake-model")),
        tool_names,
    )?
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

fn register_bridge_tools(
    mut builder: AgentBuilder,
    tool_names: Vec<String>,
) -> PyResult<AgentBuilder> {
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
    Ok(builder)
}

fn build_with_store(
    py: Python<'_>,
    mut builder: AgentBuilder,
    tool_names: Vec<String>,
    session_store: Option<Bound<'_, PyAny>>,
) -> PyResult<PyAgent> {
    builder = register_bridge_tools(builder, tool_names)?;
    let store = session_store
        .map(|o| store_bridge::resolve_store(py, &o, None, None))
        .transpose()?;
    if let Some((s, _)) = &store {
        builder = builder.session_store(s.store());
    }
    let agent = py
        .detach(|| builder.build())
        .map_err(error::agent_build_error_to_py)?;
    Ok(PyAgent::new(agent, store.map(|(s, _)| s)))
}

#[pyfunction]
#[pyo3(signature = (session_id, turns_json, tool_names, session_store=None))]
fn test_agent_with_scripted_turns(
    py: Python<'_>,
    session_id: String,
    turns_json: String,
    tool_names: Vec<String>,
    session_store: Option<Bound<'_, PyAny>>,
) -> PyResult<PyAgent> {
    let turns = parse_scripted_turns(&turns_json)?
        .into_iter()
        .map(|(o, r)| vec![completed(o, r, None)])
        .collect();
    let b = AgentBuilder::new(parse_sid(&session_id)?).model_provider(
        Arc::new(FakeModelProvider::new_turns(turns)),
        model("fake-model"),
    );
    build_with_store(py, b, tool_names, session_store)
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
    let session_id = parse_sid(&session_id)?;
    let turns = parse_scripted_turns(&turns_json)?
        .into_iter()
        .map(|(o, r)| vec![completed(o, r, Some(ModelUsage::new(100, 25)))])
        .collect();

    let mut capabilities = ModelCapabilities::new(true, true, true, true, None, None)
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    if let Some(tokens) = provider_context_window_tokens {
        capabilities =
            capabilities.with_max_input_tokens(nz_u64(tokens, "provider_context_window_tokens")?);
    }
    let provider = Arc::new(FakeModelProvider::with_turns_and_capabilities(
        turns,
        capabilities,
    ));
    let mut builder = AgentBuilder::new(session_id).model_provider(provider, model("fake-model"));
    if let Some(tokens) = explicit_context_window_tokens {
        builder = builder.context_window_tokens(nz_u64(tokens, "explicit_context_window_tokens")?);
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
    let agent = register_bridge_tools(builder, tool_names)?
        .build()
        .map_err(error::agent_build_error_to_py)?;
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
    let profile = merry::binding::config::build_prompt_profile(
        base_instructions,
        progress_commentary_instructions,
        stable_blocks,
        reasoning_visibility.as_deref(),
    )
    .map_err(error::config_message_to_py)?;
    let generation = merry::binding::config::build_generation_config(
        max_output_tokens,
        parallel_tool_calls.as_deref(),
        reasoning_effort.as_deref(),
    )
    .map_err(error::config_message_to_py)?;
    let mut builder = AgentBuilder::new(parse_sid(&session_id)?)
        .model_provider(Arc::new(EchoRequestProvider::new()), model("echo-model"))
        .prompt_profile(profile)
        .generation_config(generation);
    if let Some(enabled) = progress_commentary {
        builder = builder.progress_commentary(enabled);
    }
    Ok(PyAgent::new(
        builder.build().map_err(error::agent_build_error_to_py)?,
        None,
    ))
}

#[pyfunction]
fn test_agent_with_final_output(
    session_id: String,
    arguments_json: String,
    _final_text: String,
) -> PyResult<PyAgent> {
    let call = ModelToolCall::new(
        ModelToolCallId::new("test-final-output-call").expect("static"),
        ToolName::new(merry::FINAL_OUTPUT_TOOL_NAME).expect("static"),
        parse_tool_arguments(&arguments_json)?,
    );
    let ev = completed(
        vec![ModelOutput::tool_call(call)],
        FinishReason::ToolCalls,
        None,
    );
    build_agent(session_id, Arc::new(FakeModelProvider::new(vec![ev])))
}

#[pyfunction]
fn test_agent_with_pending_response(session_id: String) -> PyResult<PyAgent> {
    let agent = AgentBuilder::new(parse_sid(&session_id)?)
        .model_provider(Arc::new(PendingProvider::new()), model("pending-model"))
        .build()
        .map_err(error::agent_build_error_to_py)?;
    Ok(PyAgent::new(agent, None))
}

fn build_agent(session_id: String, provider: Arc<FakeModelProvider>) -> PyResult<PyAgent> {
    let agent = AgentBuilder::new(parse_sid(&session_id)?)
        .model_provider(provider, model("fake-model"))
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
        .map_err(|error| error::config_message_to_py(error.to_string()))
}

fn static_caps() -> ModelCapabilities {
    ModelCapabilities::new(true, true, false, false, None, None).expect("static caps")
}

struct PendingProvider(ProviderName, ModelCapabilities);
impl PendingProvider {
    fn new() -> Self {
        Self(
            ProviderName::new("pending-test-provider").expect("static"),
            static_caps(),
        )
    }
}
impl ModelProvider for PendingProvider {
    fn name(&self) -> &ProviderName {
        &self.0
    }
    fn capabilities(&self) -> &ModelCapabilities {
        &self.1
    }
    fn stream_model<'a>(
        &'a self,
        _request: ModelRequest,
        _context: ModelStreamContext,
    ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
        Box::pin(async { Ok(Box::pin(futures_util::stream::pending()) as ModelEventStream) })
    }
}

struct EchoRequestProvider(ProviderName, ModelCapabilities);
impl EchoRequestProvider {
    fn new() -> Self {
        Self(
            ProviderName::new("echo-test-provider").expect("static"),
            static_caps(),
        )
    }
}
impl ModelProvider for EchoRequestProvider {
    fn name(&self) -> &ProviderName {
        &self.0
    }
    fn capabilities(&self) -> &ModelCapabilities {
        &self.1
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
                .map(|m| m.content().as_text())
                .collect();
            let text = serde_json::json!({
                "stable_prefix": stable_prefix,
                "generation": request.generation(),
            })
            .to_string();
            let ev = completed(vec![ModelOutput::text(&text)], FinishReason::Stop, None);
            Ok(Box::pin(futures_util::stream::iter(vec![ev])) as ModelEventStream)
        })
    }
}

#[pyclass(name = "RecordedRequests")]
struct PyRecordedRequests {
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

fn parse_scripted_turns(turns_json: &str) -> PyResult<Vec<(Vec<ModelOutput>, FinishReason)>> {
    let specs = serde_json::from_str::<Vec<ScriptedTurnSpec>>(turns_json)
        .map_err(|e| error::protocol_message_to_py(e.to_string()))?;
    specs
        .into_iter()
        .map(|spec| match spec {
            ScriptedTurnSpec::Text { text } => {
                Ok((vec![ModelOutput::text(&text)], FinishReason::Stop))
            }
            ScriptedTurnSpec::ToolCalls { calls } => {
                Ok((parse_calls(calls)?.0, FinishReason::ToolCalls))
            }
        })
        .collect()
}

fn record_media_part(origin: &'static str, p: &merry_llm::ModelMedia) -> Value {
    let source = match &p.source {
        merry_llm::ModelMediaSource::InlineBytes { bytes } => format!("inline:{}", bytes.len()),
        merry_llm::ModelMediaSource::RemoteUrl { url } => format!("url:{url}"),
        merry_llm::ModelMediaSource::ProviderFile { file_id, .. } => format!("file:{file_id}"),
    };
    serde_json::json!({
        "origin": origin, "kind": p.kind.as_str(), "mime_type": p.mime_type.as_str(),
        "label": p.label, "byte_len": p.byte_len, "sha256": p.sha256,
        "filename": p.filename, "source": source,
    })
}

fn text_turns(responses: Vec<String>) -> Vec<(Vec<ModelOutput>, FinishReason)> {
    responses
        .into_iter()
        .map(|t| (vec![ModelOutput::text(&t)], FinishReason::Stop))
        .collect()
}

struct RecordingScriptedProvider {
    name: ProviderName,
    role_tag: &'static str,
    capabilities: ModelCapabilities,
    turns: Mutex<std::collections::VecDeque<(Vec<ModelOutput>, FinishReason)>>,
    records: Arc<Mutex<Vec<Value>>>,
}

impl RecordingScriptedProvider {
    fn new(
        provider_name: &str,
        role_tag: &'static str,
        context_window_tokens: Option<u64>,
        turns: Vec<(Vec<ModelOutput>, FinishReason)>,
        records: Arc<Mutex<Vec<Value>>>,
    ) -> PyResult<Self> {
        let media = merry_llm::MediaCapabilities {
            input_modalities: merry_llm::ModelModalities {
                text: true,
                image: true,
                pdf: true,
                audio: true,
                video: true,
            },
            supports_files_api: false,
            supports_remote_urls: true,
            supports_tool_result_media: true,
            supports_assistant_media: false,
            max_inline_request_bytes: None,
            max_inline_part_bytes: None,
            max_inline_image_bytes: None,
            max_media_items_per_request: None,
        };
        let mut capabilities = ModelCapabilities::new(true, true, true, true, None, None)
            .map_err(|e| error::config_message_to_py(e.to_string()))?
            .with_media(media);
        if let Some(tokens) = context_window_tokens {
            capabilities =
                capabilities.with_max_input_tokens(nz_u64(tokens, "context_window_tokens")?);
        }
        Ok(Self {
            name: ProviderName::new(provider_name)
                .map_err(|e| error::config_message_to_py(e.to_string()))?,
            role_tag,
            capabilities,
            turns: Mutex::new(turns.into()),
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
        let mut media_items = Vec::new();
        for item in request.input() {
            match item {
                merry_llm::ModelInputItem::Message(m) => {
                    media_items.extend(m.content().media().map(|p| record_media_part("user", p)));
                }
                merry_llm::ModelInputItem::ToolResult(r) => {
                    media_items.extend(r.media().iter().map(|p| record_media_part("tool", p)));
                }
                _ => {}
            }
        }
        let image_count = media_items
            .iter()
            .filter(|m| m["origin"] == "user" && m["kind"] == "image")
            .count();
        let last_user = request
            .messages()
            .iter()
            .rev()
            .find(|m| m.role() == merry_llm::ModelMessageRole::User)
            .map(|m| m.content().as_text());
        let record = serde_json::json!({
            "role": self.role_tag,
            "model": request.model().as_str(),
            "reasoning_effort": request.generation().reasoning_effort().map(|e| e.as_str()),
            "max_output_tokens": request.generation().max_output_tokens(),
            "last_user_message": last_user,
            "image_count": image_count,
            "media": media_items,
        });
        if let Ok(mut guard) = self.records.lock() {
            guard.push(record);
        }
        let bytes: usize = request
            .messages()
            .iter()
            .map(|m| m.content().as_text().len())
            .sum();
        let tokens = ((bytes / 4) as u64).max(100);
        let (outputs, reason) = self
            .turns
            .lock()
            .ok()
            .and_then(|mut q| q.pop_front())
            .unwrap_or_else(|| {
                (
                    vec![ModelOutput::text("<summary>\ndefault summary\n</summary>")],
                    FinishReason::Stop,
                )
            });
        let ev = completed(outputs, reason, Some(ModelUsage::new(tokens, 25)));
        Box::pin(
            async move { Ok(Box::pin(futures_util::stream::iter(vec![ev])) as ModelEventStream) },
        )
    }
}

fn recording_builder(
    session_id: &str,
    primary_turns: Vec<(Vec<ModelOutput>, FinishReason)>,
    compaction_responses: Option<Vec<String>>,
    compaction_window: Option<u64>,
) -> PyResult<(AgentBuilder, PyRecordedRequests)> {
    let records = Arc::new(Mutex::new(Vec::new()));
    let mk = |name, role, win, turns| {
        RecordingScriptedProvider::new(name, role, win, turns, Arc::clone(&records)).map(Arc::new)
    };
    let mut b = AgentBuilder::new(parse_sid(session_id)?).model_provider(
        mk("primary-test-provider", "primary", None, primary_turns)?,
        model("primary-test-model"),
    );
    if let Some(replies) = compaction_responses {
        b = b.compaction_model_provider(
            mk(
                "compaction-test-provider",
                "compaction",
                compaction_window,
                text_turns(replies),
            )?,
            model("compaction-test-model"),
        );
    }
    Ok((b, PyRecordedRequests { records }))
}

#[pyfunction]
#[pyo3(signature = (
    session_id,
    primary_responses,
    compaction_responses=None,
    compaction_context_window_tokens=None,
    explicit_context_window_tokens=None,
    compaction_config_json=None,
))]
fn test_agent_for_compaction(
    py: Python<'_>,
    session_id: String,
    primary_responses: Vec<String>,
    compaction_responses: Option<Vec<String>>,
    compaction_context_window_tokens: Option<u64>,
    explicit_context_window_tokens: Option<u64>,
    compaction_config_json: Option<String>,
) -> PyResult<(PyAgent, PyRecordedRequests)> {
    let (mut builder, rec) = recording_builder(
        &session_id,
        text_turns(primary_responses),
        compaction_responses,
        compaction_context_window_tokens,
    )?;
    if let Some(tokens) = explicit_context_window_tokens {
        builder = builder.context_window_tokens(nz_u64(tokens, "explicit_context_window_tokens")?);
    }
    if let Some(cfg) = compaction_config_json {
        builder = builder.compaction(
            crate::config::parse_compaction_config(&cfg).map_err(error::config_message_to_py)?,
        );
    }
    let agent = py
        .detach(|| builder.build())
        .map_err(error::agent_build_error_to_py)?;
    Ok((PyAgent::new(agent, None), rec))
}

fn parse_sid(s: &str) -> PyResult<SessionId> {
    SessionId::new(s).map_err(|e| error::config_message_to_py(e.to_string()))
}

fn model(name: &str) -> ModelName {
    ModelName::new(name).expect("static model")
}

#[pyfunction]
#[pyo3(signature = (session_id, primary_responses, compaction_responses=None))]
fn test_fake_builder(
    session_id: String,
    primary_responses: Vec<String>,
    compaction_responses: Option<Vec<String>>,
) -> PyResult<(PyAgentBuilder, PyRecordedRequests)> {
    let (b, rec) = recording_builder(
        &session_id,
        text_turns(primary_responses),
        compaction_responses,
        None,
    )?;
    Ok((PyAgentBuilder::from_inner(b), rec))
}

fn agent_err(e: impl Into<merry::AgentError>) -> PyErr {
    error::agent_error_to_py(e.into())
}

#[pyfunction]
fn test_save_via_subagents_store<'py>(
    py: Python<'py>,
    parent_store: Bound<'_, PyAny>,
    parent_session_id: String,
    child_session_id: String,
) -> PyResult<Bound<'py, PyAny>> {
    let pid = parse_sid(&parent_session_id)?;
    let cid = parse_sid(&child_session_id)?;
    let locals = get_current_locals(py)?;
    let (parent, guard) = store_bridge::resolve_store(py, &parent_store, None, Some(&locals))?;
    future_into_py_with_locals(py, locals, async move {
        let _guard = guard;
        let Some(child) = parent.store().subagents_store(&pid) else {
            return Ok(false);
        };
        let prov = Arc::new(FakeModelProvider::new(Vec::new()));
        let b = AgentBuilder::new(cid).model_provider(prov, model("fake-model"));
        let agent = b.build().map_err(error::agent_build_error_to_py)?;
        agent.save_session_to(child).await.map_err(agent_err)?;
        agent.close().await.map_err(agent_err)?;
        Ok(true)
    })
}

#[pyfunction]
fn test_seed_image_session<'py>(
    py: Python<'py>,
    session_id: String,
    store: Bound<'_, PyAny>,
    png_bytes: Vec<u8>,
) -> PyResult<Bound<'py, PyAny>> {
    use merry::{
        media::{UserMediaInput, UserMessageInput},
        runtime as rt,
    };
    let img = UserMediaInput::png("[Image #1]", png_bytes, 1, 1).map_err(agent_err)?;
    let msg = UserMessageInput::new("See [Image #1]", vec![img]).map_err(agent_err)?;
    let step = rt::StepInput::from_user_messages(vec![msg]).map_err(agent_err)?;
    let (sid, locals) = (parse_sid(&session_id)?, get_current_locals(py)?);
    let (target, guard) = store_bridge::resolve_store(py, &store, None, Some(&locals))?;
    let ev = completed(
        vec![ModelOutput::text("Observed image.")],
        FinishReason::Stop,
        None,
    );
    let prov = Arc::new(FakeModelProvider::new(vec![ev]));
    future_into_py_with_locals(py, locals, async move {
        let _guard = guard;
        let runtime = rt::Runtime::builder(sid)
            .model_provider(prov, model("fake-model"))
            .build()
            .map_err(|e| error::agent_build_error_to_py(e.into()))?;
        let ag = rt::RuntimeAgent::new(runtime.clone(), Default::default());
        ag.run_turn(merry::TurnRequest::new(step, Default::default()))
            .await
            .map_err(agent_err)?;
        runtime
            .save_session_to(target.store())
            .await
            .map_err(agent_err)?;
        runtime.close().await.map_err(agent_err)
    })
}

#[pyfunction]
#[pyo3(signature = (session_id, turns_json, tool_names, session_store=None))]
fn test_multimodal_agent(
    py: Python<'_>,
    session_id: String,
    turns_json: String,
    tool_names: Vec<String>,
    session_store: Option<Bound<'_, PyAny>>,
) -> PyResult<(PyAgent, PyRecordedRequests)> {
    let (b, rec) = recording_builder(&session_id, parse_scripted_turns(&turns_json)?, None, None)?;
    Ok((build_with_store(py, b, tool_names, session_store)?, rec))
}
