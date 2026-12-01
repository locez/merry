//! PyO3 adapter for the owned run and its tool handoff lifecycle.

use crate::{error, protocol};
use merry::binding::{ExclusiveState, OwnedAgentRun, StateLease};
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::future_into_py;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Single-consumer owned run handle.
#[pyclass(name = "AgentRun")]
pub(crate) struct PyAgentRun {
    inner: Arc<ExclusiveState<OwnedAgentRun>>,
    cancellation: CancellationToken,
}

impl PyAgentRun {
    pub(crate) fn new(run: OwnedAgentRun) -> Self {
        Self {
            inner: Arc::new(ExclusiveState::new("agent run", run)),
            cancellation: CancellationToken::new(),
        }
    }
}

#[pymethods]
impl PyAgentRun {
    fn next<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let state = Arc::clone(&self.inner);
        let cancellation = self.cancellation.clone();
        let lease = StateLease::try_take(state).map_err(error::run_state_message_to_py)?;
        future_into_py(py, async move {
            let mut lease = lease;
            let outcome = {
                let run = lease.value_mut().map_err(error::run_state_message_to_py)?;
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => {
                        run.cancel().await.map_err(error::agent_error_to_py)?;
                        Ok(None)
                    }
                    message = run.next() => {
                        message.map_err(error::agent_error_to_py)
                    },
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
        let state = Arc::clone(&self.inner);
        let cancellation = self.cancellation.clone();
        let lease = StateLease::try_take(state).map_err(error::run_state_message_to_py)?;
        future_into_py(py, async move {
            let mut lease = lease;
            let outcome = {
                let run = lease.value_mut().map_err(error::run_state_message_to_py)?;
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => {
                        run.cancel().await.map_err(error::agent_error_to_py)?;
                        Ok(None)
                    }
                    submission = run.submit_tool_invocation_results(&batch_id, results) => {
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
        let state = Arc::clone(&self.inner);
        let cancellation = self.cancellation.clone();
        let lease = StateLease::try_take(state).map_err(error::run_state_message_to_py)?;
        future_into_py(py, async move {
            let mut lease = lease;
            let outcome = {
                let run = lease.value_mut().map_err(error::run_state_message_to_py)?;
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => {
                        run.cancel().await.map_err(error::agent_error_to_py)?;
                        Ok(false)
                    }
                    submitted = run.submit_hook_decision(&invocation_id, decision) => {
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
        let state = Arc::clone(&self.inner);
        let cancellation = self.cancellation.clone();
        let lease = StateLease::try_take(state).map_err(error::run_state_message_to_py)?;
        future_into_py(py, async move {
            let mut lease = lease;
            let outcome = {
                let run = lease.value_mut().map_err(error::run_state_message_to_py)?;
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => {
                        run.cancel().await.map_err(error::agent_error_to_py)?;
                        Ok(false)
                    }
                    failed = run.fail_hook_invocation(&invocation_id, message) => {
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
        let state = Arc::clone(&self.inner);
        let cancellation = self.cancellation.clone();
        let lease = StateLease::try_take(state).map_err(error::run_state_message_to_py)?;
        future_into_py(py, async move {
            let mut lease = lease;
            let result = {
                let run = lease.value_mut().map_err(error::run_state_message_to_py)?;
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => run.cancel().await,
                    result = run.result() => result,
                }
            };
            lease.restore().map_err(error::run_state_message_to_py)?;
            let result = result.map_err(error::agent_error_to_py)?;
            protocol::run_result_to_json(&result).map_err(error::serialization_error_to_py)
        })
    }

    fn cancel<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.cancellation.cancel();
        let state = Arc::clone(&self.inner);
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
}
