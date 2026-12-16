//! PyO3 adapter for the unified owned agent run (single-turn and long-lived sessions).

use crate::{config, error, protocol};
use merry::{
    AgentControl, AgentError, AgentInput, FileSessionStore, InterruptReason, QueuedInputId,
    binding::{ExclusiveState, OwnedAgentEventStream, OwnedAgentRun, StateLease},
};
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::future_into_py;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Unified single-consumer owned run bridging stream, input queue, and control handles.
#[pyclass(name = "AgentRun")]
pub(crate) struct PyAgentRun {
    stream_state: Arc<ExclusiveState<OwnedAgentEventStream>>,
    input: AgentInput,
    control: AgentControl,
    session_store_path: Option<String>,
    cancellation: CancellationToken,
}

impl PyAgentRun {
    pub(crate) fn new(run: OwnedAgentRun, session_store_path: Option<String>) -> Self {
        let (stream, input, control) = run.split();
        Self {
            stream_state: Arc::new(ExclusiveState::new("agent run", stream)),
            input,
            control,
            session_store_path,
            cancellation: CancellationToken::new(),
        }
    }
}

fn try_take_unless_cancelled(
    state: Arc<ExclusiveState<OwnedAgentEventStream>>,
    cancellation: &CancellationToken,
) -> PyResult<Option<StateLease<OwnedAgentEventStream>>> {
    if cancellation.is_cancelled() {
        return Ok(None);
    }
    match StateLease::try_take(state) {
        Ok(lease) => Ok(Some(lease)),
        Err(_) if cancellation.is_cancelled() => Ok(None),
        Err(message) => Err(error::run_state_message_to_py(message)),
    }
}

async fn take_for_result(
    state: Arc<ExclusiveState<OwnedAgentEventStream>>,
    cancellation: &CancellationToken,
) -> PyResult<StateLease<OwnedAgentEventStream>> {
    if cancellation.is_cancelled() {
        return StateLease::wait_take(state)
            .await
            .map_err(error::run_state_message_to_py);
    }
    match StateLease::try_take(Arc::clone(&state)) {
        Ok(lease) => Ok(lease),
        Err(_) if cancellation.is_cancelled() => StateLease::wait_take(state)
            .await
            .map_err(error::run_state_message_to_py),
        Err(message) => Err(error::run_state_message_to_py(message)),
    }
}

#[pymethods]
impl PyAgentRun {
    fn next<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let state = Arc::clone(&self.stream_state);
        let cancellation = self.cancellation.clone();
        future_into_py(py, async move {
            let Some(mut lease) = try_take_unless_cancelled(state, &cancellation)? else {
                return Ok(None);
            };
            let outcome = {
                let stream = lease.value_mut().map_err(error::run_state_message_to_py)?;
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => {
                        stream.request_cancel();
                        Ok(None)
                    }
                    message = stream.next_message() => {
                        message.map_err(error::agent_error_to_py)
                    }
                }
            };
            lease.restore().map_err(error::run_state_message_to_py)?;
            let message = outcome?;
            message
                .as_ref()
                .map(protocol::message_to_json)
                .transpose()
                .map_err(error::serialization_error_to_py)
        })
    }

    fn submit_tool_results<'py>(
        &self,
        py: Python<'py>,
        batch_id: String,
        results_json: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let batch_id =
            protocol::parse_batch_id(&batch_id).map_err(error::protocol_message_to_py)?;
        let results =
            protocol::parse_tool_results(&results_json).map_err(error::protocol_message_to_py)?;
        let state = Arc::clone(&self.stream_state);
        let cancellation = self.cancellation.clone();
        future_into_py(py, async move {
            let Some(mut lease) = try_take_unless_cancelled(state, &cancellation)? else {
                return Err(error::cancelled_operation_to_py());
            };
            let outcome = {
                let stream = lease.value_mut().map_err(error::run_state_message_to_py)?;
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => {
                        stream.request_cancel();
                        Ok(None)
                    }
                    submission = stream.submit_tool_invocation_results(&batch_id, results) => {
                        submission.map(Some).map_err(error::agent_error_to_py)
                    }
                }
            };
            lease.restore().map_err(error::run_state_message_to_py)?;
            let Some(submission) = outcome? else {
                return Err(error::cancelled_operation_to_py());
            };
            protocol::submission_to_json(submission).map_err(error::serialization_error_to_py)
        })
    }

    fn submit_hook_decision<'py>(
        &self,
        py: Python<'py>,
        invocation_id: String,
        decision_json: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let invocation_id = protocol::parse_hook_invocation_id(&invocation_id)
            .map_err(error::protocol_message_to_py)?;
        let decision =
            protocol::parse_hook_decision(&decision_json).map_err(error::protocol_message_to_py)?;
        let state = Arc::clone(&self.stream_state);
        let cancellation = self.cancellation.clone();
        future_into_py(py, async move {
            let Some(mut lease) = try_take_unless_cancelled(state, &cancellation)? else {
                return Err(error::cancelled_operation_to_py());
            };
            let outcome = {
                let stream = lease.value_mut().map_err(error::run_state_message_to_py)?;
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => {
                        stream.request_cancel();
                        Ok(false)
                    }
                    submitted = stream.submit_hook_decision(&invocation_id, decision) => {
                        submitted.map(|()| true).map_err(error::agent_error_to_py)
                    }
                }
            };
            lease.restore().map_err(error::run_state_message_to_py)?;
            if !outcome? {
                return Err(error::cancelled_operation_to_py());
            }
            Ok(())
        })
    }

    fn fail_hook_invocation<'py>(
        &self,
        py: Python<'py>,
        invocation_id: String,
        message: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let invocation_id = protocol::parse_hook_invocation_id(&invocation_id)
            .map_err(error::protocol_message_to_py)?;
        let state = Arc::clone(&self.stream_state);
        let cancellation = self.cancellation.clone();
        future_into_py(py, async move {
            let Some(mut lease) = try_take_unless_cancelled(state, &cancellation)? else {
                return Err(error::cancelled_operation_to_py());
            };
            let outcome = {
                let stream = lease.value_mut().map_err(error::run_state_message_to_py)?;
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => {
                        stream.request_cancel();
                        Ok(false)
                    }
                    failed = stream.fail_hook_invocation(&invocation_id, message) => {
                        failed.map(|()| true).map_err(error::agent_error_to_py)
                    }
                }
            };
            lease.restore().map_err(error::run_state_message_to_py)?;
            if !outcome? {
                return Err(error::cancelled_operation_to_py());
            }
            Ok(())
        })
    }

    fn result<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let state = Arc::clone(&self.stream_state);
        let cancellation = self.cancellation.clone();
        future_into_py(py, async move {
            let mut lease = take_for_result(state, &cancellation).await?;
            let result = {
                let stream = lease.value_mut().map_err(error::run_state_message_to_py)?;
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => stream.cancel().await,
                    result = stream.result() => result,
                }
            };
            lease.restore().map_err(error::run_state_message_to_py)?;
            let result = result.map_err(error::agent_error_to_py)?;
            protocol::run_result_to_json(&result).map_err(error::serialization_error_to_py)
        })
    }

    fn cancel<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.cancellation.cancel();
        let state = Arc::clone(&self.stream_state);
        future_into_py(py, async move {
            let mut lease = StateLease::wait_take(state)
                .await
                .map_err(error::run_state_message_to_py)?;
            let result = lease
                .value_mut()
                .map_err(error::run_state_message_to_py)?
                .cancel()
                .await
                .map_err(error::agent_error_to_py)?;
            lease.restore().map_err(error::run_state_message_to_py)?;
            protocol::run_result_to_json(&result).map_err(error::serialization_error_to_py)
        })
    }

    #[pyo3(signature = (text, ephemeral_context_json=None))]
    fn submit<'py>(
        &self,
        py: Python<'py>,
        text: String,
        ephemeral_context_json: Option<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let ephemeral_context = ephemeral_context_json
            .as_deref()
            .map(protocol::parse_ephemeral_turn_context)
            .transpose()
            .map_err(error::protocol_message_to_py)?;
        let input = self.input.clone();
        future_into_py(py, async move {
            let item = match ephemeral_context {
                Some(context) => input.submit_with_ephemeral_context(&text, context).await,
                None => input.submit(&text).await,
            }
            .map_err(|err| error::agent_error_to_py(AgentError::from(err)))?;
            protocol::interactive_input_item_to_json(&item)
                .map_err(error::serialization_error_to_py)
        })
    }

    fn steer<'py>(&self, py: Python<'py>, text: String) -> PyResult<Bound<'py, PyAny>> {
        let input = self.input.clone();
        future_into_py(py, async move {
            let item = input
                .steer(&text)
                .await
                .map_err(|err| error::agent_error_to_py(AgentError::from(err)))?;
            protocol::interactive_input_item_to_json(&item)
                .map_err(error::serialization_error_to_py)
        })
    }

    fn queue<'py>(&self, py: Python<'py>, text: String) -> PyResult<Bound<'py, PyAny>> {
        let input = self.input.clone();
        future_into_py(py, async move {
            let item = input
                .queue(&text)
                .await
                .map_err(|err| error::agent_error_to_py(AgentError::from(err)))?;
            protocol::interactive_input_item_to_json(&item)
                .map_err(error::serialization_error_to_py)
        })
    }

    fn update_input<'py>(
        &self,
        py: Python<'py>,
        input_id: u64,
        text: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let input = self.input.clone();
        let id = QueuedInputId::from_u64(input_id);
        future_into_py(py, async move {
            input
                .update_by_id(id, &text)
                .await
                .map_err(|err| error::agent_error_to_py(AgentError::from(err)))
        })
    }

    fn remove_input<'py>(&self, py: Python<'py>, input_id: u64) -> PyResult<Bound<'py, PyAny>> {
        let input = self.input.clone();
        let id = QueuedInputId::from_u64(input_id);
        future_into_py(py, async move {
            input
                .remove_by_id(id)
                .await
                .map_err(|err| error::agent_error_to_py(AgentError::from(err)))
        })
    }

    fn set_paused<'py>(&self, py: Python<'py>, paused: bool) -> PyResult<Bound<'py, PyAny>> {
        let input = self.input.clone();
        future_into_py(py, async move {
            input
                .set_paused(paused)
                .await
                .map_err(|err| error::agent_error_to_py(AgentError::from(err)))
        })
    }

    fn flush<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let input = self.input.clone();
        future_into_py(py, async move {
            input
                .flush()
                .await
                .map_err(|err| error::agent_error_to_py(AgentError::from(err)))
        })
    }

    fn snapshot<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let input = self.input.clone();
        future_into_py(py, async move {
            let snapshot = input
                .snapshot()
                .await
                .map_err(|err| error::agent_error_to_py(AgentError::from(err)))?;
            protocol::interactive_input_snapshot_to_json(&snapshot)
                .map_err(error::serialization_error_to_py)
        })
    }

    fn interrupt<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let control = self.control.clone();
        future_into_py(py, async move {
            control
                .interrupt(InterruptReason::UserCancel, None)
                .await
                .map_err(|err| error::agent_error_to_py(AgentError::from(err)))
        })
    }

    #[pyo3(signature = (path=None))]
    fn save_session<'py>(
        &self,
        py: Python<'py>,
        path: Option<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let resolved_path = path
            .or_else(|| self.session_store_path.clone())
            .ok_or_else(|| {
                error::config_message_to_py(
                    "save_session requires a path or a previously configured session store",
                )
            })?;
        if resolved_path.trim().is_empty() {
            return Err(error::config_message_to_py(
                "session store path must not be blank",
            ));
        }
        let control = self.control.clone();
        let store = FileSessionStore::new(resolved_path);
        future_into_py(py, async move {
            control
                .save_session_to(store)
                .await
                .map_err(|err| error::agent_error_to_py(AgentError::from(err)))
        })
    }

    fn update_settings<'py>(
        &self,
        py: Python<'py>,
        settings_json: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let update = config::parse_interactive_settings_update(&settings_json)
            .map_err(config::ProviderBuildError::into_py_err)?;
        let control = self.control.clone();
        future_into_py(py, async move {
            control
                .update_settings(update)
                .await
                .map_err(|err| error::agent_error_to_py(AgentError::from(err)))
        })
    }

    #[pyo3(signature = (focus=None, policy_json=None))]
    fn compact<'py>(
        &self,
        py: Python<'py>,
        focus: Option<String>,
        policy_json: Option<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let policy = policy_json
            .as_deref()
            .map(config::parse_compaction_policy)
            .transpose()
            .map_err(error::config_message_to_py)?;
        let control = self.control.clone();
        future_into_py(py, async move {
            let outcome = control
                .compact(focus, policy)
                .await
                .map_err(|err| error::agent_error_to_py(AgentError::from(err)))?;
            outcome
                .as_ref()
                .map(protocol::compaction_outcome_to_json)
                .transpose()
                .map_err(error::serialization_error_to_py)
        })
    }

    fn close<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let control = self.control.clone();
        let state = Arc::clone(&self.stream_state);
        let cancellation = self.cancellation.clone();
        cancellation.cancel();
        future_into_py(py, async move {
            let mut lease = StateLease::wait_take(state)
                .await
                .map_err(error::run_state_message_to_py)?;
            let stream = lease.value_mut().map_err(error::run_state_message_to_py)?;
            // Run `control.close()` and `cancel_and_wait_until_closed()` concurrently:
            // an idle session wakes on `AgentCommand::Close`, while a busy or
            // backpressured producer unblocks via cancellation + draining.
            let (_, _) = tokio::join!(
                async {
                    let _ = control.close().await;
                },
                async {
                    let _ = stream.cancel_and_wait_until_closed().await;
                }
            );
            lease.restore().map_err(error::run_state_message_to_py)?;
            Ok(())
        })
    }
}
