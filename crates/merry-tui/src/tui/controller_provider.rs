//! Provider overlay effects and model discovery for the TUI controller.

mod host_managed;
use host_managed::dispatch_host_managed_provider_effect;

use super::{
    controller::{ControllerEffect, ModelDiscoveryCompletion, ProviderController},
    preferences::{TuiPreferencesStore, TuiSettingsDefaults},
    provider_overlay::{
        ModelDiscoveryFailure, ModelListItem, ModelPickerTarget, ProviderDraftMode,
        ProviderFormSeed, ProviderFormValues, ProviderListItem, ProviderOverlayAction,
    },
    runtime::TuiRuntimeSession,
    state::TuiState,
};
use crate::{
    cli_error::{CliError, unexpected},
    config::{ConfiguredProviderKind, ProviderAlias, derive_provider_alias},
    provider_management::{
        ProviderDiscoveryDraft, ProviderManagementError, ProviderManagementService,
    },
};
use std::collections::BTreeSet;
use tokio::{sync::mpsc, task::JoinSet};
use tokio_util::sync::CancellationToken;

pub(super) fn provider_overlay_effect(action: ProviderOverlayAction) -> ControllerEffect {
    match action {
        ProviderOverlayAction::Consumed | ProviderOverlayAction::Back => ControllerEffect::None,
        ProviderOverlayAction::OpenProviderManager => ControllerEffect::OpenProviderManager,
        ProviderOverlayAction::OpenProviderForm => ControllerEffect::OpenProviderForm,
        ProviderOverlayAction::OpenProviderEditor(alias) => {
            ControllerEffect::OpenProviderEditor(alias)
        }
        ProviderOverlayAction::OpenModelPicker(alias) => ControllerEffect::OpenModelPicker(alias),
        ProviderOverlayAction::BackToProviderForm => ControllerEffect::BackToProviderForm,
        ProviderOverlayAction::DiscoverFormModels {
            original_alias,
            values,
        } => ControllerEffect::DiscoverFormModels {
            original_alias,
            values,
        },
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
            ModelPickerTarget::RoleBinding(
                target @ (crate::tui::provider_selection::ModelBindingTarget::ContextCompaction
                | crate::tui::provider_selection::ModelBindingTarget::ApprovalReview),
            ) => ControllerEffect::ApplyRoleModel {
                alias,
                model,
                target,
            },
            target => ControllerEffect::OpenReasoningPicker {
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
        } => ControllerEffect::ApplyProviderModel {
            alias,
            model,
            reasoning_effort,
            target,
        },
    }
}

pub(super) fn is_provider_effect(effect: &ControllerEffect) -> bool {
    matches!(
        effect,
        ControllerEffect::OpenProviderManager
            | ControllerEffect::OpenProviderForm
            | ControllerEffect::OpenProviderEditor(_)
            | ControllerEffect::OpenModelPicker(_)
            | ControllerEffect::OpenTargetedModelPicker { .. }
            | ControllerEffect::BackToProviderForm
            | ControllerEffect::DiscoverFormModels { .. }
            | ControllerEffect::RefreshModels(_)
            | ControllerEffect::RefreshFormModels
            | ControllerEffect::DeleteProvider(_)
            | ControllerEffect::SaveProvider(_)
            | ControllerEffect::UpdateProvider { .. }
            | ControllerEffect::SelectProvider { .. }
            | ControllerEffect::OpenReasoningPicker { .. }
            | ControllerEffect::ApplyProviderModel { .. }
            | ControllerEffect::ApplyRoleModel { .. }
    )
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
            let items = provider_list_items(providers.management, state)?;
            state.open_provider_manager(items);
            Ok(false)
        }
        ControllerEffect::OpenProviderForm => {
            cancel_model_discovery(providers.discovery_token);
            let used = providers
                .management
                .profiles()
                .map_err(unexpected)?
                .into_iter()
                .map(|profile| profile.alias().as_str().to_owned())
                .collect::<BTreeSet<_>>();
            let alias = derive_provider_alias("Provider", &used)
                .map_err(unexpected)?
                .as_str()
                .to_owned();
            state.open_provider_form(alias, used);
            Ok(false)
        }
        ControllerEffect::OpenProviderEditor(alias) => {
            cancel_model_discovery(providers.discovery_token);
            let alias = ProviderAlias::new(&alias).map_err(unexpected)?;
            let editable = match providers.management.editable_provider(&alias) {
                Ok(editable) => editable,
                Err(error) => {
                    state.set_provider_overlay_error(error.to_string());
                    return Ok(false);
                }
            };
            let used = providers
                .management
                .profiles()
                .map_err(unexpected)?
                .into_iter()
                .map(|profile| profile.alias().as_str().to_owned())
                .collect::<BTreeSet<_>>();
            state.open_provider_editor(
                ProviderFormSeed {
                    original_alias: editable.alias.as_str().to_owned(),
                    display_name: editable.display_name,
                    alias: editable.alias.as_str().to_owned(),
                    kind: editable.kind,
                    protocol: editable.protocol,
                    base_url: editable.base_url,
                    model: editable.default_model.as_str().to_owned(),
                    reasoning_effort: editable.reasoning_effort,
                    service_tier: editable.service_tier,
                },
                used,
            );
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
        ControllerEffect::BackToProviderForm => {
            cancel_model_discovery(providers.discovery_token);
            state.back_overlay();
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
                    TuiSettingsDefaults::from_config(Some(&config)).map_err(unexpected)?,
                );
            }
            let items = provider_list_items(providers.management, state)?;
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
                TuiSettingsDefaults::from_config(Some(&config)).map_err(unexpected)?,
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
            let items = provider_list_items(providers.management, state)?;
            state.open_provider_manager(items);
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
                TuiSettingsDefaults::from_config(Some(&config)).map_err(unexpected)?,
            );
            // Provider configuration and the TUI's per-provider selection are
            // separate stores. Editing a URL, key, or provider default must
            // not replace the model/thinking pair selected for this provider.
            // Model changes go through the model picker, which atomically
            // updates the selection preferences.
            let preferences = state.preferences().clone();
            if let Err(error) = session.apply_preferences(&preferences).await {
                state.set_provider_overlay_error(format!(
                    "provider updated; runtime refresh failed: {error:?}"
                ));
                return Ok(false);
            }
            state.set_model_label(session.model_label.clone());
            state.set_reasoning_effort_label(session.reasoning_effort_label.clone());
            let items = provider_list_items(providers.management, state)?;
            state.open_provider_manager(items);
            Ok(false)
        }
        ControllerEffect::SelectProvider { alias } => {
            let alias = ProviderAlias::new(&alias).map_err(unexpected)?;
            let mut preferences = state.preferences().clone();
            preferences.provider = Some(alias.as_str().to_owned());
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
            cancel_model_discovery(providers.discovery_token);
            let items = provider_list_items(providers.management, state)?;
            state.open_provider_manager(items);
            Ok(false)
        }
        ControllerEffect::OpenReasoningPicker {
            alias,
            model,
            target,
        } => {
            if !state.open_reasoning_picker(alias, model, target) {
                state.set_provider_overlay_error(
                    "model selection is no longer available for reasoning mode selection"
                        .to_owned(),
                );
            }
            Ok(false)
        }
        ControllerEffect::ApplyProviderModel {
            alias,
            model,
            reasoning_effort,
            target,
        } => match target {
            ModelPickerTarget::ActiveProvider
            | ModelPickerTarget::QuickSwitch
            | ModelPickerTarget::SettingsActiveModel => {
                apply_active_provider_model_effect(
                    ActiveModelSelection {
                        alias: &alias,
                        model: &model,
                        reasoning_effort,
                        target,
                    },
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
                if !state
                    .select_provider_form_model_with_reasoning(&model, reasoning_effort.as_str())
                {
                    state.set_provider_overlay_error(
                        "provider form is no longer available for the selected model".to_owned(),
                    );
                }
                Ok(false)
            }
            ModelPickerTarget::RoleBinding(role_target) => {
                apply_role_binding_with_reasoning_effect(
                    &role_target,
                    &alias,
                    &model,
                    reasoning_effort,
                    providers.discovery_token,
                    state,
                    preferences_store,
                )
                .await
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

fn provider_list_items(
    provider_management: &ProviderManagementService,
    state: &TuiState,
) -> Result<Vec<ProviderListItem>, CliError> {
    provider_management
        .profiles()
        .map_err(unexpected)?
        .into_iter()
        .map(|profile| {
            let alias = profile.alias().as_str();
            let model = state.preferences().model_for_provider(alias).or_else(|| {
                profile
                    .default_model()
                    .map(merry::providers::ModelName::as_str)
            });
            let editable = provider_management.editable_provider(profile.alias()).ok();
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
            Ok(ProviderListItem::new(
                alias,
                profile.display_name(),
                profile.kind(),
                profile.protocol(),
                model,
            )
            .with_details(base_url, reasoning_effort)
            .with_service_tier(service_tier))
        })
        .collect()
}

async fn apply_settings_reasoning_effect(
    reasoning_target: crate::tui::provider_selection::ReasoningBindingTarget,
    alias: &str,
    reasoning_effort: merry::providers::ReasoningEffort,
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
    let _ = state.restore_settings_after_reasoning_picker();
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

struct ActiveModelSelection<'a> {
    alias: &'a str,
    model: &'a str,
    reasoning_effort: merry::providers::ReasoningEffort,
    target: ModelPickerTarget,
}

async fn apply_active_provider_model_effect(
    selection: ActiveModelSelection<'_>,
    management: Option<&ProviderManagementService>,
    discovery_token: &mut Option<CancellationToken>,
    session: &mut TuiRuntimeSession,
    state: &mut TuiState,
    preferences_store: &TuiPreferencesStore,
) -> Result<bool, CliError> {
    let quick_switch = matches!(selection.target, ModelPickerTarget::QuickSwitch);
    let from_settings = matches!(selection.target, ModelPickerTarget::SettingsActiveModel);
    let alias = ProviderAlias::new(selection.alias).map_err(unexpected)?;
    let mut preferences = state.preferences().clone();
    preferences.provider = Some(alias.as_str().to_owned());
    preferences
        .set_model_and_reasoning_for_provider(
            alias.as_str(),
            selection.model,
            selection.reasoning_effort,
        )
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
    cancel_model_discovery(discovery_token);
    if quick_switch {
        state.close_overlay();
    } else if from_settings && state.restore_settings_after_role_picker() {
        state.set_settings_notice(Some("Applied".to_owned()));
    } else if !state.restore_settings_after_reasoning_picker() {
        if let Some(management) = management {
            let items = provider_list_items(management, state)?;
            state.open_provider_manager(items);
        } else {
            state.close_overlay();
        }
    }
    Ok(false)
}

async fn apply_role_binding_with_reasoning_effect(
    role_target: &crate::tui::provider_selection::ModelBindingTarget,
    alias: &str,
    model: &str,
    reasoning_effort: merry::providers::ReasoningEffort,
    discovery_token: &mut Option<CancellationToken>,
    state: &mut TuiState,
    preferences_store: &TuiPreferencesStore,
) -> Result<bool, CliError> {
    cancel_model_discovery(discovery_token);
    let _ = state.restore_settings_after_role_picker();
    state.apply_role_model_binding(role_target, alias, model, Some(reasoning_effort));
    preferences_store
        .save(state.preferences())
        .await
        .map_err(unexpected)?;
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
    let _ = state.restore_settings_after_role_picker();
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

async fn open_model_picker(
    alias: &str,
    settings_target: Option<ModelPickerTarget>,
    mut providers: ManagedProviders<'_>,
    state: &mut TuiState,
    background_tasks: &mut JoinSet<()>,
) -> Result<(), CliError> {
    let alias = ProviderAlias::new(alias).map_err(unexpected)?;
    let profile = providers
        .management
        .config()
        .ok_or_else(|| unexpected("no provider config is loaded"))?
        .provider_profile(alias.as_str())
        .map_err(unexpected)?;
    let cached = providers
        .management
        .load_model_cache(&alias)
        .await
        .map_err(unexpected)?
        .map(model_list_items)
        .unwrap_or_default();
    let initial_models = seed_model_items(
        cached,
        &[
            state.preferences().model_for_provider(alias.as_str()),
            profile.default_model().map(|model| model.as_str()),
        ],
    );
    let is_anthropic = profile.kind() == ConfiguredProviderKind::Anthropic;
    if let Some(target) = settings_target {
        state.open_targeted_model_picker(
            alias.as_str().to_owned(),
            profile.display_name().to_owned(),
            initial_models,
            target,
        );
    } else {
        state.open_model_picker(
            alias.as_str().to_owned(),
            profile.display_name().to_owned(),
            initial_models,
        );
    }
    start_model_discovery(alias, is_anthropic, &mut providers, background_tasks);
    Ok(())
}

fn start_model_discovery(
    alias: ProviderAlias,
    is_anthropic: bool,
    providers: &mut ManagedProviders<'_>,
    background_tasks: &mut JoinSet<()>,
) {
    cancel_model_discovery(providers.discovery_token);
    *providers.discovery_generation = providers.discovery_generation.wrapping_add(1);
    let generation = *providers.discovery_generation;
    let token = CancellationToken::new();
    *providers.discovery_token = Some(token.clone());
    let provider_management = providers.management.clone();
    let model_discovery_tx = providers.discovery_tx.clone();
    background_tasks.spawn(async move {
        let alias_text = alias.as_str().to_owned();
        let result = provider_management
            .discover_and_cache(&alias, token)
            .await
            .map(model_list_items)
            .map_err(|error| map_management_discovery_error(error, is_anthropic));
        let _ = model_discovery_tx
            .send(ModelDiscoveryCompletion {
                generation,
                alias: alias_text,
                result,
            })
            .await;
    });
}

pub(super) fn provider_discovery_draft(
    original_alias: Option<&str>,
    values: &ProviderFormValues,
) -> Result<ProviderDiscoveryDraft, ProviderManagementError> {
    let alias = ProviderAlias::new(values.alias.trim())?;
    let original_alias = original_alias.map(ProviderAlias::new).transpose()?;
    let api_key = (!values.api_key.trim().is_empty()).then(|| values.api_key.trim());
    ProviderDiscoveryDraft::new(
        alias,
        original_alias,
        values.kind,
        values.protocol,
        values.base_url.trim(),
        api_key,
    )
}

fn start_form_model_discovery(
    alias: String,
    is_anthropic: bool,
    draft: ProviderDiscoveryDraft,
    providers: &mut ManagedProviders<'_>,
    background_tasks: &mut JoinSet<()>,
) {
    cancel_model_discovery(providers.discovery_token);
    *providers.discovery_generation = providers.discovery_generation.wrapping_add(1);
    let generation = *providers.discovery_generation;
    let token = CancellationToken::new();
    *providers.discovery_token = Some(token.clone());
    let provider_management = providers.management.clone();
    let model_discovery_tx = providers.discovery_tx.clone();
    background_tasks.spawn(async move {
        let result = provider_management
            .discover_from_draft(draft, token)
            .await
            .map(model_list_items)
            .map_err(|error| map_management_discovery_error(error, is_anthropic));
        let _ = model_discovery_tx
            .send(ModelDiscoveryCompletion {
                generation,
                alias,
                result,
            })
            .await;
    });
}

pub(super) async fn load_form_seed_models(
    provider_management: &ProviderManagementService,
    original_alias: Option<&str>,
    values: &ProviderFormValues,
) -> Result<Vec<ModelListItem>, CliError> {
    let cached = match original_alias.and_then(|alias| ProviderAlias::new(alias).ok()) {
        Some(alias)
            if provider_management
                .editable_provider(&alias)
                .ok()
                .is_some_and(|saved| {
                    saved.kind == values.kind
                        && saved.base_url.trim().trim_end_matches('/')
                            == values.base_url.trim().trim_end_matches('/')
                }) =>
        {
            provider_management
                .load_model_cache(&alias)
                .await
                .map_err(unexpected)?
                .map(model_list_items)
                .unwrap_or_default()
        }
        _ => Vec::new(),
    };
    let form_model = values.model.trim();
    let valid_form_model = (!form_model.is_empty()
        && merry::providers::ModelName::new(form_model).is_ok())
    .then_some(form_model);
    Ok(seed_model_items(cached, &[valid_form_model]))
}

pub(super) fn seed_model_items(
    mut items: Vec<ModelListItem>,
    candidates: &[Option<&str>],
) -> Vec<ModelListItem> {
    for candidate in candidates.iter().flatten() {
        if !items.iter().any(|item| item.id() == *candidate) {
            items.push(ModelListItem::new(candidate, None));
        }
    }
    items
}

pub(super) fn map_catalog_discovery_error(
    error: merry::providers::ModelCatalogError,
    is_anthropic: bool,
) -> ModelDiscoveryFailure {
    if error.kind() == merry::providers::ModelCatalogErrorKind::Unsupported {
        let notice = if is_anthropic {
            "No /v1/models — type a model ID, or use an OpenAI endpoint"
        } else {
            "No /models on this endpoint — type a model ID and press Enter"
        };
        ModelDiscoveryFailure::Unsupported(notice.to_owned())
    } else {
        ModelDiscoveryFailure::Error(error.to_string())
    }
}

pub(super) fn map_management_discovery_error(
    error: ProviderManagementError,
    is_anthropic: bool,
) -> ModelDiscoveryFailure {
    match error {
        ProviderManagementError::Catalog(catalog) => {
            map_catalog_discovery_error(catalog, is_anthropic)
        }
        other => ModelDiscoveryFailure::Error(other.to_string()),
    }
}

fn cancel_model_discovery(token: &mut Option<CancellationToken>) {
    if let Some(token) = token.take() {
        token.cancel();
    }
}

fn model_list_items(catalog: merry::providers::ModelCatalog) -> Vec<ModelListItem> {
    catalog
        .into_models()
        .into_iter()
        .map(|model| ModelListItem::new(model.id().as_str(), model.owner()))
        .collect()
}

#[cfg(test)]
#[path = "controller_provider/tests.rs"]
mod tests;
