//! High-level agent builder and session facade.

use super::run::AgentRun;
use crate::{
    errors::{AgentBuildError, AgentError},
    profile::{AgentProfile, AgentProfileContext},
    providers::{ConfiguredModelProvider, RuntimeBuilderProviderExt},
    run_result::RunResult,
    stream::{
        AgentEventStream, StructuredAgentEventStream, StructuredAgentRun, StructuredRunResult,
    },
    tools::{Tool, ToolBuildError},
};
use merry_core::{SessionId, ToolInputSchema, ToolName, ToolSpec};
use merry_llm::{GenerationConfig, ModelName, ModelProvider};
use merry_runtime::{
    Agent as RuntimeAgent, AgentConfig, AgentLoopConfig, CitationCompactionPolicy,
    CompactionConfig, CompactionOutcome, EphemeralTurnContext, FinalOutputContract,
    HistoryRetention, IntoSessionStore, MediaBlobStore, MediaHandle, MediaProcessor,
    ProviderFileCache, Runtime, RuntimeBuilder, RuntimeModelRole, RuntimeProfile, StepContext,
    StepInput, StructuredOutputConfig, StructuredOutputRetryPolicy, TurnBudget, TurnRequest,
    UserMessageInput,
};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use std::{
    borrow::Cow,
    num::{NonZeroU64, NonZeroUsize},
    sync::Arc,
};

/// Text or multimodal user input accepted by [`Agent`] execution methods.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskInput {
    /// Plain user text.
    Text(String),
    /// Validated multimodal user message.
    Message(UserMessageInput),
}

impl TaskInput {
    pub(crate) fn into_user_message(self) -> Result<UserMessageInput, merry_runtime::RuntimeError> {
        match self {
            Self::Text(text) => UserMessageInput::text_only(&text),
            Self::Message(message) => Ok(message),
        }
    }

    pub(crate) fn into_step_input(self) -> Result<StepInput, merry_runtime::RuntimeError> {
        StepInput::from_user_messages([self.into_user_message()?])
    }
}

macro_rules! impl_text_task_input {
    ($($ty:ty),+ $(,)?) => {
        $(impl From<$ty> for TaskInput {
            fn from(text: $ty) -> Self { Self::Text(text.into()) }
        })+
    };
}
impl_text_task_input!(&str, String, &String, Cow<'_, str>);

impl From<UserMessageInput> for TaskInput {
    fn from(message: UserMessageInput) -> Self {
        Self::Message(message)
    }
}

/// Builder for a high-level semantic Merry agent.
///
/// The builder owns only application-facing composition. The resulting
/// [`Agent`] delegates execution and state to [`Runtime`]. A primary provider
/// must be configured before [`Self::build`], [`Self::open`], or [`Self::resume_from_store`].
pub struct AgentBuilder {
    runtime_builder: RuntimeBuilder,
    loop_config: AgentLoopConfig,
    generation_config: GenerationConfig,
    has_primary_provider: bool,
    profile: Option<Arc<dyn AgentProfile>>,
}

impl AgentBuilder {
    /// Creates a builder for a new or persisted session.
    ///
    /// When a [`crate::SessionStore`] is configured, exclusive session
    /// locking is enabled by default so concurrent processes cannot double-write
    /// the same session. Call [`Self::session_lock`] with `false` to opt out.
    #[must_use]
    pub fn new(session_id: SessionId) -> Self {
        Self {
            runtime_builder: Runtime::builder(session_id).session_lock(true),
            loop_config: AgentLoopConfig::default(),
            generation_config: GenerationConfig::default(),
            has_primary_provider: false,
            profile: None,
        }
    }

    /// Installs a provider-neutral configured provider component.
    #[must_use]
    pub fn provider(mut self, provider: ConfiguredModelProvider) -> Self {
        self.has_primary_provider |= provider.role() == RuntimeModelRole::Primary;
        self.runtime_builder = self.runtime_builder.with_provider(provider);
        self
    }

    /// Installs a primary provider and model directly through Merry's provider trait.
    #[must_use]
    pub fn model_provider(mut self, provider: Arc<dyn ModelProvider>, model: ModelName) -> Self {
        self.runtime_builder = self.runtime_builder.model_provider(provider, model);
        self.has_primary_provider = true;
        self
    }

    /// Installs a dedicated provider component for [`RuntimeModelRole::ContextCompaction`].
    #[must_use]
    pub fn compaction_provider(self, provider: ConfiguredModelProvider) -> Self {
        self.provider(provider.with_role(RuntimeModelRole::ContextCompaction))
    }

    /// Installs a dedicated compaction provider and model directly through Merry's provider trait.
    #[must_use]
    pub fn compaction_model_provider(
        mut self,
        provider: Arc<dyn ModelProvider>,
        model: ModelName,
    ) -> Self {
        self.runtime_builder = self.runtime_builder.model_provider_for_role(
            RuntimeModelRole::ContextCompaction,
            provider,
            model,
        );
        self
    }

    /// Applies a low-level provider-neutral runtime profile directly.
    ///
    /// This is the runtime escape hatch. Use [`Self::profile`] for an
    /// application-level profile that also owns the agent loop policy.
    pub fn runtime_profile(mut self, profile: RuntimeProfile) -> Result<Self, AgentBuildError> {
        self.runtime_builder = self.runtime_builder.with_profile(profile)?;
        Ok(self)
    }

    /// Applies an application-level agent profile and its loop policy.
    pub fn profile<P>(mut self, profile: P) -> Result<Self, AgentBuildError>
    where
        P: AgentProfile + 'static,
    {
        let mut context = AgentProfileContext::new(self.runtime_builder, self.loop_config);
        profile.configure(&mut context)?;
        let (runtime_builder, loop_config) = context.into_parts()?;
        self.runtime_builder = runtime_builder;
        self.loop_config = loop_config;
        self.profile = Some(Arc::new(profile));
        Ok(self)
    }

    /// Overrides the bounded model-turn policy used by normal runs.
    #[must_use]
    pub fn loop_config(mut self, config: AgentLoopConfig) -> Self {
        self.loop_config = config;
        self
    }

    /// Sets the number of model continuations allowed after a structured
    /// output decoder rejects the model's final-output call.
    #[must_use]
    pub fn structured_output_retry_policy(mut self, policy: StructuredOutputRetryPolicy) -> Self {
        self.loop_config = self
            .loop_config
            .clone()
            .with_structured_output_retry_policy(policy);
        self
    }

    /// Sets provider-neutral model generation controls.
    #[must_use]
    pub fn generation_config(mut self, config: GenerationConfig) -> Self {
        self.generation_config = config;
        self
    }

    /// Sets an explicit context-window size in tokens for this session.
    ///
    /// This takes precedence over provider-reported capabilities and fallback
    /// defaults when computing context budgets and automatic compaction triggers.
    #[must_use]
    pub fn context_window_tokens(mut self, tokens: NonZeroU64) -> Self {
        self.runtime_builder = self.runtime_builder.context_window_tokens(tokens);
        self
    }

    /// Configures automatic checkpoint compaction policy for this session.
    #[must_use]
    pub fn compaction(mut self, config: CompactionConfig) -> Self {
        self.runtime_builder = self.runtime_builder.automatic_compaction(config);
        self
    }

    /// Installs an in-process Rust hook registry for lifecycle interception.
    #[must_use]
    pub fn hooks(mut self, hooks: merry_runtime::HookRegistry) -> Self {
        if !hooks.is_empty() {
            self.runtime_builder = self.runtime_builder.hooks(Arc::new(hooks));
        }
        self
    }

    /// Installs a custom object-safe in-process Rust hook handler.
    #[must_use]
    pub fn hook_handler(mut self, handler: Arc<dyn merry_runtime::RuntimeHookHandler>) -> Self {
        self.runtime_builder = self.runtime_builder.hooks(handler);
        self
    }

    /// Declares host-bridged lifecycle hook subscriptions (used by foreign-language SDKs).
    ///
    /// Hook points not present in `subscriptions` are never emitted on the run stream.
    #[doc(hidden)]
    #[must_use]
    pub fn bridge_hook_subscriptions(
        mut self,
        subscriptions: merry_runtime::HookSubscriptions,
    ) -> Self {
        self.runtime_builder = self
            .runtime_builder
            .bridge_hook_subscriptions(subscriptions);
        self
    }

    /// Sets the stable prompt composition for this session.
    #[must_use]
    pub fn prompt_profile(mut self, profile: merry_runtime::PromptProfile) -> Self {
        self.runtime_builder = self.runtime_builder.prompt_profile(profile);
        self
    }

    /// Controls whether the runtime asks the model to emit brief tool-progress commentary.
    #[must_use]
    pub fn progress_commentary(mut self, enabled: bool) -> Self {
        self.runtime_builder = self.runtime_builder.progress_commentary(enabled);
        self
    }

    /// Registers one typed application tool.
    #[must_use]
    pub fn tool(mut self, tool: Tool) -> Self {
        self.runtime_builder = self
            .runtime_builder
            .register_tool(tool.into_registered_tool());
        self
    }

    /// Registers discovered dynamic HTTP MCP meta-tools onto this agent.
    #[cfg(feature = "mcp")]
    #[must_use]
    pub fn mcp_toolset(self, toolset: crate::mcp::McpToolset) -> Self {
        let (tools, _warnings) = toolset.into_parts();
        self.register_tools(tools)
    }

    /// Registers a tool whose invocation is handed to the embedding host.
    ///
    /// The facade owns bridge registration and explicit opt-in. Bindings and
    /// other foreign-language hosts only need to provide the provider-neutral
    /// name, description, and object input schema; runtime admission and
    /// result persistence remain in Rust.
    pub fn bridge_tool(
        self,
        name: ToolName,
        description: &str,
        input_schema: ToolInputSchema,
    ) -> Result<Self, AgentBuildError> {
        let spec = ToolSpec::new(name, description, input_schema)
            .map_err(ToolBuildError::from)
            .map_err(|source| AgentBuildError::Tool { source })?;
        Ok(self
            .allow_bridge_tools()
            .register_tool(merry_runtime::RegisteredTool::bridge(spec)))
    }

    /// Registers an already validated bridge tool specification.
    #[doc(hidden)]
    #[must_use]
    pub fn bridge_tool_spec(self, spec: ToolSpec) -> Self {
        self.allow_bridge_tools()
            .register_tool(merry_runtime::RegisteredTool::bridge(spec))
    }

    /// Registers one low-level runtime or host integration tool.
    #[doc(hidden)]
    #[must_use]
    pub fn register_tool(mut self, tool: merry_runtime::RegisteredTool) -> Self {
        self.runtime_builder = self.runtime_builder.register_tool(tool);
        self
    }

    /// Registers low-level runtime or host integration tools in the supplied order.
    #[doc(hidden)]
    #[must_use]
    pub fn register_tools<I>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = merry_runtime::RegisteredTool>,
    {
        for tool in tools {
            self = self.register_tool(tool);
        }
        self
    }

    /// Enables explicit host-side bridge tool execution for this agent.
    #[doc(hidden)]
    #[must_use]
    pub fn allow_bridge_tools(mut self) -> Self {
        self.runtime_builder = self.runtime_builder.allow_bridge_tools();
        self
    }

    /// Sets the store used by explicit and automatic session savepoints.
    #[must_use]
    pub fn session_store(mut self, store: impl IntoSessionStore) -> Self {
        self.runtime_builder = self.runtime_builder.session_store(store);
        self
    }

    /// Controls whether this agent acquires an exclusive session lock
    /// on its configured [`crate::SessionStore`] (enabled by default).
    #[must_use]
    pub fn session_lock(mut self, enabled: bool) -> Self {
        self.runtime_builder = self.runtime_builder.session_lock(enabled);
        self
    }

    /// Configures how compacted session history is retained in memory and on disk.
    #[must_use]
    pub fn history_retention(mut self, retention: HistoryRetention) -> Self {
        self.runtime_builder = self.runtime_builder.history_retention(retention);
        self
    }

    /// Sets the bounded runtime event buffer capacity.
    #[must_use]
    pub fn event_buffer_size(mut self, size: NonZeroUsize) -> Self {
        self.runtime_builder = self.runtime_builder.event_buffer_size(size);
        self
    }

    /// Overrides the binary blob store used for session media artifacts.
    #[must_use]
    pub fn media_blob_store(mut self, store: Arc<dyn MediaBlobStore>) -> Self {
        self.runtime_builder = self.runtime_builder.media_blob_store(store);
        self
    }

    /// Overrides the media ingestion and delivery adaptation processor.
    #[must_use]
    pub fn media_processor(mut self, processor: Arc<dyn MediaProcessor>) -> Self {
        self.runtime_builder = self.runtime_builder.media_processor(processor);
        self
    }

    /// Overrides the provider Files API upload handle cache.
    #[must_use]
    pub fn provider_file_cache(mut self, cache: Arc<dyn ProviderFileCache>) -> Self {
        self.runtime_builder = self.runtime_builder.provider_file_cache(cache);
        self
    }

    fn prepare_build(
        self,
    ) -> Result<(RuntimeBuilder, impl FnOnce(Runtime) -> Agent), AgentBuildError> {
        if !self.has_primary_provider {
            return Err(AgentBuildError::MissingPrimaryProvider);
        }
        let Self {
            runtime_builder,
            loop_config,
            generation_config,
            profile,
            ..
        } = self;
        Ok((runtime_builder, move |runtime| Agent {
            runtime,
            loop_config,
            generation_config,
            profile,
        }))
    }

    /// Builds a new agent with the configured runtime state.
    pub fn build(self) -> Result<Agent, AgentBuildError> {
        let (builder, finish) = self.prepare_build()?;
        Ok(finish(builder.build()?))
    }

    /// Asynchronously opens a new agent session, acquiring an async exclusive lock if enabled.
    pub async fn open(self) -> Result<Agent, AgentBuildError> {
        let (builder, finish) = self.prepare_build()?;
        Ok(finish(builder.open().await?))
    }

    /// Resumes this agent's session from a configured or explicit session store.
    pub async fn resume_from_store(
        self,
        store: impl IntoSessionStore,
    ) -> Result<Agent, AgentBuildError> {
        let (builder, finish) = self.prepare_build()?;
        Ok(finish(builder.resume_from_store(store).await?))
    }
}

/// High-level semantic agent handle for one session.
///
/// Clones share the same runtime-owned session. The runtime admits one active
/// run or direct mutation per session at a time.
#[derive(Clone)]
pub struct Agent {
    runtime: Runtime,
    loop_config: AgentLoopConfig,
    generation_config: GenerationConfig,
    profile: Option<Arc<dyn AgentProfile>>,
}

impl Agent {
    pub(crate) fn from_runtime_parts(
        runtime: Runtime,
        loop_config: AgentLoopConfig,
        generation_config: GenerationConfig,
        profile: Option<Arc<dyn AgentProfile>>,
    ) -> Self {
        Self {
            runtime,
            loop_config,
            generation_config,
            profile,
        }
    }

    pub(crate) fn runtime(&self) -> &Runtime {
        &self.runtime
    }

    pub(crate) fn into_runtime(self) -> Runtime {
        self.runtime
    }

    /// Returns a cloneable inspection and control handle for this agent's session.
    #[must_use]
    pub fn session_handle(&self) -> crate::coding::CodingSessionHandle {
        crate::coding::CodingSessionHandle::from_runtime(self.runtime.clone())
    }

    /// Returns a scoped handle for ingesting, listing, reading, and exporting session media.
    #[must_use]
    pub fn media(&self) -> MediaHandle {
        self.runtime.media()
    }

    /// Returns a point-in-time snapshot of active session-scoped permission
    /// grants and user-authored review guidance notes.
    #[must_use]
    pub fn active_permission_grants(&self) -> crate::permissions::ActivePermissionGrants {
        self.runtime.active_permission_grants()
    }

    /// Revokes one active session-scoped permission grant by its stable ID.
    pub fn revoke_session_grant(
        &self,
        id: crate::permissions::SessionGrantId,
    ) -> Result<bool, crate::process::ProcessRunnerError> {
        self.runtime.revoke_session_grant(id)
    }

    /// Clears all active session-scoped permission grants immediately.
    pub fn clear_session_grants(&self) -> Result<(), crate::process::ProcessRunnerError> {
        self.runtime.clear_session_grants()
    }

    /// Revokes one session-scoped human review guidance note by its stable ID.
    #[must_use]
    pub fn revoke_review_guidance(&self, id: crate::permissions::ReviewGuidanceId) -> bool {
        self.runtime.revoke_review_guidance(id)
    }

    /// Returns the session identity owned by this agent.
    #[must_use]
    pub fn session_id(&self) -> &SessionId {
        self.runtime.session_id()
    }

    /// Returns the configured bounded loop policy.
    #[must_use]
    pub fn loop_config(&self) -> &AgentLoopConfig {
        &self.loop_config
    }

    /// Returns the configured application-level profile when one was installed.
    #[must_use]
    pub fn profile(&self) -> Option<&dyn AgentProfile> {
        self.profile.as_deref()
    }

    /// Runs one task to a terminal, blocked, failed, or cancelled result.
    pub async fn run(&self, task: impl Into<TaskInput>) -> Result<RunResult, AgentError> {
        self.run_with_config(task.into(), None, self.loop_config.clone())
            .await
    }

    /// Runs one task with turn-scoped non-persisted ephemeral context blocks.
    pub async fn run_with_ephemeral_context(
        &self,
        task: impl Into<TaskInput>,
        ephemeral_context: EphemeralTurnContext,
    ) -> Result<RunResult, AgentError> {
        self.run_with_config(
            task.into(),
            Some(ephemeral_context),
            self.loop_config.clone(),
        )
        .await
    }

    /// Runs one task and decodes its runtime-recorded final output as `T`.
    ///
    /// `T` must produce an object-shaped JSON Schema. Merry validates that
    /// contract before starting the model loop; scalar and array output types
    /// return [`AgentError::FinalOutputContract`] immediately.
    pub async fn run_structured<T>(
        &self,
        task: impl Into<TaskInput>,
    ) -> Result<StructuredRunResult<T>, AgentError>
    where
        T: DeserializeOwned + JsonSchema,
    {
        self.run_structured_with_config(task, StructuredOutputConfig::default())
            .await
    }

    /// Runs one task with explicit structured-output transport options and decodes
    /// its runtime-recorded final output as `T`.
    pub async fn run_structured_with_config<T>(
        &self,
        task: impl Into<TaskInput>,
        structured_output: StructuredOutputConfig,
    ) -> Result<StructuredRunResult<T>, AgentError>
    where
        T: DeserializeOwned + JsonSchema,
    {
        let config = self.structured_loop_config::<T>(structured_output)?;
        let result = self.run_with_config(task.into(), None, config).await?;
        StructuredRunResult::from_run(result)
    }

    /// Starts an event-only stream for one non-interactive task.
    ///
    /// Registered Rust tools are executed by runtime and are therefore not
    /// exposed as invocation messages. A host that deliberately owns tool
    /// callables can use [`Self::stream_with_tool_handoff`] instead.
    pub fn stream(&self, task: impl Into<TaskInput>) -> Result<AgentEventStream, AgentError> {
        let run = self.stream_with_config(task.into(), None, self.loop_config.clone())?;
        Ok(AgentEventStream::new(run))
    }

    /// Starts an event-only stream for one task with turn-scoped non-persisted
    /// ephemeral context blocks.
    pub fn stream_with_ephemeral_context(
        &self,
        task: impl Into<TaskInput>,
        ephemeral_context: EphemeralTurnContext,
    ) -> Result<AgentEventStream, AgentError> {
        let run = self.stream_with_config(
            task.into(),
            Some(ephemeral_context),
            self.loop_config.clone(),
        )?;
        Ok(AgentEventStream::new(run))
    }

    /// Starts the explicit host-tool handoff stream for one task.
    ///
    /// This is an adapter API for bindings or a Rust host that registered
    /// low-level bridge tools. The caller must submit a complete invocation
    /// batch before requesting the next message.
    #[doc(hidden)]
    pub fn stream_with_tool_handoff(
        &self,
        task: impl Into<TaskInput>,
    ) -> Result<AgentRun, AgentError> {
        self.stream_with_config(task.into(), None, self.loop_config.clone())
    }

    /// Starts an owned host-tool handoff stream for a foreign-language binding,
    /// with optional final structured-output schema and turn-scoped ephemeral context.
    ///
    /// The returned handle keeps the same message-first and batch-resolution
    /// contract as [`Self::stream_with_tool_handoff`] without exposing Rust
    /// borrow lifetimes to the binding layer.
    pub fn stream_with_owned_tool_handoff(
        &self,
        task: impl Into<TaskInput>,
        final_output: Option<FinalOutputContract>,
        ephemeral_context: Option<EphemeralTurnContext>,
    ) -> Result<crate::binding::OwnedAgentRun, AgentError> {
        let config = match final_output {
            Some(contract) => self
                .loop_config
                .clone()
                .with_final_output_contract(contract),
            None => self.loop_config.clone(),
        };
        let run = self.start_turn_runtime(task.into(), ephemeral_context, config)?;
        Ok(crate::binding::OwnedAgentRun::from_runtime_run(
            self.runtime.clone(),
            run,
        ))
    }

    /// Starts a live stream whose terminal result is decoded as `T`.
    ///
    /// `T` must produce an object-shaped JSON Schema. The schema is compiled
    /// before the provider is called, so an unsupported shape is reported at
    /// stream construction time.
    pub fn stream_structured<T>(
        &self,
        task: impl Into<TaskInput>,
    ) -> Result<StructuredAgentEventStream<T>, AgentError>
    where
        T: DeserializeOwned + JsonSchema,
    {
        self.stream_structured_with_config(task, StructuredOutputConfig::default())
    }

    /// Starts a live stream with explicit structured-output transport options
    /// whose terminal result is decoded as `T`.
    pub fn stream_structured_with_config<T>(
        &self,
        task: impl Into<TaskInput>,
        structured_output: StructuredOutputConfig,
    ) -> Result<StructuredAgentEventStream<T>, AgentError>
    where
        T: DeserializeOwned + JsonSchema,
    {
        let config = self.structured_loop_config::<T>(structured_output)?;
        Ok(StructuredAgentEventStream::new(AgentEventStream::new(
            self.stream_with_config(task.into(), None, config)?,
        )))
    }

    /// Starts a structured-output stream with explicit host-tool handoff.
    #[doc(hidden)]
    pub fn stream_structured_with_tool_handoff<T>(
        &self,
        task: impl Into<TaskInput>,
    ) -> Result<StructuredAgentRun<T>, AgentError>
    where
        T: DeserializeOwned + JsonSchema,
    {
        let config = self.structured_loop_config::<T>(StructuredOutputConfig::default())?;
        Ok(StructuredAgentRun::new(self.stream_with_config(
            task.into(),
            None,
            config,
        )?))
    }

    /// Starts a long-lived session run (`WaitForInput`) on the unified runtime [`RuntimeAgent`].
    pub fn start_session(&self) -> Result<merry_runtime::AgentRun, AgentError> {
        let config = AgentConfig::from_loop_config(self.loop_config.clone())
            .with_budget(TurnBudget::default());
        RuntimeAgent::new(self.runtime.clone(), config)
            .start_session(self.step_context())
            .map_err(AgentError::from)
    }

    /// Starts an owned long-lived session run (`WaitForInput`) for foreign-language bindings.
    pub fn start_session_owned(&self) -> Result<crate::binding::OwnedAgentRun, AgentError> {
        let run = self.start_session()?;
        Ok(crate::binding::OwnedAgentRun::from_runtime_run(
            self.runtime.clone(),
            run,
        ))
    }

    /// Manually compacts session history outside an active run, optionally
    /// emphasizing `focus` instructions and overriding the configured
    /// [`CitationCompactionPolicy`] for this call.
    ///
    /// Returns `Ok(None)` when no compressible history exists before the
    /// retained tail.
    pub async fn compact(
        &self,
        focus: Option<String>,
        policy: Option<CitationCompactionPolicy>,
    ) -> Result<Option<CompactionOutcome>, AgentError> {
        self.runtime
            .compact_context(policy, focus, StepContext::default())
            .await
            .map_err(AgentError::from)
    }

    /// Saves the current resume-safe session state to its configured store.
    pub async fn save_session(&self) -> Result<(), AgentError> {
        self.runtime.save_session().await.map_err(AgentError::from)
    }

    /// Saves the current resume-safe session state to an explicit store.
    pub async fn save_session_to(&self, store: impl IntoSessionStore) -> Result<(), AgentError> {
        self.runtime
            .save_session_to(store)
            .await
            .map_err(AgentError::from)
    }

    /// Returns a read-only trajectory observability handle for this session.
    #[must_use]
    pub fn trajectory_handle(&self) -> crate::observability::TrajectoryHandle {
        crate::observability::TrajectoryHandle::from_runtime(self.runtime.clone())
    }

    /// Returns whether [`Self::close`] has closed this agent session.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.runtime.is_closed()
    }

    /// Closes this agent session, releasing any held OS-level session lock and
    /// removing an untouched empty session directory.
    ///
    /// Closing is idempotent once completed. Subsequent operations on the
    /// closed agent fail with [`merry_runtime::RuntimeError::SessionClosed`].
    pub async fn close(&self) -> Result<(), AgentError> {
        self.runtime.close().await.map_err(AgentError::from)
    }

    fn prepare_turn(
        &self,
        task: TaskInput,
        ephemeral_context: Option<EphemeralTurnContext>,
        config: AgentLoopConfig,
    ) -> Result<(RuntimeAgent, TurnRequest), AgentError> {
        let mut input = task.into_step_input().map_err(AgentError::from)?;
        if let Some(ephemeral_context) = ephemeral_context {
            input = input.with_ephemeral_context(ephemeral_context);
        }
        let runtime_agent =
            RuntimeAgent::new(self.runtime.clone(), AgentConfig::from_loop_config(config));
        Ok((runtime_agent, TurnRequest::new(input, self.step_context())))
    }

    async fn run_with_config(
        &self,
        task: TaskInput,
        ephemeral_context: Option<EphemeralTurnContext>,
        config: AgentLoopConfig,
    ) -> Result<RunResult, AgentError> {
        let (runtime_agent, request) = self.prepare_turn(task, ephemeral_context, config)?;
        let result = runtime_agent
            .run_turn(request)
            .await
            .map_err(AgentError::from)?;
        RunResult::from_runtime(&self.runtime, &result).await
    }

    fn start_turn_runtime(
        &self,
        task: TaskInput,
        ephemeral_context: Option<EphemeralTurnContext>,
        config: AgentLoopConfig,
    ) -> Result<merry_runtime::AgentRun, AgentError> {
        let (runtime_agent, request) = self.prepare_turn(task, ephemeral_context, config)?;
        runtime_agent.start_turn(request).map_err(AgentError::from)
    }

    fn stream_with_config(
        &self,
        task: TaskInput,
        ephemeral_context: Option<EphemeralTurnContext>,
        config: AgentLoopConfig,
    ) -> Result<AgentRun, AgentError> {
        let stream = self.start_turn_runtime(task, ephemeral_context, config)?;
        Ok(AgentRun::new(self.runtime.clone(), stream))
    }

    fn step_context(&self) -> StepContext {
        StepContext::default().with_generation_config(self.generation_config.clone())
    }

    fn structured_loop_config<T>(
        &self,
        structured_output: StructuredOutputConfig,
    ) -> Result<AgentLoopConfig, AgentError>
    where
        T: DeserializeOwned + JsonSchema,
    {
        let schema = ToolInputSchema::new(schemars::schema_for!(T)).map_err(|source| {
            AgentError::FinalOutputContract {
                source: merry_runtime::FinalOutputContractError::Core(source),
            }
        })?;
        let contract = FinalOutputContract::with_config(schema, structured_output)
            .map_err(|source| AgentError::FinalOutputContract { source })?
            .with_output_decoder::<T>();
        Ok(self
            .loop_config
            .clone()
            .with_final_output_contract(contract))
    }
}
