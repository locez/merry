//! Live interactive settings updates and hook-facing runtime helpers.

use super::{Runtime, auto_compaction, state};
use crate::{
    CompactionConfig, CompactionOutcome, RuntimeError, events::ActiveStepPermit,
    model_config::ModelProviderConfig,
};
use merry_llm::ModelName;
use std::{num::NonZeroU64, sync::Arc};

impl Runtime {
    /// Returns the automatic compaction policy used by subsequent requests.
    pub async fn automatic_compaction_config(&self) -> CompactionConfig {
        self.inner.models.automatic_compaction.read().await.clone()
    }

    pub(crate) async fn update_interactive_role_model(
        &self,
        role: crate::RuntimeModelRole,
        model: Option<crate::InteractivePrimaryModel>,
    ) {
        let entry = model.map(|selected| {
            ModelProviderConfig::new(selected.provider, selected.model, selected.retry_policy)
                .with_reasoning_effort(selected.reasoning_effort)
                .with_catalog_context_window(selected.catalog_context_window)
        });
        if role == crate::RuntimeModelRole::Primary
            && let Some(ref cfg) = entry
            && let Some(manager) = self.inner.subagents.manager.as_ref()
        {
            manager.update_parent_primary_model(crate::ParentPrimaryModel {
                provider: cfg.provider(),
                model: cfg.model().clone(),
                retry_policy: cfg.retry_policy(),
            });
        }
        self.inner
            .models
            .role_overrides
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(role, entry);
    }

    pub(crate) async fn update_interactive_primary_catalog_context_window(
        &self,
        model: &ModelName,
        hint: Option<crate::CatalogContextWindowHint>,
    ) {
        let mut overrides = self
            .inner
            .models
            .role_overrides
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current = match overrides.get(&crate::RuntimeModelRole::Primary) {
            Some(Some(existing)) => Some(existing.clone()),
            Some(None) => None,
            None => self
                .inner
                .models
                .configs
                .get(crate::RuntimeModelRole::Primary),
        };
        if let Some(mut cfg) = current
            && cfg.model() == model
        {
            cfg.set_catalog_context_window(hint);
            overrides.insert(crate::RuntimeModelRole::Primary, Some(cfg));
        }
    }

    pub(crate) fn update_interactive_max_parallel_tool_calls(&self, limit: std::num::NonZeroUsize) {
        self.inner
            .tools
            .max_parallel_calls
            .store(limit.get(), std::sync::atomic::Ordering::Release);
    }

    pub(crate) async fn update_interactive_permission_review_mode(
        &self,
        mode: crate::PermissionReviewMode,
    ) {
        *self.inner.permissions.review_mode.write().await = mode;
    }

    pub(crate) async fn update_interactive_permission_admission_source(
        &self,
        source: Arc<dyn crate::PermissionAdmissionSource>,
    ) {
        *self.inner.permissions.admission_source.write().await = Some(source);
    }

    pub(crate) async fn update_interactive_process_execution(
        &self,
        update: crate::InteractiveProcessExecutionUpdate,
    ) {
        let mut lanes = self.inner.process_lanes.write().await;
        lanes.low_risk_runner = Some(Arc::clone(&update.runner));
        lanes.read_only_shell_runner = Some(Arc::clone(&update.runner));
        lanes.accepted_local_workspace_runner = Some(state::AcceptedLocalWorkspaceProcessRunner {
            admission: update.admission,
            runner: update.runner,
        });
        lanes.permissioned_runner_factory = Some(update.permissioned_factory);
    }

    pub(crate) fn update_interactive_generation_config(
        &self,
        generation_config: merry_llm::GenerationConfig,
    ) {
        if let Some(manager) = self.inner.subagents.manager.as_ref() {
            manager.update_parent_generation_config(generation_config);
        }
    }

    pub(crate) async fn update_interactive_subagents(
        &self,
        enabled: bool,
        config: crate::SubagentConfig,
    ) -> Result<(), RuntimeError> {
        let manager =
            self.inner
                .subagents
                .manager
                .as_ref()
                .ok_or(RuntimeError::InvalidStepInput {
                    reason: "interactive subagent runtime control is unavailable",
                })?;
        manager.update_policy(enabled, config).await
    }

    pub(crate) async fn update_interactive_automatic_compaction(&self, config: CompactionConfig) {
        *self.inner.models.automatic_compaction.write().await = config;
    }

    pub(crate) async fn update_interactive_context_window_tokens(
        &self,
        context_window_tokens: Option<NonZeroU64>,
    ) {
        *self.inner.models.context_window_tokens.write().await = context_window_tokens;
    }

    pub(crate) fn native_hook_handler(&self) -> Option<&Arc<dyn crate::RuntimeHookHandler>> {
        self.inner.tools.hook_handler.as_ref()
    }

    pub(crate) fn bridge_hook_subscriptions(&self) -> &crate::HookSubscriptions {
        &self.inner.tools.bridge_hook_subscriptions
    }

    pub(crate) fn validate_registered_tool_input(
        &self,
        call: &merry_core::PendingToolCall,
    ) -> Option<Result<(), crate::tool_input_validation::ToolInputValidationError>> {
        self.inner.tools.registry.validate_tool_input(call)
    }

    pub(crate) async fn compact_context_for_hook_with_active_permit(
        &self,
        user_context: Option<String>,
        cancellation_token: tokio_util::sync::CancellationToken,
        active_permit: &ActiveStepPermit,
    ) -> Result<Option<CompactionOutcome>, RuntimeError> {
        let policy = self.inner.models.automatic_compaction.read().await.policy();
        auto_compaction::compact_context_once_inner(
            &self.inner,
            policy,
            user_context,
            cancellation_token,
            active_permit.clone(),
            None,
        )
        .await
    }
}
