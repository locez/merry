//! Host-managed provider effect dispatch and in-memory model discovery for
//! `TuiConfig`-driven sessions where provider credentials live in the host app.

use super::{
    DiscoveryChannels, apply_active_provider_model_effect, apply_role_model_effect,
    apply_settings_reasoning_effect, cancel_model_discovery, map_catalog_discovery_error,
    model_list_items,
};
use crate::{
    cli_error::{CliError, unexpected},
    config::ConfiguredProviderKind,
    tui::{
        config::TuiProviderConfig,
        controller::{
            ControllerEffect, ModelDiscoveryCompletion, ModelDiscoveryKind,
            apply_preferences_and_sync_model,
        },
        preferences::TuiPreferencesStore,
        provider_overlay::{ModelListItem, ModelPickerTarget},
        provider_selection::ModelBindingTarget,
        runtime::TuiRuntimeSession,
        state::TuiState,
    },
};
use merry::providers::ModelCatalogProvider;
use std::sync::Arc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

pub(super) async fn dispatch_host_managed_provider_effect(
    effect: ControllerEffect,
    session: &mut TuiRuntimeSession,
    state: &mut TuiState,
    preferences_store: &TuiPreferencesStore,
    discovery: &mut DiscoveryChannels<'_>,
    background_tasks: &mut JoinSet<()>,
) -> Result<bool, CliError> {
    match effect {
        ControllerEffect::OpenModelPicker(alias) => {
            open_host_managed_model_picker(
                &alias,
                ModelPickerTarget::ActiveProvider,
                session,
                state,
                discovery,
                background_tasks,
            );
            Ok(false)
        }
        ControllerEffect::OpenTargetedModelPicker { alias, target } => {
            if is_subagent_role_target(&target) {
                cancel_model_discovery(discovery.discovery_token);
                show_host_managed_notice(
                    state,
                    "Subagent model overrides require managed provider configuration.",
                );
                return Ok(false);
            }
            open_host_managed_model_picker(
                &alias,
                target,
                session,
                state,
                discovery,
                background_tasks,
            );
            Ok(false)
        }
        ControllerEffect::RefreshModels(alias) => {
            let Some(provider_cfg) = session
                .configured_provider()
                .filter(|cfg| cfg.alias() == alias)
            else {
                cancel_model_discovery(discovery.discovery_token);
                show_host_managed_provider_notice(state);
                return Ok(false);
            };
            if let Some(catalog) = session.configured_catalog_provider() {
                let is_anthropic =
                    provider_cfg.provider_kind() == Some(ConfiguredProviderKind::Anthropic);
                state.mark_model_picker_loading(&alias);
                start_catalog_model_discovery(
                    alias,
                    is_anthropic,
                    catalog,
                    discovery,
                    background_tasks,
                );
            } else {
                cancel_model_discovery(discovery.discovery_token);
                let seed = host_managed_seed_models(&provider_cfg, state);
                state.update_model_picker(&alias, Ok(seed));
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
                if !session
                    .configured_provider()
                    .is_some_and(|cfg| cfg.alias() == alias)
                {
                    cancel_model_discovery(discovery.discovery_token);
                    show_host_managed_provider_notice(state);
                    return Ok(false);
                }
                apply_active_provider_model_effect(
                    &alias,
                    &model,
                    target,
                    None,
                    discovery.discovery_token,
                    session,
                    state,
                    preferences_store,
                )
                .await
            }
            ModelPickerTarget::RoleBinding(_) => {
                cancel_model_discovery(discovery.discovery_token);
                show_host_managed_notice(
                    state,
                    "Subagent model overrides require managed provider configuration.",
                );
                Ok(false)
            }
            ModelPickerTarget::QuickReasoning
            | ModelPickerTarget::SettingsReasoning(_)
            | ModelPickerTarget::ProviderForm => {
                cancel_model_discovery(discovery.discovery_token);
                show_host_managed_provider_notice(state);
                Ok(false)
            }
        },
        ControllerEffect::ApplyProviderReasoning {
            alias,
            model,
            reasoning_effort,
            target,
        } => match target {
            ModelPickerTarget::QuickReasoning => {
                let mut preferences = state.preferences().clone();
                preferences
                    .set_reasoning_effort_for_model(&alias, &model, reasoning_effort)
                    .map_err(unexpected)?;
                if let Err(error) =
                    apply_preferences_and_sync_model(session, state, &preferences).await
                {
                    state.set_provider_overlay_error(format!("reasoning switch failed: {error:?}"));
                    return Ok(false);
                }
                preferences_store
                    .save(&preferences)
                    .await
                    .map_err(unexpected)?;
                state.replace_preferences(preferences);
                state.close_overlay();
                Ok(false)
            }
            ModelPickerTarget::SettingsReasoning(reasoning_target) => {
                apply_settings_reasoning_effect(
                    reasoning_target,
                    &alias,
                    &model,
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
            if !session
                .configured_provider()
                .is_some_and(|cfg| cfg.alias() == alias)
            {
                cancel_model_discovery(discovery.discovery_token);
                show_host_managed_provider_notice(state);
                return Ok(false);
            }
            apply_role_model_effect(
                target,
                &alias,
                &model,
                discovery.discovery_token,
                session,
                state,
                preferences_store,
            )
            .await
        }
        _ => {
            cancel_model_discovery(discovery.discovery_token);
            show_host_managed_provider_notice(state);
            Ok(false)
        }
    }
}

fn is_subagent_role_target(target: &ModelPickerTarget) -> bool {
    matches!(
        target,
        ModelPickerTarget::RoleBinding(
            ModelBindingTarget::SubagentDefault | ModelBindingTarget::SubagentRole(_)
        )
    )
}

fn show_host_managed_provider_notice(state: &mut TuiState) {
    show_host_managed_notice(state, "Providers are managed by the host application.");
}

fn show_host_managed_notice(state: &mut TuiState, message: &str) {
    let notice = message.to_owned();
    if state.overlay().is_some() {
        state.set_settings_notice(Some(notice));
    } else {
        state.push_timeline_item(crate::tui::state::TimelineItem::LocalCommand {
            title: "Providers".to_owned(),
            body: notice,
        });
    }
}

fn host_managed_seed_models(
    provider_cfg: &TuiProviderConfig,
    state: &TuiState,
) -> Vec<ModelListItem> {
    let mut items = Vec::new();
    if let Some(selected) = state.preferences().model_for_provider(provider_cfg.alias()) {
        items.push(ModelListItem::new(selected, None));
    }
    let configured = provider_cfg.primary_model().as_str();
    if !items.iter().any(|item| item.id() == configured) {
        items.push(ModelListItem::new(configured, None));
    }
    items
}

fn open_host_managed_model_picker(
    alias: &str,
    target: ModelPickerTarget,
    session: &TuiRuntimeSession,
    state: &mut TuiState,
    discovery: &mut DiscoveryChannels<'_>,
    background_tasks: &mut JoinSet<()>,
) {
    let Some(provider_cfg) = session
        .configured_provider()
        .filter(|cfg| cfg.alias() == alias)
    else {
        cancel_model_discovery(discovery.discovery_token);
        show_host_managed_provider_notice(state);
        return;
    };
    let seed = host_managed_seed_models(&provider_cfg, state);
    let display_name = provider_cfg.display_name().to_owned();
    state.open_targeted_model_picker(alias.to_owned(), display_name, seed.clone(), target);
    if let Some(catalog) = session.configured_catalog_provider() {
        let is_anthropic = provider_cfg.provider_kind() == Some(ConfiguredProviderKind::Anthropic);
        start_catalog_model_discovery(
            alias.to_owned(),
            is_anthropic,
            catalog,
            discovery,
            background_tasks,
        );
    } else {
        cancel_model_discovery(discovery.discovery_token);
        state.update_model_picker(alias, Ok(seed));
    }
}

fn start_catalog_model_discovery(
    alias: String,
    is_anthropic: bool,
    catalog: Arc<dyn ModelCatalogProvider>,
    discovery: &mut DiscoveryChannels<'_>,
    background_tasks: &mut JoinSet<()>,
) {
    cancel_model_discovery(discovery.discovery_token);
    *discovery.discovery_generation = discovery.discovery_generation.wrapping_add(1);
    let generation = *discovery.discovery_generation;
    let token = CancellationToken::new();
    *discovery.discovery_token = Some(token.clone());
    let model_discovery_tx = discovery.discovery_tx.clone();
    background_tasks.spawn(async move {
        let result = catalog
            .list_models(token)
            .await
            .map(model_list_items)
            .map_err(|error| map_catalog_discovery_error(error, is_anthropic));
        let _ = model_discovery_tx
            .send(ModelDiscoveryCompletion {
                generation,
                kind: ModelDiscoveryKind::Catalog { alias, result },
            })
            .await;
    });
}
