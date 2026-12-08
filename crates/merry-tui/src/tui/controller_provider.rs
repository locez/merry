//! Provider overlay effects, SWR model discovery, and connection testing for the TUI controller.

#[cfg(feature = "chatgpt-siwc")]
pub(in crate::tui) mod chatgpt_siwc;
#[cfg(not(feature = "chatgpt-siwc"))]
pub(in crate::tui) mod chatgpt_siwc {
    use crate::{
        cli_error::CliError,
        provider_management::ProviderManagementService,
        tui::{
            preferences::{TuiPreferences, TuiPreferencesStore},
            runtime::TuiRuntimeSession,
            state::TuiState,
        },
    };

    pub(in crate::tui) struct ChatGptSiwcFlow;

    pub(in crate::tui) enum ChatGptSiwcFlowEvent {}

    impl ChatGptSiwcFlow {
        pub(in crate::tui) fn new() -> Self {
            Self
        }

        pub(in crate::tui) async fn next_event(&mut self) -> Option<ChatGptSiwcFlowEvent> {
            std::future::pending().await
        }

        pub(in crate::tui) async fn shutdown(&mut self) {}
    }

    pub(in crate::tui) async fn handle_live_siwc_event(
        event: ChatGptSiwcFlowEvent,
        _siwc_flow: &mut ChatGptSiwcFlow,
        _management: Option<&mut ProviderManagementService>,
        _session: &mut TuiRuntimeSession,
        _state: &mut TuiState,
        _preferences_store: &TuiPreferencesStore,
    ) -> Result<(), CliError> {
        match event {}
    }

    pub(in crate::tui) async fn handle_setup_siwc_event(
        event: ChatGptSiwcFlowEvent,
        _siwc_flow: &mut ChatGptSiwcFlow,
        _management: &mut ProviderManagementService,
        _state: &mut TuiState,
        _preferences_store: &TuiPreferencesStore,
        _preferences: &mut TuiPreferences,
    ) -> Result<Option<TuiPreferences>, CliError> {
        match event {}
    }
}
mod discovery;
mod host_managed;
mod pointer;
use discovery::{
    cancel_model_discovery, open_model_picker, start_form_model_discovery, start_model_discovery,
    start_provider_connection_test, start_saved_provider_connection_test,
};
pub(super) use discovery::{
    format_connection_test_result, load_form_seed_models, map_catalog_discovery_error,
    map_management_discovery_error, model_list_items, provider_discovery_draft, seed_model_items,
};
use host_managed::dispatch_host_managed_provider_effect;
pub(in crate::tui) use pointer::{
    provider_workbench_pointer_action, provider_workbench_pointer_effect,
};

use super::{
    controller::{ControllerEffect, ModelDiscoveryCompletion, ProviderController},
    preferences::{TuiPreferencesStore, TuiSettingsDefaults},
    provider_overlay::{
        ModelPickerTarget, ProviderDraftMode, ProviderListItem, ProviderOverlayAction,
    },
    runtime::TuiRuntimeSession,
    state::TuiState,
};
use crate::{
    cli_error::{CliError, unexpected},
    config::{ConfiguredProviderKind, ProviderAlias},
    provider_management::ProviderManagementService,
};
use tokio::{sync::mpsc, task::JoinSet};
use tokio_util::sync::CancellationToken;

pub(super) fn provider_overlay_effect(action: ProviderOverlayAction) -> ControllerEffect {
    match action {
        ProviderOverlayAction::Consumed | ProviderOverlayAction::Back => ControllerEffect::None,
        ProviderOverlayAction::OpenProviderManager => ControllerEffect::OpenProviderManager,
        ProviderOverlayAction::OpenModelPicker(alias) => ControllerEffect::OpenModelPicker(alias),
        ProviderOverlayAction::DiscoverFormModels {
            original_alias,
            values,
        } => ControllerEffect::DiscoverFormModels {
            original_alias,
            values,
        },
        ProviderOverlayAction::TestConnection {
            original_alias,
            values,
        } => ControllerEffect::TestProviderConnection {
            original_alias,
            values,
        },
        ProviderOverlayAction::TestSavedProvider(alias) => {
            ControllerEffect::TestSavedProvider(alias)
        }
        ProviderOverlayAction::UpdateChatGptReasoning {
            alias,
            reasoning_effort,
        } => ControllerEffect::UpdateChatGptReasoning {
            alias,
            reasoning_effort,
        },
        #[cfg(feature = "chatgpt-siwc")]
        ProviderOverlayAction::StartChatGptLogin { alias, reauth } => {
            ControllerEffect::StartChatGptLogin { alias, reauth }
        }
        #[cfg(feature = "chatgpt-siwc")]
        ProviderOverlayAction::SubmitChatGptCallbackUrl(url) => {
            ControllerEffect::SubmitChatGptCallbackUrl(url)
        }
        #[cfg(feature = "chatgpt-siwc")]
        ProviderOverlayAction::CancelChatGptLogin => ControllerEffect::CancelChatGptLogin,
        #[cfg(feature = "chatgpt-siwc")]
        ProviderOverlayAction::CopyChatGptAuthorizeUrl(url) => {
            ControllerEffect::CopyChatGptAuthorizeUrl(url)
        }
        #[cfg(feature = "chatgpt-siwc")]
        ProviderOverlayAction::SignOutChatGpt(alias) => ControllerEffect::SignOutChatGpt(alias),
        ProviderOverlayAction::CopyApiKey => ControllerEffect::CopyProviderApiKey,
        ProviderOverlayAction::SaveProvider(values) => ControllerEffect::SaveProvider(values),
        ProviderOverlayAction::UpdateProvider {
            original_alias,
            values,
        } => ControllerEffect::UpdateProvider {
            original_alias,
            values,
        },
        ProviderOverlayAction::RefreshModels(alias) => ControllerEffect::RefreshModels(alias),
        ProviderOverlayAction::RefreshFormModels => ControllerEffect::RefreshFormModels,
        ProviderOverlayAction::DeleteProvider(alias) => ControllerEffect::DeleteProvider(alias),
        ProviderOverlayAction::SelectProvider(alias) => ControllerEffect::SelectProvider { alias },
        ProviderOverlayAction::SelectModel {
            alias,
            model,
            target,
        } => match target {
            ModelPickerTarget::RoleBinding(target) => ControllerEffect::ApplyRoleModel {
                alias,
                model,
                target,
            },
            target => ControllerEffect::ApplyProviderModel {
                alias,
                model,
                target,
            },
        },
        ProviderOverlayAction::SelectReasoning {
            alias,
            model,
            reasoning_effort,
            target,
        } => ControllerEffect::ApplyProviderReasoning {
            alias,
            model,
            reasoning_effort,
            target,
        },
    }
}

pub(super) fn is_provider_effect(effect: &ControllerEffect) -> bool {
    match effect {
        ControllerEffect::OpenProviderManager
        | ControllerEffect::OpenModelPicker(_)
        | ControllerEffect::OpenTargetedModelPicker { .. }
        | ControllerEffect::DiscoverFormModels { .. }
        | ControllerEffect::TestProviderConnection { .. }
        | ControllerEffect::TestSavedProvider(_)
        | ControllerEffect::UpdateChatGptReasoning { .. }
        | ControllerEffect::RefreshModels(_)
        | ControllerEffect::RefreshFormModels
        | ControllerEffect::DeleteProvider(_)
        | ControllerEffect::SaveProvider(_)
        | ControllerEffect::UpdateProvider { .. }
        | ControllerEffect::SelectProvider { .. }
        | ControllerEffect::ApplyProviderModel { .. }
        | ControllerEffect::ApplyProviderReasoning { .. }
        | ControllerEffect::ApplyRoleModel { .. } => true,
        #[cfg(feature = "chatgpt-siwc")]
        ControllerEffect::StartChatGptLogin { .. }
        | ControllerEffect::SubmitChatGptCallbackUrl(_)
        | ControllerEffect::CancelChatGptLogin
        | ControllerEffect::SignOutChatGpt(_) => true,
        _ => false,
    }
}

struct DiscoveryChannels<'a> {
    discovery_tx: &'a mpsc::Sender<ModelDiscoveryCompletion>,
    discovery_generation: &'a mut u64,
    discovery_token: &'a mut Option<CancellationToken>,
}

struct ManagedProviders<'a> {
    management: &'a mut ProviderManagementService,
    discovery_tx: &'a mpsc::Sender<ModelDiscoveryCompletion>,
    discovery_generation: &'a mut u64,
    discovery_token: &'a mut Option<CancellationToken>,
}

pub(super) async fn dispatch_provider_effect(
    effect: ControllerEffect,
    session: &mut TuiRuntimeSession,
    state: &mut TuiState,
    preferences_store: &TuiPreferencesStore,
    providers: ProviderController<'_>,
    background_tasks: &mut JoinSet<()>,
) -> Result<bool, CliError> {
    let ProviderController {
        management,
        discovery_tx,
        discovery_generation,
        discovery_token,
        #[cfg(feature = "chatgpt-siwc")]
        siwc_flow,
    } = providers;
    let Some(management) = management else {
        let mut discovery = DiscoveryChannels {
            discovery_tx,
            discovery_generation,
            discovery_token,
        };
        return dispatch_host_managed_provider_effect(
            effect,
            session,
            state,
            preferences_store,
            &mut discovery,
            background_tasks,
        )
        .await;
    };
    let mut providers = ManagedProviders {
        management,
        discovery_tx,
        discovery_generation,
        discovery_token,
    };
    match effect {
        ControllerEffect::OpenProviderManager => {
            cancel_model_discovery(providers.discovery_token);
            let items = provider_list_items(providers.management, state).await?;
            if items.is_empty() && !cfg!(feature = "chatgpt-siwc") {
                state.open_provider_manager_adding(items);
            } else {
                state.open_provider_manager(items);
            }
            Ok(false)
        }
        ControllerEffect::OpenModelPicker(alias) => {
            open_model_picker(&alias, None, providers, state, background_tasks).await?;
            Ok(false)
        }
        ControllerEffect::OpenTargetedModelPicker { alias, target } => {
            open_model_picker(&alias, Some(target), providers, state, background_tasks).await?;
            Ok(false)
        }
        ControllerEffect::DiscoverFormModels {
            original_alias,
            values,
        } => {
            cancel_model_discovery(providers.discovery_token);
            let draft = match provider_discovery_draft(original_alias.as_deref(), &values) {
                Ok(draft) => draft,
                Err(error) => {
                    state.set_provider_overlay_error(error.to_string());
                    return Ok(false);
                }
            };
            let alias = draft.alias().as_str().to_owned();
            let is_anthropic = values.kind == ConfiguredProviderKind::Anthropic;
            let initial_models =
                load_form_seed_models(providers.management, original_alias.as_deref(), &values)
                    .await?;
            if !state.open_provider_form_model_picker(
                alias.clone(),
                values.display_name.clone(),
                initial_models,
            ) {
                state.set_provider_overlay_error(
                    "provider form is no longer available for model discovery".to_owned(),
                );
                return Ok(false);
            }
            start_form_model_discovery(
                alias,
                is_anthropic,
                draft,
                &mut providers,
                background_tasks,
            );
            Ok(false)
        }
        ControllerEffect::TestProviderConnection {
            original_alias,
            values,
        } => {
            start_provider_connection_test(
                original_alias.as_deref(),
                &values,
                &mut providers,
                state,
                background_tasks,
            );
            Ok(false)
        }
        ControllerEffect::TestSavedProvider(alias) => {
            start_saved_provider_connection_test(&alias, &mut providers, state, background_tasks);
            Ok(false)
        }
        ControllerEffect::UpdateChatGptReasoning {
            alias,
            reasoning_effort,
        } => {
            let alias = ProviderAlias::new(&alias).map_err(unexpected)?;
            let existing_default = providers
                .management
                .editable_provider(&alias)
                .ok()
                .and_then(|profile| profile.default_model);
            if let Err(error) = providers
                .management
                .update_chatgpt_plan_settings(
                    &alias,
                    existing_default.as_ref(),
                    reasoning_effort.as_ref(),
                )
                .await
            {
                state.set_provider_form_notice(Some(format!("✗ {error}")));
                return Ok(false);
            }
            let mut preferences = state.preferences().clone();
            preferences
                .set_reasoning_effort_for_provider(alias.as_str(), reasoning_effort)
                .map_err(unexpected)?;
            if let Some(config) = providers.management.config().cloned() {
                session.replace_config(config.clone());
                state.replace_settings_defaults(
                    TuiSettingsDefaults::from_config(Some(&config))
                        .map_err(unexpected)?
                        .with_explicit_cli_flags(session.flag_overrides()),
                );
            }
            let apply_error = session.apply_preferences(&preferences).await.err();
            let save_error = preferences_store.save(&preferences).await.err();
            if apply_error.is_none() {
                state.replace_preferences(preferences);
                state.set_model_label(session.model_label.clone());
                state.set_reasoning_effort_label(session.reasoning_effort_label.clone());
            }
            let items = provider_list_items(providers.management, state).await?;
            state.open_provider_manager(items);
            state.select_provider_manager_alias(alias.as_str());
            state.focus_chatgpt_detail_field(
                crate::tui::provider_overlay::ChatGptDetailField::ReasoningEffort,
            );
            let notice = match (apply_error, save_error) {
                (Some(error), _) => {
                    format!("✗ Thinking mode saved, but runtime update failed: {error:?}")
                }
                (None, Some(error)) => {
                    format!("✗ Thinking mode updated, but saving preferences failed: {error}")
                }
                (None, None) => "✓ Thinking mode updated".to_owned(),
            };
            state.set_provider_form_notice(Some(notice));
            Ok(false)
        }
        #[cfg(feature = "chatgpt-siwc")]
        ControllerEffect::StartChatGptLogin { alias, reauth } => {
            cancel_model_discovery(providers.discovery_token);
            match siwc_flow
                .start_login(providers.management, alias.clone(), reauth)
                .await
            {
                Ok(ssh_or_headless) => {
                    state.begin_chatgpt_login(alias, ssh_or_headless);
                }
                Err(error) => {
                    state.set_provider_form_notice(Some(format!(
                        "✗ Could not start ChatGPT sign-in: {error}"
                    )));
                }
            }
            Ok(false)
        }
        #[cfg(feature = "chatgpt-siwc")]
        ControllerEffect::SubmitChatGptCallbackUrl(raw) => {
            match siwc_flow.submit_manual_callback_url(&raw) {
                Ok(()) => {
                    state.mark_chatgpt_login_completing();
                }
                Err(error) => {
                    state.set_chatgpt_login_error(Some(error));
                }
            }
            Ok(false)
        }
        #[cfg(feature = "chatgpt-siwc")]
        ControllerEffect::CancelChatGptLogin => {
            siwc_flow.cancel_and_wait().await;
            state.finish_chatgpt_login();
            state.set_provider_form_notice(Some("ChatGPT sign-in cancelled".to_owned()));
            Ok(false)
        }
        #[cfg(feature = "chatgpt-siwc")]
        ControllerEffect::SignOutChatGpt(alias) => {
            if let Err(error) = siwc_flow.start_sign_out(providers.management, alias).await {
                state.set_provider_form_notice(Some(format!("✗ Could not sign out: {error}")));
            } else {
                state.set_provider_form_notice(Some("Signing out of ChatGPT…".to_owned()));
            }
            Ok(false)
        }
        ControllerEffect::RefreshModels(alias) => {
            let alias_id = ProviderAlias::new(&alias).map_err(unexpected)?;
            let is_anthropic = providers
                .management
                .config()
                .and_then(|config| config.provider_profile(alias_id.as_str()).ok())
                .is_some_and(|profile| profile.kind() == ConfiguredProviderKind::Anthropic);
            state.mark_model_picker_loading(&alias);
            start_model_discovery(alias_id, is_anthropic, &mut providers, background_tasks);
            Ok(false)
        }
        ControllerEffect::RefreshFormModels => {
            let Some((original_alias, values)) = state.provider_form_discovery_request() else {
                state.set_provider_overlay_error(
                    "provider form is no longer available for model discovery".to_owned(),
                );
                return Ok(false);
            };
            let draft = match provider_discovery_draft(original_alias.as_deref(), &values) {
                Ok(draft) => draft,
                Err(error) => {
                    state.set_provider_overlay_error(error.to_string());
                    return Ok(false);
                }
            };
            let alias = draft.alias().as_str().to_owned();
            let is_anthropic = values.kind == ConfiguredProviderKind::Anthropic;
            state.mark_model_picker_loading(&alias);
            start_form_model_discovery(
                alias,
                is_anthropic,
                draft,
                &mut providers,
                background_tasks,
            );
            Ok(false)
        }
        ControllerEffect::DeleteProvider(alias) => {
            let alias = ProviderAlias::new(&alias).map_err(unexpected)?;
            if state.current_provider_alias() == Some(alias.as_str()) {
                state.set_provider_overlay_error(
                    "switch provider before deleting the active one".to_owned(),
                );
                return Ok(false);
            }
            if let Err(error) = providers.management.delete_provider(&alias).await {
                state.set_provider_overlay_error(error.to_string());
                return Ok(false);
            }
            let mut preferences = state.preferences().clone();
            preferences
                .clear_provider_state(alias.as_str())
                .map_err(unexpected)?;
            let preference_cleanup_error = preferences_store.save(&preferences).await.err();
            state.replace_preferences(preferences);
            if let Some(config) = providers.management.config().cloned() {
                session.replace_config(config.clone());
                state.replace_settings_defaults(
                    TuiSettingsDefaults::from_config(Some(&config))
                        .map_err(unexpected)?
                        .with_explicit_cli_flags(session.flag_overrides()),
                );
            }
            let items = provider_list_items(providers.management, state).await?;
            state.open_provider_manager(items);
            if let Some(error) = preference_cleanup_error {
                state.set_provider_overlay_error(format!(
                    "Provider deleted, but its saved model preference could not be removed: {error}"
                ));
            }
            Ok(false)
        }
        ControllerEffect::SaveProvider(values) => {
            let (alias, model, draft) = match values.to_draft(ProviderDraftMode::Create) {
                Ok(values) => values,
                Err(error) => {
                    state.set_provider_overlay_error(error.to_string());
                    return Ok(false);
                }
            };
            let reasoning_effort = draft.reasoning_effort().cloned();
            if let Err(error) = providers.management.save_provider(draft).await {
                state.set_provider_overlay_error(error.to_string());
                return Ok(false);
            }
            let config = providers
                .management
                .config()
                .cloned()
                .ok_or_else(|| unexpected("saved provider config did not reload"))?;
            session.replace_config(config.clone());
            state.replace_settings_defaults(
                TuiSettingsDefaults::from_config(Some(&config))
                    .map_err(unexpected)?
                    .with_explicit_cli_flags(session.flag_overrides()),
            );
            let mut preferences = state.preferences().clone();
            preferences.provider = Some(alias.as_str().to_owned());
            preferences
                .set_model_for_provider(alias.as_str(), Some(model.as_str()))
                .map_err(unexpected)?;
            preferences
                .set_reasoning_effort_for_provider(alias.as_str(), reasoning_effort)
                .map_err(unexpected)?;
            if let Err(error) = session.apply_preferences(&preferences).await {
                state.set_provider_overlay_error(format!(
                    "provider saved; switch failed: {error:?}"
                ));
                return Ok(false);
            }
            preferences_store
                .save(&preferences)
                .await
                .map_err(unexpected)?;
            state.replace_preferences(preferences);
            state.set_model_label(session.model_label.clone());
            state.set_reasoning_effort_label(session.reasoning_effort_label.clone());
            state.set_current_provider_is_managed_chatgpt(
                session.is_active_provider_managed_chatgpt(),
            );
            let items = provider_list_items(providers.management, state).await?;
            state.open_provider_manager(items);
            state.set_provider_form_notice(Some("✓ Provider saved and activated".to_owned()));
            Ok(false)
        }
        ControllerEffect::UpdateProvider {
            original_alias,
            values,
        } => {
            let original_alias = ProviderAlias::new(&original_alias).map_err(unexpected)?;
            let (_, _, draft) = match values.to_draft(ProviderDraftMode::Update) {
                Ok(values) => values,
                Err(error) => {
                    state.set_provider_overlay_error(error.to_string());
                    return Ok(false);
                }
            };
            if let Err(error) = providers
                .management
                .update_provider(&original_alias, draft)
                .await
            {
                state.set_provider_overlay_error(error.to_string());
                return Ok(false);
            }
            let config = providers
                .management
                .config()
                .cloned()
                .ok_or_else(|| unexpected("updated provider config did not reload"))?;
            session.replace_config(config.clone());
            state.replace_settings_defaults(
                TuiSettingsDefaults::from_config(Some(&config))
                    .map_err(unexpected)?
                    .with_explicit_cli_flags(session.flag_overrides()),
            );
            let preferences = state.preferences().clone();
            if let Err(error) = session.apply_preferences(&preferences).await {
                state.set_provider_overlay_error(format!(
                    "provider updated; runtime refresh failed: {error:?}"
                ));
                return Ok(false);
            }
            state.set_model_label(session.model_label.clone());
            state.set_reasoning_effort_label(session.reasoning_effort_label.clone());
            state.set_current_provider_is_managed_chatgpt(
                session.is_active_provider_managed_chatgpt(),
            );
            let items = provider_list_items(providers.management, state).await?;
            state.open_provider_manager(items);
            state.set_provider_form_notice(Some("✓ Provider updated".to_owned()));
            Ok(false)
        }
        ControllerEffect::SelectProvider { alias } => {
            let alias = ProviderAlias::new(&alias).map_err(unexpected)?;
            let mut preferences = state.preferences().clone();
            preferences.provider = Some(alias.as_str().to_owned());
            if let Err(error) = session.apply_preferences(&preferences).await {
                if matches!(
                    state.overlay(),
                    Some(crate::tui::overlay::Overlay::ProviderManager(_))
                ) {
                    state.set_provider_form_notice(Some(format!("✗ {error}")));
                } else {
                    state.set_provider_overlay_error(format!("switch failed: {error}"));
                }
                return Ok(false);
            }
            preferences_store
                .save(&preferences)
                .await
                .map_err(unexpected)?;
            state.replace_preferences(preferences);
            state.set_model_label(session.model_label.clone());
            state.set_reasoning_effort_label(session.reasoning_effort_label.clone());
            state.set_current_provider_is_managed_chatgpt(
                session.is_active_provider_managed_chatgpt(),
            );
            cancel_model_discovery(providers.discovery_token);
            if !state.restore_settings_after_picker() {
                state.close_overlay();
            }
            Ok(false)
        }
        ControllerEffect::ApplyProviderModel {
            alias,
            model,
            target,
        } => match target {
            ModelPickerTarget::ActiveProvider
            | ModelPickerTarget::QuickSwitch
            | ModelPickerTarget::SettingsActiveModel => {
                apply_active_provider_model_effect(
                    &alias,
                    &model,
                    target,
                    Some(providers.management),
                    providers.discovery_token,
                    session,
                    state,
                    preferences_store,
                )
                .await
            }
            ModelPickerTarget::ProviderForm => {
                cancel_model_discovery(providers.discovery_token);
                if !state.select_provider_form_model(&model) {
                    state.set_provider_overlay_error(
                        "provider form is no longer available for the selected model".to_owned(),
                    );
                }
                Ok(false)
            }
            ModelPickerTarget::RoleBinding(role_target) => {
                apply_role_model_effect(
                    role_target,
                    &alias,
                    &model,
                    providers.discovery_token,
                    session,
                    state,
                    preferences_store,
                )
                .await
            }
            ModelPickerTarget::QuickReasoning | ModelPickerTarget::SettingsReasoning(_) => {
                Ok(false)
            }
        },
        ControllerEffect::ApplyProviderReasoning {
            alias,
            reasoning_effort,
            target,
            ..
        } => match target {
            ModelPickerTarget::QuickReasoning => {
                let mut preferences = state.preferences().clone();
                preferences
                    .set_reasoning_effort_for_provider(&alias, reasoning_effort)
                    .map_err(unexpected)?;
                if let Err(error) = session.apply_preferences(&preferences).await {
                    state.set_provider_overlay_error(format!("reasoning switch failed: {error:?}"));
                    return Ok(false);
                }
                preferences_store
                    .save(&preferences)
                    .await
                    .map_err(unexpected)?;
                state.replace_preferences(preferences);
                state.set_model_label(session.model_label.clone());
                state.set_reasoning_effort_label(session.reasoning_effort_label.clone());
                state.close_overlay();
                Ok(false)
            }
            ModelPickerTarget::SettingsReasoning(reasoning_target) => {
                apply_settings_reasoning_effect(
                    reasoning_target,
                    &alias,
                    reasoning_effort,
                    session,
                    state,
                    preferences_store,
                )
                .await
            }
            _ => {
                state.back_overlay();
                Ok(false)
            }
        },
        ControllerEffect::ApplyRoleModel {
            alias,
            model,
            target,
        } => {
            apply_role_model_effect(
                target,
                &alias,
                &model,
                providers.discovery_token,
                session,
                state,
                preferences_store,
            )
            .await
        }
        _ => unreachable!("non-provider effect passed to provider dispatcher"),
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
            let service_tier = editable
                .as_ref()
                .and_then(|entry| entry.service_tier)
                .or_else(|| profile.service_tier());
            let item = ProviderListItem::new(
                alias,
                profile.display_name(),
                profile.kind(),
                profile.protocol(),
                active_model,
            )
            .with_default_model(default_model)
            .with_details(base_url, reasoning_effort)
            .with_service_tier(service_tier)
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

async fn apply_settings_reasoning_effect(
    reasoning_target: crate::tui::provider_selection::ReasoningBindingTarget,
    alias: &str,
    reasoning_effort: Option<merry::providers::ReasoningEffort>,
    session: &mut TuiRuntimeSession,
    state: &mut TuiState,
    preferences_store: &TuiPreferencesStore,
) -> Result<bool, CliError> {
    use crate::tui::provider_selection::ReasoningBindingTarget;
    let applies_live = matches!(
        reasoning_target,
        ReasoningBindingTarget::ActiveProvider
            | ReasoningBindingTarget::Compaction
            | ReasoningBindingTarget::ApprovalReview
    );
    let _ = state.restore_settings_after_picker();
    let previous = state.preferences().clone();
    state.apply_reasoning_binding(&reasoning_target, alias, reasoning_effort);
    if applies_live {
        let updated = state.preferences().clone();
        if let Err(error) = session.apply_preferences(&updated).await {
            state.replace_preferences(previous);
            state.set_settings_notice(Some(format!("apply failed: {error:?}")));
            return Ok(false);
        }
        state.set_model_label(session.model_label.clone());
        state.set_reasoning_effort_label(session.reasoning_effort_label.clone());
    }
    preferences_store
        .save(state.preferences())
        .await
        .map_err(unexpected)?;
    Ok(false)
}

#[allow(clippy::too_many_arguments)]
async fn apply_active_provider_model_effect(
    alias_str: &str,
    model: &str,
    target: ModelPickerTarget,
    management: Option<&ProviderManagementService>,
    discovery_token: &mut Option<CancellationToken>,
    session: &mut TuiRuntimeSession,
    state: &mut TuiState,
    preferences_store: &TuiPreferencesStore,
) -> Result<bool, CliError> {
    let quick_switch = matches!(target, ModelPickerTarget::QuickSwitch);
    let from_settings = matches!(target, ModelPickerTarget::SettingsActiveModel);
    let alias = ProviderAlias::new(alias_str).map_err(unexpected)?;
    let mut preferences = state.preferences().clone();
    preferences.provider = Some(alias.as_str().to_owned());
    preferences
        .set_model_for_provider(alias.as_str(), Some(model))
        .map_err(unexpected)?;
    if let Err(error) = session.apply_preferences(&preferences).await {
        state.set_provider_overlay_error(format!("switch failed: {error:?}"));
        return Ok(false);
    }
    preferences_store
        .save(&preferences)
        .await
        .map_err(unexpected)?;
    state.replace_preferences(preferences);
    state.set_model_label(session.model_label.clone());
    state.set_reasoning_effort_label(session.reasoning_effort_label.clone());
    state.set_current_provider_is_managed_chatgpt(session.is_active_provider_managed_chatgpt());
    cancel_model_discovery(discovery_token);
    if quick_switch {
        state.close_overlay();
    } else if from_settings && state.restore_settings_after_picker() {
        state.set_settings_notice(Some("Applied".to_owned()));
    } else if let Some(management) = management {
        let items = provider_list_items(management, state).await?;
        state.open_provider_manager(items);
    } else {
        state.close_overlay();
    }
    Ok(false)
}

async fn apply_role_model_effect(
    target: crate::tui::provider_selection::ModelBindingTarget,
    alias: &str,
    model: &str,
    discovery_token: &mut Option<CancellationToken>,
    session: &mut TuiRuntimeSession,
    state: &mut TuiState,
    preferences_store: &TuiPreferencesStore,
) -> Result<bool, CliError> {
    use crate::tui::provider_selection::ModelBindingTarget;
    cancel_model_discovery(discovery_token);
    let _ = state.restore_settings_after_picker();
    let previous = state.preferences().clone();
    state.apply_role_model_binding(&target, alias, model, None);
    if matches!(
        target,
        ModelBindingTarget::ContextCompaction | ModelBindingTarget::ApprovalReview
    ) {
        let updated = state.preferences().clone();
        if let Err(error) = session.apply_preferences(&updated).await {
            state.replace_preferences(previous);
            state.set_settings_notice(Some(format!("apply failed: {error:?}")));
            return Ok(false);
        }
    }
    preferences_store
        .save(state.preferences())
        .await
        .map_err(unexpected)?;
    Ok(false)
}

#[cfg(test)]
#[path = "controller_provider/tests.rs"]
mod tests;
