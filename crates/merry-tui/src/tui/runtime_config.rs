//! Direct [`TuiConfig`]-driven runtime startup and unified live preference
//! updates for [`TuiRuntimeSession`].

use super::{
    ActiveSandboxSnapshot, ApplyPreferencesOutcome, LocalProcessController, TuiProviderSource,
    TuiRuntimeSession, TuiSessionStartError,
    helpers::{
        MemoryRootMode, PreparedSessionStart, apply_local_process_options, attach_live_role_models,
        build_process_backend, clear_policy_for_preferences, configured_generation_config,
        configured_primary_model, configured_primary_provider_with_preferences,
        configured_role_provider, open_tui_runtime_session, prepare_live_process_execution,
        resolve_workspace_writability_for_sandbox_switch, session_context_window_tokens,
    },
};
use crate::{
    cli_error::{CliError, unexpected, usage_error},
    coding::{CodingRuntimeError, CodingSubagentsConfig, SandboxMode},
    config::MerryConfig,
    provider_config::{RuntimePrimaryProviderConfig, RuntimeProviderBundle, SiwcStorePool},
    runtime_config::{
        apply_symlinked_skill_rules_to_backend_options,
        prepared_action_process_backend_options_with_overrides,
    },
    runtime_selection::{
        ResolvedConfigProviderSelection, automatic_compaction_with_preferences,
        context_window_tokens_with_preferences, effective_retry_policy_with_preferences,
        max_parallel_tool_calls_with_preferences, resolve_config_provider_selection_async,
        resolve_model_card_for_config_async, select_provider_alias, subagents_with_preferences,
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
    AgentModelSelection, AgentSettingsUpdate,
    coding::{AgentSubagentSettings, RuntimeModelRole},
    mcp::McpToolset,
    paths::HostPathPolicy,
    permissions::PermissionReviewRules,
    process::SessionGrantClearPolicy,
    providers::{GenerationConfig, ModelCatalogProvider, ModelProvider},
};
use std::{num::NonZeroUsize, sync::Arc};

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
        &model,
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
        &model,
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

    let configured_sandbox_mode = config.process().default_sandbox_mode();
    let workspace_permissions_store = WorkspacePermissionsStore::in_state_dir(config.state_dir());
    let workspace_permissions = workspace_permissions_store
        .load_for_workspace_async(workspace_root.clone())
        .await?;
    let host_path_policy =
        HostPathPolicy::new().extend_product_readonly([config.state_dir().to_path_buf()]);
    let (process_backend, local_process) = build_process_backend(
        config.process(),
        &workspace_root,
        workspace_writable,
        preferences,
        &workspace_permissions,
    )
    .await?;
    let mcp_tools = McpToolset::discover(config.mcp_servers())
        .await
        .map_err(unexpected)?;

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
    let context_window_tokens = context_window_tokens_with_preferences(
        Some(preferences),
        Some(&active_provider_alias),
        Some(model.as_str()),
    );
    let retry_policy = Some(effective_retry_policy_with_preferences(
        provider_cfg.retry_policy(),
        Some(preferences),
    ));

    open_tui_runtime_session(
        PreparedSessionStart {
            workspace_root,
            workspace_writable,
            state_dir: config.state_dir().to_path_buf(),
            denied_secret_paths: Vec::new(),
            skip_workspace_trust: config.skip_workspace_trust(),
            active_provider_alias,
            provider,
            model,
            generation,
            retry_policy,
            context_compaction,
            approval_review,
            context_window_tokens,
            catalog_context_window: catalog_hint,
            automatic_compaction,
            history_retention: merry::HistoryRetention::default(),
            max_parallel_tool_calls,
            skill_roots: Vec::new(),
            skill_catalog: None,
            global_instructions: None,
            host_path_policy,
            coding_subagents,
            permission_review_rules: PermissionReviewRules::default(),
            mcp_tools,
            process_backend,
            local_process,
            user_shell_process_config: config.process().clone(),
            workspace_permissions_store,
            workspace_permissions,
            flag_overrides: TuiFlagOverrides::default(),
            configured_sandbox_mode,
            effective_permission_mode,
            effective_auto_fallback,
            configured_permission_mode: config.permission_mode(),
            configured_auto_fallback: config.auto_fallback(),
            provider_source: TuiProviderSource::Configured {
                config: provider_cfg,
                primary: base_provider,
                catalog,
            },
            siwc_pool: SiwcStorePool::new(),
            model_cards,
            xdg_paths: None,
            memory_root: MemoryRootMode::Explicit(
                config.memory_dir().map(std::path::Path::to_path_buf),
            ),
        },
        session_store,
        selection,
        preferences,
    )
    .await
}

struct ResolvedLiveSelection {
    provider_alias: String,
    provider: Arc<dyn ModelProvider>,
    model: merry::providers::ModelName,
    retry_policy: merry::providers::ModelRetryPolicy,
    generation: GenerationConfig,
    catalog_hint: Option<merry::coding::CatalogContextWindowHint>,
    context_compaction: Option<crate::coding::RuntimeRoleProviderConfig>,
    approval_review: Option<crate::coding::RuntimeRoleProviderConfig>,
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
                resolve_model_card_for_config_async(
                    &self.model_cards,
                    self.xdg_paths.as_ref(),
                    cfg,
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
                AgentSettingsUpdate::default()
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

    async fn resolve_live_selection(
        &self,
        preferences: &TuiPreferences,
    ) -> Result<ResolvedLiveSelection, CliError> {
        match &self.provider_source {
            TuiProviderSource::CliConfig(merry_config) => {
                let ResolvedConfigProviderSelection {
                    provider_alias,
                    bundle:
                        RuntimeProviderBundle {
                            primary: RuntimePrimaryProviderConfig { provider, model },
                            context_compaction,
                            approval_review,
                            retry_policy,
                        },
                    generation,
                    catalog_context_window,
                    ..
                } = resolve_config_provider_selection_async(
                    merry_config.as_ref().clone(),
                    Some(preferences.clone()),
                    Some(Arc::clone(&self.model_cards)),
                    self.xdg_paths.clone(),
                    self.siwc_pool.clone(),
                    usage_error,
                )
                .await?;
                let retry_policy =
                    effective_retry_policy_with_preferences(retry_policy, Some(preferences));
                Ok(ResolvedLiveSelection {
                    provider_alias,
                    provider,
                    model,
                    retry_policy,
                    generation,
                    catalog_hint: catalog_context_window,
                    context_compaction,
                    approval_review,
                })
            }
            TuiProviderSource::Configured {
                config: provider_cfg,
                primary: base_provider,
                ..
            } => {
                let provider = configured_primary_provider_with_preferences(
                    provider_cfg,
                    base_provider,
                    preferences,
                )?;
                let model = configured_primary_model(provider_cfg, preferences)?;
                let retry_policy = effective_retry_policy_with_preferences(
                    provider_cfg.retry_policy(),
                    Some(preferences),
                );
                let resolved_card = self
                    .resolve_card_for(provider_cfg.alias(), model.as_str())
                    .await;
                let catalog_hint = resolved_card
                    .as_ref()
                    .and_then(|resolved| resolved.catalog_window_hint());
                let generation = configured_generation_config(
                    provider_cfg,
                    &model,
                    preferences,
                    resolved_card.as_ref(),
                );
                let context_compaction = configured_role_provider(
                    RuntimeModelRole::ContextCompaction,
                    provider_cfg,
                    &provider,
                    &model,
                    provider_cfg.context_compaction(),
                    preferences.context_compaction_model.as_ref(),
                )?;
                let approval_review = configured_role_provider(
                    RuntimeModelRole::ApprovalReview,
                    provider_cfg,
                    &provider,
                    &model,
                    provider_cfg.approval_review(),
                    preferences.approval_review_model.as_ref(),
                )?;
                Ok(ResolvedLiveSelection {
                    provider_alias: provider_cfg.alias().to_owned(),
                    provider,
                    model,
                    retry_policy,
                    generation,
                    catalog_hint,
                    context_compaction,
                    approval_review,
                })
            }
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
        let resolved = self.resolve_live_selection(preferences).await?;
        let merry_config = match &self.provider_source {
            TuiProviderSource::CliConfig(cfg) => Some(cfg.as_ref()),
            TuiProviderSource::Configured { .. } => None,
        };
        let mut update = self.build_base_settings_update(merry_config, preferences, &resolved)?;
        update = attach_live_role_models(
            update,
            resolved.retry_policy,
            resolved.context_compaction.as_ref(),
            resolved.approval_review.as_ref(),
        );

        let effective_sandbox = crate::tui::resolve_effective_sandbox(
            self.flag_overrides,
            preferences,
            self.configured_sandbox_mode,
        );
        let next_sandbox =
            ActiveSandboxSnapshot::from_effective(effective_sandbox, &preferences.permissions);
        let mut next_workspace_writable = self.workspace_writable;
        let mut notice = None;
        let mut updated_sandbox = None;
        let backend_arc;
        let prepared = match self.local_process.as_ref() {
            Some(controller) => {
                let (
                    live_process_backend,
                    active_sandbox,
                    needs_replace,
                    direct_base_options,
                    skill_sandbox_rules,
                ) = match controller {
                    LocalProcessController::CliConfig {
                        live_process_backend,
                        active_sandbox,
                        sandbox_config_dirty,
                        skill_sandbox_rules,
                    } => (
                        live_process_backend,
                        *active_sandbox,
                        *sandbox_config_dirty || next_sandbox != *active_sandbox,
                        None,
                        skill_sandbox_rules.as_slice(),
                    ),
                    LocalProcessController::Direct {
                        live_process_backend,
                        base_options,
                        active_sandbox,
                    } => (
                        live_process_backend,
                        *active_sandbox,
                        next_sandbox != *active_sandbox,
                        Some(base_options.as_ref()),
                        &[][..],
                    ),
                };
                if needs_replace {
                    let previous_sandbox = active_sandbox.sandbox_mode;
                    let (writable, transition_notice) =
                        resolve_workspace_writability_for_sandbox_switch(
                            previous_sandbox,
                            effective_sandbox,
                            self.workspace_writable,
                            self.skip_workspace_trust,
                            &self.workspace_root,
                            &self.state_dir,
                        )
                        .await?;
                    next_workspace_writable = writable;
                    notice = transition_notice;
                    let options = match direct_base_options {
                        Some(base) => apply_local_process_options(
                            base.clone(),
                            next_workspace_writable,
                            &preferences.permissions,
                            &self.workspace_permissions,
                        ),
                        None => {
                            let mut options = apply_symlinked_skill_rules_to_backend_options(
                                prepared_action_process_backend_options_with_overrides(
                                    merry_config,
                                    effective_sandbox,
                                    Some(&self.workspace_permissions),
                                    &preferences.permissions,
                                    &self.denied_secret_paths,
                                )
                                .await?,
                                skill_sandbox_rules,
                            );
                            if !next_workspace_writable {
                                options = options.read_only_workspace();
                            }
                            options
                        }
                    };
                    let clear_policy =
                        clear_policy_for_preferences(previous_sandbox, effective_sandbox, &options);
                    backend_arc = Arc::clone(live_process_backend);
                    let (prepared, exec_update) = prepare_live_process_execution(
                        &backend_arc,
                        &self.workspace_root,
                        effective_sandbox,
                        options,
                        clear_policy,
                    )?;
                    update = update
                        .with_process_execution(exec_update)
                        .with_workspace_writable(effective_runtime_workspace_writable(
                            effective_sandbox,
                            next_workspace_writable,
                        ));
                    updated_sandbox = Some(next_sandbox);
                    Some(prepared)
                } else {
                    None
                }
            }
            None => {
                let sandbox_changed = preferences.permissions.sandbox
                    != self.last_applied_preferences.permissions.sandbox;
                if sandbox_changed
                    && preferences.permissions.sandbox == Some(SandboxMode::Workspace)
                {
                    return Err(usage_error(
                        "workspace sandbox settings require TuiProcessConfig::Local; process execution is managed externally or disabled in this session",
                    ));
                }
                let network_changed = preferences.permissions.network
                    != self.last_applied_preferences.permissions.network;
                if network_changed && preferences.permissions.network.is_some() {
                    return Err(usage_error(
                        "local sandbox network settings require TuiProcessConfig::Local; process execution is managed externally or disabled in this session",
                    ));
                }
                None
            }
        };

        let effective_permission_mode = crate::tui::resolve_effective_permission_mode(
            self.flag_overrides,
            preferences,
            self.configured_permission_mode,
        );
        self.control
            .update_settings(update)
            .await
            .map_err(unexpected)?;
        // `update_settings` is the runtime apply point for the model, provider,
        // and permission review mode. Record those before the process-execution
        // commit so a commit failure cannot drift UI posture from the runtime.
        self.active_permission_mode = effective_permission_mode;
        self.record_applied_model_identity(
            resolved.provider.as_ref(),
            &resolved.provider_alias,
            preferences,
            &resolved.model,
            &resolved.generation,
            resolved.catalog_hint,
        );
        if let Some(prepared) = prepared {
            prepared.commit().map_err(CodingRuntimeError::from)?;
        }

        self.workspace_writable = next_workspace_writable;
        if let Some(next_sandbox) = updated_sandbox {
            match self.local_process.as_mut() {
                Some(LocalProcessController::CliConfig {
                    active_sandbox,
                    sandbox_config_dirty,
                    ..
                }) => {
                    *active_sandbox = next_sandbox;
                    *sandbox_config_dirty = false;
                }
                Some(LocalProcessController::Direct { active_sandbox, .. }) => {
                    *active_sandbox = next_sandbox;
                }
                None => {}
            }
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
        let Ok(alias) = select_provider_alias(
            config,
            Some(&self.last_applied_preferences),
            None,
            None,
            usage_error,
        ) else {
            return false;
        };
        config.provider_profile(&alias).ok().is_some_and(|profile| {
            profile.kind() == crate::config::ConfiguredProviderKind::ChatGptPlan
        })
    }

    fn build_base_settings_update(
        &self,
        merry_config: Option<&MerryConfig>,
        preferences: &TuiPreferences,
        primary: &ResolvedLiveSelection,
    ) -> Result<AgentSettingsUpdate, CliError> {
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
        let review_mode = effective_permission_mode.review_mode(effective_auto_fallback);

        let explicit_window = context_window_tokens_with_preferences(
            Some(preferences),
            Some(&primary.provider_alias),
            Some(primary.model.as_str()),
        );
        Ok(AgentSettingsUpdate::default()
            .with_primary_model(
                AgentModelSelection::new(
                    Arc::clone(&primary.provider),
                    primary.model.clone(),
                    primary.retry_policy,
                )
                .with_catalog_context_window(primary.catalog_hint),
            )
            .with_generation_config(primary.generation.clone())
            .with_subagents(AgentSubagentSettings::new(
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
        let mut update = AgentSettingsUpdate::default();
        let backend_arc;
        let prepared = match (&self.provider_source, self.local_process.as_ref()) {
            (
                TuiProviderSource::CliConfig(merry_config),
                Some(LocalProcessController::CliConfig {
                    live_process_backend,
                    active_sandbox,
                    skill_sandbox_rules,
                    ..
                }),
            ) => {
                let mut backend_options = apply_symlinked_skill_rules_to_backend_options(
                    prepared_action_process_backend_options_with_overrides(
                        Some(merry_config),
                        active_sandbox.sandbox_mode,
                        Some(workspace_permissions),
                        &self.last_applied_preferences.permissions,
                        &self.denied_secret_paths,
                    )
                    .await?,
                    skill_sandbox_rules,
                );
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
                update = update
                    .with_process_execution(exec_update)
                    .with_workspace_writable(effective_runtime_workspace_writable(
                        active_sandbox.sandbox_mode,
                        workspace_writable,
                    ));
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
                update = update
                    .with_process_execution(exec_update)
                    .with_workspace_writable(effective_runtime_workspace_writable(
                        active_sandbox.sandbox_mode,
                        workspace_writable,
                    ));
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
        let updated = self
            .apply_local_process_update(
                true,
                &self.workspace_permissions,
                SessionGrantClearPolicy::PreserveAll,
            )
            .await?;
        if !updated && !self.workspace_writable {
            self.control
                .update_settings(AgentSettingsUpdate::default().with_workspace_writable(true))
                .await
                .map_err(unexpected)?;
        }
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

pub(super) const fn effective_runtime_workspace_writable(
    sandbox_mode: SandboxMode,
    workspace_writable: bool,
) -> bool {
    !sandbox_mode.uses_action_sandbox() || workspace_writable
}
