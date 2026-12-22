//! UniFFI adapter for typed agent construction.

use crate::{
    agent::MerryAgent,
    auth::{HostBearerTokenProvider, HostBearerTokenProviderAdapter},
    config::{
        CompactionConfigRecord, GenerationConfigRecord, HistoryRetentionRecord,
        HookSubscriptionsRecord, McpServerConfigRecord, PromptProfileRecord, ProviderConfig,
        WorkspaceConfigRecord, u64_to_usize,
    },
    error::{self, MerryFfiError},
};
use merry::{
    AgentBuilder, AgentLoopConfig, BearerTokenProvider, FileSessionStore, PromptProfile, SessionId,
    SessionStore, StructuredOutputRetryPolicy, ToolName,
    binding::{ToolSpec, wire},
};
use std::{
    num::{NonZeroU64, NonZeroUsize},
    sync::{Arc, Mutex},
};

struct BuilderState {
    inner: AgentBuilder,
    provider_config: Option<ProviderConfig>,
    compaction_provider_config: Option<ProviderConfig>,
    bearer_token_provider: Option<Arc<dyn HostBearerTokenProvider>>,
    session_store: Option<Arc<dyn SessionStore>>,
    prompt_profile: Option<PromptProfile>,
    progress_commentary: Option<bool>,
    structured_output_retry_policy: Option<StructuredOutputRetryPolicy>,
    mcp_servers: Vec<McpServerConfigRecord>,
}

struct FinalizedBuilder {
    builder: AgentBuilder,
    session_store: Option<Arc<dyn SessionStore>>,
    mcp_servers: Vec<McpServerConfigRecord>,
}

/// Mutable construction handle for building or resuming a [`MerryAgent`].
#[derive(uniffi::Object)]
pub struct MerryAgentBuilder {
    state: Mutex<Option<BuilderState>>,
}

#[uniffi::export(async_runtime = "tokio")]
impl MerryAgentBuilder {
    /// Creates a new agent builder for `session_id`.
    #[uniffi::constructor]
    pub fn new(session_id: String) -> Result<Arc<Self>, MerryFfiError> {
        let session_id =
            SessionId::new(&session_id).map_err(|err| error::config_error(err.to_string()))?;
        Ok(Arc::new(Self {
            state: Mutex::new(Some(BuilderState {
                inner: AgentBuilder::new(session_id),
                provider_config: None,
                compaction_provider_config: None,
                bearer_token_provider: None,
                session_store: None,
                prompt_profile: None,
                progress_commentary: None,
                structured_output_retry_policy: None,
                mcp_servers: Vec::new(),
            })),
        }))
    }

    /// Configures the primary model provider from in-memory credentials.
    pub fn set_provider(&self, config: ProviderConfig) -> Result<(), MerryFfiError> {
        config.validate_early()?;
        self.with_state_mut(|state| {
            state.provider_config = Some(config);
            Ok(())
        })
    }

    /// Configures a dedicated model provider for context compaction.
    pub fn set_compaction_provider(&self, config: ProviderConfig) -> Result<(), MerryFfiError> {
        config.validate_early()?;
        self.with_state_mut(|state| {
            state.compaction_provider_config = Some(config);
            Ok(())
        })
    }

    /// Installs or clears the host bearer token provider required by
    /// [`ProviderConfig::ChatGptPlan`]. May be called before or after
    /// [`Self::set_provider`] / [`Self::set_compaction_provider`].
    pub fn set_bearer_token_provider(
        &self,
        token_provider: Option<Arc<dyn HostBearerTokenProvider>>,
    ) -> Result<(), MerryFfiError> {
        self.with_state_mut(|state| {
            state.bearer_token_provider = token_provider;
            Ok(())
        })
    }

    /// Sets stable prompt instructions and commentary preferences.
    pub fn set_prompt_profile(&self, profile: PromptProfileRecord) -> Result<(), MerryFfiError> {
        let (parsed, commentary) = profile.to_merry()?;
        self.with_state_mut(|state| {
            state.prompt_profile = Some(parsed);
            state.progress_commentary = commentary;
            Ok(())
        })
    }

    /// Configures provider-neutral model generation parameters.
    pub fn set_generation_config(
        &self,
        config: GenerationConfigRecord,
    ) -> Result<(), MerryFfiError> {
        let parsed = config.to_merry()?;
        self.update_builder(|builder| Ok(builder.generation_config(parsed)))
    }

    /// Installs the workspace coding profile and file tools.
    pub fn set_workspace(&self, workspace: WorkspaceConfigRecord) -> Result<(), MerryFfiError> {
        let profile = workspace.build_profile()?;
        self.update_builder(|builder| {
            builder
                .profile(profile)
                .map_err(error::from_agent_build_error)
        })
    }

    /// Registers trusted Streamable HTTP MCP servers discovered asynchronously
    /// during [`Self::build`] or [`Self::resume`].
    pub fn set_mcp_servers(
        &self,
        servers: Vec<McpServerConfigRecord>,
    ) -> Result<(), MerryFfiError> {
        #[cfg(not(feature = "mcp"))]
        if !servers.is_empty() {
            return Err(error::feature_disabled("mcp", "MCP server integration"));
        }
        #[cfg(feature = "mcp")]
        for server in &servers {
            if let Some(proxy_policy) = &server.proxy_policy {
                proxy_policy.to_merry()?;
            }
        }
        self.with_state_mut(|state| {
            state.mcp_servers = servers;
            Ok(())
        })
    }

    /// Registers one host-executed bridge tool in deterministic registration order.
    pub fn register_bridge_tool(
        &self,
        name: String,
        description: String,
        schema_json: String,
    ) -> Result<(), MerryFfiError> {
        let name = ToolName::new(&name).map_err(|err| error::config_error(err.to_string()))?;
        let schema = wire::parse_input_schema(&schema_json).map_err(error::protocol_error)?;
        let spec = ToolSpec::new(name, &description, schema)
            .map_err(|err| error::config_error(err.to_string()))?;
        self.update_builder(|builder| Ok(builder.bridge_tool_spec(spec)))
    }

    /// Configures a file-backed session store path.
    pub fn set_session_store(&self, path: String) -> Result<(), MerryFfiError> {
        if path.trim().is_empty() {
            return Err(error::config_error("session store path must not be empty"));
        }
        let mut guard = self
            .state
            .lock()
            .map_err(|_| error::run_state_error("agent builder lock is poisoned"))?;
        let state = guard.take().ok_or_else(error::builder_consumed)?;
        let BuilderState {
            inner,
            provider_config,
            compaction_provider_config,
            bearer_token_provider,
            prompt_profile,
            progress_commentary,
            structured_output_retry_policy,
            mcp_servers,
            ..
        } = state;
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(path));
        let inner = inner.session_store(Arc::clone(&store));
        *guard = Some(BuilderState {
            inner,
            provider_config,
            compaction_provider_config,
            bearer_token_provider,
            session_store: Some(store),
            prompt_profile,
            progress_commentary,
            structured_output_retry_policy,
            mcp_servers,
        });
        Ok(())
    }

    /// Controls whether exclusive OS-level session locking is enabled.
    pub fn set_session_lock(&self, enabled: bool) -> Result<(), MerryFfiError> {
        self.update_builder(|builder| Ok(builder.session_lock(enabled)))
    }

    /// Configures how compacted session history is retained.
    pub fn set_history_retention(
        &self,
        retention: HistoryRetentionRecord,
    ) -> Result<(), MerryFfiError> {
        let parsed = retention.to_merry()?;
        self.update_builder(|builder| Ok(builder.history_retention(parsed)))
    }

    /// Sets the maximum model turns allowed per run.
    pub fn set_max_model_turns(&self, max_model_turns: u64) -> Result<(), MerryFfiError> {
        let turns = u64_to_usize("max_model_turns", max_model_turns)?;
        let config =
            AgentLoopConfig::new(turns).map_err(|err| error::config_error(err.to_string()))?;
        self.update_builder(|builder| Ok(builder.loop_config(config)))
    }

    /// Sets the structured output decoder retry budget.
    pub fn set_structured_output_retry_policy(
        &self,
        max_retries: u64,
    ) -> Result<(), MerryFfiError> {
        let retries = u64_to_usize("max_retries", max_retries)?;
        self.with_state_mut(|state| {
            state.structured_output_retry_policy = Some(StructuredOutputRetryPolicy::new(retries));
            Ok(())
        })
    }

    /// Sets an explicit session context window override in tokens.
    pub fn set_context_window_tokens(&self, tokens: u64) -> Result<(), MerryFfiError> {
        let tokens = NonZeroU64::new(tokens).ok_or_else(|| {
            error::config_error("context_window_tokens must be greater than zero")
        })?;
        self.update_builder(|builder| Ok(builder.context_window_tokens(tokens)))
    }

    /// Configures automatic checkpoint compaction.
    pub fn set_compaction(&self, config: CompactionConfigRecord) -> Result<(), MerryFfiError> {
        let parsed = config.to_merry()?;
        self.update_builder(|builder| Ok(builder.compaction(parsed)))
    }

    /// Sets the bounded runtime event buffer capacity.
    pub fn set_event_buffer_size(&self, size: u64) -> Result<(), MerryFfiError> {
        let size = u64_to_usize("event_buffer_size", size)?;
        let size = NonZeroUsize::new(size)
            .ok_or_else(|| error::config_error("event_buffer_size must be greater than zero"))?;
        self.update_builder(|builder| Ok(builder.event_buffer_size(size)))
    }

    /// Subscribes host-bridged lifecycle hooks.
    pub fn set_hook_subscriptions(
        &self,
        subscriptions: HookSubscriptionsRecord,
    ) -> Result<(), MerryFfiError> {
        let parsed = subscriptions.to_merry()?;
        self.update_builder(|builder| {
            Ok(if parsed.is_empty() {
                builder
            } else {
                builder.bridge_hook_subscriptions(parsed)
            })
        })
    }

    /// Returns whether `build`, `build_sync`, or `resume` has already consumed this builder.
    pub fn is_consumed(&self) -> bool {
        self.state
            .lock()
            .map(|guard| guard.is_none())
            .unwrap_or(true)
    }

    /// Builds a new [`MerryAgent`] synchronously without performing network IO.
    ///
    /// Fails with a `Config` error if MCP servers are configured; use
    /// [`Self::build`] when MCP server discovery is required.
    pub fn build_sync(&self) -> Result<Arc<MerryAgent>, MerryFfiError> {
        let FinalizedBuilder {
            builder,
            session_store,
            mcp_servers,
        } = self.take_finalized_state()?;
        if !mcp_servers.is_empty() {
            return Err(error::config_error(
                "build_sync cannot perform async MCP server discovery; call async build() instead",
            ));
        }
        let agent = builder.build().map_err(error::from_agent_build_error)?;
        Ok(Arc::new(MerryAgent::new(agent, session_store)))
    }

    /// Builds a new [`MerryAgent`], discovering any configured HTTP MCP servers
    /// asynchronously without blocking the caller thread.
    pub async fn build(&self) -> Result<Arc<MerryAgent>, MerryFfiError> {
        let FinalizedBuilder {
            mut builder,
            session_store,
            mcp_servers,
        } = self.take_finalized_state()?;
        builder = attach_mcp_servers(builder, &mcp_servers).await?;
        let agent = builder.build().map_err(error::from_agent_build_error)?;
        Ok(Arc::new(MerryAgent::new(agent, session_store)))
    }

    /// Resumes an existing session from `path` (or the configured session store),
    /// discovering any configured HTTP MCP servers asynchronously.
    pub async fn resume(&self, path: Option<String>) -> Result<Arc<MerryAgent>, MerryFfiError> {
        let FinalizedBuilder {
            mut builder,
            session_store,
            mcp_servers,
        } = self.take_finalized_state()?;
        let resolved_store: Arc<dyn SessionStore> = match path {
            Some(path) => {
                if path.trim().is_empty() {
                    return Err(error::config_error("session store path must not be empty"));
                }
                Arc::new(FileSessionStore::new(path))
            }
            None => session_store.ok_or_else(|| {
                error::config_error(
                    "resume requires a path or a previously configured session store",
                )
            })?,
        };
        builder = attach_mcp_servers(builder, &mcp_servers).await?;
        let final_store = Some(Arc::clone(&resolved_store));
        let agent = builder
            .resume_from_store(resolved_store)
            .await
            .map_err(error::from_agent_build_error)?;
        Ok(Arc::new(MerryAgent::new(agent, final_store)))
    }
}

impl MerryAgentBuilder {
    fn with_state_mut<R>(
        &self,
        f: impl FnOnce(&mut BuilderState) -> Result<R, MerryFfiError>,
    ) -> Result<R, MerryFfiError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| error::run_state_error("agent builder lock is poisoned"))?;
        let state = guard.as_mut().ok_or_else(error::builder_consumed)?;
        f(state)
    }

    fn update_builder(
        &self,
        f: impl FnOnce(AgentBuilder) -> Result<AgentBuilder, MerryFfiError>,
    ) -> Result<(), MerryFfiError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| error::run_state_error("agent builder lock is poisoned"))?;
        let state = guard.take().ok_or_else(error::builder_consumed)?;
        let BuilderState {
            inner,
            provider_config,
            compaction_provider_config,
            bearer_token_provider,
            session_store,
            prompt_profile,
            progress_commentary,
            structured_output_retry_policy,
            mcp_servers,
        } = state;
        match f(inner) {
            Ok(updated) => {
                *guard = Some(BuilderState {
                    inner: updated,
                    provider_config,
                    compaction_provider_config,
                    bearer_token_provider,
                    session_store,
                    prompt_profile,
                    progress_commentary,
                    structured_output_retry_policy,
                    mcp_servers,
                });
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    fn take_finalized_state(&self) -> Result<FinalizedBuilder, MerryFfiError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| error::run_state_error("agent builder lock is poisoned"))?;
        let state = guard.take().ok_or_else(error::builder_consumed)?;
        let mut builder = state.inner;
        let uses_chatgpt_plan = state
            .provider_config
            .as_ref()
            .is_some_and(ProviderConfig::requires_bearer_token_provider)
            || state
                .compaction_provider_config
                .as_ref()
                .is_some_and(ProviderConfig::requires_bearer_token_provider);
        let adapted_token_provider: Option<Arc<dyn BearerTokenProvider>> =
            match (uses_chatgpt_plan, state.bearer_token_provider) {
                (true, Some(host)) => Some(Arc::new(HostBearerTokenProviderAdapter::new(host))),
                (true, None) => {
                    return Err(error::config_error(
                        "ChatGptPlan provider requires a HostBearerTokenProvider",
                    ));
                }
                (false, Some(_)) => {
                    return Err(error::config_error(
                        "bearer_token_provider was provided without a ChatGptPlan provider",
                    ));
                }
                (false, None) => None,
            };
        if let Some(provider_config) = state.provider_config {
            let provider =
                provider_config.build_configured_provider(adapted_token_provider.as_ref())?;
            builder = builder.provider(provider);
        }
        if let Some(compaction_config) = state.compaction_provider_config {
            let compaction =
                compaction_config.build_configured_provider(adapted_token_provider.as_ref())?;
            builder = builder.compaction_provider(compaction);
        }
        if let Some(profile) = state.prompt_profile {
            builder = builder.prompt_profile(profile);
        }
        if let Some(enabled) = state.progress_commentary {
            builder = builder.progress_commentary(enabled);
        }
        if let Some(policy) = state.structured_output_retry_policy {
            builder = builder.structured_output_retry_policy(policy);
        }
        Ok(FinalizedBuilder {
            builder,
            session_store: state.session_store,
            mcp_servers: state.mcp_servers,
        })
    }
}

#[cfg(feature = "mcp")]
async fn attach_mcp_servers(
    builder: AgentBuilder,
    records: &[McpServerConfigRecord],
) -> Result<AgentBuilder, MerryFfiError> {
    if records.is_empty() {
        return Ok(builder);
    }
    let servers = crate::config::build_mcp_server_configs(records)?;
    let toolset = merry::mcp::McpToolset::discover(&servers)
        .await
        .map_err(|err| error::config_error(format!("MCP server discovery failed: {err}")))?;
    Ok(builder.mcp_toolset(toolset))
}

#[cfg(not(feature = "mcp"))]
async fn attach_mcp_servers(
    builder: AgentBuilder,
    records: &[McpServerConfigRecord],
) -> Result<AgentBuilder, MerryFfiError> {
    if !records.is_empty() {
        return Err(error::feature_disabled("mcp", "MCP server integration"));
    }
    Ok(builder)
}
