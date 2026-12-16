//! PyO3 adapter for the built Rust agent.

use crate::{config, error, protocol, run::PyAgentRun};
use merry::Agent;
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::future_into_py;
use std::sync::Arc;

/// Built Rust-owned agent handle.
#[pyclass(name = "Agent")]
pub(crate) struct PyAgent {
    inner: Arc<Agent>,
    session_store_path: Option<String>,
}

impl PyAgent {
    pub(crate) fn new(agent: Agent, session_store_path: Option<String>) -> Self {
        Self {
            inner: Arc::new(agent),
            session_store_path,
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
        let session_store_path = self.session_store_path.clone();
        let result = py.detach(move || {
            let _guard = pyo3_async_runtimes::tokio::get_runtime().enter();
            agent.stream_with_owned_tool_handoff(&task, final_output, ephemeral_context)
        });
        result
            .map(|run| PyAgentRun::new(run, session_store_path))
            .map_err(error::agent_error_to_py)
    }

    fn start_session(&self, py: Python<'_>) -> PyResult<PyAgentRun> {
        let agent = Arc::clone(&self.inner);
        let session_store_path = self.session_store_path.clone();
        let result = py.detach(move || {
            let _guard = pyo3_async_runtimes::tokio::get_runtime().enter();
            agent.start_session_owned()
        });
        result
            .map(|run| PyAgentRun::new(run, session_store_path))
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
        let agent = Arc::clone(&self.inner);
        future_into_py(py, async move {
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

    fn save_session<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let agent = Arc::clone(&self.inner);
        future_into_py(py, async move {
            agent.save_session().await.map_err(error::agent_error_to_py)
        })
    }

    fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    fn close<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let agent = Arc::clone(&self.inner);
        future_into_py(py, async move {
            agent.close().await.map_err(error::agent_error_to_py)
        })
    }
}
