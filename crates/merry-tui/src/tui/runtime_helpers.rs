//! Pure helper functions shared between [`super::TuiRuntimeSession`] startup,
//! live preference updates, and direct [`TuiConfig`] configuration.

use super::{
    ActiveSandboxSnapshot, LocalProcessController, TuiProviderSource, TuiRuntimeSession,
    TuiSessionStartError, default_tui_session_id,
};
use crate::{
    cli_error::{CliError, unexpected, usage_error},
    coding::{
        AutoFallback, CodingPermissionPolicy, CodingRuntimeError, HeadlessCodingRuntimeInput,
        PermissionMode, SandboxMode, build_coding_session_builder,
        build_coding_session_builder_with_memory_root,
    },
    provider_config::SiwcStorePool,
    runtime_config::apply_permission_layers_to_backend_options,
    tui::{
        config::{TuiFlagOverrides, TuiProcessConfig, TuiProviderConfig},
        preferences::{RoleModelOverride, TuiPermissionPreferences, TuiPreferences},
        session_list::{TuiSessionMetadata, TuiSessionStore, now_unix_ms},
        session_picker::SessionPickerSelection,
    },
    workspace_permissions::{WorkspacePermissions, WorkspacePermissionsStore},
    workspace_trust::{TrustWorkspace, lookup_stored_trust_async},
};
use merry::{
    AgentModelSelection, AgentProcessExecutionUpdate, AgentSettingsUpdate,
    coding::{
        CodingSessionOpenError, CodingSessionOpenMode, CodingSessionRun, GlobalInstructions,
        RuntimeModelRole, SkillCatalog,
    },
    events::SessionId,
    permissions::{CapabilityPolicy, PermissionReviewChannel, PermissionReviewRequest},
    process::{
        LiveProcessBackend, PreparedLiveReplace, ProcessBackend, ProcessBackendOptions,
        SessionGrantClearPolicy,
    },
    profiles::CodingModelRoleConfig,
    providers::{GenerationConfig, ModelName, ModelProvider, ModelRetryPolicy},
};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::Arc,
};

pub(super) enum MemoryRootMode {
    FromEnv,
    Explicit(Option<PathBuf>),
}

pub(super) struct PreparedSessionStart {
    pub(super) workspace_root: PathBuf,
    pub(super) workspace_writable: bool,
    pub(super) state_dir: PathBuf,
    pub(super) denied_secret_paths: Vec<PathBuf>,
    pub(super) skip_workspace_trust: bool,
    pub(super) active_provider_alias: String,
    pub(super) provider: Arc<dyn ModelProvider>,
    pub(super) model: ModelName,
    pub(super) generation: GenerationConfig,
    pub(super) retry_policy: Option<ModelRetryPolicy>,
    pub(super) context_compaction: Option<CodingModelRoleConfig>,
    pub(super) approval_review: Option<CodingModelRoleConfig>,
    pub(super) context_window_tokens: Option<std::num::NonZeroU64>,
    pub(super) catalog_context_window: Option<merry::coding::CatalogContextWindowHint>,
    pub(super) automatic_compaction: merry::CompactionConfig,
    pub(super) history_retention: merry::HistoryRetention,
    pub(super) max_parallel_tool_calls: Option<std::num::NonZeroUsize>,
    pub(super) skill_roots: Vec<PathBuf>,
    pub(super) skill_catalog: Option<SkillCatalog>,
    pub(super) global_instructions: Option<GlobalInstructions>,
    pub(super) host_path_policy: merry::paths::HostPathPolicy,
    pub(super) coding_subagents: crate::coding::CodingSubagentsConfig,
    pub(super) permission_review_rules: merry::permissions::PermissionReviewRules,
    pub(super) mcp_tools: merry::mcp::McpToolset,
    pub(super) process_backend: Arc<dyn ProcessBackend>,
    pub(super) local_process: Option<LocalProcessController>,
    pub(super) user_shell_process_config: TuiProcessConfig,
    pub(super) workspace_permissions_store: WorkspacePermissionsStore,
    pub(super) workspace_permissions: WorkspacePermissions,
    pub(super) flag_overrides: TuiFlagOverrides,
    pub(super) configured_sandbox_mode: SandboxMode,
    pub(super) effective_permission_mode: PermissionMode,
    pub(super) effective_auto_fallback: AutoFallback,
    pub(super) configured_permission_mode: PermissionMode,
    pub(super) configured_auto_fallback: AutoFallback,
    pub(super) provider_source: TuiProviderSource,
    pub(super) siwc_pool: SiwcStorePool,
    pub(super) model_cards: Arc<merry_app::model_cards::ModelCardRegistry>,
    pub(super) xdg_paths: Option<crate::config::XdgPaths>,
    pub(super) memory_root: MemoryRootMode,
}

pub(super) async fn open_tui_runtime_session(
    prepared: PreparedSessionStart,
    session_store: TuiSessionStore,
    selection: SessionPickerSelection,
    preferences: &TuiPreferences,
) -> Result<TuiRuntimeSession, TuiSessionStartError> {
    let PreparedSessionStart {
        workspace_root,
        workspace_writable,
        state_dir,
        denied_secret_paths,
        skip_workspace_trust,
        active_provider_alias,
        provider,
        model,
        generation,
        retry_policy,
        context_compaction,
        approval_review,
        context_window_tokens,
        catalog_context_window,
        automatic_compaction,
        history_retention,
        max_parallel_tool_calls,
        skill_roots,
        skill_catalog,
        global_instructions,
        host_path_policy,
        coding_subagents,
        permission_review_rules,
        mcp_tools,
        process_backend,
        local_process,
        user_shell_process_config,
        workspace_permissions_store,
        workspace_permissions,
        flag_overrides,
        configured_sandbox_mode,
        effective_permission_mode,
        effective_auto_fallback,
        configured_permission_mode,
        configured_auto_fallback,
        provider_source,
        siwc_pool,
        model_cards,
        xdg_paths,
        memory_root,
    } = prepared;
    let model_label = model.as_str().to_owned();
    let reasoning_effort_label = generation
        .reasoning_effort()
        .map(|effort| effort.as_str().to_owned());
    let active_provider_capabilities = provider.capabilities().max_input_tokens();
    let session_context_window = session_context_window_tokens(
        provider.as_ref(),
        &model,
        &active_provider_alias,
        preferences,
        catalog_context_window,
    );
    let (session_id, mut metadata, should_resume) = session_start(selection, &workspace_root);
    let state_store = session_store.session_state_store();
    metadata.model = Some(model_label.clone());
    metadata.reasoning_effort = reasoning_effort_label.clone();

    let (permission_source, permission_requests) = PermissionReviewChannel::new(8).into_parts();
    let startup_warnings = mcp_tools.warnings().to_vec();
    let runtime_input = HeadlessCodingRuntimeInput {
        session_id: session_id.as_str(),
        root: &workspace_root,
        provider,
        model,
        process_backend,
        extra_tools: Vec::new(),
        automatic_compaction,
        history_retention,
        retry_policy,
        context_compaction,
        approval_review,
        context_window_tokens,
        catalog_context_window,
        skill_roots,
        skill_catalog,
        global_instructions,
        host_path_policy: host_path_policy.clone(),
        subagents: coding_subagents,
        workspace_tool_limits: None,
        workspace_writable,
    };
    let permission_policy = CodingPermissionPolicy::for_permission_mode(
        effective_permission_mode.coding_mode(),
        effective_auto_fallback.coding_fallback(),
        Some(Arc::clone(&permission_source)
            as Arc<dyn merry::permissions::PermissionAdmissionSource>),
    )
    .map_err(unexpected)?;
    let builder = match memory_root {
        MemoryRootMode::FromEnv => build_coding_session_builder(
            runtime_input,
            permission_policy,
            permission_review_rules,
            max_parallel_tool_calls,
        ),
        MemoryRootMode::Explicit(ref memory_dir) => build_coding_session_builder_with_memory_root(
            runtime_input,
            permission_policy,
            permission_review_rules,
            max_parallel_tool_calls,
            memory_dir.as_deref(),
        ),
    }
    .map_err(CliError::from)?;
    let open_mode = if should_resume {
        CodingSessionOpenMode::Resume
    } else {
        CodingSessionOpenMode::New
    };
    let session = builder
        .with_session_handoff_supported(true)
        .with_workspace_review_notes(workspace_permissions.review_notes.clone())
        .mcp_tools(mcp_tools)
        .open(state_store, open_mode)
        .await
        .map_err(|error| match error {
            CodingSessionOpenError::ResumeUnavailable {
                kind,
                session_id,
                session_dir,
                message,
            } => {
                tracing::warn!(
                    session_id = %session_id,
                    error = %message,
                    "cannot resume historical session directly"
                );
                TuiSessionStartError::ResumeUnavailable {
                    kind,
                    session_id,
                    session_dir,
                }
            }
            other => TuiSessionStartError::Fatal(unexpected(other)),
        })?;
    let CodingSessionRun {
        stream,
        input,
        control,
        subagent_activity,
        skills,
    } = session
        .start_session(generation)
        .await
        .map_err(unexpected)?;

    Ok(TuiRuntimeSession {
        workspace_root,
        workspace_writable,
        state_dir,
        denied_secret_paths,
        skip_workspace_trust,
        model_label,
        reasoning_effort_label,
        context_window_tokens: session_context_window,
        metadata,
        metadata_written: should_resume,
        resumed: should_resume,
        startup_warnings,
        session,
        session_store,
        stream,
        subagent_activity,
        input,
        control,
        skills,
        flag_overrides,
        configured_sandbox_mode,
        configured_permission_mode,
        configured_auto_fallback,
        active_permission_mode: effective_permission_mode,
        provider_source,
        local_process,
        user_shell_process_config,
        host_path_policy,
        workspace_permissions_store,
        workspace_permissions,
        last_applied_preferences: preferences.clone(),
        permission_source,
        permission_requests,
        pending_permission_reviews: VecDeque::new(),
        siwc_pool,
        model_cards,
        xdg_paths,
        active_provider_alias,
        active_provider_capabilities,
    })
}

pub(super) async fn resolve_workspace_writability_for_sandbox_switch(
    previous_sandbox: SandboxMode,
    next_sandbox: SandboxMode,
    current_writable: bool,
    skip_workspace_trust: bool,
    workspace_root: &Path,
    state_dir: &Path,
) -> Result<(bool, Option<String>), CliError> {
    if previous_sandbox == SandboxMode::Off
        && next_sandbox == SandboxMode::Workspace
        && !skip_workspace_trust
    {
        let (_, stored) =
            lookup_stored_trust_async(workspace_root.to_path_buf(), state_dir.to_path_buf())
                .await?;
        return match stored {
            Some(TrustWorkspace::Yes) => Ok((true, None)),
            Some(TrustWorkspace::No) => Ok((
                false,
                Some("Workspace sandbox enabled in read-only mode (saved trust choice).".to_owned()),
            )),
            None => Ok((
                false,
                Some(
                    "Workspace is untrusted — sandbox entered read-only mode. Select 'Trust workspace (rw)' below to enable writes."
                        .to_owned(),
                ),
            )),
        };
    }
    Ok((current_writable, None))
}

pub(super) fn clear_policy_for_preferences(
    previous_sandbox: SandboxMode,
    next_sandbox: SandboxMode,
    options: &ProcessBackendOptions,
) -> SessionGrantClearPolicy {
    if previous_sandbox != next_sandbox {
        SessionGrantClearPolicy::ClearAll
    } else {
        SessionGrantClearPolicy::RevokeDenied {
            network_denied: options.network_policy() == CapabilityPolicy::Deny,
            denied_host_integrations: options.denied_host_integrations().to_vec(),
        }
    }
}

pub(super) fn prepare_live_process_execution<'a>(
    live_process_backend: &'a LiveProcessBackend,
    workspace_root: &Path,
    effective_sandbox: SandboxMode,
    options: ProcessBackendOptions,
    clear_policy: SessionGrantClearPolicy,
) -> Result<(PreparedLiveReplace<'a>, AgentProcessExecutionUpdate), CliError> {
    if effective_sandbox == SandboxMode::Workspace
        && let Err(error) = merry::process::probe_workspace_sandbox()
    {
        return Err(usage_error(error));
    }
    let prepared = live_process_backend
        .prepare_replace(
            workspace_root,
            effective_sandbox.backend_mode(),
            options,
            clear_policy,
        )
        .map_err(CodingRuntimeError::from)?;
    let exec_update = AgentProcessExecutionUpdate::new(
        prepared.session().admission(),
        prepared.session().runner(),
        prepared.session().permissioned_factory(),
    );
    Ok((prepared, exec_update))
}

pub(super) fn attach_live_role_models(
    update: AgentSettingsUpdate,
    retry_policy: ModelRetryPolicy,
    context_compaction: Option<&CodingModelRoleConfig>,
    approval_review: Option<&CodingModelRoleConfig>,
) -> AgentSettingsUpdate {
    let to_selection = |role_cfg: Option<&CodingModelRoleConfig>| {
        role_cfg.map(|cfg| {
            AgentModelSelection::new(cfg.provider(), cfg.model().clone(), retry_policy)
                .with_reasoning_effort(cfg.reasoning_effort().cloned())
        })
    };
    update
        .with_role_model(
            RuntimeModelRole::ContextCompaction,
            to_selection(context_compaction),
        )
        .with_role_model(
            RuntimeModelRole::ApprovalReview,
            to_selection(approval_review),
        )
}

pub(super) async fn build_process_backend(
    process: &TuiProcessConfig,
    workspace_root: &Path,
    workspace_writable: bool,
    preferences: &TuiPreferences,
    workspace_permissions: &WorkspacePermissions,
) -> Result<(Arc<dyn ProcessBackend>, Option<LocalProcessController>), CliError> {
    match process {
        TuiProcessConfig::Disabled => Ok((TuiProcessConfig::disabled_backend(), None)),
        TuiProcessConfig::Custom(backend) => Ok((Arc::clone(backend), None)),
        TuiProcessConfig::Local { sandbox, options } => {
            let effective_sandbox = crate::tui::resolve_effective_sandbox(
                TuiFlagOverrides::default(),
                preferences,
                *sandbox,
            );
            if effective_sandbox == SandboxMode::Workspace
                && let Err(error) = merry::process::probe_workspace_sandbox()
            {
                return Err(usage_error(error));
            }
            let base_options = match merry::process::probe_login_shell_path().await {
                Some(p) => options.as_ref().clone().with_login_shell_path(p),
                None => options.as_ref().clone(),
            };
            let effective_options = apply_local_process_options(
                base_options.clone(),
                workspace_writable,
                &preferences.permissions,
                workspace_permissions,
            );
            let live_process_backend = Arc::new(
                LiveProcessBackend::new(
                    workspace_root,
                    effective_sandbox.backend_mode(),
                    effective_options,
                )
                .map_err(CodingRuntimeError::from)?,
            );
            let backend = Arc::clone(&live_process_backend) as Arc<dyn ProcessBackend>;
            let controller = LocalProcessController::Direct {
                live_process_backend,
                base_options: Box::new(base_options),
                active_sandbox: ActiveSandboxSnapshot::from_effective(
                    effective_sandbox,
                    &preferences.permissions,
                ),
            };
            Ok((backend, Some(controller)))
        }
    }
}

pub(super) fn apply_local_process_options(
    options: ProcessBackendOptions,
    workspace_writable: bool,
    overrides: &TuiPermissionPreferences,
    workspace_permissions: &WorkspacePermissions,
) -> ProcessBackendOptions {
    let mut options =
        apply_permission_layers_to_backend_options(options, Some(workspace_permissions), overrides);
    if !workspace_writable {
        options = options.read_only_workspace();
    }
    options
}

pub(super) fn configured_primary_model(
    provider: &TuiProviderConfig,
    preferences: &TuiPreferences,
) -> Result<ModelName, CliError> {
    match preferences.model_for_provider(provider.alias()) {
        Some(model) => ModelName::new(model).map_err(|error| usage_error(error.to_string())),
        None => Ok(provider.primary_model().clone()),
    }
}

pub(super) fn configured_role_provider(
    role: RuntimeModelRole,
    provider_cfg: &TuiProviderConfig,
    primary_provider: &Arc<dyn ModelProvider>,
    primary_model: &ModelName,
    configured_role: Option<&CodingModelRoleConfig>,
    override_binding: Option<&RoleModelOverride>,
) -> Result<Option<CodingModelRoleConfig>, CliError> {
    let reasoning_effort = override_binding.and_then(|binding| binding.reasoning_effort.clone());
    if let Some(binding) = override_binding
        && let Some(model) = binding.model.as_deref()
        && binding
            .provider
            .as_deref()
            .is_none_or(|alias| alias == provider_cfg.alias())
    {
        let model = ModelName::new(model).map_err(|error| usage_error(error.to_string()))?;
        return CodingModelRoleConfig::new(role, Arc::clone(primary_provider), model)
            .map(|cfg| Some(cfg.with_reasoning_effort(reasoning_effort)))
            .map_err(|error| usage_error(error.to_string()));
    }
    if let Some(role_cfg) = configured_role {
        let mut cfg = role_cfg.clone();
        if reasoning_effort.is_some() {
            cfg = cfg.with_reasoning_effort(reasoning_effort);
        }
        return Ok(Some(cfg));
    }
    if let Some(effort) = reasoning_effort {
        return CodingModelRoleConfig::new(
            role,
            Arc::clone(primary_provider),
            primary_model.clone(),
        )
        .map(|cfg| Some(cfg.with_reasoning_effort(Some(effort))))
        .map_err(|error| usage_error(error.to_string()));
    }
    Ok(None)
}

pub(crate) fn configured_generation_config(
    provider: &TuiProviderConfig,
    model: &ModelName,
    preferences: &TuiPreferences,
    resolved_card: Option<&merry_app::model_cards::ResolvedModelCard>,
) -> GenerationConfig {
    let explicit = preferences
        .reasoning_effort_for_model(provider.alias(), model.as_str())
        .cloned();
    let reasoning_effort = merry_app::runtime_selection::resolve_generation_reasoning_effort(
        explicit,
        provider.generation().reasoning_effort().cloned(),
        resolved_card,
        None,
    );
    provider
        .generation()
        .clone()
        .with_reasoning_effort(reasoning_effort)
}

pub(crate) fn tier_kind_for_param(
    param_name: &str,
) -> Option<crate::config::ConfiguredProviderKind> {
    match param_name {
        "speed" => Some(crate::config::ConfiguredProviderKind::Anthropic),
        "service_tier" => Some(crate::config::ConfiguredProviderKind::OpenAiCompatible),
        _ => None,
    }
}

pub(crate) fn configured_primary_provider_with_preferences(
    provider_cfg: &TuiProviderConfig,
    base_primary: &Arc<dyn ModelProvider>,
    preferences: &TuiPreferences,
) -> Result<Arc<dyn ModelProvider>, CliError> {
    let kind = provider_cfg.provider_kind().or_else(|| {
        base_primary
            .tier_spec()
            .and_then(|s| tier_kind_for_param(s.param_name))
    });
    let Some(kind) = kind else {
        return Ok(Arc::clone(base_primary));
    };
    let protocol = provider_cfg.openai_protocol();
    let Some(tier_override) = preferences.tier_for_provider(provider_cfg.alias(), kind, protocol)
    else {
        return Ok(Arc::clone(base_primary));
    };
    base_primary
        .with_tier(Some(tier_override))
        .map_err(|error| usage_error(error.to_string()))
}

/// Effective context window the runtime resolves for `model` on `provider`:
/// an explicit per-model preference, then provider metadata / catalog card,
/// then the bundled catalog, then the fallback, each after the default
/// effective-window percentage.
pub(crate) fn session_context_window_tokens(
    provider: &dyn ModelProvider,
    model: &ModelName,
    provider_alias: &str,
    preferences: &TuiPreferences,
    catalog_hint: Option<merry::coding::CatalogContextWindowHint>,
) -> Option<u64> {
    let explicit = preferences
        .context_window_for_model(provider_alias, model.as_str())
        .map(std::num::NonZeroU64::get);
    match merry::coding::resolve_effective_context_window_with_hint(
        explicit,
        provider.capabilities().max_input_tokens(),
        catalog_hint,
        model.as_str(),
    ) {
        Ok(tokens) => Some(tokens),
        Err(error) => {
            tracing::debug!(error = %error, "effective context window unavailable");
            None
        }
    }
}

pub(super) fn permission_review_view(
    request: &PermissionReviewRequest,
    queue_previews: Vec<crate::permission_prompt::PermissionQueueSummary>,
    presentation: crate::permission_prompt::PermissionReviewPresentation,
) -> crate::permission_prompt::PermissionReviewView {
    let queue_total = queue_previews.len().max(1);
    crate::permission_prompt::PermissionReviewView::from_request_with_presentation(
        request,
        queue_total,
        presentation,
    )
    .with_queue_previews(queue_previews)
}

pub(super) fn session_start(
    selection: SessionPickerSelection,
    workspace_root: &Path,
) -> (SessionId, TuiSessionMetadata, bool) {
    let now = now_unix_ms();
    match selection {
        SessionPickerSelection::Resume(mut metadata) => {
            metadata.mark_active(now);
            (metadata.session_id.clone(), metadata, true)
        }
        SessionPickerSelection::New | SessionPickerSelection::Quit => {
            let session_id = default_tui_session_id();
            let metadata =
                TuiSessionMetadata::new(session_id.clone(), workspace_root.to_path_buf(), now);
            (session_id, metadata, false)
        }
    }
}
