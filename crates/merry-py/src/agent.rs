//! PyO3 adapter for the built Rust agent.

use crate::{
    config, error, media, protocol,
    run::PyAgentRun,
    session_store::{self, ConfiguredStore},
};
use merry::Agent;
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::future_into_py_with_locals;
use std::{future::Future, path::Path, sync::Arc};

/// Built Rust-owned agent handle.
#[pyclass(name = "Agent")]
pub(crate) struct PyAgent {
    inner: Arc<Agent>,
    store: Option<ConfiguredStore>,
    close_lock: Arc<tokio::sync::Mutex<()>>,
}

impl PyAgent {
    pub(crate) fn new(agent: Agent, store: Option<ConfiguredStore>) -> Self {
        Self {
            inner: Arc::new(agent),
            store,
            close_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    fn run_async<'py, F, T>(
        &self,
        py: Python<'py>,
        f: impl FnOnce(Arc<Agent>) -> F,
    ) -> PyResult<Bound<'py, PyAny>>
    where
        F: Future<Output = PyResult<T>> + Send + 'static,
        T: for<'a> IntoPyObject<'a> + Send + 'static,
    {
        let locals = session_store::refresh(py, self.store.as_ref(), self.inner.is_closed())?;
        future_into_py_with_locals(py, locals, f(Arc::clone(&self.inner)))
    }
}

#[pymethods]
impl PyAgent {
    fn session_id(&self) -> String {
        self.inner.session_id().to_string()
    }

    #[pyo3(signature = (task, final_output_schema_json=None, ephemeral_context_json=None, final_output_options_json=None, attachments=None))]
    fn stream(
        &self,
        py: Python<'_>,
        task: String,
        final_output_schema_json: Option<String>,
        ephemeral_context_json: Option<String>,
        final_output_options_json: Option<String>,
        attachments: Option<Vec<Bound<'_, PyAny>>>,
    ) -> PyResult<PyAgentRun> {
        let agent = Arc::clone(&self.inner);
        let raw_media = media::extract_raw_media_list(py, attachments)?;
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
        session_store::sync_refresh(py, self.store.as_ref(), self.inner.is_closed());
        let store = self.store.clone();
        let result = py.detach(move || {
            let input =
                media::build_task_input(task, raw_media).map_err(merry::AgentError::from)?;
            let _guard = pyo3_async_runtimes::tokio::get_runtime().enter();
            agent.stream_with_owned_tool_handoff(input, final_output, ephemeral_context)
        });
        result
            .map(|run| PyAgentRun::new(run, Arc::clone(&self.inner), store))
            .map_err(error::agent_error_to_py)
    }

    fn start_session(&self, py: Python<'_>) -> PyResult<PyAgentRun> {
        session_store::sync_refresh(py, self.store.as_ref(), self.inner.is_closed());
        let agent = Arc::clone(&self.inner);
        let store = self.store.clone();
        let result = py.detach(move || {
            let _guard = pyo3_async_runtimes::tokio::get_runtime().enter();
            agent.start_session_owned()
        });
        result
            .map(|run| PyAgentRun::new(run, Arc::clone(&self.inner), store))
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
        self.run_async(py, |agent| async move {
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
        let locals = session_store::refresh(py, self.store.as_ref(), self.inner.is_closed())?;
        let target = store
            .map(|o| session_store::resolve_store(py, &o, self.store.as_ref(), Some(&locals)))
            .transpose()?;
        let agent = Arc::clone(&self.inner);
        future_into_py_with_locals(py, locals, async move {
            match target {
                None => agent.save_session().await,
                Some((s, _guard)) => agent.save_session_to(s.store()).await,
            }
            .map_err(error::agent_error_to_py)
        })
    }

    fn media_ingest<'py>(
        &self,
        py: Python<'py>,
        source: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let raw = media::extract_raw_media(py, source)?;
        self.run_async(py, |agent| async move {
            let input = media::blocking(move || raw.into_user_media(1)).await?;
            let s = agent
                .media()
                .ingest(input)
                .await
                .map_err(error::runtime_error_to_py)?;
            protocol::media_summary_to_json(&s).map_err(error::serialization_error_to_py)
        })
    }

    fn media_list<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.run_async(py, |agent| async move {
            protocol::media_summaries_to_json(&agent.media().list().await)
                .map_err(error::serialization_error_to_py)
        })
    }

    fn media_read_bytes<'py>(
        &self,
        py: Python<'py>,
        artifact_id: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let id = media::parse_artifact_id(&artifact_id)?;
        self.run_async(py, |agent| async move {
            let bytes = agent
                .media()
                .read_bytes(&id)
                .await
                .map_err(error::runtime_error_to_py)?;
            Ok(media::PyBytesOut(bytes))
        })
    }

    fn media_export<'py>(
        &self,
        py: Python<'py>,
        artifact_id: String,
        dest_path: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let id = media::parse_artifact_id(&artifact_id)?;
        if dest_path.trim().is_empty() || dest_path.contains('\0') {
            return Err(error::config_message_to_py(
                "dest_path must not be blank or contain NUL",
            ));
        }
        self.run_async(py, |agent| async move {
            let h = agent.media();
            h.export(&id, Path::new(&dest_path))
                .await
                .map_err(error::runtime_error_to_py)?;
            let summary = h
                .list()
                .await
                .into_iter()
                .find(|s| s.artifact_id.as_ref() == Some(&id))
                .ok_or_else(|| {
                    error::config_message_to_py(format!("media artifact {id} not found"))
                })?;
            protocol::media_summary_to_json(&summary).map_err(error::serialization_error_to_py)
        })
    }

    fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    fn close<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let (store, close_lock) = (self.store.clone(), Arc::clone(&self.close_lock));
        self.run_async(py, |agent| async move {
            let _guard = close_lock.lock().await;
            agent.close().await.map_err(error::agent_error_to_py)?;
            if let Some(s) = store {
                s.clear_locals();
            }
            Ok(())
        })
    }
}
