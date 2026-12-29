//! Managed provider CRUD, SWR discovery dispatch, and ChatGPT setting patches
//! shared by the live TUI controller and the first-run Provider Setup modal.

#[cfg(feature = "chatgpt-siwc")]
use super::chatgpt_siwc;
use super::{
    ModelDiscoveryController, ProviderDispatchTarget,
    discovery::{
        load_form_seed_models, open_model_picker, provider_discovery_draft,
        start_form_model_discovery, start_model_discovery, start_provider_connection_test,
        start_saved_provider_connection_test,
    },
};
use crate::{
    cli_error::{CliError, unexpected},
    config::{ConfiguredProviderKind, ProviderAlias},
    provider_management::ProviderManagementService,
    tui::{
        controller::apply_preferences_and_sync_model,
        preferences::{TuiPreferences, TuiPreferencesStore, TuiSettingsDefaults},
        provider_overlay::{ProviderDraftMode, ProviderListItem, ProviderOverlayAction},
        runtime::TuiRuntimeSession,
        state::TuiState,
    },
};
use tokio::task::JoinSet;

pub(super) struct ManagedDispatchContext<'a> {
    pub(super) management: &'a mut ProviderManagementService,
    pub(super) discovery: &'a mut ModelDiscoveryController,
    #[cfg(feature = "chatgpt-siwc")]
    pub(super) siwc_flow: &'a mut chatgpt_siwc::ChatGptSiwcFlow,
    pub(super) state: &'a mut TuiState,
    pub(super) preferences_store: &'a TuiPreferencesStore,
    pub(super) background_tasks: &'a mut JoinSet<()>,
}

pub(in crate::tui) async fn open_provider_manager_overlay(
    state: &mut TuiState,
    management: &ProviderManagementService,
) -> Result<(), CliError> {
    let items = provider_list_items(management, state).await?;
    if items.is_empty() && !cfg!(feature = "chatgpt-siwc") {
        state.open_provider_manager_adding(items);
    } else {
        state.open_provider_manager(items);
    }
    Ok(())
}

pub(super) async fn dispatch_managed_provider_action(
    action: ProviderOverlayAction,
    target: ProviderDispatchTarget<'_>,
    ctx: ManagedDispatchContext<'_>,
) -> Result<Option<TuiPreferences>, CliError> {
    let ManagedDispatchContext {
        management,
        discovery,
        #[cfg(feature = "chatgpt-siwc")]
        siwc_flow,
        state,
        preferences_store,
        background_tasks,
    } = ctx;
    match action {
        ProviderOverlayAction::OpenProviderManager => {
            discovery.cancel();
            open_provider_manager_overlay(state, management).await?;
            Ok(None)
        }
        ProviderOverlayAction::OpenModelPicker {
            alias,
            target: picker_target,
        } => {
            let model_cards = match &target {
                ProviderDispatchTarget::Live(session) => Some(session.model_cards().as_ref()),
                ProviderDispatchTarget::Setup(_) => None,
            };
            open_model_picker(
                &alias,
                picker_target,
                management,
                discovery,
                model_cards,
                state,
                background_tasks,
            )
            .await?;
            Ok(None)
        }
        ProviderOverlayAction::DiscoverFormModels {
            original_alias,
            values,
        } => {
            discovery.cancel();
            let draft = match provider_discovery_draft(original_alias.as_deref(), &values) {
                Ok(draft) => draft,
                Err(error) => {
                    state.set_provider_overlay_error(error.to_string());
                    return Ok(None);
                }
            };
            let alias = draft.alias().as_str().to_owned();
            let is_anthropic = values.kind == ConfiguredProviderKind::Anthropic;
            let initial_models =
                load_form_seed_models(management, original_alias.as_deref(), &values).await?;
            if !state.open_provider_form_model_picker(
                alias.clone(),
                values.display_name.clone(),
                initial_models,
            ) {
                state.set_provider_overlay_error(
                    "provider form is no longer available for model discovery".to_owned(),
                );
                return Ok(None);
            }
            start_form_model_discovery(
                alias,
                is_anthropic,
                draft,
                management,
                discovery,
                background_tasks,
            );
            Ok(None)
        }
        ProviderOverlayAction::TestConnection {
            original_alias,
            values,
        } => {
            start_provider_connection_test(
                original_alias.as_deref(),
                &values,
                management,
                discovery,
                state,
                background_tasks,
            );
            Ok(None)
        }
        ProviderOverlayAction::TestSavedProvider(alias) => {
            start_saved_provider_connection_test(
                &alias,
                management,
                discovery,
                state,
                background_tasks,
            );
            Ok(None)
        }
        ProviderOverlayAction::UpdateChatGptSetting { alias, change } => {
            match target {
                ProviderDispatchTarget::Live(session) => {
                    let mut preferences = state.preferences().clone();
                    apply_chatgpt_setting_patch(
                        management,
                        state,
                        &mut preferences,
                        preferences_store,
                        Some(session),
                        &alias,
                        change,
                    )
                    .await?;
                }
                ProviderDispatchTarget::Setup(preferences) => {
                    apply_chatgpt_setting_patch(
                        management,
                        state,
                        preferences,
                        preferences_store,
                        None,
                        &alias,
                        change,
                    )
                    .await?;
                }
            }
            Ok(None)
        }
        #[cfg(feature = "chatgpt-siwc")]
        ProviderOverlayAction::StartChatGptLogin { alias, reauth } => {
            discovery.cancel();
            siwc_flow
                .start_login_into_state(management, state, alias, reauth)
                .await;
            Ok(None)
        }
        #[cfg(feature = "chatgpt-siwc")]
        ProviderOverlayAction::SubmitChatGptCallbackUrl(raw) => {
            siwc_flow.submit_callback_into_state(state, &raw);
            Ok(None)
        }
        #[cfg(feature = "chatgpt-siwc")]
        ProviderOverlayAction::CancelChatGptLogin => {
            siwc_flow.cancel_into_state(state).await;
            Ok(None)
        }
        #[cfg(feature = "chatgpt-siwc")]
        ProviderOverlayAction::SignOutChatGpt(alias) => {
            siwc_flow
                .sign_out_into_state(management, state, alias)
                .await;
            Ok(None)
        }
        ProviderOverlayAction::RefreshModels(alias) => {
            let alias_id = ProviderAlias::new(&alias).map_err(unexpected)?;
            let is_anthropic = management
                .config()
                .and_then(|config| config.provider_profile(alias_id.as_str()).ok())
                .is_some_and(|profile| profile.kind() == ConfiguredProviderKind::Anthropic);
            state.mark_model_picker_loading(&alias);
            start_model_discovery(
                alias_id,
                is_anthropic,
                management,
                discovery,
                background_tasks,
            );
            Ok(None)
        }
        ProviderOverlayAction::RefreshFormModels => {
            let Some((original_alias, values)) = state.provider_form_discovery_request() else {
                state.set_provider_overlay_error(
                    "provider form is no longer available for model discovery".to_owned(),
                );
                return Ok(None);
            };
            let draft = match provider_discovery_draft(original_alias.as_deref(), &values) {
                Ok(draft) => draft,
                Err(error) => {
                    state.set_provider_overlay_error(error.to_string());
                    return Ok(None);
                }
            };
            let alias = draft.alias().as_str().to_owned();
            let is_anthropic = values.kind == ConfiguredProviderKind::Anthropic;
            state.mark_model_picker_loading(&alias);
            start_form_model_discovery(
                alias,
                is_anthropic,
                draft,
                management,
                discovery,
                background_tasks,
            );
            Ok(None)
        }
        ProviderOverlayAction::DeleteProvider(alias) => {
            let alias = ProviderAlias::new(&alias).map_err(unexpected)?;
            if matches!(target, ProviderDispatchTarget::Live(_))
                && state.current_provider_alias() == Some(alias.as_str())
            {
                state.set_provider_overlay_error(
                    "switch provider before deleting the active one".to_owned(),
                );
                return Ok(None);
            }
            if let Err(error) = management.delete_provider(&alias).await {
                state.set_provider_overlay_error(error.to_string());
                return Ok(None);
            }
            let cleanup_error = match target {
                ProviderDispatchTarget::Live(session) => {
                    let mut preferences = state.preferences().clone();
                    preferences
                        .clear_provider_state(alias.as_str())
                        .map_err(unexpected)?;
                    let err = preferences_store.save(&preferences).await.err();
                    state.replace_preferences(preferences);
                    if let Some(config) = management.config().cloned() {
                        sync_config_into_session(session, state, config)?;
                    }
                    let items = provider_list_items(management, state).await?;
                    state.open_provider_manager(items);
                    err
                }
                ProviderDispatchTarget::Setup(preferences) => {
                    preferences
                        .clear_provider_state(alias.as_str())
                        .map_err(unexpected)?;
                    let err = preferences_store.save(preferences).await.err();
                    state.replace_preferences(preferences.clone());
                    open_provider_manager_overlay(state, management).await?;
                    err
                }
            };
            if let Some(error) = cleanup_error {
                state.set_provider_overlay_error(format!(
                    "Provider deleted, but its saved model preference could not be removed: {error}"
                ));
            }
            Ok(None)
        }
        ProviderOverlayAction::SaveProvider(values) => {
            let (alias, model, draft) = match values.to_draft(ProviderDraftMode::Create) {
                Ok(values) => values,
                Err(error) => {
                    state.set_provider_overlay_error(error.to_string());
                    return Ok(None);
                }
            };
            if let Err(error) = management.save_provider(draft).await {
                state.set_provider_overlay_error(error.to_string());
                return Ok(None);
            }
            match target {
                ProviderDispatchTarget::Setup(preferences) => {
                    preferences.provider = Some(alias.as_str().to_owned());
                    preferences
                        .set_model_for_provider(alias.as_str(), Some(model.as_str()))
                        .map_err(unexpected)?;
                    preferences
                        .set_reasoning_effort_for_model(alias.as_str(), model.as_str(), None)
                        .map_err(unexpected)?;
                    preferences_store
                        .save(preferences)
                        .await
                        .map_err(unexpected)?;
                    discovery.cancel();
                    Ok(Some(preferences.clone()))
                }
                ProviderDispatchTarget::Live(session) => {
                    let config = management
                        .config()
                        .cloned()
                        .ok_or_else(|| unexpected("saved provider config did not reload"))?;
                    sync_config_into_session(session, state, config)?;
                    let mut preferences = state.preferences().clone();
                    preferences.provider = Some(alias.as_str().to_owned());
                    preferences
                        .set_model_for_provider(alias.as_str(), Some(model.as_str()))
                        .map_err(unexpected)?;
                    // Provider form saves the provider-level default in `providers.toml`;
                    // clear any stale per-model override so this model inherits it.
                    preferences
                        .set_reasoning_effort_for_model(alias.as_str(), model.as_str(), None)
                        .map_err(unexpected)?;
                    if let Err(error) =
                        apply_preferences_and_sync_model(session, state, &preferences).await
                    {
                        state.set_provider_overlay_error(format!(
                            "provider saved; switch failed: {error:?}"
                        ));
                        return Ok(None);
                    }
                    preferences_store
                        .save(&preferences)
                        .await
                        .map_err(unexpected)?;
                    state.replace_preferences(preferences);
                    state.set_current_provider_is_managed_chatgpt(
                        session.is_active_provider_managed_chatgpt(),
                    );
                    let items = provider_list_items(management, state).await?;
                    state.open_provider_manager(items);
                    state.set_provider_form_notice(Some(
                        "✓ Provider saved and activated".to_owned(),
                    ));
                    Ok(None)
                }
            }
        }
        ProviderOverlayAction::UpdateProvider {
            original_alias,
            values,
        } => {
            let original_alias = ProviderAlias::new(&original_alias).map_err(unexpected)?;
            let (_, _, draft) = match values.to_draft(ProviderDraftMode::Update) {
                Ok(values) => values,
                Err(error) => {
                    state.set_provider_overlay_error(error.to_string());
                    return Ok(None);
                }
            };
            if let Err(error) = management.update_provider(&original_alias, draft).await {
                state.set_provider_overlay_error(error.to_string());
                return Ok(None);
            }
            match target {
                ProviderDispatchTarget::Setup(_) => {
                    open_provider_manager_overlay(state, management).await?;
                }
                ProviderDispatchTarget::Live(session) => {
                    let config = management
                        .config()
                        .cloned()
                        .ok_or_else(|| unexpected("updated provider config did not reload"))?;
                    let mut preferences = state.preferences().clone();
                    let tier_cleared = config
                        .provider_profile(original_alias.as_str())
                        .ok()
                        .is_some_and(|p| {
                            preferences.clear_unsupported_tier(
                                original_alias.as_str(),
                                p.kind(),
                                p.protocol(),
                            )
                        });
                    sync_config_into_session(session, state, config)?;
                    if let Err(error) =
                        apply_preferences_and_sync_model(session, state, &preferences).await
                    {
                        state.set_provider_overlay_error(format!(
                            "provider updated; runtime refresh failed: {error:?}"
                        ));
                        return Ok(None);
                    }
                    if tier_cleared {
                        preferences_store
                            .save(&preferences)
                            .await
                            .map_err(unexpected)?;
                        state.replace_preferences(preferences);
                    }
                    state.set_current_provider_is_managed_chatgpt(
                        session.is_active_provider_managed_chatgpt(),
                    );
                    let items = provider_list_items(management, state).await?;
                    state.open_provider_manager(items);
                    state.set_provider_form_notice(Some("✓ Provider updated".to_owned()));
                }
            }
            Ok(None)
        }
        ProviderOverlayAction::SelectProvider(alias) => {
            let alias = ProviderAlias::new(&alias).map_err(unexpected)?;
            match target {
                ProviderDispatchTarget::Setup(preferences) => {
                    preferences.provider = Some(alias.as_str().to_owned());
                    preferences_store
                        .save(preferences)
                        .await
                        .map_err(unexpected)?;
                    discovery.cancel();
                    Ok(Some(preferences.clone()))
                }
                ProviderDispatchTarget::Live(session) => {
                    let mut preferences = state.preferences().clone();
                    preferences.provider = Some(alias.as_str().to_owned());
                    if let Err(error) =
                        apply_preferences_and_sync_model(session, state, &preferences).await
                    {
                        if matches!(
                            state.overlay(),
                            Some(crate::tui::overlay::Overlay::ProviderManager(_))
                        ) {
                            state.set_provider_form_notice(Some(format!("✗ {error}")));
                        } else {
                            state.set_provider_overlay_error(format!("switch failed: {error}"));
                        }
                        return Ok(None);
                    }
                    preferences_store
                        .save(&preferences)
                        .await
                        .map_err(unexpected)?;
                    state.replace_preferences(preferences);
                    state.set_current_provider_is_managed_chatgpt(
                        session.is_active_provider_managed_chatgpt(),
                    );
                    discovery.cancel();
                    if !state.restore_settings_after_picker() {
                        state.close_overlay();
                    }
                    Ok(None)
                }
            }
        }
        ProviderOverlayAction::Consumed
        | ProviderOverlayAction::Back
        | ProviderOverlayAction::CopyApiKey
        | ProviderOverlayAction::SelectModel { .. }
        | ProviderOverlayAction::SelectReasoning { .. } => {
            unreachable!("target-agnostic provider action handled above")
        }
        #[cfg(feature = "chatgpt-siwc")]
        ProviderOverlayAction::CopyChatGptAuthorizeUrl(_) => {
            unreachable!("target-agnostic provider action handled above")
        }
    }
}

pub(super) async fn provider_list_items(
    provider_management: &ProviderManagementService,
    state: &TuiState,
) -> Result<Vec<ProviderListItem>, CliError> {
    let items: Vec<ProviderListItem> = provider_management
        .profiles()
        .map_err(unexpected)?
        .into_iter()
        .map(|profile| {
            let alias = profile.alias().as_str();
            let active_model = state.preferences().model_for_provider(alias).or_else(|| {
                profile
                    .default_model()
                    .map(merry::providers::ModelName::as_str)
            });
            let editable = provider_management.editable_provider(profile.alias()).ok();
            let is_managed = editable.is_some();
            let default_model = editable
                .as_ref()
                .and_then(|entry| entry.default_model.as_ref())
                .map(|model| model.as_str().to_owned())
                .or_else(|| profile.default_model().map(|m| m.as_str().to_owned()));
            let base_url = editable
                .as_ref()
                .map(|entry| entry.base_url.clone())
                .or_else(|| {
                    provider_management
                        .config()
                        .and_then(|config| config.provider_by_alias(alias).ok())
                        .and_then(|effective| match effective {
                            crate::config::EffectiveProviderConfig::OpenAiCompatible(cfg) => {
                                cfg.base_url
                            }
                            crate::config::EffectiveProviderConfig::Anthropic(cfg) => cfg.base_url,
                            crate::config::EffectiveProviderConfig::Gemini(cfg) => cfg.base_url,
                            crate::config::EffectiveProviderConfig::ChatGptPlan(cfg) => {
                                cfg.base_url
                            }
                        })
                });
            let reasoning_effort = editable
                .as_ref()
                .and_then(|entry| entry.reasoning_effort.as_ref())
                .or_else(|| profile.reasoning_effort())
                .map(|effort| effort.as_str().to_owned());
            let tier = editable
                .as_ref()
                .and_then(|entry| entry.tier)
                .or_else(|| profile.tier());
            let item = ProviderListItem::new(
                alias,
                profile.display_name(),
                profile.kind(),
                profile.protocol(),
                active_model,
            )
            .with_default_model(default_model)
            .with_details(base_url, reasoning_effort)
            .with_tier(tier)
            .with_managed(is_managed);
            #[cfg(not(feature = "chatgpt-siwc"))]
            let item = if item.kind() == ConfiguredProviderKind::ChatGptPlan {
                item.with_chatgpt_account(Some(
                    crate::tui::provider_overlay::ChatGptAccountSummary::feature_disabled(),
                ))
            } else {
                item
            };
            item
        })
        .collect();
    #[cfg(feature = "chatgpt-siwc")]
    let mut items = items;
    #[cfg(feature = "chatgpt-siwc")]
    chatgpt_siwc::enrich_chatgpt_provider_items(&mut items, provider_management).await;
    Ok(items)
}

pub(super) async fn apply_chatgpt_setting_patch(
    management: &mut ProviderManagementService,
    state: &mut TuiState,
    preferences: &mut TuiPreferences,
    preferences_store: &TuiPreferencesStore,
    session: Option<&mut TuiRuntimeSession>,
    alias: &str,
    change: crate::config::ChatGptPlanSettingPatch,
) -> Result<(), CliError> {
    use crate::config::{ChatGptPlanSettingPatch as Patch, ConfiguredProviderKind};
    use crate::tui::provider_overlay::ChatGptDetailField as Field;

    let alias_id = ProviderAlias::new(alias).map_err(unexpected)?;
    let (label, focus_field) = match &change {
        Patch::DefaultModel(_) => ("Default model", Field::Model),
        Patch::ReasoningEffort(_) => ("Thinking mode", Field::ReasoningEffort),
        Patch::ServiceTier(_) => ("Service tier", Field::ServiceTier),
    };
    if let Err(error) = management
        .patch_chatgpt_plan_setting(&alias_id, change.clone())
        .await
    {
        state.set_provider_form_notice(Some(format!("✗ {error}")));
        return Ok(());
    }
    match change {
        Patch::DefaultModel(m) => {
            preferences.set_model_for_provider(alias_id.as_str(), m.as_ref().map(|m| m.as_str()))
        }
        Patch::ReasoningEffort(_) => {
            // Patching the provider default in `providers.toml`: clear any
            // stale per-model override on the active model so it inherits the
            // newly saved provider default instead of elevating it.
            let active_model = preferences
                .model_for_provider(alias_id.as_str())
                .map(str::to_owned)
                .or_else(|| {
                    management
                        .config()
                        .and_then(|cfg| cfg.provider_profile(alias_id.as_str()).ok())
                        .and_then(|p| p.default_model().map(|m| m.as_str().to_owned()))
                });
            if let Some(model) = active_model {
                preferences.set_reasoning_effort_for_model(alias_id.as_str(), &model, None)
            } else {
                Ok(())
            }
        }
        Patch::ServiceTier(t) => preferences.set_tier_for_provider(
            alias_id.as_str(),
            ConfiguredProviderKind::ChatGptPlan,
            None,
            t.map(merry::providers::OpenAiServiceTier::as_str),
        ),
    }
    .map_err(unexpected)?;
    let apply_error = if let Some(session) = session {
        if let Some(config) = management.config().cloned() {
            sync_config_into_session(session, state, config)?;
        }
        // Mirror whatever the session recorded: on a post-update failure the
        // runtime may already be on the new model.
        let err = apply_preferences_and_sync_model(session, state, preferences)
            .await
            .err();
        if err.is_none() {
            state.replace_preferences(preferences.clone());
        }
        err
    } else {
        state.replace_preferences(preferences.clone());
        None
    };
    let save_error = if apply_error.is_none() {
        preferences_store.save(preferences).await.err()
    } else {
        None
    };
    let items = provider_list_items(management, state).await?;
    state.open_provider_manager(items);
    if let Some(m) = state.provider_manager_mut() {
        m.select_alias(alias_id.as_str());
        m.focus_chatgpt_detail_field(focus_field);
    }
    let notice = match (apply_error, save_error) {
        (Some(e), _) => format!("✗ {label} saved, but runtime update failed: {e:?}"),
        (None, Some(e)) => format!("✗ {label} updated, but saving preferences failed: {e}"),
        (None, None) => format!("✓ {label} updated"),
    };
    state.set_provider_form_notice(Some(notice));
    Ok(())
}

fn sync_config_into_session(
    session: &mut TuiRuntimeSession,
    state: &mut TuiState,
    config: crate::config::MerryConfig,
) -> Result<(), CliError> {
    session.replace_config(config.clone());
    state.replace_settings_defaults(
        TuiSettingsDefaults::from_config(Some(&config))
            .map_err(unexpected)?
            .with_explicit_cli_flags(session.flag_overrides()),
    );
    Ok(())
}
