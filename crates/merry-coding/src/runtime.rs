//! Parent coding-runtime composition.
//!
//! This module owns the typed assembly boundary between a coding surface and
//! the provider-neutral runtime. It constructs runtime state through
//! [`merry_runtime::RuntimeBuilder`], but it does not own that state after the
//! builder returns a [`CodingRuntime`].

use crate::child_runtime::{
    CodingAssemblyHost, ResolvedAgentSpec, ResolvedPermissionSpec, ResolvedSubagentInstall,
    assemble_coding_runtime,
};
use crate::{
    CodingAgentProfile, CodingAgentProfileBuildError, MIN_CODING_SUBAGENT_MODEL_TURNS,
    ProjectRulesLoadError, SubagentRoleCatalog, load_root_project_rules,
};
use merry_core::{CoreError, HostPathPolicy, SessionId};
use merry_llm::{ModelName, ModelProvider, ModelRetryPolicy, ReasoningEffort};
use merry_process::ProcessBackend;
use merry_runtime::{
    AgentLoopConfig, AgentLoopConfigError, CompactionConfig, DurableMemory, GlobalInstructions,
    HistoryRetention, IntoSessionStore, LoadedSession, PermissionReviewRules, RegisteredTool,
    Runtime, RuntimeError, RuntimeHookHandler, RuntimeModelRole, SessionStore, SkillCatalog,
    SkillError, SubagentConfig, SubagentError,
};
use merry_tools::{BrowserProcessLauncher, WorkspaceToolLimits};
pub use permission_policy::{
    CodingAutoFallback, CodingPermissionMode, CodingPermissionPolicy, CodingPermissionPolicyError,
};
use std::{collections::BTreeSet, path::PathBuf, sync::Arc};
use thiserror::Error;

mod permission_policy;

/// A provider-neutral model/provider pair for one non-primary runtime role.
///
/// Provider adapters are represented by the Merry-owned [`ModelProvider`] trait;
/// provider wire request and response types never cross this contract.
#[derive(Clone)]
pub struct CodingModelRoleConfig {
    role: RuntimeModelRole,
    provider: Arc<dyn ModelProvider>,
    model: ModelName,
    retry_policy: Option<ModelRetryPolicy>,
    reasoning_effort: Option<ReasoningEffort>,
}

impl CodingModelRoleConfig {
    /// Creates a role-specific model configuration.
    pub fn new(
        role: RuntimeModelRole,
        provider: Arc<dyn ModelProvider>,
        model: ModelName,
    ) -> Result<Self, CodingModelRoleConfigError> {
        if role == RuntimeModelRole::Primary {
            return Err(CodingModelRoleConfigError::PrimaryRole);
        }
        Ok(Self {
            role,
            provider,
            model,
            retry_policy: None,
            reasoning_effort: None,
        })
    }

    /// Sets an optional explicit retry policy override for this runtime model role.
    #[must_use]
    pub fn with_retry_policy(mut self, retry_policy: Option<ModelRetryPolicy>) -> Self {
        self.retry_policy = retry_policy;
        self
    }

    /// Sets an optional reasoning-effort override for this runtime model role.
    #[must_use]
    pub fn with_reasoning_effort(mut self, reasoning_effort: Option<ReasoningEffort>) -> Self {
        self.reasoning_effort = reasoning_effort;
        self
    }

    /// Returns the runtime role receiving this provider/model pair.
    #[must_use]
    pub const fn role(&self) -> RuntimeModelRole {
        self.role
    }

    /// Returns the provider handle for this role.
    #[must_use]
    pub fn provider(&self) -> Arc<dyn ModelProvider> {
        Arc::clone(&self.provider)
    }

    /// Returns the model name for this role.
    #[must_use]
    pub fn model(&self) -> &ModelName {
        &self.model
    }

    /// Returns the optional explicit retry policy override for this role.
    #[must_use]
    pub const fn retry_policy(&self) -> Option<ModelRetryPolicy> {
        self.retry_policy
    }

    /// Returns the optional reasoning-effort override for this role.
    #[must_use]
    pub fn reasoning_effort(&self) -> Option<&ReasoningEffort> {
        self.reasoning_effort.as_ref()
    }
}

/// Error returned when a secondary coding role is constructed with the
/// primary role identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum CodingModelRoleConfigError {
    /// The primary provider/model belongs to [`CodingRuntimeInput::new`].
    #[error("primary model must be configured as the coding runtime's primary provider")]
    PrimaryRole,
}

/// Typed subagent composition policy for a parent coding runtime.
#[derive(Clone, Default)]
pub struct CodingSubagentsConfig {
    installed: bool,
    enabled: bool,
    limits: SubagentConfig,
    role_catalog: SubagentRoleCatalog,
}

impl CodingSubagentsConfig {
    /// Installs and enables subagent tools with the supplied runtime limits.
    #[must_use]
    pub fn enabled(limits: SubagentConfig) -> Self {
        Self {
            installed: true,
            enabled: true,
            limits,
            role_catalog: SubagentRoleCatalog::builtin(),
        }
    }

    /// Installs subagent tools while leaving their runtime admission controlled
    /// by `enabled`.
    #[must_use]
    pub fn runtime_controlled(enabled: bool, limits: SubagentConfig) -> Self {
        Self {
            installed: true,
            enabled,
            limits,
            role_catalog: SubagentRoleCatalog::builtin(),
        }
    }

    /// Attaches a customized role catalog (built-in + `.merry/roles/*.toml` +
    /// `[subagents.roles.*]` + `[subagents.default]` + `[subagents.toggle]`).
    #[must_use]
    pub fn with_role_catalog(mut self, role_catalog: SubagentRoleCatalog) -> Self {
        self.role_catalog = role_catalog;
        self
    }

    /// Returns whether the parent should advertise subagent tools.
    #[must_use]
    pub const fn is_installed(&self) -> bool {
        self.installed
    }

    /// Returns whether new subagent work is enabled by the parent policy.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Returns the runtime-owned subagent limits.
    #[must_use]
    pub const fn limits(&self) -> SubagentConfig {
        self.limits
    }

    /// Returns the configured role catalog.
    #[must_use]
    pub fn role_catalog(&self) -> &SubagentRoleCatalog {
        &self.role_catalog
    }
}

/// Typed parent coding-runtime inputs shared by full and read-only variants.
///
/// The full constructor requires a [`ProcessBackend`]. The read-only
/// constructor intentionally has no process backend, making it impossible for
/// the command-generation variant to install a process session by accident.
#[derive(Clone)]
pub struct CodingRuntimeInput {
    session_id: SessionId,
    root: PathBuf,
    provider: Arc<dyn ModelProvider>,
    model: ModelName,
    process_backend: Option<Arc<dyn ProcessBackend>>,
    extra_tools: Vec<RegisteredTool>,
    automatic_compaction: CompactionConfig,
    history_retention: HistoryRetention,
    history_retention_explicit: bool,
    retry_policy: Option<ModelRetryPolicy>,
    model_roles: Vec<CodingModelRoleConfig>,
    skill_roots: Vec<PathBuf>,
    skill_catalog: Option<SkillCatalog>,
    global_instructions: Option<GlobalInstructions>,
    host_path_policy: HostPathPolicy,
    subagents: CodingSubagentsConfig,
    workspace_tool_limits: WorkspaceToolLimits,
    /// When false, the workspace is read-only: `AGENTS.md` stays unloaded and
    /// `apply_patch` cannot write.
    workspace_writable: bool,
    headless: bool,
    session_handoff_supported: bool,
    durable_memory: Option<Arc<DurableMemory>>,
    browser_process_launcher: Option<Arc<dyn BrowserProcessLauncher>>,
    permission_review_rules: PermissionReviewRules,
    workspace_review_notes: Vec<String>,
    max_parallel_tool_calls: Option<std::num::NonZeroUsize>,
    context_window_tokens: Option<std::num::NonZeroU64>,
    catalog_context_window: Option<merry_runtime::CatalogContextWindowHint>,
    native_hooks: Option<Arc<dyn RuntimeHookHandler>>,
}

impl CodingRuntimeInput {
    /// Creates full coding-runtime inputs with a typed process backend.
    #[must_use]
    pub fn new(
        session_id: SessionId,
        root: impl Into<PathBuf>,
        provider: Arc<dyn ModelProvider>,
        model: ModelName,
        process_backend: Arc<dyn ProcessBackend>,
    ) -> Self {
        Self {
            session_id,
            root: root.into(),
            provider,
            model,
            process_backend: Some(process_backend),
            extra_tools: Vec::new(),
            automatic_compaction: CompactionConfig::default(),
            history_retention: HistoryRetention::default(),
            history_retention_explicit: false,
            retry_policy: None,
            model_roles: Vec::new(),
            skill_roots: Vec::new(),
            skill_catalog: None,
            global_instructions: None,
            host_path_policy: HostPathPolicy::new(),
            subagents: CodingSubagentsConfig::default(),
            workspace_tool_limits: WorkspaceToolLimits::default(),
            workspace_writable: true,
            headless: false,
            session_handoff_supported: false,
            durable_memory: None,
            browser_process_launcher: None,
            permission_review_rules: PermissionReviewRules::default(),
            workspace_review_notes: Vec::new(),
            max_parallel_tool_calls: None,
            context_window_tokens: None,
            catalog_context_window: None,
            native_hooks: None,
        }
    }

    /// Configures this runtime for unattended headless execution with private reasoning.
    #[must_use]
    pub fn headless(mut self) -> Self {
        self.headless = true;
        self
    }

    /// Sets whether the workspace is writable (`false` keeps it read-only and
    /// skips `AGENTS.md`).
    #[must_use]
    pub fn read_only_workspace(mut self) -> Self {
        self.workspace_writable = false;
        self
    }

    /// Sets whether the host supports launching fresh sessions from staged
    /// model-initiated handoffs (`false` by default for headless hosts).
    #[must_use]
    pub fn with_session_handoff_supported(mut self, enabled: bool) -> Self {
        self.session_handoff_supported = enabled;
        self
    }

    /// Returns the session identifier owned by this input.
    #[must_use]
    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    /// Returns the workspace root directory owned by this input.
    #[must_use]
    pub fn root(&self) -> &std::path::Path {
        &self.root
    }

    /// Creates read-only command-generation inputs without a process backend.
    #[must_use]
    pub fn read_only(
        session_id: SessionId,
        root: impl Into<PathBuf>,
        provider: Arc<dyn ModelProvider>,
        model: ModelName,
    ) -> Self {
        Self {
            session_id,
            root: root.into(),
            provider,
            model,
            process_backend: None,
            extra_tools: Vec::new(),
            automatic_compaction: CompactionConfig::default(),
            history_retention: HistoryRetention::default(),
            history_retention_explicit: false,
            retry_policy: None,
            model_roles: Vec::new(),
            skill_roots: Vec::new(),
            skill_catalog: None,
            global_instructions: None,
            host_path_policy: HostPathPolicy::new(),
            subagents: CodingSubagentsConfig::default(),
            workspace_tool_limits: WorkspaceToolLimits::default(),
            workspace_writable: true,
            headless: false,
            session_handoff_supported: false,
            durable_memory: None,
            browser_process_launcher: None,
            permission_review_rules: PermissionReviewRules::default(),
            workspace_review_notes: Vec::new(),
            max_parallel_tool_calls: None,
            context_window_tokens: None,
            catalog_context_window: None,
            native_hooks: None,
        }
    }

    /// Attaches durable memory for this runtime and the children it spawns.
    ///
    /// The parent maintains memory after completed user turns. Children see the
    /// same store with maintenance disabled.
    #[must_use]
    pub fn durable_memory(mut self, memory: Arc<DurableMemory>) -> Self {
        self.durable_memory = Some(memory);
        self
    }

    /// Overrides the headless browser process launcher used by `browser_tab`
    /// for this runtime and its spawned subagents (for example in `rootshell`
    /// hosts that disable local browser launches or supply a custom launcher).
    #[must_use]
    pub fn with_browser_process_launcher(
        mut self,
        launcher: Arc<dyn BrowserProcessLauncher>,
    ) -> Self {
        self.browser_process_launcher = Some(launcher);
        self
    }

    /// Adds provider-neutral tools owned by the calling surface or adapter.
    #[must_use]
    pub fn with_extra_tools<I>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = RegisteredTool>,
    {
        self.extra_tools.extend(tools);
        self
    }

    /// Sets automatic context compaction policy.
    #[must_use]
    pub fn with_automatic_compaction(mut self, config: CompactionConfig) -> Self {
        self.automatic_compaction = config;
        self
    }

    /// Sets how compacted history is retained in memory and on disk.
    #[must_use]
    pub fn with_history_retention(mut self, retention: HistoryRetention) -> Self {
        self.history_retention = retention;
        self.history_retention_explicit = true;
        self
    }

    /// Sets the model retry/recovery policy shared by parent and child runtimes.
    #[must_use]
    pub fn with_retry_policy(mut self, policy: ModelRetryPolicy) -> Self {
        self.retry_policy = Some(policy);
        self
    }

    /// Adds one non-primary runtime model role.
    #[must_use]
    pub fn with_model_role(mut self, role: CodingModelRoleConfig) -> Self {
        self.model_roles.push(role);
        self
    }

    /// Adds model roles in the supplied deterministic order.
    #[must_use]
    pub fn with_model_roles<I>(mut self, roles: I) -> Self
    where
        I: IntoIterator<Item = CodingModelRoleConfig>,
    {
        self.model_roles.extend(roles);
        self
    }

    /// Sets the read-only skill/resource roots.
    #[must_use]
    pub fn with_skill_roots<I, P>(mut self, roots: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        self.skill_roots = roots.into_iter().map(Into::into).collect();
        self
    }

    /// Supplies a preloaded skill catalog (for example scanned on a blocking
    /// worker pool at startup) so composition reuses the startup snapshot
    /// without re-scanning disk.
    #[must_use]
    pub fn with_skill_catalog(mut self, catalog: SkillCatalog) -> Self {
        self.skill_catalog = Some(catalog);
        self
    }

    /// Attaches user-trusted global instructions inherited by parent and child
    /// runtimes (including read-only workspaces).
    #[must_use]
    pub fn with_global_instructions(mut self, global_instructions: GlobalInstructions) -> Self {
        self.global_instructions = Some(global_instructions);
        self
    }

    /// Sets the shared host path policy so in-process file tools enforce the
    /// exact same private-path and read-only session-journal boundaries as the
    /// process sandbox, inherited by parent and child runtimes.
    #[must_use]
    pub fn with_host_path_policy(mut self, policy: HostPathPolicy) -> Self {
        self.host_path_policy = policy;
        self
    }

    /// Sets the parent subagent policy.
    #[must_use]
    pub fn with_subagents(mut self, subagents: CodingSubagentsConfig) -> Self {
        self.subagents = subagents;
        self
    }

    /// Sets the workspace tool limits for the coding profile.
    #[must_use]
    pub fn with_workspace_tool_limits(mut self, limits: WorkspaceToolLimits) -> Self {
        self.workspace_tool_limits = limits;
        self
    }

    /// Sets user-trusted custom rules for AI permission review, inherited by
    /// both parent and child coding runtimes.
    #[must_use]
    pub fn with_permission_review_rules(mut self, rules: PermissionReviewRules) -> Self {
        self.permission_review_rules = rules;
        self
    }

    /// Sets saved per-workspace AI review guidance notes inherited live by both
    /// parent and child coding runtimes.
    #[must_use]
    pub fn with_workspace_review_notes(mut self, notes: Vec<String>) -> Self {
        self.workspace_review_notes = notes;
        self
    }

    /// Sets the maximum number of parallel-safe tool calls executed together in
    /// one model turn for both parent and child runtimes.
    #[must_use]
    pub fn with_max_parallel_tool_calls(mut self, limit: std::num::NonZeroUsize) -> Self {
        self.max_parallel_tool_calls = Some(limit);
        self
    }

    /// Sets an explicit context-window override in tokens for budget and
    /// automatic compaction calculations.
    #[must_use]
    pub fn with_context_window_tokens(mut self, tokens: std::num::NonZeroU64) -> Self {
        self.context_window_tokens = Some(tokens);
        self
    }

    /// Sets a catalog/registry context-window hint for the primary model.
    #[must_use]
    pub fn with_catalog_context_window(
        mut self,
        hint: merry_runtime::CatalogContextWindowHint,
    ) -> Self {
        self.catalog_context_window = Some(hint);
        self
    }

    /// Installs an in-process Rust lifecycle hook handler inherited by
    /// descendant subagents via [`merry_runtime::LiveAgentEnv`].
    #[must_use]
    pub fn with_hooks(mut self, handler: Arc<dyn RuntimeHookHandler>) -> Self {
        self.native_hooks = Some(handler);
        self
    }
}

/// Internal parent coding-runtime variant selected by the surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CodingRuntimeVariant {
    /// Full coding runtime with process, patch, plan, and optional subagent lanes.
    FullCoding,
    /// Read-only workspace runtime for command generation.
    ReadOnlyCommandGeneration,
}

/// Builder for parent coding runtime composition.
pub struct CodingRuntimeBuilder {
    input: CodingRuntimeInput,
    variant: CodingRuntimeVariant,
    permission: CodingPermissionPolicy,
    loaded_session: Option<LoadedSession>,
    session_store: Option<Arc<dyn SessionStore>>,
}

impl CodingRuntimeBuilder {
    /// Creates a full coding-runtime builder.
    #[must_use]
    pub fn new(input: CodingRuntimeInput) -> Self {
        Self {
            input,
            variant: CodingRuntimeVariant::FullCoding,
            permission: CodingPermissionPolicy::default(),
            loaded_session: None,
            session_store: None,
        }
    }

    /// Creates the explicit read-only command-generation variant.
    ///
    /// Full-only inputs such as a process backend and subagent configuration
    /// are intentionally ignored by this variant. The read-only profile is
    /// selected by construction so those capabilities cannot be advertised or
    /// admitted accidentally.
    #[must_use]
    pub fn for_command_generation(input: CodingRuntimeInput) -> Self {
        Self {
            input,
            variant: CodingRuntimeVariant::ReadOnlyCommandGeneration,
            permission: CodingPermissionPolicy::default(),
            loaded_session: None,
            session_store: None,
        }
    }

    /// Sets the complete permission policy shared by parent and child runtimes.
    #[must_use]
    pub fn permission_policy(mut self, policy: CodingPermissionPolicy) -> Self {
        self.permission = policy;
        self
    }

    /// Installs an already loaded session without performing another store read.
    #[must_use]
    pub fn with_loaded_session(mut self, loaded: LoadedSession) -> Self {
        self.loaded_session = Some(loaded);
        self
    }

    /// Configures automatic incremental session persistence into `store`.
    #[must_use]
    pub fn session_store(mut self, store: impl IntoSessionStore) -> Self {
        self.session_store = Some(store.into_session_store());
        self
    }

    /// Builds a new parent runtime and its stable coding loop policy.
    pub fn build(self) -> Result<CodingRuntime, CodingRuntimeBuildError> {
        let mut reservation = None;
        self.build_with_reservation(&mut reservation)
    }

    /// Builds a new parent runtime and transfers an already-acquired
    /// [`merry_runtime::SessionReservation`] into the runtime once validation
    /// succeeds.
    pub fn build_with_reservation(
        self,
        reservation: &mut Option<merry_runtime::SessionReservation>,
    ) -> Result<CodingRuntime, CodingRuntimeBuildError> {
        let (builder, profile) = self.compose()?;
        let loop_config = profile.loop_config()?;
        let runtime = builder
            .build_with_reservation(reservation)
            .map_err(|source| CodingRuntimeBuildError::RuntimeBuild { source })?;
        let agent = merry_runtime::Agent::new(
            runtime,
            merry_runtime::AgentConfig::from_loop_config(loop_config.clone()),
        );
        Ok(CodingRuntime {
            agent,
            profile,
            loop_config,
        })
    }

    /// Resumes a parent runtime without automatic savepoints.
    pub async fn resume_from_store_without_automatic_savepoints(
        self,
        store: impl IntoSessionStore,
    ) -> Result<CodingRuntime, CodingRuntimeBuildError> {
        let (builder, profile) = self.compose()?;
        let loop_config = profile.loop_config()?;
        let runtime = builder
            .resume_from_store_without_automatic_savepoints(store)
            .await
            .map_err(|source| CodingRuntimeBuildError::RuntimeBuild { source })?;
        let agent = merry_runtime::Agent::new(
            runtime,
            merry_runtime::AgentConfig::from_loop_config(loop_config.clone()),
        );
        Ok(CodingRuntime {
            agent,
            profile,
            loop_config,
        })
    }

    fn compose(
        self,
    ) -> Result<(merry_runtime::RuntimeBuilder, CodingAgentProfile), CodingRuntimeBuildError> {
        let Self {
            input,
            variant,
            permission,
            loaded_session,
            session_store,
        } = self;
        let CodingRuntimeInput {
            session_id,
            root,
            provider,
            model,
            process_backend,
            extra_tools,
            automatic_compaction,
            history_retention,
            history_retention_explicit,
            retry_policy,
            model_roles,
            skill_roots,
            skill_catalog,
            global_instructions,
            host_path_policy,
            subagents,
            workspace_tool_limits,
            workspace_writable,
            headless,
            session_handoff_supported,
            durable_memory,
            browser_process_launcher,
            permission_review_rules,
            workspace_review_notes,
            max_parallel_tool_calls,
            context_window_tokens,
            catalog_context_window,
            native_hooks,
        } = input;

        let mut configured_roles = BTreeSet::new();
        for role in &model_roles {
            if !configured_roles.insert(role.role()) {
                return Err(CodingRuntimeBuildError::DuplicateModelRole { role: role.role() });
            }
        }

        let full_coding = matches!(variant, CodingRuntimeVariant::FullCoding);
        if full_coding && process_backend.is_none() {
            return Err(CodingRuntimeBuildError::MissingProcessBackend);
        }

        let project_rules = if workspace_writable {
            load_root_project_rules(&root)?
        } else {
            None
        };
        let skill_catalog = match skill_catalog {
            Some(catalog) => Some(catalog),
            None if skill_roots.is_empty() => None,
            None => Some(SkillCatalog::load_from_roots_with_policy(
                skill_roots.clone(),
                &host_path_policy,
            )?),
        };
        if let Some(catalog) = skill_catalog.as_ref() {
            const MAX_LOGGED_SKILL_NAMES: usize = 64;
            let skill_names = catalog
                .skills()
                .iter()
                .take(MAX_LOGGED_SKILL_NAMES)
                .map(|skill| skill.name())
                .collect::<Vec<_>>();
            tracing::info!(
                event = "runtime.skill_catalog.load",
                session_id = %session_id,
                configured_root_count = skill_roots.len(),
                readable_root_count = skill_roots.iter().filter(|root| root.is_dir()).count(),
                skill_count = catalog.skills().len(),
                warning_count = catalog.warnings().len(),
                skill_names = ?skill_names,
                "runtime skill catalog loaded"
            );
        }

        if let Some(instructions) = global_instructions.as_ref() {
            let sources: Vec<&str> = instructions
                .sections()
                .iter()
                .map(|section| section.source())
                .collect();
            tracing::info!(
                event = "runtime.global_instructions.load",
                session_id = %session_id,
                sources = ?sources,
                section_count = instructions.sections().len(),
                total_bytes = instructions.total_bytes(),
                content_hash = instructions.content_hash(),
                "runtime global instructions loaded"
            );
        }

        let (subagent_config, subagent_install) = if full_coding && subagents.is_installed() {
            let subagent_config = subagents.limits().with_model_turn_bounds(
                MIN_CODING_SUBAGENT_MODEL_TURNS,
                subagents.limits().max_model_turns(),
            )?;
            tracing::info!(
                event = "runtime.subagents.enabled",
                session_id = %session_id,
                enabled = subagents.is_enabled(),
                max_threads = subagent_config.max_threads(),
                max_depth = subagent_config.max_depth(),
                min_model_turns = subagent_config.min_model_turns(),
                max_model_turns = ?subagent_config.max_model_turns(),
                "runtime subagent tools installed"
            );
            (
                subagent_config,
                Some(ResolvedSubagentInstall {
                    enabled: subagents.is_enabled(),
                    config: subagent_config,
                }),
            )
        } else {
            (subagents.limits(), None)
        };

        let host = Arc::new(CodingAssemblyHost {
            process_backend: if full_coding { process_backend } else { None },
            parent_process_permissions: None,
            skill_roots,
            skill_catalog,
            global_instructions,
            project_rules,
            host_path_policy,
            workspace_tool_limits,
            extra_tools,
            durable_memory,
            browser_process_launcher,
            subagent_config,
            role_catalog: subagents.role_catalog().clone(),
            max_parallel_tool_calls,
        });

        let workspace_scope = subagent_install.map(|_| {
            if workspace_writable {
                merry_runtime::ChildWorkspaceScope::workspace_root()
            } else {
                merry_runtime::ChildWorkspaceScope::read_only_workspace_root()
            }
        });
        let root_session_id = session_id.clone();
        let spec = ResolvedAgentSpec {
            session_id,
            root_session_id,
            owner_agent_id: None,
            prompt_cache_key: None,
            depth: 0,
            tree_slot_pool: None,
            tree_settle_tx: None,
            workspace_root: root,
            default_working_dir: None,
            workspace_writable,
            workspace_scope,
            provider,
            model,
            retry_policy,
            context_window_tokens,
            catalog_context_window,
            automatic_compaction,
            history_retention,
            history_retention_explicit,
            model_roles,
            permission: ResolvedPermissionSpec::Root {
                policy: permission,
                review_rules: permission_review_rules,
                workspace_review_notes,
            },
            permission_actor: merry_runtime::PermissionActor::MainAgent,
            full_coding,
            headless: full_coding && headless,
            coordinator_plan_tools: full_coding,
            session_handoff_supported: full_coding && session_handoff_supported,
            allowed_tools: None,
            deny_trusted_external: false,
            prompt_profile_override: (!full_coding)
                .then(merry_runtime::PromptProfile::for_command_generation),
            initial_context_summaries: Vec::new(),
            native_hooks,
            durable_memory_maintenance: true,
            session_store,
            session_lock: false,
            loaded_session,
            activity_hub: None,
            subagent_install,
            host,
            generation_config: None,
            max_model_turns: None,
            timeout_secs: None,
            max_total_tokens: None,
            resolved_role: None,
            inherits_parent_primary_model: true,
            pinned_reasoning_effort: None,
        };
        assemble_coding_runtime(spec)
    }
}

/// A built parent coding [`merry_runtime::Agent`] and the policy that governs it.
pub struct CodingRuntime {
    agent: merry_runtime::Agent,
    profile: CodingAgentProfile,
    loop_config: AgentLoopConfig,
}

impl CodingRuntime {
    /// Borrows the unified [`merry_runtime::Agent`] owned by this composition result.
    #[must_use]
    pub fn agent(&self) -> &merry_runtime::Agent {
        &self.agent
    }

    /// Consumes the composition result and returns its unified [`merry_runtime::Agent`].
    #[must_use]
    pub fn into_agent(self) -> merry_runtime::Agent {
        self.agent
    }

    /// Borrows the runtime state handle owned by this composition result.
    #[must_use]
    pub fn runtime(&self) -> &Runtime {
        self.agent.runtime()
    }

    /// Consumes the composition result and returns its runtime handle.
    #[must_use]
    pub fn into_runtime(self) -> Runtime {
        self.agent.runtime().clone()
    }

    /// Borrows the shared coding profile used by this runtime.
    #[must_use]
    pub fn profile(&self) -> &CodingAgentProfile {
        &self.profile
    }

    /// Clones the loop configuration derived from the shared coding profile.
    #[must_use]
    pub fn loop_config(&self) -> AgentLoopConfig {
        self.loop_config.clone()
    }
}

/// Errors raised while composing a parent coding runtime.
#[derive(Debug, Error)]
pub enum CodingRuntimeBuildError {
    /// A full coding runtime was requested without its process backend.
    #[error("full coding runtime requires a process backend")]
    MissingProcessBackend,
    /// A role was configured more than once.
    #[error("coding model role {role:?} was configured more than once")]
    DuplicateModelRole { role: RuntimeModelRole },
    /// A provider-neutral protocol value failed validation.
    #[error(transparent)]
    Core(#[from] CoreError),
    /// Project rules could not be loaded safely.
    #[error(transparent)]
    ProjectRules(#[from] ProjectRulesLoadError),
    /// The skill catalog could not be loaded.
    #[error(transparent)]
    SkillCatalog(#[from] SkillError),
    /// The coding profile was invalid.
    #[error(transparent)]
    CodingProfile(#[from] CodingAgentProfileBuildError),
    /// The profile's coding loop policy was invalid.
    #[error(transparent)]
    LoopConfig(#[from] AgentLoopConfigError),
    /// The coding profile's child-agent model-turn bounds were invalid.
    #[error(transparent)]
    SubagentConfig(#[from] SubagentError),
    /// Applying the profile to the runtime builder failed.
    #[error("failed to apply coding profile to runtime builder: {source}")]
    RuntimeProfileApply { source: RuntimeError },
    /// Runtime construction or resume failed.
    #[error("failed to build coding runtime: {source}")]
    RuntimeBuild { source: RuntimeError },
}
