//! PyO3 adapter for the unified owned agent run (single-turn and long-lived sessions).

use crate::{
    config, error, protocol,
    session_store::{self, ConfiguredStore},
};
use merry::{
    Agent,
    binding::{BindingAgentRun, OwnedAgentRun},
};
use pyo3::prelude::*;
use pyo3_async_runtimes::{
    TaskLocals,
    tokio::{future_into_py_with_locals, get_current_locals},
};
use std::sync::Arc;

/// Unified single-consumer owned run bridging stream, input queue, and control handles.
#[pyclass(name = "AgentRun")]
pub(crate) struct PyAgentRun {
    inner: BindingAgentRun,
    agent: Arc<Agent>,
    configured_store: Option<ConfiguredStore>,
}

impl PyAgentRun {
    pub(crate) fn new(
        run: OwnedAgentRun,
        agent: Arc<Agent>,
        configured_store: Option<ConfiguredStore>,
    ) -> Self {
        let session_store = configured_store.as_ref().map(ConfiguredStore::store);
        Self {
            inner: BindingAgentRun::new(run, session_store),
            agent,
            configured_store,
        }
    }

    fn refresh_locals(&self, py: Python<'_>) -> PyResult<TaskLocals> {
        let locals = get_current_locals(py)?;
        if !self.agent.is_closed()
            && let Some(store) = &self.configured_store
        {
            store.set_locals(py, locals.clone());
        }
        Ok(locals)
    }
}

#[pymethods]
impl PyAgentRun {
    fn next<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let locals = self.refresh_locals(py)?;
        let run = self.inner.clone();
        future_into_py_with_locals(py, locals, async move {
            let message = run
                .next_message()
                .await
                .map_err(error::binding_run_error_to_py)?;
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
        let locals = self.refresh_locals(py)?;
        let run = self.inner.clone();
        future_into_py_with_locals(py, locals, async move {
            let submission = run
                .submit_tool_results(batch_id, results)
                .await
                .map_err(error::binding_run_error_to_py)?;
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
        let locals = self.refresh_locals(py)?;
        let run = self.inner.clone();
        future_into_py_with_locals(py, locals, async move {
            run.submit_hook_decision(invocation_id, decision)
                .await
                .map_err(error::binding_run_error_to_py)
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
        let locals = self.refresh_locals(py)?;
        let run = self.inner.clone();
        future_into_py_with_locals(py, locals, async move {
            run.fail_hook_invocation(invocation_id, message)
                .await
                .map_err(error::binding_run_error_to_py)
        })
    }

    fn result<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let locals = self.refresh_locals(py)?;
        let run = self.inner.clone();
        future_into_py_with_locals(py, locals, async move {
            let result = run.result().await.map_err(error::binding_run_error_to_py)?;
            protocol::run_result_to_json(&result).map_err(error::serialization_error_to_py)
        })
    }

    fn cancel<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let locals = self.refresh_locals(py)?;
        self.inner.request_cancel();
        let run = self.inner.clone();
        future_into_py_with_locals(py, locals, async move {
            let result = run.cancel().await.map_err(error::binding_run_error_to_py)?;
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
        let locals = self.refresh_locals(py)?;
        let run = self.inner.clone();
        future_into_py_with_locals(py, locals, async move {
            let item = run
                .submit_input(&text, ephemeral_context)
                .await
                .map_err(error::binding_run_error_to_py)?;
            protocol::interactive_input_item_to_json(&item)
                .map_err(error::serialization_error_to_py)
        })
    }

    fn steer<'py>(&self, py: Python<'py>, text: String) -> PyResult<Bound<'py, PyAny>> {
        let locals = self.refresh_locals(py)?;
        let run = self.inner.clone();
        future_into_py_with_locals(py, locals, async move {
            let item = run
                .steer_input(&text)
                .await
                .map_err(error::binding_run_error_to_py)?;
            protocol::interactive_input_item_to_json(&item)
                .map_err(error::serialization_error_to_py)
        })
    }

    fn queue<'py>(&self, py: Python<'py>, text: String) -> PyResult<Bound<'py, PyAny>> {
        let locals = self.refresh_locals(py)?;
        let run = self.inner.clone();
        future_into_py_with_locals(py, locals, async move {
            let item = run
                .queue_input(&text)
                .await
                .map_err(error::binding_run_error_to_py)?;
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
        let locals = self.refresh_locals(py)?;
        let run = self.inner.clone();
        future_into_py_with_locals(py, locals, async move {
            run.update_input(input_id, &text)
                .await
                .map_err(error::binding_run_error_to_py)
        })
    }

    fn remove_input<'py>(&self, py: Python<'py>, input_id: u64) -> PyResult<Bound<'py, PyAny>> {
        let locals = self.refresh_locals(py)?;
        let run = self.inner.clone();
        future_into_py_with_locals(py, locals, async move {
            run.remove_input(input_id)
                .await
                .map_err(error::binding_run_error_to_py)
        })
    }

    fn set_paused<'py>(&self, py: Python<'py>, paused: bool) -> PyResult<Bound<'py, PyAny>> {
        let locals = self.refresh_locals(py)?;
        let run = self.inner.clone();
        future_into_py_with_locals(py, locals, async move {
            run.set_paused(paused)
                .await
                .map_err(error::binding_run_error_to_py)
        })
    }

    fn flush<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let locals = self.refresh_locals(py)?;
        let run = self.inner.clone();
        future_into_py_with_locals(py, locals, async move {
            run.flush().await.map_err(error::binding_run_error_to_py)
        })
    }

    fn snapshot<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let locals = self.refresh_locals(py)?;
        let run = self.inner.clone();
        future_into_py_with_locals(py, locals, async move {
            let snapshot = run
                .input_snapshot()
                .await
                .map_err(error::binding_run_error_to_py)?;
            protocol::interactive_input_snapshot_to_json(&snapshot)
                .map_err(error::serialization_error_to_py)
        })
    }

    fn interrupt<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let locals = self.refresh_locals(py)?;
        let run = self.inner.clone();
        future_into_py_with_locals(py, locals, async move {
            run.interrupt()
                .await
                .map_err(error::binding_run_error_to_py)
        })
    }

    #[pyo3(signature = (store=None))]
    fn save_session<'py>(
        &self,
        py: Python<'py>,
        store: Option<Bound<'_, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let locals = self.refresh_locals(py)?;
        let (target, temp_guard) = match store {
            Some(obj) => {
                let (resolved, guard) = session_store::resolve_store_for_operation(
                    py,
                    &obj,
                    self.configured_store.as_ref(),
                    &locals,
                )?;
                (Some(resolved), guard)
            }
            None => (None, None),
        };
        let run = self.inner.clone();
        future_into_py_with_locals(py, locals, async move {
            let _guard = temp_guard;
            run.save_session_to(target)
                .await
                .map_err(error::binding_run_error_to_py)
        })
    }

    fn update_settings<'py>(
        &self,
        py: Python<'py>,
        settings_json: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let update = config::parse_interactive_settings_update(&settings_json)
            .map_err(config::ProviderBuildError::into_py_err)?;
        let locals = self.refresh_locals(py)?;
        let run = self.inner.clone();
        future_into_py_with_locals(py, locals, async move {
            run.update_settings(update)
                .await
                .map_err(error::binding_run_error_to_py)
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
        let locals = self.refresh_locals(py)?;
        let run = self.inner.clone();
        future_into_py_with_locals(py, locals, async move {
            let outcome = run
                .compact(focus, policy)
                .await
                .map_err(error::binding_run_error_to_py)?;
            outcome
                .as_ref()
                .map(protocol::compaction_outcome_to_json)
                .transpose()
                .map_err(error::serialization_error_to_py)
        })
    }

    fn close<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let locals = self.refresh_locals(py)?;
        self.inner.request_cancel();
        let run = self.inner.clone();
        future_into_py_with_locals(py, locals, async move {
            run.close().await.map_err(error::binding_run_error_to_py)
        })
    }
}
