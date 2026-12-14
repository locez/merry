//! Direct [`TuiConfig`]-driven runtime startup and live preference updates for
//! [`TuiRuntimeSession`].

use super::{
    ActiveSandboxSnapshot, ApplyPreferencesOutcome, LocalProcessController, TuiProviderSource,
    TuiRuntimeSession, TuiSessionStartError,
    helpers::{
        apply_local_process_options, attach_live_role_models, attach_role_models_with_preferences,
        build_process_backend, clear_policy_for_preferences, configured_generation_config,
        configured_primary_model, configured_primary_provider_with_preferences,
        configured_role_provider, generation_config_with_preferences, permission_review_mode_for,
        preference_model_override, preference_tier_override, prepare_live_process_execution,
        resolve_workspace_writability_for_sandbox_switch, runtime_role_overrides,
        session_context_window_tokens, session_start,
    },
};
use crate::{
    cli_error::{CliError, unexpected, usage_error},
    coding::{
        CodingPermissionPolicy, CodingRuntimeError, CodingSubagentsConfig,
        HeadlessCodingRuntimeInput, SandboxMode, build_coding_session_builder_with_memory_root,
    },
    config::MerryConfig,
    provider_config::{SiwcStorePool, runtime_provider_bundle_from_config_with_overrides},
    runtime_config::prepared_action_process_backend_options_with_overrides,
    runtime_selection::{
        automatic_compaction_with_preferences, context_window_tokens_with_preferences,
        max_parallel_tool_calls_with_preferences, subagents_with_preferences,
    },
    tui::{
        config::{TuiConfig, TuiFlagOverrides, TuiProviderConfig},
        preferences::TuiPreferences,
        session_list::TuiSessionStore,
        session_picker::SessionPickerSelection,
    },
    workspace_permissions::{WorkspacePermissions, WorkspacePermissionsStore},
    workspace_trust::{TrustWorkspace, remember_trust_async},
};
use merry::{
    InteractivePrimaryModel, InteractiveSettingsUpdate,
    coding::{
        CodingSessionOpenError, CodingSessionOpenMode, InteractiveCodingRun,
        InteractiveSubagentSettings, RuntimeModelRole,
    },
    mcp::McpToolset,
    paths::HostPathPolicy,
    permissions::{PermissionReviewChannel, PermissionReviewRules},
    process::SessionGrantClearPolicy,
    providers::{GenerationConfig, ModelCatalogProvider, ModelProvider},
};
use std::{collections::VecDeque, num::NonZeroUsize, sync::Arc};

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
    let (base_provider, catalog) = provider_cfg.build_providers()?;
    let provider =
        configured_primary_provider_with_preferences(&provider_cfg, &base_provider, preferences)
            .unwrap_or_else(|error| {
                tracing::warn!(
                    alias = provider_cfg.alias(),
                    error = %error,
                    "ignoring invalid persisted service tier preference; falling back to configured provider"
                );
                Arc::clone(&base_provider)
            });
    let model = configured_primary_model(&provider_cfg, preferences).unwrap_or_else(|error| {
        tracing::warn!(
            alias = provider_cfg.alias(),
            error = %error,
            "ignoring invalid persisted primary model preference; falling back to configured model"
        );
        provider_cfg.primary_model().clone()
    });
    let model_label = model.as_str().to_owned();
    let model_cards = config.model_cards();
    let resolved_card = model_cards
        .resolve_async(
            model.as_str(),
            merry_app::model_cards::ModelCardLookupContext {
                provider_kind: provider_cfg.provider_kind(),
                base_url: provider_cfg.base_url(),
                provider_card: None,
            },
        )
        .await;
    let catalog_hint = resolved_card
        .as_ref()
        .and_then(|resolved| resolved.catalog_window_hint());
    let generation =
        configured_generation_config(&provider_cfg, &model, preferences, resolved_card.as_ref());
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
    let active_provider_alias = provider_cfg.alias().to_owned();
    let active_provider_capabilities = provider.capabilities().max_input_tokens();
    let context_window_tokens = context_window_tokens_with_preferences(
        Some(preferences),
        Some(&active_provider_alias),
        Some(model.as_str()),
    );
    let session_context_window = session_context_window_tokens(
        provider.as_ref(),
        &model,
        &active_provider_alias,
        preferences,
        catalog_hint,
    );

    let runtime_input = HeadlessCodingRuntimeInput {
        session_id: session_id.as_str(),
        root: &workspace_root,
        provider: Arc::clone(&provider),
        model: model.clone(),
        process_backend,
        extra_tools: Vec::new(),
        automatic_compaction,
        history_retention: merry::HistoryRetention::default(),
        retry_policy: Some(
            merry_app::runtime_selection::effective_retry_policy_with_preferences(
                provider_cfg.retry_policy(),
                Some(preferences),
            ),
        ),
        context_compaction: context_compaction.clone(),
        approval_review: approval_review.clone(),
        context_window_tokens,
        catalog_context_window: catalog_hint,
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
            merry_app::runtime_selection::effective_retry_policy_with_preferences(
                provider_cfg.retry_policy(),
                Some(preferences),
            ),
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
        flag_overrides: TuiFlagOverrides::default(),
        configured_sandbox_mode,
        configured_permission_mode: config.permission_mode(),
        configured_auto_fallback: config.auto_fallback(),
        provider_source: TuiProviderSource::Configured {
            config: provider_cfg,
            primary: base_provider,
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
        siwc_pool: SiwcStorePool::new(),
        model_cards,
        xdg_paths: None,
        active_provider_alias,
        active_provider_capabilities,
    })
}

impl TuiRuntimeSession {
    pub(crate) fn model_cards(&self) -> &Arc<merry_app::model_cards::ModelCardRegistry> {
        &self.model_cards
    }

    pub(crate) async fn resolve_card_for(
        &self,
        alias: &str,
        model: &str,
    ) -> Option<merry_app::model_cards::ResolvedModelCard> {
        match &self.provider_source {
            TuiProviderSource::CliConfig(cfg) => {
                super::helpers::resolve_card_for_config(
                    &self.model_cards,
                    self.xdg_paths.as_ref(),
                    Some(cfg),
                    alias,
                    model,
                )
                .await
            }
            TuiProviderSource::Configured { config, .. } => {
                self.model_cards
                    .resolve_async(
                        model,
                        merry_app::model_cards::ModelCardLookupContext {
                            provider_kind: config.provider_kind(),
                            base_url: config.base_url(),
                            provider_card: None,
                        },
                    )
                    .await
            }
        }
    }

    pub(crate) async fn active_model_card(
        &self,
    ) -> Option<merry_app::model_cards::ResolvedModelCard> {
        self.resolve_card_for(&self.active_provider_alias, &self.model_label)
            .await
    }

    pub(crate) async fn refresh_active_catalog_context_window(
        &mut self,
    ) -> Result<Option<merry_app::model_cards::ResolvedModelCard>, CliError> {
        let Ok(model) = merry::providers::ModelName::new(&self.model_label) else {
            return Ok(None);
        };
        let active_card = self.active_model_card().await;
        let hint = active_card
            .as_ref()
            .and_then(|resolved| resolved.catalog_window_hint());
        self.control
            .update_settings(
                InteractiveSettingsUpdate::default()
                    .with_primary_catalog_context_window(model.clone(), hint),
            )
            .await
            .map_err(unexpected)?;
        let explicit = self
            .last_applied_preferences
            .context_window_for_model(&self.active_provider_alias, model.as_str())
            .map(std::num::NonZeroU64::get);
        self.context_window_tokens = merry::coding::resolve_effective_context_window_with_hint(
            explicit,
            self.active_provider_capabilities,
            hint,
            model.as_str(),
        )
        .ok();
        Ok(active_card)
    }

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

    /// Applies preferences live. The primary model identity is recorded as soon
    /// as `update_settings` succeeds; `last_applied_preferences` and local
    /// process state are recorded only after the process-execution commit.
    ///
    /// A caller that owns a `TuiState` applies preferences through
    /// `apply_preferences_and_sync_model` instead, which also mirrors the
    /// recorded model identity into the state on success and failure alike.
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
            preference_tier_override(merry_config, preferences)?,
            role_overrides,
            &self.siwc_pool,
            usage_error,
        )?;
        let provider = Arc::clone(&bundle.primary.provider);
        let model = bundle.primary.model.clone();
        let retry_policy = merry_app::runtime_selection::effective_retry_policy_with_preferences(
            bundle.retry_policy,
            Some(preferences),
        );
        let active_alias =
            super::helpers::selected_provider_alias_from_config(Some(merry_config), preferences)
                .map_err(unexpected)?
                .unwrap_or_else(|| provider.name().as_str().to_owned());
        let resolved_card = super::helpers::resolve_card_for_config(
            &self.model_cards,
            self.xdg_paths.as_ref(),
            Some(merry_config),
            &active_alias,
            model.as_str(),
        )
        .await;
        let catalog_hint = resolved_card
            .as_ref()
            .and_then(|resolved| resolved.catalog_window_hint());
        let generation = generation_config_with_preferences(
            Some(merry_config),
            &model,
            preferences,
            resolved_card.as_ref(),
        )
        .map_err(unexpected)?;
        let mut update = self.build_base_settings_update(
            Some(merry_config),
            preferences,
            PrimarySettingsInput {
                provider_alias: &active_alias,
                provider: Arc::clone(&provider),
                model: model.clone(),
                retry_policy,
                generation: &generation,
                catalog_hint,
            },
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
        // `update_settings` is the runtime apply point for the model and
        // provider. Record the applied model identity before the
        // process-execution commit so a commit failure cannot leave the session
        // on the previous model.
        self.record_applied_model_identity(
            provider.as_ref(),
            &active_alias,
            preferences,
            &model,
            &generation,
            catalog_hint,
        );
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
        self.last_applied_preferences = preferences.clone();
        Ok(ApplyPreferencesOutcome { notice })
    }

    pub(crate) fn is_active_provider_managed_chatgpt(&self) -> bool {
        if !cfg!(feature = "chatgpt-siwc") {
            return false;
        }
        let TuiProviderSource::CliConfig(config) = &self.provider_source else {
            return false;
        };
        let alias = self
            .last_applied_preferences
            .provider
            .as_deref()
            .map(str::to_owned)
            .or_else(|| {
                config
                    .configured_default_provider()
                    .ok()
                    .flatten()
                    .map(|provider| provider.alias)
            })
            .or_else(|| match config.provider_aliases().as_slice() {
                [sole] => Some(sole.clone()),
                _ => None,
            });
        alias.is_some_and(|alias| {
            config.provider_profile(&alias).ok().is_some_and(|profile| {
                profile.kind() == crate::config::ConfiguredProviderKind::ChatGptPlan
            })
        })
    }

    fn build_base_settings_update(
        &self,
        merry_config: Option<&MerryConfig>,
        preferences: &TuiPreferences,
        primary: PrimarySettingsInput<'_>,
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

        let explicit_window = context_window_tokens_with_preferences(
            Some(preferences),
            Some(primary.provider_alias),
            Some(primary.model.as_str()),
        );
        Ok(InteractiveSettingsUpdate::default()
            .with_primary_model(
                InteractivePrimaryModel::new(primary.provider, primary.model, primary.retry_policy)
                    .with_catalog_context_window(primary.catalog_hint),
            )
            .with_generation_config(primary.generation.clone())
            .with_subagents(InteractiveSubagentSettings::new(
                subagents.is_enabled(),
                subagents.limits(),
            ))
            .with_automatic_compaction(automatic_compaction)
            .with_context_window_tokens(explicit_window)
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

    /// Records the model identity the runtime now applies: the label, reasoning
    /// effort, and effective context window the TUI mirrors into its state.
    ///
    /// Call this immediately after `update_settings` succeeds and before the
    /// process-execution commit, so a late commit failure cannot leave the
    /// session mirroring the previous model. The caller records
    /// `last_applied_preferences` only after the commit succeeds.
    fn record_applied_model_identity(
        &mut self,
        provider: &dyn ModelProvider,
        provider_alias: &str,
        preferences: &TuiPreferences,
        model: &merry::providers::ModelName,
        generation: &GenerationConfig,
        catalog_hint: Option<merry::coding::CatalogContextWindowHint>,
    ) {
        self.active_provider_alias = provider_alias.to_owned();
        self.active_provider_capabilities = provider.capabilities().max_input_tokens();
        self.model_label = model.as_str().to_owned();
        self.reasoning_effort_label = generation
            .reasoning_effort()
            .map(|effort| effort.as_str().to_owned());
        self.context_window_tokens = session_context_window_tokens(
            provider,
            model,
            provider_alias,
            preferences,
            catalog_hint,
        );
        self.metadata.model = Some(self.model_label.clone());
        self.metadata.reasoning_effort = self.reasoning_effort_label.clone();
    }
}

struct PrimarySettingsInput<'a> {
    provider_alias: &'a str,
    provider: Arc<dyn merry::providers::ModelProvider>,
    model: merry::providers::ModelName,
    retry_policy: merry::providers::ModelRetryPolicy,
    generation: &'a GenerationConfig,
    catalog_hint: Option<merry::coding::CatalogContextWindowHint>,
}

async fn apply_configured_preferences(
    session: &mut TuiRuntimeSession,
    provider_cfg: &TuiProviderConfig,
    base_provider: Arc<dyn ModelProvider>,
    preferences: &TuiPreferences,
) -> Result<ApplyPreferencesOutcome, CliError> {
    let provider =
        configured_primary_provider_with_preferences(provider_cfg, &base_provider, preferences)?;
    let model = configured_primary_model(provider_cfg, preferences)?;
    let retry_policy = merry_app::runtime_selection::effective_retry_policy_with_preferences(
        provider_cfg.retry_policy(),
        Some(preferences),
    );
    let resolved_card = session
        .resolve_card_for(provider_cfg.alias(), model.as_str())
        .await;
    let catalog_hint = resolved_card
        .as_ref()
        .and_then(|resolved| resolved.catalog_window_hint());
    let generation =
        configured_generation_config(provider_cfg, &model, preferences, resolved_card.as_ref());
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
        PrimarySettingsInput {
            provider_alias: provider_cfg.alias(),
            provider: Arc::clone(&provider),
            model: model.clone(),
            retry_policy,
            generation: &generation,
            catalog_hint,
        },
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
    // `update_settings` is the runtime apply point for the model and provider.
    // Record the applied model identity before the process-execution commit so
    // a commit failure cannot leave the session on the previous model.
    session.record_applied_model_identity(
        provider.as_ref(),
        provider_cfg.alias(),
        preferences,
        &model,
        &generation,
        catalog_hint,
    );
    if let Some(prepared) = prepared {
        prepared.commit().map_err(CodingRuntimeError::from)?;
    }

    session.workspace_writable = next_workspace_writable;
    if let (Some(next_sandbox), Some(LocalProcessController::Direct { active_sandbox, .. })) =
        (updated_local_state, session.local_process.as_mut())
    {
        *active_sandbox = next_sandbox;
    }
    session.last_applied_preferences = preferences.clone();
    Ok(ApplyPreferencesOutcome { notice })
}
