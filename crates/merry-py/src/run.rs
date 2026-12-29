//! PyO3 adapter for the unified owned agent run (single-turn and long-lived sessions).

use crate::{
    config, error, media, protocol,
    session_store::{self, ConfiguredStore},
};
use merry::{
    Agent,
    binding::{BindingAgentRun, OwnedAgentRun},
};
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::future_into_py_with_locals;
use std::{future::Future, sync::Arc};

/// Unified single-consumer owned run bridging stream, input queue, and control handles.
#[pyclass(name = "AgentRun")]
pub(crate) struct PyAgentRun {
    inner: BindingAgentRun,
    agent: Arc<Agent>,
    store: Option<ConfiguredStore>,
}

impl PyAgentRun {
    pub(crate) fn new(
        run: OwnedAgentRun,
        agent: Arc<Agent>,
        store: Option<ConfiguredStore>,
    ) -> Self {
        let inner = BindingAgentRun::new(run, store.as_ref().map(ConfiguredStore::store));
        Self {
            inner,
            agent,
            store,
        }
    }

    fn refresh(&self, py: Python<'_>) -> PyResult<pyo3_async_runtimes::TaskLocals> {
        session_store::refresh(py, self.store.as_ref(), self.agent.is_closed())
    }

    fn run_async<'py, F, T>(&self, py: Python<'py>, fut: F) -> PyResult<Bound<'py, PyAny>>
    where
        F: Future<Output = PyResult<T>> + Send + 'static,
        T: for<'a> IntoPyObject<'a> + Send + 'static,
    {
        future_into_py_with_locals(py, self.refresh(py)?, fut)
    }

    fn send_input<'py>(
        &self,
        py: Python<'py>,
        text: String,
        attachments: Option<Vec<Bound<'_, PyAny>>>,
        ephemeral_json: Option<String>,
        mode: u8,
    ) -> PyResult<Bound<'py, PyAny>> {
        let raw_media = media::extract_raw_media_list(py, attachments)?;
        let ephemeral = ephemeral_json
            .as_deref()
            .map(protocol::parse_ephemeral_turn_context)
            .transpose()
            .map_err(error::protocol_message_to_py)?;
        let run = self.inner.clone();
        self.run_async(py, async move {
            let input = media::build_task_input_async(text, raw_media).await?;
            let item = match mode {
                0 => run.submit_input(input, ephemeral).await,
                1 => run.steer_input(input).await,
                _ => run.queue_input(input).await,
            }
            .map_err(error::binding_run_error_to_py)?;
            protocol::interactive_input_item_to_json(&item)
                .map_err(error::serialization_error_to_py)
        })
    }
}

#[pymethods]
impl PyAgentRun {
    fn next<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let run = self.inner.clone();
        self.run_async(py, async move {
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

    #[pyo3(signature = (batch_id, results_json, media_batches=None, artifact_batches=None))]
    fn submit_tool_results<'py>(
        &self,
        py: Python<'py>,
        batch_id: String,
        results_json: String,
        media_batches: Option<Vec<Vec<Bound<'_, PyAny>>>>,
        artifact_batches: Option<Vec<Vec<String>>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let batch_id =
            protocol::parse_batch_id(&batch_id).map_err(error::protocol_message_to_py)?;
        let results =
            protocol::parse_tool_results(&results_json).map_err(error::protocol_message_to_py)?;
        let (raw_media, parsed_artifacts) =
            media::extract_tool_batches(py, results.len(), media_batches, artifact_batches)?;
        let (run, agent) = (self.inner.clone(), Arc::clone(&self.agent));
        self.run_async(py, async move {
            let results =
                media::attach_tool_media(&agent, results, raw_media, parsed_artifacts).await?;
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
        let run = self.inner.clone();
        self.run_async(py, async move {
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
        let run = self.inner.clone();
        self.run_async(py, async move {
            run.fail_hook_invocation(invocation_id, message)
                .await
                .map_err(error::binding_run_error_to_py)
        })
    }

    fn result<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let run = self.inner.clone();
        self.run_async(py, async move {
            let result = run.result().await.map_err(error::binding_run_error_to_py)?;
            protocol::run_result_to_json(&result).map_err(error::serialization_error_to_py)
        })
    }

    fn cancel<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let locals = self.refresh(py)?;
        self.inner.request_cancel();
        let run = self.inner.clone();
        future_into_py_with_locals(py, locals, async move {
            let result = run.cancel().await.map_err(error::binding_run_error_to_py)?;
            protocol::run_result_to_json(&result).map_err(error::serialization_error_to_py)
        })
    }

    #[pyo3(signature = (text, ephemeral_context_json=None, attachments=None))]
    fn submit<'py>(
        &self,
        py: Python<'py>,
        text: String,
        ephemeral_context_json: Option<String>,
        attachments: Option<Vec<Bound<'_, PyAny>>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.send_input(py, text, attachments, ephemeral_context_json, 0)
    }

    #[pyo3(signature = (text, attachments=None))]
    fn steer<'py>(
        &self,
        py: Python<'py>,
        text: String,
        attachments: Option<Vec<Bound<'_, PyAny>>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.send_input(py, text, attachments, None, 1)
    }

    #[pyo3(signature = (text, attachments=None))]
    fn queue<'py>(
        &self,
        py: Python<'py>,
        text: String,
        attachments: Option<Vec<Bound<'_, PyAny>>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.send_input(py, text, attachments, None, 2)
    }

    fn update_input<'py>(
        &self,
        py: Python<'py>,
        input_id: u64,
        text: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let run = self.inner.clone();
        self.run_async(py, async move {
            run.update_input(input_id, &text)
                .await
                .map_err(error::binding_run_error_to_py)
        })
    }

    fn remove_input<'py>(&self, py: Python<'py>, input_id: u64) -> PyResult<Bound<'py, PyAny>> {
        let run = self.inner.clone();
        self.run_async(py, async move {
            run.remove_input(input_id)
                .await
                .map_err(error::binding_run_error_to_py)
        })
    }

    fn set_paused<'py>(&self, py: Python<'py>, paused: bool) -> PyResult<Bound<'py, PyAny>> {
        let run = self.inner.clone();
        self.run_async(py, async move {
            run.set_paused(paused)
                .await
                .map_err(error::binding_run_error_to_py)
        })
    }

    fn flush<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let run = self.inner.clone();
        self.run_async(py, async move {
            run.flush().await.map_err(error::binding_run_error_to_py)
        })
    }

    fn snapshot<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let run = self.inner.clone();
        self.run_async(py, async move {
            let snapshot = run
                .input_snapshot()
                .await
                .map_err(error::binding_run_error_to_py)?;
            protocol::interactive_input_snapshot_to_json(&snapshot)
                .map_err(error::serialization_error_to_py)
        })
    }

    fn interrupt<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let run = self.inner.clone();
        self.run_async(py, async move {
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
        let locals = self.refresh(py)?;
        let target = match store {
            Some(o) => Some(session_store::resolve_store(
                py,
                &o,
                self.store.as_ref(),
                Some(&locals),
            )?),
            None => None,
        };
        let run = self.inner.clone();
        future_into_py_with_locals(py, locals, async move {
            let (s, _guard) = target.map_or((None, None), |(c, g)| (Some(c.store()), g));
            run.save_session_to(s)
                .await
                .map_err(error::binding_run_error_to_py)
        })
    }

    fn update_settings<'py>(
        &self,
        py: Python<'py>,
        settings_json: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let update = config::parse_interactive_settings_update(&settings_json)?;
        let run = self.inner.clone();
        self.run_async(py, async move {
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
        let run = self.inner.clone();
        self.run_async(py, async move {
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
        let locals = self.refresh(py)?;
        self.inner.request_cancel();
        let run = self.inner.clone();
        future_into_py_with_locals(py, locals, async move {
            run.close().await.map_err(error::binding_run_error_to_py)
        })
    }
}
