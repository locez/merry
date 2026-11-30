//! Direct [`TuiConfig`]-driven runtime startup and live preference updates for
//! [`TuiRuntimeSession`].

use super::{
    LocalProcessController, TuiProviderSource, TuiRuntimeSession, TuiSessionStartError,
    attach_role_models_with_preferences, permission_review_mode_for, session_start,
};
use crate::{
    cli_error::{CliError, unexpected, usage_error},
    coding::{
        CodingPermissionPolicy, CodingRuntimeError, CodingSubagentsConfig,
        HeadlessCodingRuntimeInput, SandboxMode, build_coding_session_builder_with_memory_root,
    },
    runtime_selection::{
        automatic_compaction_with_preferences, context_window_tokens_with_preferences,
        max_parallel_tool_calls_with_preferences, subagents_with_preferences,
    },
    tui::{
        config::{TuiConfig, TuiFlagOverrides, TuiProcessConfig, TuiProviderConfig},
        preferences::TuiPreferences,
        session_list::TuiSessionStore,
        session_picker::SessionPickerSelection,
    },
};
use merry::{
    InteractivePrimaryModel, InteractiveProcessExecutionUpdate, InteractiveSettingsUpdate,
    coding::{
        CodingSessionOpenError, CodingSessionOpenMode, InteractiveCodingRun,
        InteractiveSubagentSettings,
    },
    mcp::McpToolset,
    paths::HostPathPolicy,
    permissions::{PermissionReviewChannel, PermissionReviewRules},
    process::{LiveProcessBackend, ProcessBackend, ProcessBackendOptions},
    providers::GenerationConfig,
};
use std::{collections::VecDeque, num::NonZeroUsize, path::Path, sync::Arc};

/// Starts a [`TuiRuntimeSession`] from an explicit [`TuiConfig`] without
/// reading `config.toml`, `providers.toml`, or `XDG_*` paths.
#[allow(dead_code)] // Phase 2 TUI API seam; wired into tui::run_with_config.
pub(crate) async fn start_tui_runtime_session_with_config(
    config: &TuiConfig,
    session_store: TuiSessionStore,
    selection: SessionPickerSelection,
    preferences: &TuiPreferences,
) -> Result<TuiRuntimeSession, TuiSessionStartError> {
    let workspace_root = config.workspace_root().to_path_buf();
    let workspace_writable = config.workspace_writable();
    let provider_cfg = Arc::new(config.provider().clone());
    let provider = provider_cfg.primary_provider();
    let model = provider_cfg.primary_model().clone();
    let model_label = model.as_str().to_owned();
    let generation = configured_generation_config(&provider_cfg, preferences);
    let reasoning_effort_label = generation
        .reasoning_effort()
        .map(|effort| effort.as_str().to_owned());

    let (session_id, mut metadata, should_resume) = session_start(selection, &workspace_root);
    let state_store = session_store.session_state_store();
    metadata.model = Some(model_label.clone());
    metadata.reasoning_effort = reasoning_effort_label.clone();

    let configured_sandbox_mode = config.process().default_sandbox_mode();
    let (process_backend, local_process) = build_process_backend(
        config.process(),
        &workspace_root,
        workspace_writable,
        preferences,
    )?;

    let (permission_source, permission_requests) = PermissionReviewChannel::new(8).into_parts();
    let mcp = McpToolset::discover(config.mcp_servers())
        .await
        .map_err(unexpected)?;
    let startup_warnings = mcp.warnings().to_vec();

    let effective_permission_mode = crate::tui::resolve_effective_permission_mode(
        TuiFlagOverrides::default(),
        preferences,
        config.permission_mode(),
    );
    let effective_auto_fallback = crate::tui::resolve_effective_auto_fallback(
        TuiFlagOverrides::default(),
        preferences,
        config.auto_fallback(),
    );

    let subagents = subagents_with_preferences(None, Some(preferences), true)?;
    let coding_subagents =
        CodingSubagentsConfig::runtime_controlled(subagents.is_enabled(), subagents.limits());
    let automatic_compaction = automatic_compaction_with_preferences(None, Some(preferences))?;
    let max_parallel_tool_calls =
        max_parallel_tool_calls_with_preferences(None, Some(preferences))?;
    let context_window_tokens = context_window_tokens_with_preferences(Some(preferences))?;

    let runtime_input = HeadlessCodingRuntimeInput {
        session_id: session_id.as_str(),
        root: &workspace_root,
        provider: Arc::clone(&provider),
        model: model.clone(),
        process_backend,
        #[cfg(test)]
        extra_tools: Vec::new(),
        automatic_compaction,
        history_retention: merry::HistoryRetention::default(),
        retry_policy: provider_cfg.retry_policy(),
        context_compaction: provider_cfg.context_compaction().cloned(),
        approval_review: provider_cfg.approval_review().cloned(),
        context_window_tokens,
        skill_roots: Vec::new(),
        host_path_policy: HostPathPolicy::new(),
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

    let open_mode = if should_resume {
        CodingSessionOpenMode::Resume
    } else {
        CodingSessionOpenMode::New
    };
    let session = build_coding_session_builder_with_memory_root(
        runtime_input,
        permission_policy,
        PermissionReviewRules::default(),
        max_parallel_tool_calls,
        config.memory_dir(),
    )
    .map_err(CliError::from)?
    .mcp_tools(mcp)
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

    let InteractiveCodingRun {
        stream,
        input,
        control,
        subagent_activity,
        skills,
    } = session
        .start_interactive(generation)
        .await
        .map_err(unexpected)?;

    if preferences
        .context_compaction_model
        .as_ref()
        .is_some_and(|binding| binding.reasoning_effort.is_some())
        || preferences
            .approval_review_model
            .as_ref()
            .is_some_and(|binding| binding.reasoning_effort.is_some())
    {
        let startup_update = attach_role_models_with_preferences(
            InteractiveSettingsUpdate::default(),
            &provider,
            &model,
            provider_cfg.retry_policy().unwrap_or_default(),
            provider_cfg.context_compaction(),
            provider_cfg.approval_review(),
            preferences,
        );
        control
            .update_settings(startup_update)
            .await
            .map_err(unexpected)?;
    }

    Ok(TuiRuntimeSession {
        workspace_root,
        workspace_writable,
        model_label,
        reasoning_effort_label,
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
        flag_overrides: TuiFlagOverrides::default(),
        configured_sandbox_mode,
        configured_permission_mode: config.permission_mode(),
        configured_auto_fallback: config.auto_fallback(),
        provider_source: TuiProviderSource::Configured(provider_cfg),
        local_process,
        last_applied_preferences: preferences.clone(),
        permission_source,
        permission_requests,
        pending_permission_reviews: VecDeque::new(),
    })
}

pub(super) async fn apply_configured_preferences(
    session: &mut TuiRuntimeSession,
    provider_cfg: &TuiProviderConfig,
    preferences: &TuiPreferences,
) -> Result<(), CliError> {
    let provider = provider_cfg.primary_provider();
    let model = provider_cfg.primary_model().clone();
    let retry_policy = provider_cfg.retry_policy().unwrap_or_default();
    let generation = configured_generation_config(provider_cfg, preferences);
    let subagents = subagents_with_preferences(None, Some(preferences), false)?;
    let automatic_compaction = automatic_compaction_with_preferences(None, Some(preferences))?;
    let max_parallel_tool_calls =
        max_parallel_tool_calls_with_preferences(None, Some(preferences))?
            .unwrap_or(NonZeroUsize::new(8).expect("default parallel limit is non-zero"));
    let effective_permission_mode = crate::tui::resolve_effective_permission_mode(
        session.flag_overrides,
        preferences,
        session.configured_permission_mode,
    );
    let effective_auto_fallback = crate::tui::resolve_effective_auto_fallback(
        session.flag_overrides,
        preferences,
        session.configured_auto_fallback,
    );
    let review_mode =
        permission_review_mode_for(effective_permission_mode, effective_auto_fallback);

    let mut update = InteractiveSettingsUpdate::default()
        .with_primary_model(InteractivePrimaryModel::new(
            Arc::clone(&provider),
            model.clone(),
            retry_policy,
        ))
        .with_generation_config(generation.clone())
        .with_subagents(InteractiveSubagentSettings::new(
            subagents.is_enabled(),
            subagents.limits(),
        ))
        .with_automatic_compaction(automatic_compaction)
        .with_context_window_tokens(context_window_tokens_with_preferences(Some(preferences))?)
        .with_max_parallel_tool_calls(max_parallel_tool_calls)
        .with_permission_admission_source(Arc::clone(&session.permission_source)
            as Arc<dyn merry::permissions::PermissionAdmissionSource>)
        .with_permission_review_mode(review_mode);

    update = attach_role_models_with_preferences(
        update,
        &provider,
        &model,
        retry_policy,
        provider_cfg.context_compaction(),
        provider_cfg.approval_review(),
        preferences,
    );

    let mut updated_local_state = None;
    if let Some(LocalProcessController::Direct {
        live_process_backend,
        base_options,
        active_sandbox,
        active_network,
    }) = session.local_process.as_ref()
    {
        let effective_sandbox = crate::tui::resolve_effective_sandbox(
            session.flag_overrides,
            preferences,
            session.configured_sandbox_mode,
        );
        let next_network = preferences.permissions.network;
        if effective_sandbox != *active_sandbox || next_network != *active_network {
            if effective_sandbox == SandboxMode::Workspace
                && let Err(error) = merry::process::probe_workspace_sandbox()
            {
                return Err(usage_error(error));
            }
            let options = apply_local_process_options(
                base_options.clone(),
                session.workspace_writable,
                next_network,
            );
            let next_session = live_process_backend
                .replace(
                    &session.workspace_root,
                    effective_sandbox.backend_mode(),
                    options,
                )
                .map_err(CodingRuntimeError::from)?;
            update = update.with_process_execution(InteractiveProcessExecutionUpdate::new(
                next_session.admission(),
                next_session.runner(),
                next_session.permissioned_factory(),
            ));
            updated_local_state = Some((effective_sandbox, next_network));
        }
    } else {
        let sandbox_changed =
            preferences.permissions.sandbox != session.last_applied_preferences.permissions.sandbox;
        if sandbox_changed && preferences.permissions.sandbox == Some(SandboxMode::Workspace) {
            return Err(usage_error(
                "workspace sandbox settings require TuiProcessConfig::Local; process execution is managed externally or disabled in this session",
            ));
        }
        let network_changed =
            preferences.permissions.network != session.last_applied_preferences.permissions.network;
        if network_changed && preferences.permissions.network.is_some() {
            return Err(usage_error(
                "local sandbox network settings require TuiProcessConfig::Local; process execution is managed externally or disabled in this session",
            ));
        }
    }

    session
        .control
        .update_settings(update)
        .await
        .map_err(unexpected)?;

    if let (
        Some((next_sandbox, next_network)),
        Some(LocalProcessController::Direct {
            active_sandbox,
            active_network,
            ..
        }),
    ) = (updated_local_state, session.local_process.as_mut())
    {
        *active_sandbox = next_sandbox;
        *active_network = next_network;
    }
    session.last_applied_preferences = preferences.clone();
    session.model_label = model.as_str().to_owned();
    session.reasoning_effort_label = generation
        .reasoning_effort()
        .map(|effort| effort.as_str().to_owned());
    session.metadata.model = Some(session.model_label.clone());
    session.metadata.reasoning_effort = session.reasoning_effort_label.clone();
    Ok(())
}

fn build_process_backend(
    process: &TuiProcessConfig,
    workspace_root: &Path,
    workspace_writable: bool,
    preferences: &TuiPreferences,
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
            let effective_options = apply_local_process_options(
                options.clone(),
                workspace_writable,
                preferences.permissions.network,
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
                base_options: options.clone(),
                active_sandbox: effective_sandbox,
                active_network: preferences.permissions.network,
            };
            Ok((backend, Some(controller)))
        }
    }
}

fn apply_local_process_options(
    mut options: ProcessBackendOptions,
    workspace_writable: bool,
    network_override: Option<bool>,
) -> ProcessBackendOptions {
    if !workspace_writable {
        options = options.read_only_workspace();
    }
    if let Some(allowed) = network_override {
        options = options.with_network_requests_allowed(allowed);
    }
    options
}

pub(crate) fn configured_generation_config(
    provider: &TuiProviderConfig,
    preferences: &TuiPreferences,
) -> GenerationConfig {
    let reasoning_effort = preferences
        .reasoning_effort_for_provider(provider.alias())
        .cloned()
        .or_else(|| provider.generation().reasoning_effort().cloned());
    let service_tier = preferences
        .service_tier_for_provider(provider.alias())
        .filter(
            |tier| match (provider.provider_kind(), provider.openai_protocol()) {
                (Some(crate::config::ConfiguredProviderKind::OpenAiCompatible), Some(protocol)) => {
                    protocol.supports_service_tier(*tier)
                }
                (Some(crate::config::ConfiguredProviderKind::Anthropic), _) => false,
                _ => true,
            },
        )
        .or_else(|| provider.generation().service_tier());
    provider
        .generation()
        .clone()
        .with_reasoning_effort(reasoning_effort)
        .with_service_tier(service_tier)
}
