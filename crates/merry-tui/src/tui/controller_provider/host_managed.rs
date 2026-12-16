//! Host-managed provider action dispatch and in-memory model discovery for
//! `TuiConfig`-driven sessions where provider credentials live in the host app.

use super::{discovery::ModelDiscoveryController, map_catalog_discovery_error, model_list_items};
use crate::{
    config::ConfiguredProviderKind,
    tui::{
        config::TuiProviderConfig,
        controller::{ModelDiscoveryCompletion, ModelDiscoveryKind},
        provider_overlay::{ModelListItem, ModelPickerTarget, ProviderOverlayAction},
        provider_selection::ModelBindingTarget,
        runtime::TuiRuntimeSession,
        state::TuiState,
    },
};
use merry::providers::ModelCatalogProvider;
use std::sync::Arc;
use tokio::task::JoinSet;

pub(super) fn dispatch_host_managed_provider_action(
    action: ProviderOverlayAction,
    session: &TuiRuntimeSession,
    state: &mut TuiState,
    discovery: &mut ModelDiscoveryController,
    background_tasks: &mut JoinSet<()>,
) {
    match action {
        ProviderOverlayAction::OpenModelPicker { alias, target } => {
            if is_subagent_role_target(&target) {
                discovery.cancel();
                show_host_managed_notice(
                    state,
                    "Subagent model overrides require managed provider configuration.",
                );
                return;
            }
            open_host_managed_model_picker(
                &alias,
                target,
                session,
                state,
                discovery,
                background_tasks,
            );
        }
        ProviderOverlayAction::RefreshModels(alias) => {
            let Some(provider_cfg) = session
                .configured_provider()
                .filter(|cfg| cfg.alias() == alias)
            else {
                discovery.cancel();
                show_host_managed_provider_notice(state);
                return;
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
                discovery.cancel();
                let seed = host_managed_seed_models(&provider_cfg, state);
                state.update_model_picker(&alias, Ok(seed));
            }
        }
        _ => {
            discovery.cancel();
            show_host_managed_provider_notice(state);
        }
    }
}

pub(super) fn is_subagent_role_target(target: &ModelPickerTarget) -> bool {
    matches!(
        target,
        ModelPickerTarget::RoleBinding(
            ModelBindingTarget::SubagentDefault | ModelBindingTarget::SubagentRole(_)
        )
    )
}

pub(super) fn show_host_managed_provider_notice(state: &mut TuiState) {
    show_host_managed_notice(state, "Providers are managed by the host application.");
}

pub(super) fn show_host_managed_notice(state: &mut TuiState, message: &str) {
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
    discovery: &mut ModelDiscoveryController,
    background_tasks: &mut JoinSet<()>,
) {
    let Some(provider_cfg) = session
        .configured_provider()
        .filter(|cfg| cfg.alias() == alias)
    else {
        discovery.cancel();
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
        discovery.cancel();
        state.update_model_picker(alias, Ok(seed));
    }
}

fn start_catalog_model_discovery(
    alias: String,
    is_anthropic: bool,
    catalog: Arc<dyn ModelCatalogProvider>,
    discovery: &mut ModelDiscoveryController,
    background_tasks: &mut JoinSet<()>,
) {
    let (generation, token, model_discovery_tx) = discovery.begin();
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
