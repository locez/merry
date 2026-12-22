//! PyO3 adapter for the built Rust agent.

use crate::{
    config, error, protocol,
    run::PyAgentRun,
    session_store::{self, ConfiguredStore},
};
use merry::Agent;
use pyo3::prelude::*;
use pyo3_async_runtimes::{
    TaskLocals,
    tokio::{future_into_py_with_locals, get_current_locals},
};
use std::sync::Arc;

/// Built Rust-owned agent handle.
#[pyclass(name = "Agent")]
pub(crate) struct PyAgent {
    inner: Arc<Agent>,
    configured_store: Option<ConfiguredStore>,
    close_lock: Arc<tokio::sync::Mutex<()>>,
}

impl PyAgent {
    pub(crate) fn new(agent: Agent, configured_store: Option<ConfiguredStore>) -> Self {
        Self {
            inner: Arc::new(agent),
            configured_store,
            close_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    fn refresh_locals(&self, py: Python<'_>) -> PyResult<TaskLocals> {
        let locals = get_current_locals(py)?;
        if !self.inner.is_closed()
            && let Some(store) = &self.configured_store
        {
            store.set_locals(py, locals.clone());
        }
        Ok(locals)
    }

    fn sync_refresh_or_clear_closed_locals(&self, py: Python<'_>) {
        if self.inner.is_closed() {
            return;
        }
        if let Some(store) = &self.configured_store {
            store.sync_refresh_or_clear_closed_locals(py);
        }
    }
}

#[pymethods]
impl PyAgent {
    fn session_id(&self) -> String {
        self.inner.session_id().to_string()
    }

    #[pyo3(signature = (task, final_output_schema_json=None, ephemeral_context_json=None, final_output_options_json=None))]
    fn stream(
        &self,
        py: Python<'_>,
        task: String,
        final_output_schema_json: Option<String>,
        ephemeral_context_json: Option<String>,
        final_output_options_json: Option<String>,
    ) -> PyResult<PyAgentRun> {
        let agent = Arc::clone(&self.inner);
        let schema = final_output_schema_json
            .as_deref()
            .map(protocol::parse_input_schema)
            .transpose()
            .map_err(error::protocol_message_to_py)?;
        let options = final_output_options_json
            .as_deref()
            .map(protocol::parse_structured_output_config)
            .transpose()
            .map_err(error::config_message_to_py)?;
        let final_output = match (schema, options) {
            (Some(schema), options) => {
                let contract = merry::runtime::FinalOutputContract::with_config(
                    schema,
                    options.unwrap_or_default(),
                )
                .map_err(|source| {
                    error::agent_error_to_py(merry::AgentError::FinalOutputContract { source })
                })?;
                Some(contract)
            }
            (None, Some(_)) => {
                return Err(error::config_message_to_py(
                    "structured_output_options requires final_output_schema_json",
                ));
            }
            (None, None) => None,
        };
        let ephemeral_context = ephemeral_context_json
            .as_deref()
            .map(protocol::parse_ephemeral_turn_context)
            .transpose()
            .map_err(error::protocol_message_to_py)?;
        self.sync_refresh_or_clear_closed_locals(py);
        let configured_store = self.configured_store.clone();
        let result = py.detach(move || {
            let _guard = pyo3_async_runtimes::tokio::get_runtime().enter();
            agent.stream_with_owned_tool_handoff(&task, final_output, ephemeral_context)
        });
        result
            .map(|run| PyAgentRun::new(run, Arc::clone(&self.inner), configured_store))
            .map_err(error::agent_error_to_py)
    }

    fn start_session(&self, py: Python<'_>) -> PyResult<PyAgentRun> {
        self.sync_refresh_or_clear_closed_locals(py);
        let agent = Arc::clone(&self.inner);
        let configured_store = self.configured_store.clone();
        let result = py.detach(move || {
            let _guard = pyo3_async_runtimes::tokio::get_runtime().enter();
            agent.start_session_owned()
        });
        result
            .map(|run| PyAgentRun::new(run, Arc::clone(&self.inner), configured_store))
            .map_err(error::agent_error_to_py)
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
        let agent = Arc::clone(&self.inner);
        future_into_py_with_locals(py, locals, async move {
            let outcome = agent
                .compact(focus, policy)
                .await
                .map_err(error::agent_error_to_py)?;
            outcome
                .as_ref()
                .map(protocol::compaction_outcome_to_json)
                .transpose()
                .map_err(error::serialization_error_to_py)
        })
    }

    #[pyo3(signature = (store=None))]
    fn save_session<'py>(
        &self,
        py: Python<'py>,
        store: Option<Bound<'_, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let locals = self.refresh_locals(py)?;
        let agent = Arc::clone(&self.inner);
        match store {
            None => future_into_py_with_locals(py, locals, async move {
                agent.save_session().await.map_err(error::agent_error_to_py)
            }),
            Some(obj) => {
                let (target, temp_guard) = session_store::resolve_store_for_operation(
                    py,
                    &obj,
                    self.configured_store.as_ref(),
                    &locals,
                )?;
                future_into_py_with_locals(py, locals, async move {
                    let _guard = temp_guard;
                    agent
                        .save_session_to(target)
                        .await
                        .map_err(error::agent_error_to_py)
                })
            }
        }
    }

    fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    fn close<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let locals = self.refresh_locals(py)?;
        let agent = Arc::clone(&self.inner);
        let configured_store = self.configured_store.clone();
        let close_lock = Arc::clone(&self.close_lock);
        future_into_py_with_locals(py, locals, async move {
            let _close_guard = close_lock.lock().await;
            agent.close().await.map_err(error::agent_error_to_py)?;
            if let Some(store) = configured_store {
                store.clear_locals();
            }
            Ok(())
        })
    }
}
