//! PyO3 adapter for typed agent construction.

use crate::{
    agent::PyAgent,
    config, error, protocol,
    session_store::{self, ConfiguredStore},
};
use merry::{
    AgentBuilder, AgentLoopConfig, PromptProfile, StructuredOutputRetryPolicy, ToolName, ToolSpec,
    binding::config::{
        self as binding_config, BindingWorkspaceProfileError, WorkspaceProfileInput,
    },
};
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::{future_into_py_with_locals, get_current_locals};
use std::num::{NonZeroU64, NonZeroUsize};

/// Mutable construction state exposed to Python before an agent is built.
#[pyclass(name = "AgentBuilder")]
pub(crate) struct PyAgentBuilder {
    inner: Option<AgentBuilder>,
    configured_store: Option<ConfiguredStore>,
    prompt_profile: Option<PromptProfile>,
    progress_commentary: Option<bool>,
    structured_output_retry_policy: Option<StructuredOutputRetryPolicy>,
}

#[pymethods]
impl PyAgentBuilder {
    #[new]
    fn new(session_id: String) -> PyResult<Self> {
        let session_id = merry::SessionId::new(&session_id)
            .map_err(|error| error::config_message_to_py(error.to_string()))?;
        Ok(Self {
            inner: Some(AgentBuilder::new(session_id)),
            configured_store: None,
            prompt_profile: None,
            progress_commentary: None,
            structured_output_retry_policy: None,
        })
    }

    // Keep the PyO3 ABI scalar-only; Python groups these fields in OpenAICompatible.
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (api_key, model, base_url=None, protocol=None, context_window_tokens=None, service_tier=None, headers_json=None, extra_body_json=None))]
    fn with_openai_compatible(
        &mut self,
        api_key: String,
        model: String,
        base_url: Option<String>,
        protocol: Option<String>,
        context_window_tokens: Option<u64>,
        service_tier: Option<String>,
        headers_json: Option<String>,
        extra_body_json: Option<String>,
    ) -> PyResult<()> {
        let provider = config::build_openai_compatible_provider(
            &api_key,
            &model,
            base_url.as_deref(),
            protocol.as_deref(),
            context_window_tokens,
            service_tier.as_deref(),
            headers_json.as_deref(),
            extra_body_json.as_deref(),
        )
        .map_err(config::ProviderBuildError::into_py_err)?;
        let builder = self.take_builder()?;
        self.inner = Some(builder.provider(provider));
        Ok(())
    }

    // Keep the PyO3 ABI scalar-only; Python groups these fields in Anthropic.
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (api_key, model, base_url=None, context_window_tokens=None, speed=None, headers_json=None, extra_body_json=None))]
    fn with_anthropic(
        &mut self,
        api_key: String,
        model: String,
        base_url: Option<String>,
        context_window_tokens: Option<u64>,
        speed: Option<String>,
        headers_json: Option<String>,
        extra_body_json: Option<String>,
    ) -> PyResult<()> {
        let provider = config::build_anthropic_provider(
            &api_key,
            &model,
            base_url.as_deref(),
            context_window_tokens,
            speed.as_deref(),
            headers_json.as_deref(),
            extra_body_json.as_deref(),
        )
        .map_err(config::ProviderBuildError::into_py_err)?;
        let builder = self.take_builder()?;
        self.inner = Some(builder.provider(provider));
        Ok(())
    }

    // Keep the PyO3 ABI scalar-only; Python groups these fields in OpenAICompatible.
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (api_key, model, base_url=None, protocol=None, context_window_tokens=None, service_tier=None, headers_json=None, extra_body_json=None))]
    fn with_compaction_openai_compatible(
        &mut self,
        api_key: String,
        model: String,
        base_url: Option<String>,
        protocol: Option<String>,
        context_window_tokens: Option<u64>,
        service_tier: Option<String>,
        headers_json: Option<String>,
        extra_body_json: Option<String>,
    ) -> PyResult<()> {
        let provider = config::build_openai_compatible_provider(
            &api_key,
            &model,
            base_url.as_deref(),
            protocol.as_deref(),
            context_window_tokens,
            service_tier.as_deref(),
            headers_json.as_deref(),
            extra_body_json.as_deref(),
        )
        .map_err(config::ProviderBuildError::into_py_err)?;
        let builder = self.take_builder()?;
        self.inner = Some(builder.compaction_provider(provider));
        Ok(())
    }

    // Keep the PyO3 ABI scalar-only; Python groups these fields in Anthropic.
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (api_key, model, base_url=None, context_window_tokens=None, speed=None, headers_json=None, extra_body_json=None))]
    fn with_compaction_anthropic(
        &mut self,
        api_key: String,
        model: String,
        base_url: Option<String>,
        context_window_tokens: Option<u64>,
        speed: Option<String>,
        headers_json: Option<String>,
        extra_body_json: Option<String>,
    ) -> PyResult<()> {
        let provider = config::build_anthropic_provider(
            &api_key,
            &model,
            base_url.as_deref(),
            context_window_tokens,
            speed.as_deref(),
            headers_json.as_deref(),
            extra_body_json.as_deref(),
        )
        .map_err(config::ProviderBuildError::into_py_err)?;
        let builder = self.take_builder()?;
        self.inner = Some(builder.compaction_provider(provider));
        Ok(())
    }

    #[pyo3(signature = (base_instructions, progress_commentary, progress_commentary_instructions, stable_blocks, reasoning_visibility=None))]
    fn with_prompt_profile(
        &mut self,
        base_instructions: Option<String>,
        progress_commentary: Option<bool>,
        progress_commentary_instructions: Option<String>,
        stable_blocks: Vec<(String, String)>,
        reasoning_visibility: Option<String>,
    ) -> PyResult<()> {
        if self.inner.is_none() {
            return Err(error::builder_consumed_to_py());
        }
        let profile = binding_config::build_prompt_profile(
            base_instructions,
            progress_commentary_instructions,
            stable_blocks,
            reasoning_visibility.as_deref(),
        )
        .map_err(error::config_message_to_py)?;
        self.prompt_profile = Some(profile);
        self.progress_commentary = progress_commentary;
        Ok(())
    }

    fn with_generation_config(
        &mut self,
        max_output_tokens: Option<u64>,
        parallel_tool_calls: Option<String>,
        reasoning_effort: Option<String>,
    ) -> PyResult<()> {
        let config = binding_config::build_generation_config(
            max_output_tokens,
            parallel_tool_calls.as_deref(),
            reasoning_effort.as_deref(),
        )
        .map_err(error::config_message_to_py)?;
        let builder = self.take_builder()?;
        self.inner = Some(builder.generation_config(config));
        Ok(())
    }

    // Keep the PyO3 ABI scalar-only; Python groups these values in WorkspaceLimits.
    #[allow(clippy::too_many_arguments)]
    fn with_workspace(
        &mut self,
        root: String,
        readonly_resource_roots: Vec<String>,
        enable_patch: bool,
        patch_write_scope: Option<Vec<String>>,
        forbidden_paths: Vec<String>,
        max_read_bytes: Option<usize>,
        max_read_lines: Option<usize>,
        max_write_bytes: Option<usize>,
        max_patch_bytes: Option<usize>,
    ) -> PyResult<()> {
        let profile = binding_config::build_workspace_profile(WorkspaceProfileInput {
            root,
            readonly_resource_roots,
            enable_patch,
            patch_write_scope,
            forbidden_paths,
            max_read_bytes,
            max_read_lines,
            max_write_bytes,
            max_patch_bytes,
        })
        .map_err(|err| match err {
            BindingWorkspaceProfileError::Config(message) => error::config_message_to_py(message),
            BindingWorkspaceProfileError::Profile(profile_err) => {
                error::profile_build_error_to_py(profile_err)
            }
        })?;
        let builder = self.take_builder()?;
        self.inner = Some(
            builder
                .profile(profile)
                .map_err(error::agent_build_error_to_py)?,
        );
        Ok(())
    }

    fn register_bridge_tool(
        &mut self,
        name: String,
        description: String,
        schema_json: String,
    ) -> PyResult<()> {
        let name =
            ToolName::new(&name).map_err(|error| error::config_message_to_py(error.to_string()))?;
        let schema =
            protocol::parse_input_schema(&schema_json).map_err(error::protocol_message_to_py)?;
        let spec = ToolSpec::new(name, &description, schema)
            .map_err(|error| error::config_message_to_py(error.to_string()))?;
        let builder = self.take_builder()?;
        self.inner = Some(builder.bridge_tool_spec(spec));
        Ok(())
    }

    fn with_session_store(&mut self, py: Python<'_>, store: Bound<'_, PyAny>) -> PyResult<()> {
        if self.inner.is_none() {
            return Err(error::builder_consumed_to_py());
        }
        let resolved =
            session_store::resolve_configured_store(py, &store, self.configured_store.as_ref())?;
        let builder = self.take_builder()?;
        self.inner = Some(builder.session_store(resolved.store()));
        self.configured_store = Some(resolved);
        Ok(())
    }

    fn with_session_lock(&mut self, enabled: bool) -> PyResult<()> {
        let builder = self.take_builder()?;
        self.inner = Some(builder.session_lock(enabled));
        Ok(())
    }

    fn with_history_retention(
        &mut self,
        mode: &str,
        max_segments: Option<usize>,
        max_bytes: Option<u64>,
        export_markdown: Option<bool>,
    ) -> PyResult<()> {
        let retention =
            binding_config::build_history_retention(mode, max_segments, max_bytes, export_markdown)
                .map_err(error::config_message_to_py)?;
        let builder = self.take_builder()?;
        self.inner = Some(builder.history_retention(retention));
        Ok(())
    }

    fn with_max_model_turns(&mut self, max_model_turns: usize) -> PyResult<()> {
        let config = AgentLoopConfig::new(max_model_turns)
            .map_err(|error| error::config_message_to_py(error.to_string()))?;
        let builder = self.take_builder()?;
        self.inner = Some(builder.loop_config(config));
        Ok(())
    }

    fn with_structured_output_retry_policy(&mut self, max_retries: usize) -> PyResult<()> {
        if self.inner.is_none() {
            return Err(error::builder_consumed_to_py());
        }
        self.structured_output_retry_policy = Some(StructuredOutputRetryPolicy::new(max_retries));
        Ok(())
    }

    fn with_context_window_tokens(&mut self, tokens: u64) -> PyResult<()> {
        let tokens = NonZeroU64::new(tokens).ok_or_else(|| {
            error::config_message_to_py("context_window_tokens must be greater than zero")
        })?;
        let builder = self.take_builder()?;
        self.inner = Some(builder.context_window_tokens(tokens));
        Ok(())
    }

    fn with_compaction(&mut self, config_json: String) -> PyResult<()> {
        let config =
            config::parse_compaction_config(&config_json).map_err(error::config_message_to_py)?;
        let builder = self.take_builder()?;
        self.inner = Some(builder.compaction(config));
        Ok(())
    }

    fn with_event_buffer_size(&mut self, size: usize) -> PyResult<()> {
        let size = NonZeroUsize::new(size).ok_or_else(|| {
            error::config_message_to_py("event buffer size must be greater than zero")
        })?;
        let builder = self.take_builder()?;
        self.inner = Some(builder.event_buffer_size(size));
        Ok(())
    }

    fn with_hook_subscriptions(&mut self, subscriptions_json: String) -> PyResult<()> {
        let subscriptions = protocol::parse_hook_subscriptions(&subscriptions_json)
            .map_err(error::config_message_to_py)?;
        let builder = self.take_builder()?;
        self.inner = Some(if subscriptions.is_empty() {
            builder
        } else {
            builder.bridge_hook_subscriptions(subscriptions)
        });
        Ok(())
    }

    fn build(&mut self, py: Python<'_>) -> PyResult<PyAgent> {
        let builder = self.take_finalized_builder()?;
        let configured_store = self.configured_store.take();
        let agent = py
            .detach(move || builder.build())
            .map_err(error::agent_build_error_to_py)?;
        Ok(PyAgent::new(agent, configured_store))
    }

    fn open<'py>(&mut self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        if self.inner.is_none() {
            return Err(error::builder_consumed_to_py());
        }
        let locals = get_current_locals(py)?;
        let builder = self.take_finalized_builder()?;
        let configured_store = self.configured_store.take();
        if let Some(store) = &configured_store {
            store.set_locals(py, locals.clone());
        }
        future_into_py_with_locals(py, locals, async move {
            match builder.open().await {
                Ok(agent) => Ok(PyAgent::new(agent, configured_store)),
                Err(err) => {
                    if let Some(store) = &configured_store {
                        store.clear_locals();
                    }
                    Err(error::agent_build_error_to_py(err))
                }
            }
        })
    }

    #[doc(hidden)]
    fn is_consumed(&self) -> bool {
        self.inner.is_none()
    }

    #[pyo3(signature = (store=None))]
    fn resume<'py>(
        &mut self,
        py: Python<'py>,
        store: Option<Bound<'_, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        if self.inner.is_none() {
            return Err(error::builder_consumed_to_py());
        }
        let locals = get_current_locals(py)?;
        let resolved = match store {
            Some(obj) => {
                session_store::resolve_configured_store(py, &obj, self.configured_store.as_ref())?
            }
            None => self.configured_store.clone().ok_or_else(|| {
                error::config_message_to_py(
                    "resume requires a store or a previously configured session store",
                )
            })?,
        };
        let builder = self.take_finalized_builder()?;
        self.configured_store = None;
        resolved.set_locals(py, locals.clone());
        let store_arc = resolved.store();
        future_into_py_with_locals(py, locals, async move {
            match builder.resume_from_store(store_arc).await {
                Ok(agent) => Ok(PyAgent::new(agent, Some(resolved))),
                Err(err) => {
                    resolved.clear_locals();
                    Err(error::agent_build_error_to_py(err))
                }
            }
        })
    }
}

impl PyAgentBuilder {
    fn take_builder(&mut self) -> PyResult<AgentBuilder> {
        self.inner.take().ok_or_else(error::builder_consumed_to_py)
    }

    fn take_finalized_builder(&mut self) -> PyResult<AgentBuilder> {
        let mut builder = self.take_builder()?;
        if let Some(profile) = self.prompt_profile.take() {
            builder = builder.prompt_profile(profile);
        }
        if let Some(enabled) = self.progress_commentary.take() {
            builder = builder.progress_commentary(enabled);
        }
        if let Some(policy) = self.structured_output_retry_policy.take() {
            builder = builder.structured_output_retry_policy(policy);
        }
        Ok(builder)
    }
}
