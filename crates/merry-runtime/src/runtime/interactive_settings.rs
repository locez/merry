//! Live interactive settings updates and hook-facing runtime helpers.

use super::{Runtime, state};
use crate::{CompactionConfig, RuntimeError, model_config::ModelProviderConfig};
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
        model: Option<crate::AgentModelSelection>,
    ) {
        let entry = model.map(|selected| {
            ModelProviderConfig::new(selected.provider, selected.model, selected.retry_policy)
                .with_reasoning_effort(selected.reasoning_effort)
                .with_catalog_context_window(selected.catalog_context_window)
        });
        self.inner
            .models
            .role_overrides
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(role, entry);
        self.inner.models.bump_settings_epoch();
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
            drop(overrides);
            self.inner.models.bump_settings_epoch();
        }
    }

    pub(crate) fn update_interactive_max_parallel_tool_calls(&self, limit: std::num::NonZeroUsize) {
        self.inner
            .tools
            .max_parallel_calls
            .store(limit.get(), std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn update_interactive_workspace_writable(&self, writable: bool) {
        self.inner
            .workspace_writable
            .store(writable, std::sync::atomic::Ordering::Release);
    }

    pub(crate) async fn update_interactive_permission_review_mode(
        &self,
        mode: crate::PermissionReviewMode,
    ) {
        self.inner.permissions.governance.set_review_mode(mode);
    }

    pub(crate) async fn update_interactive_permission_admission_source(
        &self,
        source: Arc<dyn crate::PermissionAdmissionSource>,
    ) {
        self.inner
            .permissions
            .governance
            .set_admission_source(Some(source));
    }

    pub(crate) async fn update_interactive_process_execution(
        &self,
        update: crate::AgentProcessExecutionUpdate,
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

    pub(crate) fn live_generation_config(&self) -> merry_llm::GenerationConfig {
        self.inner.models.live_generation_config_snapshot()
    }

    pub(crate) fn update_interactive_generation_config(
        &self,
        generation_config: merry_llm::GenerationConfig,
    ) {
        if self
            .inner
            .models
            .set_live_generation_config(generation_config)
        {
            self.inner.models.bump_settings_epoch();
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
        self.inner.models.bump_settings_epoch();
    }

    pub(crate) async fn update_interactive_context_window_tokens(
        &self,
        context_window_tokens: Option<NonZeroU64>,
    ) {
        *self.inner.models.context_window_tokens.write().await = context_window_tokens;
        self.inner.models.bump_settings_epoch();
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

    pub(crate) async fn record_model_retry_event(
        &self,
        retry_event: merry_llm::ModelRetryEvent,
    ) -> merry_core::RuntimeJournalEvent {
        let kind = super::provider_stream::runtime_event_kind_from_model_retry_event(retry_event);
        let event = {
            let mut session = self.inner.session.lock().await;
            session.record_model_retry_event(kind)
        };
        self.inner
            .commit_journal_events(std::slice::from_ref(&event))
            .await;
        event
    }
}
