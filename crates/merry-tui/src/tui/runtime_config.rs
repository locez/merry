//! Direct [`TuiConfig`]-driven runtime startup and live preference updates for
//! [`TuiRuntimeSession`].

use super::{
    ActiveSandboxSnapshot, ApplyPreferencesOutcome, LocalProcessController, TuiProviderSource,
    TuiRuntimeSession, TuiSessionStartError, generation_config_with_preferences,
    permission_review_mode_for, preference_model_override, runtime_role_overrides, session_start,
};
use crate::{
    cli_error::{CliError, unexpected, usage_error},
    coding::{
        CodingPermissionPolicy, CodingRuntimeError, CodingSubagentsConfig,
        HeadlessCodingRuntimeInput, SandboxMode, build_coding_session_builder_with_memory_root,
    },
    config::MerryConfig,
    provider_config::{RuntimeProviderBundle, runtime_provider_bundle_from_config_with_overrides},
    runtime_config::{
        apply_permission_layers_to_backend_options,
        prepared_action_process_backend_options_with_overrides,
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
    workspace_permissions::{WorkspacePermissions, WorkspacePermissionsStore},
    workspace_trust::{TrustWorkspace, lookup_stored_trust_async, remember_trust_async},
};
use merry::{
    InteractivePrimaryModel, InteractiveProcessExecutionUpdate, InteractiveSettingsUpdate,
    coding::{
        CodingSessionOpenError, CodingSessionOpenMode, InteractiveCodingRun,
        InteractiveSubagentSettings, RuntimeModelRole,
    },
    mcp::McpToolset,
    paths::HostPathPolicy,
    permissions::{CapabilityPolicy, PermissionReviewChannel, PermissionReviewRules},
    process::{
        LiveProcessBackend, PreparedLiveReplace, ProcessBackend, ProcessBackendOptions,
        SessionGrantClearPolicy,
    },
    providers::{GenerationConfig, ModelCatalogProvider, ModelProvider},
};
use std::{collections::VecDeque, num::NonZeroUsize, path::Path, sync::Arc};

/// Starts a [`TuiRuntimeSession`] from an explicit [`TuiConfig`] without
/// reading `config.toml`, `providers.toml`, or `XDG_*` paths.
pub(crate) async fn start_tui_runtime_session_with_config(
    config: &TuiConfig,
    session_store: TuiSessionStore,
    selection: SessionPickerSelection,
    preferences: &TuiPreferences,
) -> Result<TuiRuntimeSession, TuiSessionStartError> {
    let workspace_root = config.workspace_root().to_path_buf();
    let workspace_writable = config.workspace_writable();
    let provider_cfg = Arc::new(config.provider().clone());
    let (provider, catalog) = provider_cfg.build_providers()?;
    let model = configured_primary_model(&provider_cfg, preferences).unwrap_or_else(|error| {
        tracing::warn!(
            alias = provider_cfg.alias(),
            error = %error,
            "ignoring invalid persisted primary model preference; falling back to configured model"
        );
        provider_cfg.primary_model().clone()
    });
    let model_label = model.as_str().to_owned();
    let generation = configured_generation_config(&provider_cfg, preferences);
    let context_compaction = configured_role_provider(
        RuntimeModelRole::ContextCompaction,
        &provider_cfg,
        &provider,
        provider_cfg.context_compaction(),
        preferences.context_compaction_model.as_ref(),
    )
    .unwrap_or_else(|error| {
        tracing::warn!(
            role = "context_compaction",
            error = %error,
            "ignoring invalid persisted role model preference; falling back to configured role"
        );
        provider_cfg.context_compaction().cloned()
    });
    let approval_review = configured_role_provider(
        RuntimeModelRole::ApprovalReview,
        &provider_cfg,
        &provider,
        provider_cfg.approval_review(),
        preferences.approval_review_model.as_ref(),
    )
    .unwrap_or_else(|error| {
        tracing::warn!(
            role = "approval_review",
            error = %error,
            "ignoring invalid persisted role model preference; falling back to configured role"
        );
        provider_cfg.approval_review().cloned()
    });
    let reasoning_effort_label = generation
        .reasoning_effort()
        .map(|effort| effort.as_str().to_owned());

    let (session_id, mut metadata, should_resume) = session_start(selection, &workspace_root);
    let state_store = session_store.session_state_store();
    metadata.model = Some(model_label.clone());
    metadata.reasoning_effort = reasoning_effort_label.clone();

    let configured_sandbox_mode = config.process().default_sandbox_mode();
    let workspace_permissions_store = WorkspacePermissionsStore::in_state_dir(config.state_dir());
    let workspace_permissions = workspace_permissions_store
        .load_for_workspace_async(workspace_root.clone())
        .await?;
    let direct_host_path_policy =
        HostPathPolicy::new().extend_product_readonly([config.state_dir().to_path_buf()]);
    let (process_backend, local_process) = build_process_backend(
        config.process(),
        &workspace_root,
        workspace_writable,
        preferences,
        &workspace_permissions,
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
        extra_tools: Vec::new(),
        automatic_compaction,
        history_retention: merry::HistoryRetention::default(),
        retry_policy: provider_cfg.retry_policy(),
        context_compaction: context_compaction.clone(),
        approval_review: approval_review.clone(),
        context_window_tokens,
        skill_roots: Vec::new(),
        host_path_policy: direct_host_path_policy.clone(),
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
    .with_workspace_review_notes(workspace_permissions.review_notes.clone())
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
            context_compaction.as_ref(),
            approval_review.as_ref(),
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
        state_dir: config.state_dir().to_path_buf(),
        denied_secret_paths: Vec::new(),
        skip_workspace_trust: config.skip_workspace_trust(),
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
        provider_source: TuiProviderSource::Configured {
            config: provider_cfg,
            primary: provider,
            catalog,
        },
        local_process,
        host_path_policy: direct_host_path_policy,
        workspace_permissions_store,
        workspace_permissions,
        last_applied_preferences: preferences.clone(),
        permission_source,
        permission_requests,
        pending_permission_reviews: VecDeque::new(),
    })
}

impl TuiRuntimeSession {
    pub(crate) fn configured_provider(&self) -> Option<Arc<TuiProviderConfig>> {
        match &self.provider_source {
            TuiProviderSource::Configured { config, .. } => Some(Arc::clone(config)),
            TuiProviderSource::CliConfig(_) => None,
        }
    }

    pub(crate) fn configured_catalog_provider(&self) -> Option<Arc<dyn ModelCatalogProvider>> {
        match &self.provider_source {
            TuiProviderSource::Configured { catalog, .. } => catalog.as_ref().map(Arc::clone),
            TuiProviderSource::CliConfig(_) => None,
        }
    }

    pub(crate) async fn apply_preferences(
        &mut self,
        preferences: &TuiPreferences,
    ) -> Result<ApplyPreferencesOutcome, CliError> {
        if let TuiProviderSource::Configured {
            config, primary, ..
        } = &self.provider_source
        {
            let (cfg, primary) = (Arc::clone(config), Arc::clone(primary));
            return apply_configured_preferences(self, &cfg, primary, preferences).await;
        }
        let TuiProviderSource::CliConfig(merry_config) = &self.provider_source else {
            unreachable!("configured provider returned above");
        };
        let role_overrides = runtime_role_overrides(Some(merry_config), preferences);
        let bundle = runtime_provider_bundle_from_config_with_overrides(
            Some(merry_config),
            preferences.provider.as_deref(),
            preference_model_override(merry_config, preferences)?,
            role_overrides,
            usage_error,
        )?;
        let provider = Arc::clone(&bundle.primary.provider);
        let model = bundle.primary.model.clone();
        let retry_policy = bundle.retry_policy.unwrap_or_default();
        let generation = generation_config_with_preferences(Some(merry_config), preferences)
            .map_err(unexpected)?;
        let mut update = self.build_base_settings_update(
            Some(merry_config),
            preferences,
            provider,
            model.clone(),
            retry_policy,
            &generation,
        )?;
        update = attach_live_role_models(update, &bundle, preferences);
        let effective_sandbox = crate::tui::resolve_effective_sandbox(
            self.flag_overrides,
            preferences,
            self.configured_sandbox_mode,
        );
        let next_sandbox =
            ActiveSandboxSnapshot::from_effective(effective_sandbox, &preferences.permissions);
        let (previous_sandbox, needs_process_replace, backend_arc) = match &self.local_process {
            Some(LocalProcessController::CliConfig {
                live_process_backend,
                active_sandbox,
                sandbox_config_dirty,
            }) => (
                active_sandbox.sandbox_mode,
                *sandbox_config_dirty || next_sandbox != *active_sandbox,
                Arc::clone(live_process_backend),
            ),
            _ => unreachable!("CLI config sessions always own a CLI local process controller"),
        };
        let (next_workspace_writable, notice) = resolve_workspace_writability_for_sandbox_switch(
            previous_sandbox,
            effective_sandbox,
            self.workspace_writable,
            self.skip_workspace_trust,
            &self.workspace_root,
            &self.state_dir,
        )
        .await?;
        let prepared = if needs_process_replace {
            let mut backend_options = prepared_action_process_backend_options_with_overrides(
                Some(merry_config),
                effective_sandbox,
                Some(&self.workspace_permissions),
                &preferences.permissions,
                &self.denied_secret_paths,
            )
            .await?;
            if !next_workspace_writable {
                backend_options = backend_options.read_only_workspace();
            }
            let clear_policy =
                clear_policy_for_preferences(previous_sandbox, effective_sandbox, &backend_options);
            let (prepared, exec_update) = prepare_live_process_execution(
                &backend_arc,
                &self.workspace_root,
                effective_sandbox,
                backend_options,
                clear_policy,
            )?;
            update = update.with_process_execution(exec_update);
            Some(prepared)
        } else {
            None
        };
        self.control
            .update_settings(update)
            .await
            .map_err(unexpected)?;
        if let Some(prepared) = prepared {
            prepared.commit().map_err(CodingRuntimeError::from)?;
        }

        self.workspace_writable = next_workspace_writable;
        if let Some(LocalProcessController::CliConfig {
            active_sandbox,
            sandbox_config_dirty,
            ..
        }) = self.local_process.as_mut()
        {
            *active_sandbox = next_sandbox;
            *sandbox_config_dirty = false;
        }
        self.record_applied_preferences(preferences, &model, &generation);
        Ok(ApplyPreferencesOutcome { notice })
    }

    fn build_base_settings_update(
        &self,
        merry_config: Option<&MerryConfig>,
        preferences: &TuiPreferences,
        provider: Arc<dyn merry::providers::ModelProvider>,
        model: merry::providers::ModelName,
        retry_policy: merry::providers::ModelRetryPolicy,
        generation: &GenerationConfig,
    ) -> Result<InteractiveSettingsUpdate, CliError> {
        let subagents = subagents_with_preferences(merry_config, Some(preferences), false)?;
        let automatic_compaction =
            automatic_compaction_with_preferences(merry_config, Some(preferences))?;
        let max_parallel_tool_calls =
            max_parallel_tool_calls_with_preferences(merry_config, Some(preferences))?
                .unwrap_or(NonZeroUsize::new(8).expect("default parallel limit is non-zero"));
        let effective_permission_mode = crate::tui::resolve_effective_permission_mode(
            self.flag_overrides,
            preferences,
            self.configured_permission_mode,
        );
        let effective_auto_fallback = crate::tui::resolve_effective_auto_fallback(
            self.flag_overrides,
            preferences,
            self.configured_auto_fallback,
        );
        let review_mode =
            permission_review_mode_for(effective_permission_mode, effective_auto_fallback);

        Ok(InteractiveSettingsUpdate::default()
            .with_primary_model(InteractivePrimaryModel::new(provider, model, retry_policy))
            .with_generation_config(generation.clone())
            .with_subagents(InteractiveSubagentSettings::new(
                subagents.is_enabled(),
                subagents.limits(),
            ))
            .with_automatic_compaction(automatic_compaction)
            .with_context_window_tokens(context_window_tokens_with_preferences(Some(preferences))?)
            .with_max_parallel_tool_calls(max_parallel_tool_calls)
            .with_permission_admission_source(Arc::clone(&self.permission_source)
                as Arc<dyn merry::permissions::PermissionAdmissionSource>)
            .with_permission_review_mode(review_mode))
    }

    async fn apply_local_process_update(
        &self,
        workspace_writable: bool,
        workspace_permissions: &WorkspacePermissions,
        clear_policy: SessionGrantClearPolicy,
    ) -> Result<bool, CliError> {
        let mut update = InteractiveSettingsUpdate::default();
        let backend_arc;
        let prepared = match (&self.provider_source, self.local_process.as_ref()) {
            (
                TuiProviderSource::CliConfig(merry_config),
                Some(LocalProcessController::CliConfig {
                    live_process_backend,
                    active_sandbox,
                    ..
                }),
            ) => {
                let mut backend_options = prepared_action_process_backend_options_with_overrides(
                    Some(merry_config),
                    active_sandbox.sandbox_mode,
                    Some(workspace_permissions),
                    &self.last_applied_preferences.permissions,
                    &self.denied_secret_paths,
                )
                .await?;
                if !workspace_writable {
                    backend_options = backend_options.read_only_workspace();
                }
                backend_arc = Arc::clone(live_process_backend);
                let (prepared, exec_update) = prepare_live_process_execution(
                    &backend_arc,
                    &self.workspace_root,
                    active_sandbox.sandbox_mode,
                    backend_options,
                    clear_policy,
                )?;
                update = update.with_process_execution(exec_update);
                Some(prepared)
            }
            (
                _,
                Some(LocalProcessController::Direct {
                    live_process_backend,
                    base_options,
                    active_sandbox,
                }),
            ) => {
                let options = apply_local_process_options(
                    base_options.as_ref().clone(),
                    workspace_writable,
                    &self.last_applied_preferences.permissions,
                    workspace_permissions,
                );
                backend_arc = Arc::clone(live_process_backend);
                let (prepared, exec_update) = prepare_live_process_execution(
                    &backend_arc,
                    &self.workspace_root,
                    active_sandbox.sandbox_mode,
                    options,
                    clear_policy,
                )?;
                update = update.with_process_execution(exec_update);
                Some(prepared)
            }
            _ => None,
        };
        let Some(prepared) = prepared else {
            return Ok(false);
        };
        self.control
            .update_settings(update)
            .await
            .map_err(unexpected)?;
        prepared.commit().map_err(CodingRuntimeError::from)?;
        Ok(true)
    }

    pub(super) async fn reload_workspace_permissions(
        &mut self,
        next: WorkspacePermissions,
    ) -> Result<bool, CliError> {
        let updated = self
            .apply_local_process_update(
                self.workspace_writable,
                &next,
                SessionGrantClearPolicy::PreserveAll,
            )
            .await?;
        self.session
            .handle()
            .set_workspace_review_notes(next.review_notes.clone());
        self.workspace_permissions = next;
        Ok(updated)
    }

    /// Promotes a read-only workspace sandbox to read-write live, saving
    /// `TrustWorkspace::Yes` in `workspace-trust.json` when trust persistence
    /// is enabled.
    pub(crate) async fn trust_workspace_read_write(&mut self) -> Result<(), CliError> {
        if !self.skip_workspace_trust {
            remember_trust_async(
                self.workspace_root.clone(),
                self.state_dir.clone(),
                TrustWorkspace::Yes,
            )
            .await?;
        }
        let _ = self
            .apply_local_process_update(
                true,
                &self.workspace_permissions,
                SessionGrantClearPolicy::PreserveAll,
            )
            .await?;
        self.workspace_writable = true;
        Ok(())
    }

    fn record_applied_preferences(
        &mut self,
        preferences: &TuiPreferences,
        model: &merry::providers::ModelName,
        generation: &GenerationConfig,
    ) {
        self.last_applied_preferences = preferences.clone();
        self.model_label = model.as_str().to_owned();
        self.reasoning_effort_label = generation
            .reasoning_effort()
            .map(|effort| effort.as_str().to_owned());
        self.metadata.model = Some(self.model_label.clone());
        self.metadata.reasoning_effort = self.reasoning_effort_label.clone();
    }
}

async fn apply_configured_preferences(
    session: &mut TuiRuntimeSession,
    provider_cfg: &TuiProviderConfig,
    provider: Arc<dyn ModelProvider>,
    preferences: &TuiPreferences,
) -> Result<ApplyPreferencesOutcome, CliError> {
    let model = configured_primary_model(provider_cfg, preferences)?;
    let retry_policy = provider_cfg.retry_policy().unwrap_or_default();
    let generation = configured_generation_config(provider_cfg, preferences);
    let context_compaction = configured_role_provider(
        RuntimeModelRole::ContextCompaction,
        provider_cfg,
        &provider,
        provider_cfg.context_compaction(),
        preferences.context_compaction_model.as_ref(),
    )?;
    let approval_review = configured_role_provider(
        RuntimeModelRole::ApprovalReview,
        provider_cfg,
        &provider,
        provider_cfg.approval_review(),
        preferences.approval_review_model.as_ref(),
    )?;

    let mut update = session.build_base_settings_update(
        None,
        preferences,
        Arc::clone(&provider),
        model.clone(),
        retry_policy,
        &generation,
    )?;

    update = attach_role_models_with_preferences(
        update,
        &provider,
        &model,
        retry_policy,
        context_compaction.as_ref(),
        approval_review.as_ref(),
        preferences,
    );

    let mut updated_local_state = None;
    let mut next_workspace_writable = session.workspace_writable;
    let mut notice = None;
    let backend_arc;
    let prepared = if let Some(LocalProcessController::Direct {
        live_process_backend,
        base_options,
        active_sandbox,
    }) = session.local_process.as_ref()
    {
        let effective_sandbox = crate::tui::resolve_effective_sandbox(
            session.flag_overrides,
            preferences,
            session.configured_sandbox_mode,
        );
        let next_sandbox =
            ActiveSandboxSnapshot::from_effective(effective_sandbox, &preferences.permissions);
        if next_sandbox != *active_sandbox {
            let (writable, transition_notice) = resolve_workspace_writability_for_sandbox_switch(
                active_sandbox.sandbox_mode,
                effective_sandbox,
                session.workspace_writable,
                session.skip_workspace_trust,
                &session.workspace_root,
                &session.state_dir,
            )
            .await?;
            next_workspace_writable = writable;
            notice = transition_notice;
            let options = apply_local_process_options(
                base_options.as_ref().clone(),
                next_workspace_writable,
                &preferences.permissions,
                &session.workspace_permissions,
            );
            let clear_policy = clear_policy_for_preferences(
                active_sandbox.sandbox_mode,
                effective_sandbox,
                &options,
            );
            backend_arc = Arc::clone(live_process_backend);
            let (prepared, exec_update) = prepare_live_process_execution(
                &backend_arc,
                &session.workspace_root,
                effective_sandbox,
                options,
                clear_policy,
            )?;
            update = update.with_process_execution(exec_update);
            updated_local_state = Some(next_sandbox);
            Some(prepared)
        } else {
            None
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
        None
    };

    session
        .control
        .update_settings(update)
        .await
        .map_err(unexpected)?;
    if let Some(prepared) = prepared {
        prepared.commit().map_err(CodingRuntimeError::from)?;
    }

    session.workspace_writable = next_workspace_writable;
    if let (Some(next_sandbox), Some(LocalProcessController::Direct { active_sandbox, .. })) =
        (updated_local_state, session.local_process.as_mut())
    {
        *active_sandbox = next_sandbox;
    }
    session.record_applied_preferences(preferences, &model, &generation);
    Ok(ApplyPreferencesOutcome { notice })
}

async fn resolve_workspace_writability_for_sandbox_switch(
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

fn clear_policy_for_preferences(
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

fn prepare_live_process_execution<'a>(
    live_process_backend: &'a LiveProcessBackend,
    workspace_root: &Path,
    effective_sandbox: SandboxMode,
    options: ProcessBackendOptions,
    clear_policy: SessionGrantClearPolicy,
) -> Result<(PreparedLiveReplace<'a>, InteractiveProcessExecutionUpdate), CliError> {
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
    let exec_update = InteractiveProcessExecutionUpdate::new(
        prepared.session().admission(),
        prepared.session().runner(),
        prepared.session().permissioned_factory(),
    );
    Ok((prepared, exec_update))
}

pub(super) fn attach_live_role_models(
    update: InteractiveSettingsUpdate,
    bundle: &RuntimeProviderBundle,
    preferences: &TuiPreferences,
) -> InteractiveSettingsUpdate {
    attach_role_models_with_preferences(
        update,
        &bundle.primary.provider,
        &bundle.primary.model,
        bundle.retry_policy.unwrap_or_default(),
        bundle.context_compaction.as_ref(),
        bundle.approval_review.as_ref(),
        preferences,
    )
}

fn attach_role_models_with_preferences(
    mut update: InteractiveSettingsUpdate,
    primary_provider: &Arc<dyn merry::providers::ModelProvider>,
    primary_model: &merry::providers::ModelName,
    retry_policy: merry::providers::ModelRetryPolicy,
    context_compaction: Option<&merry::profiles::CodingModelRoleConfig>,
    approval_review: Option<&merry::profiles::CodingModelRoleConfig>,
    preferences: &TuiPreferences,
) -> InteractiveSettingsUpdate {
    let build_role = |role_cfg: Option<&merry::profiles::CodingModelRoleConfig>,
                      effort: Option<merry::providers::ReasoningEffort>|
     -> Option<InteractivePrimaryModel> {
        if let Some(cfg) = role_cfg {
            Some(
                InteractivePrimaryModel::new(cfg.provider(), cfg.model().clone(), retry_policy)
                    .with_reasoning_effort(effort),
            )
        } else if effort.is_some() {
            Some(
                InteractivePrimaryModel::new(
                    Arc::clone(primary_provider),
                    primary_model.clone(),
                    retry_policy,
                )
                .with_reasoning_effort(effort),
            )
        } else {
            None
        }
    };
    let compaction_effort = preferences
        .context_compaction_model
        .as_ref()
        .and_then(|binding| binding.reasoning_effort.clone());
    let approval_effort = preferences
        .approval_review_model
        .as_ref()
        .and_then(|binding| binding.reasoning_effort.clone());
    update = update.with_role_model(
        RuntimeModelRole::ContextCompaction,
        build_role(context_compaction, compaction_effort),
    );
    update = update.with_role_model(
        RuntimeModelRole::ApprovalReview,
        build_role(approval_review, approval_effort),
    );
    update
}

fn build_process_backend(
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
            let effective_options = apply_local_process_options(
                options.as_ref().clone(),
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
                base_options: options.clone(),
                active_sandbox: ActiveSandboxSnapshot::from_effective(
                    effective_sandbox,
                    &preferences.permissions,
                ),
            };
            Ok((backend, Some(controller)))
        }
    }
}

fn apply_local_process_options(
    options: ProcessBackendOptions,
    workspace_writable: bool,
    overrides: &crate::tui::preferences::TuiPermissionPreferences,
    workspace_permissions: &WorkspacePermissions,
) -> ProcessBackendOptions {
    let mut options =
        apply_permission_layers_to_backend_options(options, Some(workspace_permissions), overrides);
    if !workspace_writable {
        options = options.read_only_workspace();
    }
    options
}

fn configured_primary_model(
    provider: &TuiProviderConfig,
    preferences: &TuiPreferences,
) -> Result<merry::providers::ModelName, CliError> {
    match preferences.model_for_provider(provider.alias()) {
        Some(model) => {
            merry::providers::ModelName::new(model).map_err(|error| usage_error(error.to_string()))
        }
        None => Ok(provider.primary_model().clone()),
    }
}

fn configured_role_provider(
    role: RuntimeModelRole,
    provider_cfg: &TuiProviderConfig,
    primary_provider: &Arc<dyn merry::providers::ModelProvider>,
    configured_role: Option<&merry::profiles::CodingModelRoleConfig>,
    override_binding: Option<&crate::tui::preferences::RoleModelOverride>,
) -> Result<Option<merry::profiles::CodingModelRoleConfig>, CliError> {
    if let Some(binding) = override_binding
        && let Some(model) = binding.model.as_deref()
        && binding
            .provider
            .as_deref()
            .is_none_or(|alias| alias == provider_cfg.alias())
    {
        let model = merry::providers::ModelName::new(model)
            .map_err(|error| usage_error(error.to_string()))?;
        return merry::profiles::CodingModelRoleConfig::new(
            role,
            Arc::clone(primary_provider),
            model,
        )
        .map(Some)
        .map_err(|error| usage_error(error.to_string()));
    }
    Ok(configured_role.cloned())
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
        .filter(|tier| {
            use crate::config::ConfiguredProviderKind as Kind;
            match (provider.provider_kind(), provider.openai_protocol()) {
                (Some(Kind::OpenAiCompatible), Some(protocol)) => {
                    protocol.supports_service_tier(*tier)
                }
                (Some(Kind::Anthropic | Kind::ChatGptPlan), _) => false,
                _ => true,
            }
        })
        .or_else(|| provider.generation().service_tier());
    provider
        .generation()
        .clone()
        .with_reasoning_effort(reasoning_effort)
        .with_service_tier(service_tier)
}
