//! Runtime-owned model configuration by role.
//!
//! Role-scoped model configuration is runtime-local planning state. The current
//! provider step uses only the primary role; review roles are stored for later
//! gates without affecting provider-visible request shapes.

use crate::CatalogContextWindowHint;
use merry_llm::{ModelName, ModelProvider, ModelRetryPolicy, ReasoningEffort};
use std::{collections::BTreeMap, sync::Arc};

/// Runtime model role for a configured provider/model pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RuntimeModelRole {
    /// Model used by normal [`crate::Runtime::step`] provider requests.
    Primary,
    /// Model reserved for future approval review.
    ApprovalReview,
    /// Model reserved for future summary or memory work.
    SummaryMemory,
    /// Model used to compact old dynamic context into citation-backed checkpoints.
    ContextCompaction,
}

impl RuntimeModelRole {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::ApprovalReview => "approval_review",
            Self::SummaryMemory => "summary_memory",
            Self::ContextCompaction => "context_compaction",
        }
    }
}

#[derive(Clone)]
pub(crate) struct ModelProviderConfig {
    provider: Arc<dyn ModelProvider>,
    model: ModelName,
    retry_policy: ModelRetryPolicy,
    explicit_retry_policy: bool,
    reasoning_effort: Option<ReasoningEffort>,
    catalog_context_window: Option<CatalogContextWindowHint>,
}

impl ModelProviderConfig {
    pub(crate) fn new(
        provider: Arc<dyn ModelProvider>,
        model: ModelName,
        retry_policy: ModelRetryPolicy,
    ) -> Self {
        Self {
            provider,
            model,
            retry_policy,
            explicit_retry_policy: false,
            reasoning_effort: None,
            catalog_context_window: None,
        }
    }

    pub(crate) fn with_explicit_retry_policy(mut self, explicit: bool) -> Self {
        self.explicit_retry_policy = explicit;
        self
    }

    pub(crate) fn with_reasoning_effort(
        mut self,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Self {
        self.reasoning_effort = reasoning_effort;
        self
    }

    pub(crate) fn with_catalog_context_window(
        mut self,
        catalog_context_window: Option<CatalogContextWindowHint>,
    ) -> Self {
        self.catalog_context_window = catalog_context_window;
        self
    }

    pub(crate) fn provider(&self) -> Arc<dyn ModelProvider> {
        Arc::clone(&self.provider)
    }

    pub(crate) fn model(&self) -> &ModelName {
        &self.model
    }

    pub(crate) fn retry_policy(&self) -> ModelRetryPolicy {
        self.retry_policy
    }

    pub(crate) fn has_explicit_retry_policy(&self) -> bool {
        self.explicit_retry_policy
    }

    pub(crate) fn reasoning_effort(&self) -> Option<&ReasoningEffort> {
        self.reasoning_effort.as_ref()
    }

    pub(crate) fn catalog_context_window(&self) -> Option<CatalogContextWindowHint> {
        self.catalog_context_window
    }

    pub(crate) fn set_catalog_context_window(
        &mut self,
        catalog_context_window: Option<CatalogContextWindowHint>,
    ) {
        self.catalog_context_window = catalog_context_window;
    }

    pub(crate) fn set_retry_policy(&mut self, retry_policy: ModelRetryPolicy) {
        self.retry_policy = retry_policy;
    }
}

/// Runtime-owned role-scoped model configuration.
#[derive(Clone, Default)]
pub(crate) struct RuntimeModelConfigs {
    configs: BTreeMap<RuntimeModelRole, ModelProviderConfig>,
}

impl RuntimeModelConfigs {
    pub(crate) fn insert(
        &mut self,
        role: RuntimeModelRole,
        provider: Arc<dyn ModelProvider>,
        model: ModelName,
        retry_policy: ModelRetryPolicy,
    ) {
        self.insert_with_reasoning_effort(role, provider, model, retry_policy, None);
    }

    pub(crate) fn insert_with_explicit_retry(
        &mut self,
        role: RuntimeModelRole,
        provider: Arc<dyn ModelProvider>,
        model: ModelName,
        retry_policy: ModelRetryPolicy,
    ) {
        self.insert_with_explicit_retry_and_reasoning(role, provider, model, retry_policy, None);
    }

    pub(crate) fn insert_with_explicit_retry_and_reasoning(
        &mut self,
        role: RuntimeModelRole,
        provider: Arc<dyn ModelProvider>,
        model: ModelName,
        retry_policy: ModelRetryPolicy,
        reasoning_effort: Option<ReasoningEffort>,
    ) {
        self.configs.insert(
            role,
            ModelProviderConfig::new(provider, model, retry_policy)
                .with_explicit_retry_policy(true)
                .with_reasoning_effort(reasoning_effort),
        );
    }

    pub(crate) fn insert_with_reasoning_effort(
        &mut self,
        role: RuntimeModelRole,
        provider: Arc<dyn ModelProvider>,
        model: ModelName,
        retry_policy: ModelRetryPolicy,
        reasoning_effort: Option<ReasoningEffort>,
    ) {
        self.configs.insert(
            role,
            ModelProviderConfig::new(provider, model, retry_policy)
                .with_reasoning_effort(reasoning_effort),
        );
    }

    pub(crate) fn get(&self, role: RuntimeModelRole) -> Option<ModelProviderConfig> {
        self.configs.get(&role).cloned()
    }

    pub(crate) fn contains_role(&self, role: RuntimeModelRole) -> bool {
        self.configs.contains_key(&role)
    }

    pub(crate) fn set_retry_policy(&mut self, retry_policy: ModelRetryPolicy) {
        for config in self.configs.values_mut() {
            config.set_retry_policy(retry_policy);
        }
    }

    pub(crate) fn set_default_retry_policy(&mut self, retry_policy: ModelRetryPolicy) {
        for config in self.configs.values_mut() {
            if !config.has_explicit_retry_policy() {
                config.set_retry_policy(retry_policy);
            }
        }
    }

    pub(crate) fn set_catalog_context_window(
        &mut self,
        role: RuntimeModelRole,
        hint: Option<CatalogContextWindowHint>,
    ) {
        if let Some(config) = self.configs.get_mut(&role) {
            config.set_catalog_context_window(hint);
        }
    }

    #[cfg(test)]
    pub(crate) fn model_for_role(&self, role: RuntimeModelRole) -> Option<&ModelName> {
        self.configs.get(&role).map(ModelProviderConfig::model)
    }
}
