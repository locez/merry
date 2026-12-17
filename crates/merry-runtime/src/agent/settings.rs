//! Live runtime settings updates applied both while idle and during active agent runs.

use super::AgentError;
use crate::{
    AcceptedLocalWorkspaceProcessAdmission, CatalogContextWindowHint, CompactionConfig,
    PermissionAdmissionSource, PermissionReviewMode, PermissionedProcessRunnerFactory,
    ProcessRunner, Runtime, RuntimeModelRole, SubagentConfig,
};
use merry_llm::{GenerationConfig, ModelName, ModelProvider, ModelRetryPolicy, ReasoningEffort};
use std::{
    num::{NonZeroU64, NonZeroUsize},
    sync::Arc,
};

/// Provider-neutral model selection for subsequent agent requests.
#[derive(Clone)]
pub struct AgentModelSelection {
    pub(crate) provider: Arc<dyn ModelProvider>,
    pub(crate) model: ModelName,
    pub(crate) retry_policy: ModelRetryPolicy,
    pub(crate) reasoning_effort: Option<ReasoningEffort>,
    pub(crate) catalog_context_window: Option<CatalogContextWindowHint>,
}

/// Subagent admission and concurrency settings for subsequent delegated work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentSubagentSettings {
    pub(crate) enabled: bool,
    pub(crate) config: SubagentConfig,
}

impl AgentSubagentSettings {
    /// Creates subagent admission and concurrency settings.
    #[must_use]
    pub fn new(enabled: bool, config: SubagentConfig) -> Self {
        Self { enabled, config }
    }
}

/// Replacement local-workspace process execution lane for subsequent tool actions.
#[derive(Clone)]
pub struct AgentProcessExecutionUpdate {
    pub(crate) admission: AcceptedLocalWorkspaceProcessAdmission,
    pub(crate) runner: Arc<dyn ProcessRunner>,
    pub(crate) permissioned_factory: Arc<dyn PermissionedProcessRunnerFactory>,
}

impl AgentProcessExecutionUpdate {
    /// Creates a replacement process execution lane update.
    #[must_use]
    pub fn new(
        admission: AcceptedLocalWorkspaceProcessAdmission,
        runner: Arc<dyn ProcessRunner>,
        permissioned_factory: Arc<dyn PermissionedProcessRunnerFactory>,
    ) -> Self {
        Self {
            admission,
            runner,
            permissioned_factory,
        }
    }
}

impl AgentModelSelection {
    /// Creates a model selection for a provider, model name, and retry policy.
    #[must_use]
    pub fn new(
        provider: Arc<dyn ModelProvider>,
        model: ModelName,
        retry_policy: ModelRetryPolicy,
    ) -> Self {
        Self {
            provider,
            model,
            retry_policy,
            reasoning_effort: None,
            catalog_context_window: None,
        }
    }

    /// Sets an optional reasoning-effort override.
    #[must_use]
    pub fn with_reasoning_effort(mut self, reasoning_effort: Option<ReasoningEffort>) -> Self {
        self.reasoning_effort = reasoning_effort;
        self
    }

    /// Sets an optional catalog context-window hint.
    #[must_use]
    pub fn with_catalog_context_window(
        mut self,
        catalog_context_window: Option<CatalogContextWindowHint>,
    ) -> Self {
        self.catalog_context_window = catalog_context_window;
        self
    }
}

/// Live settings update applicable to an [`crate::Agent`] (idle) or [`crate::AgentControl`] (running).
#[derive(Clone, Default)]
pub struct AgentSettingsUpdate {
    pub(crate) generation_config: Option<GenerationConfig>,
    primary_model: Option<AgentModelSelection>,
    role_models: Vec<(RuntimeModelRole, Option<AgentModelSelection>)>,
    subagents: Option<AgentSubagentSettings>,
    automatic_compaction: Option<CompactionConfig>,
    context_window_tokens: Option<Option<NonZeroU64>>,
    primary_catalog_context_window: Option<(ModelName, Option<CatalogContextWindowHint>)>,
    max_parallel_tool_calls: Option<NonZeroUsize>,
    permission_review_mode: Option<PermissionReviewMode>,
    permission_admission_source: Option<Arc<dyn PermissionAdmissionSource>>,
    process_execution: Option<AgentProcessExecutionUpdate>,
    workspace_writable: Option<bool>,
}

impl AgentSettingsUpdate {
    /// Replaces the generation config used by subsequent model steps.
    #[must_use]
    pub fn with_generation_config(mut self, generation_config: GenerationConfig) -> Self {
        self.generation_config = Some(generation_config);
        self
    }

    /// Replaces the primary model selection for subsequent steps.
    #[must_use]
    pub fn with_primary_model(mut self, primary_model: AgentModelSelection) -> Self {
        self.primary_model = Some(primary_model);
        self
    }

    /// Replaces or clears a role-specific model selection.
    #[must_use]
    pub fn with_role_model(
        mut self,
        role: RuntimeModelRole,
        model: Option<AgentModelSelection>,
    ) -> Self {
        self.role_models.push((role, model));
        self
    }

    /// Replaces subagent admission and concurrency settings.
    #[must_use]
    pub fn with_subagents(mut self, subagents: AgentSubagentSettings) -> Self {
        self.subagents = Some(subagents);
        self
    }

    /// Replaces automatic compaction settings for subsequent requests.
    #[must_use]
    pub fn with_automatic_compaction(mut self, automatic_compaction: CompactionConfig) -> Self {
        self.automatic_compaction = Some(automatic_compaction);
        self
    }

    /// Replaces or clears the explicit context-window override.
    #[must_use]
    pub fn with_context_window_tokens(mut self, context_window_tokens: Option<NonZeroU64>) -> Self {
        self.context_window_tokens = Some(context_window_tokens);
        self
    }

    /// Updates the primary model's catalog context-window hint if the model matches.
    #[must_use]
    pub fn with_primary_catalog_context_window(
        mut self,
        model: ModelName,
        hint: Option<CatalogContextWindowHint>,
    ) -> Self {
        self.primary_catalog_context_window = Some((model, hint));
        self
    }

    /// Replaces the maximum concurrent parallel tool calls per wave.
    #[must_use]
    pub fn with_max_parallel_tool_calls(mut self, limit: NonZeroUsize) -> Self {
        self.max_parallel_tool_calls = Some(limit);
        self
    }

    /// Replaces the live permission review mode.
    #[must_use]
    pub fn with_permission_review_mode(mut self, mode: PermissionReviewMode) -> Self {
        self.permission_review_mode = Some(mode);
        self
    }

    /// Replaces the host permission admission source.
    #[must_use]
    pub fn with_permission_admission_source(
        mut self,
        source: Arc<dyn PermissionAdmissionSource>,
    ) -> Self {
        self.permission_admission_source = Some(source);
        self
    }

    /// Replaces the local-workspace process execution lane.
    #[must_use]
    pub fn with_process_execution(
        mut self,
        process_execution: AgentProcessExecutionUpdate,
    ) -> Self {
        self.process_execution = Some(process_execution);
        self
    }

    /// Updates whether the workspace is currently writable for runtime features
    /// such as Plan Mode guidance and `.git/info/exclude` management.
    #[must_use]
    pub fn with_workspace_writable(mut self, workspace_writable: bool) -> Self {
        self.workspace_writable = Some(workspace_writable);
        self
    }
}

pub(crate) async fn apply_settings_to_runtime(
    runtime: &Runtime,
    active_generation_config: Option<&mut GenerationConfig>,
    update: AgentSettingsUpdate,
) -> Result<(), AgentError> {
    if let Some(subagents) = update.subagents {
        runtime
            .update_interactive_subagents(subagents.enabled, subagents.config)
            .await?;
    }
    if let Some(generation_config) = update.generation_config {
        runtime.update_interactive_generation_config(generation_config.clone());
        if let Some(slot) = active_generation_config {
            *slot = generation_config;
        }
    }
    if let Some(primary_model) = update.primary_model {
        runtime
            .update_interactive_role_model(RuntimeModelRole::Primary, Some(primary_model))
            .await;
    }
    for (role, model) in update.role_models {
        runtime.update_interactive_role_model(role, model).await;
    }
    if let Some((model, hint)) = update.primary_catalog_context_window {
        runtime
            .update_interactive_primary_catalog_context_window(&model, hint)
            .await;
    }
    if let Some(automatic_compaction) = update.automatic_compaction {
        runtime
            .update_interactive_automatic_compaction(automatic_compaction)
            .await;
    }
    if let Some(context_window_tokens) = update.context_window_tokens {
        runtime
            .update_interactive_context_window_tokens(context_window_tokens)
            .await;
    }
    if let Some(limit) = update.max_parallel_tool_calls {
        runtime.update_interactive_max_parallel_tool_calls(limit);
    }
    if let Some(source) = update.permission_admission_source {
        runtime
            .update_interactive_permission_admission_source(source)
            .await;
    }
    if let Some(mode) = update.permission_review_mode {
        runtime
            .update_interactive_permission_review_mode(mode)
            .await;
    }
    if let Some(process_execution) = update.process_execution {
        runtime
            .update_interactive_process_execution(process_execution)
            .await;
    }
    if let Some(workspace_writable) = update.workspace_writable {
        runtime.update_interactive_workspace_writable(workspace_writable);
    }
    Ok(())
}
