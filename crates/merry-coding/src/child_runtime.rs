//! Unified fractal two-stage coding runtime assembly (`depth = 0, 1, 2, ...`).
//!
//! - Step 1 (`ResolvedAgentSpec` / `ResolvedAgentSpec::derive_child`):
//!   pure data derivation from root inputs or an immediate parent's live
//!   [`LiveAgentEnv`], with zero side effects or duplicated runtime state.
//! - Step 2 (`assemble_coding_runtime`): the single `Runtime::builder(...)`
//!   assembly path shared by Root, Child, and Grandchild agents.

use crate::{
    CODING_LOOP_PROCESS_TOOL, CodingAgentProfile, CodingAgentProfileBuilder, CodingModelRoleConfig,
    CodingPermissionPolicy, CodingRuntimeBuildError, SubagentResolutionInput, SubagentRoleCatalog,
    coding_agent, coding_subagent_policy_prompt, project_rules::SubtreeProjectRulesHook,
    resolve_subagent_runtime,
};
use merry_core::{HostPathPolicy, SessionId, SubagentId, ToolName};
use merry_llm::{GenerationConfig, ModelName, ModelProvider, ModelRetryPolicy, ReasoningEffort};
use merry_process::{ProcessBackend, ProcessSessionRequest};
use merry_runtime::{
    Agent, AgentConfig, BuiltChildAgent, CatalogContextWindowHint, ChildAgentFactory,
    ChildAgentInput, ChildWorkspaceScope, CompactionConfig, DurableMemory, GlobalInstructions,
    HistoryRetention, LiveAgentEnv, LivePermissionGovernance, LoadedSession,
    LocalWorkspaceProcessSandboxProfile, PermissionActor, PermissionReviewRules,
    ProcessSessionPermissionView, ProjectRules, PromptBlock, PromptProfile, RegisteredTool,
    Runtime, RuntimeBuilder, RuntimeError, RuntimeHookHandler, RuntimeModelRole,
    SUBAGENT_HANDOFF_CONTEXT_ID, SessionStore, SkillCatalog, SubagentActivityHub, SubagentConfig,
    SubagentManager, SubagentPersistencePolicy, ToolAdmission, ToolRunner, TreeSettleSender,
    TreeSlotPool, WorkspaceReviewNotes, child_agent_config, preload_context_files,
    render_subagent_handoff, subagent_registered_tools_with_roles,
};
use merry_tools::{BrowserProcessLauncher, WorkspaceToolLimits};
use std::{
    num::{NonZeroU64, NonZeroUsize},
    path::{Path, PathBuf},
    sync::Arc,
};

/// Static host-level resources shared across a root coding runtime and all of
/// its fractal descendants (`depth = 0, 1, 2, ...`).
///
/// Contains only non-runtime infrastructure not owned by `RuntimeInner`; all
/// live model, window, compaction, retention, hook, scope, and permission
/// governance state is pulled dynamically from [`LiveAgentEnv`].
#[derive(Clone)]
pub(crate) struct CodingAssemblyHost {
    pub(crate) process_backend: Option<Arc<dyn ProcessBackend>>,
    pub(crate) parent_process_permissions: Option<ProcessSessionPermissionView>,
    pub(crate) skill_roots: Vec<PathBuf>,
    pub(crate) skill_catalog: Option<SkillCatalog>,
    pub(crate) global_instructions: Option<GlobalInstructions>,
    pub(crate) project_rules: Option<ProjectRules>,
    pub(crate) host_path_policy: HostPathPolicy,
    pub(crate) workspace_tool_limits: WorkspaceToolLimits,
    pub(crate) extra_tools: Vec<RegisteredTool>,
    pub(crate) durable_memory: Option<Arc<DurableMemory>>,
    pub(crate) browser_process_launcher: Option<Arc<dyn BrowserProcessLauncher>>,
    pub(crate) subagent_config: SubagentConfig,
    pub(crate) role_catalog: SubagentRoleCatalog,
    pub(crate) max_parallel_tool_calls: Option<NonZeroUsize>,
}

/// Permission governance wiring for root vs inherited child runtimes.
pub(crate) enum ResolvedPermissionSpec {
    /// Root runtime creates a fresh [`LivePermissionGovernance`] tree.
    Root {
        policy: CodingPermissionPolicy,
        review_rules: PermissionReviewRules,
        workspace_review_notes: Vec<String>,
    },
    /// Child runtime shares its parent's [`LivePermissionGovernance`] handle.
    Inherited(LivePermissionGovernance),
}

/// Subagent delegation installation parameters for a node that can delegate.
#[derive(Clone, Copy)]
pub(crate) struct ResolvedSubagentInstall {
    pub(crate) enabled: bool,
    pub(crate) config: SubagentConfig,
}

/// Pure, fully resolved specification for assembling any coding runtime at
/// `depth = 0` (root) or `depth >= 1` (child / grandchild).
pub(crate) struct ResolvedAgentSpec {
    pub(crate) session_id: SessionId,
    pub(crate) root_session_id: SessionId,
    pub(crate) owner_agent_id: Option<SubagentId>,
    pub(crate) prompt_cache_key: Option<SessionId>,
    pub(crate) depth: u8,
    pub(crate) tree_slot_pool: Option<Arc<TreeSlotPool>>,
    pub(crate) tree_settle_tx: Option<Arc<TreeSettleSender>>,
    pub(crate) workspace_root: PathBuf,
    pub(crate) default_working_dir: Option<PathBuf>,
    pub(crate) workspace_writable: bool,
    pub(crate) workspace_scope: Option<ChildWorkspaceScope>,
    pub(crate) provider: Arc<dyn ModelProvider>,
    pub(crate) model: ModelName,
    pub(crate) retry_policy: Option<ModelRetryPolicy>,
    pub(crate) context_window_tokens: Option<NonZeroU64>,
    pub(crate) catalog_context_window: Option<CatalogContextWindowHint>,
    pub(crate) automatic_compaction: CompactionConfig,
    pub(crate) history_retention: HistoryRetention,
    pub(crate) history_retention_explicit: bool,
    pub(crate) model_roles: Vec<CodingModelRoleConfig>,
    pub(crate) permission: ResolvedPermissionSpec,
    pub(crate) permission_actor: PermissionActor,
    pub(crate) full_coding: bool,
    pub(crate) headless: bool,
    pub(crate) coordinator_plan_tools: bool,
    pub(crate) session_handoff_supported: bool,
    pub(crate) allowed_tools: Option<Vec<ToolName>>,
    pub(crate) deny_trusted_external: bool,
    pub(crate) prompt_profile_override: Option<PromptProfile>,
    pub(crate) initial_context_summaries: Vec<(String, String)>,
    pub(crate) native_hooks: Option<Arc<dyn RuntimeHookHandler>>,
    pub(crate) durable_memory_maintenance: bool,
    pub(crate) session_store: Option<Arc<dyn SessionStore>>,
    pub(crate) session_lock: bool,
    pub(crate) loaded_session: Option<LoadedSession>,
    pub(crate) activity_hub: Option<Arc<SubagentActivityHub>>,
    pub(crate) subagent_install: Option<ResolvedSubagentInstall>,
    pub(crate) host: Arc<CodingAssemblyHost>,
    // Child execution metadata returned in `BuiltChildAgent`:
    pub(crate) generation_config: Option<GenerationConfig>,
    pub(crate) max_model_turns: Option<u32>,
    pub(crate) timeout_secs: Option<u64>,
    pub(crate) max_total_tokens: Option<u64>,
    pub(crate) resolved_role: Option<String>,
    pub(crate) inherits_parent_primary_model: bool,
    pub(crate) pinned_reasoning_effort: Option<ReasoningEffort>,
}

impl ResolvedAgentSpec {
    /// Step 1 (Fractal Child): derives a pure `ResolvedAgentSpec` for any child
    /// depth (`parent_env.depth + 1`) from the immediate parent's live
    /// [`LiveAgentEnv`], never narrowing OS `workspace_root`, never leaking
    /// `SummaryMemory` or Plan tools, and strictly isolating override model
    /// context windows.
    pub(crate) fn derive_child(
        parent_env: &LiveAgentEnv,
        input: &ChildAgentInput,
        host: Arc<CodingAssemblyHost>,
    ) -> Result<Self, RuntimeError> {
        let depth = parent_env.depth.saturating_add(1);
        let workspace_root = parent_env.workspace_root.clone();
        let effective_working_dir = compose_and_validate_child_working_dir(
            &workspace_root,
            &parent_env.effective_working_dir,
            input.task.working_dir(),
        )?;
        let workspace_scope = ChildWorkspaceScope::new(
            input.workspace_scope.writable(),
            effective_working_dir.clone(),
        );

        let resolved = resolve_subagent_runtime(
            &host.role_catalog,
            &SubagentResolutionInput {
                parent_env,
                task: &input.task,
                workspace_scope: &workspace_scope,
                max_depth: host.subagent_config.max_depth(),
                max_model_turns_cap: host.subagent_config.max_model_turns(),
            },
        )
        .map_err(|source| RuntimeError::ChildRuntimeBuild {
            message: source.to_string(),
        })?;

        let child_workspace_writable = resolved.workspace_writable;
        let effective_scope =
            ChildWorkspaceScope::new(child_workspace_writable, effective_working_dir.clone());

        // Inherit ContextCompaction and ApprovalReview live from parent; NEVER
        // inherit RuntimeModelRole::SummaryMemory (prevents session_topic burn).
        let mut model_roles = Vec::new();
        if let Some(compaction) = parent_env.compaction_role.as_ref()
            && let Ok(cfg) = CodingModelRoleConfig::new(
                RuntimeModelRole::ContextCompaction,
                Arc::clone(&compaction.provider),
                compaction.model.clone(),
            )
        {
            model_roles.push(
                cfg.with_retry_policy(Some(compaction.retry_policy))
                    .with_reasoning_effort(compaction.reasoning_effort.clone()),
            );
        }
        if let Some(approval) = parent_env.approval_review_role.as_ref()
            && let Ok(cfg) = CodingModelRoleConfig::new(
                RuntimeModelRole::ApprovalReview,
                Arc::clone(&approval.provider),
                approval.model.clone(),
            )
        {
            model_roles.push(
                cfg.with_retry_policy(Some(approval.retry_policy))
                    .with_reasoning_effort(approval.reasoning_effort.clone()),
            );
        }

        let prompt_profile = build_child_prompt_profile(
            &resolved.allowed_tools,
            resolved.role_instructions.as_deref(),
        )
        .map_err(|source| RuntimeError::ChildRuntimeBuild {
            message: source.to_string(),
        })?;

        let mut initial_context_summaries = Vec::new();
        let preloaded_files = preload_context_files(
            &workspace_root,
            &effective_scope,
            input.task.context_files(),
        );
        if let Some(handoff) =
            render_subagent_handoff(input.task.expected_output(), &preloaded_files)
        {
            initial_context_summaries.push((SUBAGENT_HANDOFF_CONTEXT_ID.to_owned(), handoff));
        }

        let session_store = match input.task.persistence() {
            SubagentPersistencePolicy::InheritParent => input
                .session_store
                .clone()
                .or_else(|| parent_env.child_session_store.clone()),
            SubagentPersistencePolicy::Ephemeral => None,
        };
        let loaded_session = input
            .loaded_session
            .as_ref()
            .and_then(merry_runtime::ResumableChildSession::take);
        let permission_actor = match input.agent_id.clone() {
            Some(agent_id) => PermissionActor::Subagent {
                agent_id,
                display_name: input.task.display_name().map(str::to_owned),
                role: Some(resolved.role_name.clone()),
            },
            None => PermissionActor::MainAgent,
        };
        let can_delegate = depth < host.subagent_config.max_depth()
            && resolved
                .allowed_tools
                .iter()
                .any(|tool| tool.as_str() == "spawn_subagents");
        let subagent_install = can_delegate.then_some(ResolvedSubagentInstall {
            enabled: true,
            config: host.subagent_config,
        });

        Ok(Self {
            session_id: input.session_id.clone(),
            root_session_id: parent_env.root_session_id.clone(),
            owner_agent_id: input.agent_id.clone(),
            prompt_cache_key: Some(shared_child_prompt_cache_key(
                &parent_env.root_session_id,
                &resolved.role_name,
                &resolved.allowed_tools,
                can_delegate,
            )),
            depth,
            tree_slot_pool: Some(Arc::clone(&parent_env.tree_slot_pool)),
            tree_settle_tx: Some(Arc::clone(&parent_env.tree_settle_tx)),
            workspace_root,
            default_working_dir: effective_working_dir,
            workspace_writable: child_workspace_writable,
            workspace_scope: Some(effective_scope),
            provider: resolved.provider,
            model: resolved.model,
            retry_policy: resolved.retry_policy,
            context_window_tokens: resolved.context_window_tokens,
            catalog_context_window: resolved.catalog_context_window,
            automatic_compaction: parent_env.automatic_compaction.clone().unwrap_or_default(),
            history_retention: parent_env.history_retention,
            history_retention_explicit: parent_env.history_retention_explicit,
            model_roles,
            permission: ResolvedPermissionSpec::Inherited(parent_env.permission_governance.clone()),
            permission_actor,
            full_coding: true,
            headless: false,
            coordinator_plan_tools: false,
            session_handoff_supported: false,
            deny_trusted_external: !child_workspace_writable,
            allowed_tools: Some(resolved.allowed_tools),
            prompt_profile_override: Some(prompt_profile),
            initial_context_summaries,
            native_hooks: parent_env.native_hooks.clone(),
            durable_memory_maintenance: false,
            session_store,
            session_lock: false,
            loaded_session,
            activity_hub: input.activity_hub.clone(),
            subagent_install,
            host,
            generation_config: Some(resolved.generation_config),
            max_model_turns: resolved.max_model_turns,
            timeout_secs: resolved.timeout_secs,
            max_total_tokens: resolved.max_total_tokens,
            resolved_role: Some(resolved.role_name),
            inherits_parent_primary_model: resolved.inherits_parent_primary_model,
            pinned_reasoning_effort: resolved.pinned_reasoning_effort,
        })
    }
}

/// Step 2 (Unique Assembly Path): builds a `RuntimeBuilder` and
/// `CodingAgentProfile` identically for `depth = 0`, `1`, `2`, ...
pub(crate) fn assemble_coding_runtime(
    spec: ResolvedAgentSpec,
) -> Result<(RuntimeBuilder, CodingAgentProfile), CodingRuntimeBuildError> {
    let mut builder = Runtime::builder(spec.session_id.clone())
        .root_session_id(spec.root_session_id.clone())
        .delegation_depth(spec.depth)
        .automatic_compaction(spec.automatic_compaction)
        .model_provider(Arc::clone(&spec.provider), spec.model.clone())
        .session_lock(spec.session_lock)
        .permission_actor(spec.permission_actor)
        .workspace_root(spec.workspace_root.clone())
        .workspace_writable(spec.workspace_writable)
        .subagent_workspace_root(spec.workspace_root.clone());

    if spec.history_retention_explicit {
        builder = builder.history_retention(spec.history_retention);
    }

    if let Some(cache_key) = spec.prompt_cache_key {
        builder = builder.prompt_cache_key(cache_key);
    }
    if let Some(retry_policy) = spec.retry_policy {
        builder = builder.model_retry_policy(retry_policy);
    }
    if let Some(limit) = spec.host.max_parallel_tool_calls {
        builder = builder.max_parallel_tool_calls(limit);
    }
    if let Some(tokens) = spec.context_window_tokens {
        builder = builder.context_window_tokens(tokens);
    }
    if let Some(hint) = spec.catalog_context_window {
        builder = builder.primary_catalog_context_window(hint);
    }
    if spec.coordinator_plan_tools {
        builder = builder.coordinator_plan_tools();
    }
    if spec.session_handoff_supported {
        builder = builder.session_handoff_supported(true);
    }
    if spec.depth == 0 && spec.workspace_writable && spec.full_coding {
        builder = builder.hooks(Arc::new(SubtreeProjectRulesHook::new(
            spec.workspace_root.clone(),
            spec.native_hooks,
        )));
    } else if let Some(hooks) = spec.native_hooks {
        builder = builder.hooks(hooks);
    }
    if let Some(allowed_tools) = spec.allowed_tools.as_ref() {
        let mut admission = ToolAdmission::allow_only(allowed_tools.iter().cloned());
        if spec.deny_trusted_external {
            admission = admission.deny_trusted_external();
        }
        builder = builder.tool_admission(admission);
    }
    if let Some(activity_hub) = spec.activity_hub {
        builder = builder.subagent_activity_hub(activity_hub);
    }
    for (id, text) in &spec.initial_context_summaries {
        builder = builder.initial_context_summary(id, text);
    }
    if let Some(scope) = spec.workspace_scope.as_ref() {
        builder = builder.subagent_parent_scope(scope.clone());
    }
    for role in &spec.model_roles {
        builder = if let Some(retry_policy) = role.retry_policy() {
            builder.model_provider_for_role_with_retry_and_reasoning(
                role.role(),
                role.provider(),
                role.model().clone(),
                retry_policy,
                role.reasoning_effort().cloned(),
            )
        } else {
            builder.model_provider_for_role_with_reasoning(
                role.role(),
                role.provider(),
                role.model().clone(),
                role.reasoning_effort().cloned(),
            )
        };
    }
    builder = match spec.permission {
        ResolvedPermissionSpec::Root {
            policy,
            review_rules,
            workspace_review_notes,
        } => {
            if !review_rules.is_empty() {
                builder = builder.permission_review_rules(review_rules);
            }
            builder = builder
                .workspace_review_notes(WorkspaceReviewNotes::from_notes(workspace_review_notes))
                .permission_review_workspace_root(spec.workspace_root.clone());
            policy.apply_to(builder)
        }
        ResolvedPermissionSpec::Inherited(live_governance) => builder
            .live_permission_governance(live_governance)
            .permission_review_workspace_root(spec.workspace_root.clone()),
    };

    let extra_tools = if spec.depth == 0 {
        spec.host.extra_tools.clone()
    } else {
        // Children never register Bridge tools (`delegatable_tool_names` also excludes them).
        spec.host
            .extra_tools
            .iter()
            .filter(|tool| tool.runner() != ToolRunner::Bridge)
            .cloned()
            .collect()
    };

    let mut profile_builder: CodingAgentProfileBuilder = coding_agent(&spec.workspace_root)
        .readonly_resource_roots(spec.host.skill_roots.clone())
        .host_path_policy(spec.host.host_path_policy.clone())
        .limits(spec.host.workspace_tool_limits.clone())
        .register_tools(extra_tools);
    if let Some(global_instructions) = spec.host.global_instructions.clone() {
        profile_builder = profile_builder.global_instructions(global_instructions);
    }
    if let Some(project_rules) = spec.host.project_rules.clone() {
        profile_builder = profile_builder.project_rules(project_rules);
    }
    if let Some(skill_catalog) = spec.host.skill_catalog.clone() {
        profile_builder = profile_builder
            .readonly_resource_symlink_targets(skill_catalog.external_symlink_targets())
            .skill_catalog(skill_catalog);
    }
    if let Some(retry_policy) = spec.retry_policy {
        profile_builder = profile_builder.retry_policy(retry_policy);
    }
    if let Some(memory) = spec.host.durable_memory.clone() {
        profile_builder = profile_builder.durable_memory(memory);
    }
    if let Some(launcher) = spec.host.browser_process_launcher.clone() {
        profile_builder = profile_builder.browser_process_launcher(launcher);
    }
    if spec.headless {
        profile_builder = profile_builder.headless();
    }
    if let Some(prompt_profile) = spec.prompt_profile_override {
        profile_builder = profile_builder.prompt_profile(prompt_profile);
    }
    if let Some(working_dir) = spec.default_working_dir.as_ref() {
        profile_builder = profile_builder.default_working_dir(working_dir.clone());
    }

    let mut host_for_children = Arc::clone(&spec.host);
    let mut profile_tools = Vec::new();
    if spec.full_coding {
        let process_backend = spec
            .host
            .process_backend
            .as_ref()
            .ok_or(CodingRuntimeBuildError::MissingProcessBackend)?;
        profile_builder = profile_builder.patch_tool().web_tools();

        if spec.depth == 0 {
            let process_session = process_backend.new_session();
            let parent_process_permissions = process_session.permission_view();
            if !spec.workspace_writable && !process_session.has_live_policy() {
                profile_builder = profile_builder.read_only_patch_scope();
            }
            profile_builder = profile_builder.accepted_process_session(process_session);
            if parent_process_permissions.is_some()
                && host_for_children.parent_process_permissions.is_none()
            {
                let mut updated_host = (*host_for_children).clone();
                updated_host.parent_process_permissions = parent_process_permissions;
                host_for_children = Arc::new(updated_host);
            }
        } else {
            if !spec.workspace_writable {
                profile_builder = profile_builder.read_only_patch_scope();
            } else if let Some(dir) = spec.default_working_dir.as_ref() {
                profile_builder = profile_builder.patch_write_scope(vec![dir.clone()]);
            }

            let mut session_request =
                ProcessSessionRequest::new().with_workspace_writable(spec.workspace_writable);
            if let Some(dir) = spec.default_working_dir.as_ref() {
                session_request = session_request.with_default_working_dir(dir);
            }
            if let Some(view) = spec.host.parent_process_permissions.clone() {
                session_request = session_request.with_inherited_permissions(view);
            }
            let process_session =
                process_backend
                    .new_session_with(session_request)
                    .map_err(|source| CodingRuntimeBuildError::RuntimeBuild {
                        source: RuntimeError::ChildRuntimeBuild {
                            message: source.to_string(),
                        },
                    })?;
            let allow_local_workspace_process = spec.allowed_tools.as_ref().is_none_or(|tools| {
                tools
                    .iter()
                    .any(|tool| tool.as_str() == CODING_LOOP_PROCESS_TOOL)
            });
            let use_accepted_session = allow_local_workspace_process
                && (spec.workspace_writable
                    || process_session.admission().sandbox_profile()
                        == LocalWorkspaceProcessSandboxProfile::LocalWorkspace);
            profile_builder = if use_accepted_session {
                profile_builder.accepted_process_session(process_session)
            } else {
                profile_builder.read_only_process_session(process_session)
            };
        }

        if let Some(install) = spec.subagent_install {
            let role_summaries = host_for_children.role_catalog.enabled_role_summaries();
            let child_factory: Arc<dyn ChildAgentFactory> = Arc::new(CodingChildAgentFactory {
                host: Arc::clone(&host_for_children),
            });
            let manager = match (spec.tree_slot_pool, spec.tree_settle_tx) {
                (Some(tree_slot_pool), Some(tree_settle_tx)) => {
                    SubagentManager::runtime_controlled_in_tree(
                        spec.session_id.clone(),
                        install.config,
                        child_factory,
                        install.enabled,
                        spec.depth,
                        tree_slot_pool,
                        tree_settle_tx,
                    )
                    .with_owner_agent_id(spec.owner_agent_id.clone())
                }
                _ => SubagentManager::runtime_controlled_at_depth(
                    spec.session_id.clone(),
                    install.config,
                    child_factory,
                    install.enabled,
                    spec.depth,
                ),
            };
            let [spawn_tool, send_tool, wait_tool, cancel_tool] =
                subagent_registered_tools_with_roles(manager.clone(), &role_summaries)?;
            builder = builder.subagent_manager(manager);
            profile_tools.extend([spawn_tool, send_tool, wait_tool, cancel_tool]);
        }
    }

    let profile = profile_builder.register_tools(profile_tools).build()?;
    builder = profile
        .apply_to(builder)
        .map_err(|source| CodingRuntimeBuildError::RuntimeProfileApply { source })?;
    if let Some(memory) = spec.host.durable_memory.clone() {
        builder = builder.durable_memory(memory, spec.durable_memory_maintenance);
    }
    if let Some(loaded_session) = spec.loaded_session {
        builder = builder.with_loaded_session(loaded_session);
    }
    if let Some(store) = spec.session_store {
        builder = builder.session_store(store);
    }

    Ok((builder, profile))
}

/// Step 2 (Unique Agent Assembly Path): builds a unified [`merry_runtime::Agent`]
/// and [`CodingAgentProfile`] identically for `depth = 0`, `1`, `2`, ...
pub(crate) fn assemble_coding_agent(
    spec: ResolvedAgentSpec,
    agent_config: AgentConfig,
) -> Result<(Agent, CodingAgentProfile), CodingRuntimeBuildError> {
    let (builder, profile) = assemble_coding_runtime(spec)?;
    let runtime = builder
        .build()
        .map_err(|source| CodingRuntimeBuildError::RuntimeBuild { source })?;
    Ok((Agent::new(runtime, agent_config), profile))
}

/// Fractal coding child agent factory backed by [`ResolvedAgentSpec::derive_child`]
/// and [`assemble_coding_agent`].
#[derive(Clone)]
pub(crate) struct CodingChildAgentFactory {
    pub(crate) host: Arc<CodingAssemblyHost>,
}

impl ChildAgentFactory for CodingChildAgentFactory {
    fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
        self.build_child_with_overrides(input)
            .map(|built| built.agent)
    }

    fn build_child_with_overrides(
        &self,
        input: ChildAgentInput,
    ) -> Result<BuiltChildAgent, RuntimeError> {
        let parent_env =
            input
                .live_env
                .as_ref()
                .ok_or_else(|| RuntimeError::ChildRuntimeBuild {
                    message: "coding child agent requires live parent agent environment".to_owned(),
                })?;
        let spec = ResolvedAgentSpec::derive_child(parent_env, &input, Arc::clone(&self.host))?;
        let generation_config = spec.generation_config.clone();
        let max_model_turns = spec.max_model_turns;
        let timeout_secs = spec.timeout_secs;
        let max_total_tokens = spec.max_total_tokens;
        let resolved_role = spec.resolved_role.clone();
        let resolved_model = Some(spec.model.clone());
        let context_window_tokens = merry_runtime::resolve_effective_context_window_with_hint(
            spec.context_window_tokens.map(NonZeroU64::get),
            spec.provider.capabilities().max_input_tokens(),
            spec.catalog_context_window,
            spec.model.as_str(),
        )
        .ok();
        let inherits_parent_primary_model = spec.inherits_parent_primary_model;
        let pinned_reasoning_effort = spec.pinned_reasoning_effort.clone();
        let (agent, _profile) =
            assemble_coding_agent(spec, child_agent_config()).map_err(|source| {
                RuntimeError::ChildRuntimeBuild {
                    message: source.to_string(),
                }
            })?;
        Ok(BuiltChildAgent {
            agent,
            generation_config,
            max_model_turns,
            timeout_secs,
            max_total_tokens,
            resolved_role,
            resolved_model,
            context_window_tokens,
            inherits_parent_primary_model,
            pinned_reasoning_effort,
        })
    }

    fn is_read_only_role(&self, role: Option<&str>) -> bool {
        let requested_role = role.unwrap_or("coder");
        self.host
            .role_catalog
            .role(requested_role)
            .is_some_and(|spec| {
                spec.enabled
                    && spec.workspace_access == crate::SubagentWorkspaceAccess::ReadOnlyWorkspace
            })
    }

    fn default_role_max_model_turns(&self, role: Option<&str>) -> Option<u32> {
        crate::subagent_roles::resolve_role_default_max_model_turns(
            &self.host.role_catalog,
            role,
            self.host.subagent_config.max_model_turns(),
        )
    }
}

fn compose_and_validate_child_working_dir(
    workspace_root: &Path,
    parent_effective_working_dir: &Path,
    requested: Option<&Path>,
) -> Result<Option<PathBuf>, RuntimeError> {
    let Some(dir) =
        ChildWorkspaceScope::compose_working_dir(parent_effective_working_dir, requested)
    else {
        return Ok(None);
    };
    let canonical_root =
        std::fs::canonicalize(workspace_root).map_err(|error| RuntimeError::ChildRuntimeBuild {
            message: format!("failed to canonicalize workspace root: {error}"),
        })?;
    merry_core::host_paths::validate_workspace_relative_working_dir(&canonical_root, &dir)
        .map_err(|reason| RuntimeError::ChildRuntimeBuild {
            message: format!("invalid child working_dir {:?}: {reason}", dir),
        })?;
    Ok(Some(dir))
}

fn build_child_prompt_profile(
    allowed_tools: &[ToolName],
    role_instructions: Option<&str>,
) -> Result<PromptProfile, merry_runtime::PromptError> {
    let mut profile =
        PromptProfile::for_subagent(allowed_tools).with_stable_block(PromptBlock::new(
            "merry_coding_subagent_policy",
            coding_subagent_policy_prompt(allowed_tools),
        )?)?;
    if let Some(role_text) = role_instructions.filter(|text| !text.trim().is_empty()) {
        profile = profile.with_stable_block(PromptBlock::new("merry_subagent_role", role_text)?)?;
    }
    Ok(profile)
}

/// Encodes the 5 prefix-sensitive capability bits (`read_file`, `apply_patch`,
/// `run_process`, `web`, `spawn_subagents`) into a deterministic 2-char hex suffix.
fn capability_bits_code(allowed_tools: &[ToolName], can_delegate: bool) -> String {
    let has = |name: &str| allowed_tools.iter().any(|tool| tool.as_str() == name);
    let mut bits = 0u8;
    if has("read_file") {
        bits |= 1 << 0;
    }
    if has("apply_patch") {
        bits |= 1 << 1;
    }
    if has("run_process") {
        bits |= 1 << 2;
    }
    if has("web_fetch") || has("browser_tab") || has("browser_network") {
        bits |= 1 << 3;
    }
    if can_delegate {
        bits |= 1 << 4;
    }
    format!("{bits:02x}")
}

fn shared_child_prompt_cache_key(
    root_session_id: &SessionId,
    effective_role: &str,
    allowed_tools: &[ToolName],
    can_delegate: bool,
) -> SessionId {
    let sanitized_role: String = effective_role
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .take(32)
        .collect();
    let role_part = if sanitized_role.is_empty() {
        "default"
    } else {
        sanitized_role.as_str()
    };
    let cap_bits = capability_bits_code(allowed_tools, can_delegate);
    let suffix = format!("-role-{role_part}-{cap_bits}");
    let max_root_chars = 128usize.saturating_sub(suffix.len());
    let root_prefix: String = root_session_id
        .as_str()
        .chars()
        .take(max_root_chars)
        .collect();
    SessionId::new(&format!("{root_prefix}{suffix}")).unwrap_or_else(|_| root_session_id.clone())
}

#[cfg(test)]
pub(crate) mod tests;
