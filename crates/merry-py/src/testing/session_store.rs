//! Async and image-bearing session store test factories for `test-utils`.

use super::{PyRecordedRequests, build_compaction_builder, build_scripted_turns_builder};
use crate::{
    agent::PyAgent,
    error,
    session_store::{self, ConfiguredStore},
};
use merry::{
    AgentBuilder, ModelName,
    events::{ModelUsage, SessionId, UserImageInput, UserMessageInput},
};
use merry_llm::{FinishReason, ModelEvent, ModelOutput, ModelResponse, testing::FakeModelProvider};
use pyo3::{prelude::*, types::PyModule};
use pyo3_async_runtimes::tokio::{future_into_py_with_locals, get_current_locals};
use std::sync::Arc;

pub(super) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(
        test_open_agent_with_scripted_turns,
        module
    )?)?;
    module.add_function(wrap_pyfunction!(test_open_agent_for_compaction, module)?)?;
    module.add_function(wrap_pyfunction!(test_seed_image_session, module)?)?;
    module.add_function(wrap_pyfunction!(test_save_via_subagents_store, module)?)?;
    Ok(())
}

async fn open_or_resume_builder(
    builder: AgentBuilder,
    configured_store: Option<ConfiguredStore>,
    resume: bool,
) -> PyResult<PyAgent> {
    let outcome = match (resume, configured_store.as_ref()) {
        (true, Some(store)) => builder.resume_from_store(store.store()).await,
        (true, None) => {
            return Err(error::config_message_to_py(
                "resume=True requires a session_store",
            ));
        }
        (false, _) => builder.open().await,
    };
    match outcome {
        Ok(agent) => Ok(PyAgent::new(agent, configured_store)),
        Err(err) => {
            if let Some(store) = &configured_store {
                store.clear_locals();
            }
            Err(error::agent_build_error_to_py(err))
        }
    }
}

#[pyfunction]
#[pyo3(signature = (session_id, turns_json, tool_names, session_store=None, session_lock=true, resume=false))]
fn test_open_agent_with_scripted_turns<'py>(
    py: Python<'py>,
    session_id: String,
    turns_json: String,
    tool_names: Vec<String>,
    session_store: Option<Bound<'_, PyAny>>,
    session_lock: bool,
    resume: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let (builder, configured_store) = build_scripted_turns_builder(
        py,
        session_id,
        turns_json,
        tool_names,
        session_store,
        session_lock,
    )?;
    if resume && configured_store.is_none() {
        return Err(error::config_message_to_py(
            "test_open_agent_with_scripted_turns(..., resume=True) requires session_store",
        ));
    }
    let locals = get_current_locals(py)?;
    if let Some(store) = &configured_store {
        store.set_locals(py, locals.clone());
    }
    future_into_py_with_locals(
        py,
        locals,
        open_or_resume_builder(builder, configured_store, resume),
    )
}

// Keep test-only PyO3 factory scalar-only to mirror PyAgentBuilder's ABI.
#[allow(clippy::too_many_arguments)]
#[pyfunction]
#[pyo3(signature = (session_id, primary_responses, compaction_responses=None, compaction_context_window_tokens=None, explicit_context_window_tokens=None, compaction_config_json=None, session_store=None, session_lock=true, history_retention_mode=None, history_retention_max_segments=None, history_retention_max_bytes=None, history_retention_export_markdown=None, resume=false))]
fn test_open_agent_for_compaction<'py>(
    py: Python<'py>,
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
    resume: bool,
) -> PyResult<Bound<'py, PyAny>> {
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
    if resume && configured_store.is_none() {
        return Err(error::config_message_to_py(
            "test_open_agent_for_compaction(..., resume=True) requires session_store",
        ));
    }
    let locals = get_current_locals(py)?;
    if let Some(store) = &configured_store {
        store.set_locals(py, locals.clone());
    }
    future_into_py_with_locals(py, locals, async move {
        let agent: PyAgent = open_or_resume_builder(builder, configured_store, resume).await?;
        let result: (PyAgent, PyRecordedRequests) = (agent, recorder);
        Ok(result)
    })
}

// Keep test-only PyO3 helper scalar-only to mirror PyAgentBuilder's ABI.
#[allow(clippy::too_many_arguments)]
#[pyfunction]
#[pyo3(signature = (session_id, store, text, label, png_bytes, width, height, reply_text=None))]
fn test_seed_image_session<'py>(
    py: Python<'py>,
    session_id: String,
    store: Bound<'_, PyAny>,
    text: String,
    label: String,
    png_bytes: Vec<u8>,
    width: u32,
    height: u32,
    reply_text: Option<String>,
) -> PyResult<Bound<'py, PyAny>> {
    let session_id = SessionId::new(&session_id)
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    let model_name = ModelName::new("fake-model")
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    let image = UserImageInput::png(&label, png_bytes, width, height)
        .map_err(|err| error::agent_error_to_py(merry::AgentError::from(err)))?;
    let message = UserMessageInput::new(&text, vec![image])
        .map_err(|err| error::agent_error_to_py(merry::AgentError::from(err)))?;
    let step_input = merry::runtime::StepInput::from_user_messages(vec![message])
        .map_err(|err| error::agent_error_to_py(merry::AgentError::from(err)))?;
    let locals = get_current_locals(py)?;
    let (target_store, temp_guard) =
        session_store::resolve_store_for_operation(py, &store, None, &locals)?;
    let reply = reply_text.unwrap_or_else(|| "Observed image.".to_owned());
    let provider = Arc::new(FakeModelProvider::new(vec![Ok(ModelEvent::Completed {
        response: ModelResponse::new(
            vec![ModelOutput::text(&reply)],
            FinishReason::Stop,
            Some(ModelUsage::new(100, 25)),
        ),
    })]));
    future_into_py_with_locals(py, locals, async move {
        let _guard = temp_guard;
        let runtime = merry::runtime::Runtime::builder(session_id)
            .model_provider(provider, model_name)
            .session_lock(false)
            .build()
            .map_err(|err| error::agent_build_error_to_py(merry::AgentBuildError::from(err)))?;
        let runtime_agent = merry::runtime::RuntimeAgent::new(
            runtime.clone(),
            merry::AgentConfig::from_loop_config(merry::AgentLoopConfig::default()),
        );
        runtime_agent
            .run_turn(merry::TurnRequest::new(
                step_input,
                merry::runtime::StepContext::default(),
            ))
            .await
            .map_err(|err| error::agent_error_to_py(merry::AgentError::from(err)))?;
        runtime
            .save_session_to(target_store)
            .await
            .map_err(|err| error::agent_error_to_py(merry::AgentError::from(err)))?;
        runtime
            .close()
            .await
            .map_err(|err| error::agent_error_to_py(merry::AgentError::from(err)))?;
        Ok(())
    })
}

#[pyfunction]
fn test_save_via_subagents_store<'py>(
    py: Python<'py>,
    parent_store: Bound<'_, PyAny>,
    parent_session_id: String,
    child_session_id: String,
) -> PyResult<Bound<'py, PyAny>> {
    let parent_id = SessionId::new(&parent_session_id)
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    let child_id = SessionId::new(&child_session_id)
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    let model_name = ModelName::new("fake-model")
        .map_err(|error| error::config_message_to_py(error.to_string()))?;
    let locals = get_current_locals(py)?;
    let (resolved_parent, temp_guard) =
        session_store::resolve_store_for_operation(py, &parent_store, None, &locals)?;
    let provider = Arc::new(FakeModelProvider::new(Vec::new()));
    future_into_py_with_locals(py, locals, async move {
        let _guard = temp_guard;
        let Some(child_store) = resolved_parent.subagents_store(&parent_id) else {
            return Ok(false);
        };
        let runtime = merry::runtime::Runtime::builder(child_id)
            .model_provider(provider, model_name)
            .session_lock(false)
            .build()
            .map_err(|err| error::agent_build_error_to_py(merry::AgentBuildError::from(err)))?;
        runtime
            .save_session_to(child_store)
            .await
            .map_err(|err| error::agent_error_to_py(merry::AgentError::from(err)))?;
        runtime
            .close()
            .await
            .map_err(|err| error::agent_error_to_py(merry::AgentError::from(err)))?;
        Ok(true)
    })
}
