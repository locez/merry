//! Model-card host wiring, picker enrichment, and manual/conditional sync helpers.

use super::super::{
    provider_overlay::ModelListItem,
    runtime::TuiRuntimeSession,
    state::{TimelineItem, TuiState},
};
use crate::config::ConfiguredProviderKind;
use merry_app::model_cards::{
    ModelCardLookupContext, ModelCardLookupRequest, ModelCardRegistry, ModelCardsRefreshOutcome,
    ModelCardsSyncService,
};
use std::sync::Arc;
use tokio::{sync::mpsc, task::JoinSet};
use tokio_util::sync::CancellationToken;

/// Host-supplied model-card registry and optional sync service for desktop TUI.
#[derive(Clone)]
pub struct ModelCardsHost {
    pub registry: Arc<ModelCardRegistry>,
    pub sync: Option<ModelCardsSyncService>,
}

pub(in crate::tui) struct ModelCardsRefreshCompletion {
    pub(in crate::tui) result: Result<ModelCardsRefreshOutcome, String>,
}

impl ModelCardsRefreshCompletion {
    pub(in crate::tui) fn apply(self, state: &mut TuiState) {
        let (title, detail) = match self.result {
            Ok(ModelCardsRefreshOutcome::Updated { model_count }) => (
                "Model cards updated".to_owned(),
                format!("Synced {model_count} model cards from registry."),
            ),
            Ok(ModelCardsRefreshOutcome::NotModified | ModelCardsRefreshOutcome::FreshCache) => (
                "Model cards up to date".to_owned(),
                "Local model-card cache is already current.".to_owned(),
            ),
            Ok(ModelCardsRefreshOutcome::Suppressed) => (
                "Model cards sync disabled".to_owned(),
                "Sync is suppressed by MERRY_NO_MODEL_CARDS_SYNC / CI.".to_owned(),
            ),
            Err(error) => ("Model cards refresh failed".to_owned(), error),
        };
        state.push_timeline_item(TimelineItem::Muted { title, detail });
    }
}

/// Enriches model picker rows sharing one provider context with merged
/// `ModelCard` metadata from `registry` in a single streaming pass.
pub(in crate::tui) async fn enrich_model_items(
    items: &mut [ModelListItem],
    registry: &ModelCardRegistry,
    kind: Option<ConfiguredProviderKind>,
    base_url: Option<&str>,
) {
    let resolved_cards = {
        let requests: Vec<ModelCardLookupRequest<'_>> = items
            .iter()
            .map(|item| ModelCardLookupRequest {
                model: item.id(),
                ctx: ModelCardLookupContext {
                    provider_kind: kind,
                    base_url,
                    provider_card: item.card(),
                },
            })
            .collect();
        registry.resolve_batch_async(&requests).await
    };
    apply_resolved_cards(items, resolved_cards);
}

/// Enriches model picker rows spanning multiple providers in a single
/// streaming pass over the local model-cards cache.
pub(in crate::tui) async fn enrich_model_items_with_contexts(
    items: &mut [ModelListItem],
    contexts: &[(Option<ConfiguredProviderKind>, Option<String>)],
    registry: &ModelCardRegistry,
) {
    debug_assert_eq!(items.len(), contexts.len());
    let resolved_cards = {
        let requests: Vec<ModelCardLookupRequest<'_>> = items
            .iter()
            .zip(contexts.iter())
            .map(|(item, (kind, base_url))| ModelCardLookupRequest {
                model: item.id(),
                ctx: ModelCardLookupContext {
                    provider_kind: *kind,
                    base_url: base_url.as_deref(),
                    provider_card: item.card(),
                },
            })
            .collect();
        registry.resolve_batch_async(&requests).await
    };
    apply_resolved_cards(items, resolved_cards);
}

fn apply_resolved_cards(
    items: &mut [ModelListItem],
    resolved_cards: Vec<Option<merry_app::model_cards::ResolvedModelCard>>,
) {
    for (item, resolved) in items.iter_mut().zip(resolved_cards) {
        if let Some(resolved) = resolved {
            *item = item.clone().with_card(Some(resolved.card));
        }
    }
}

/// Handles a hot-reload epoch advance from `ModelCardRegistry`: updates the
/// live runtime's primary catalog hint, state model identity, active card, and
/// any open model or reasoning picker.
pub(in crate::tui) async fn apply_model_cards_epoch_change(
    session: &mut TuiRuntimeSession,
    state: &mut TuiState,
    provider_management: Option<&crate::provider_management::ProviderManagementService>,
) {
    let active_card = match session.refresh_active_catalog_context_window().await {
        Ok(card) => card,
        Err(_) => session.active_model_card().await,
    };
    state.set_model(session.model_identity());
    state.set_active_model_card(active_card);
    enrich_open_reasoning_picker(session, state, true).await;
    refresh_open_model_picker_cards(session, state, provider_management).await;
}

async fn refresh_open_model_picker_cards(
    session: &TuiRuntimeSession,
    state: &mut TuiState,
    provider_management: Option<&crate::provider_management::ProviderManagementService>,
) {
    let Some(picker) = state.open_model_picker_mut() else {
        return;
    };
    let (default_alias, items) = picker.models_mut();
    let contexts: Vec<(Option<ConfiguredProviderKind>, Option<String>)> = items
        .iter()
        .map(|item| {
            let alias = item.provider_alias().unwrap_or(default_alias);
            provider_management
                .and_then(|mgmt| mgmt.config())
                .and_then(|cfg| cfg.provider_by_alias(alias).ok())
                .map(|eff| (Some(eff.kind()), eff.base_url().map(str::to_owned)))
                .unwrap_or((None, None))
        })
        .collect();
    enrich_model_items_with_contexts(items, &contexts, session.model_cards()).await;
}

/// Enriches freshly discovered `/models` items before handing them to the open
/// `ModelPickerOverlay`.
pub(in crate::tui) async fn enrich_discovered_catalog_items(
    items: &mut [ModelListItem],
    alias: &str,
    provider_management: Option<&crate::provider_management::ProviderManagementService>,
    session: &TuiRuntimeSession,
) {
    let (kind, base_url) = provider_management
        .and_then(|mgmt| mgmt.config())
        .and_then(|cfg| cfg.provider_by_alias(alias).ok())
        .map(|eff| (Some(eff.kind()), eff.base_url().map(str::to_owned)))
        .unwrap_or((None, None));
    enrich_model_items(items, session.model_cards(), kind, base_url.as_deref()).await;
}

/// Enriches the currently open `ReasoningPickerOverlay` (if any) with the
/// target `(alias, model)` card's `ReasoningCapability`, covering both the
/// primary model and role models (Compaction / ApprovalReview / Subagents).
///
/// Only queries when the picker has not yet been resolved or `force` is true
/// (for hot-reload epoch changes), avoiding per-frame disk I/O.
pub(in crate::tui) async fn enrich_open_reasoning_picker(
    session: &TuiRuntimeSession,
    state: &mut TuiState,
    force: bool,
) {
    let Some((alias, model)) = state.open_reasoning_picker_target(force) else {
        return;
    };
    let capability = session
        .resolve_card_for(&alias, &model)
        .await
        .and_then(|resolved| resolved.card.reasoning);
    state.set_open_reasoning_picker_capability(capability.as_ref());
}

/// Triggers an explicit forced refresh from the command palette and reports the
/// outcome back into the TUI timeline.
pub(in crate::tui) fn start_manual_model_cards_refresh(
    sync: Option<ModelCardsSyncService>,
    sender: mpsc::Sender<ModelCardsRefreshCompletion>,
    background_tasks: &mut JoinSet<()>,
) {
    let Some(sync) = sync else {
        let _ = sender.try_send(ModelCardsRefreshCompletion {
            result: Ok(ModelCardsRefreshOutcome::Suppressed),
        });
        return;
    };
    background_tasks.spawn(async move {
        let result = sync
            .refresh_force(CancellationToken::new())
            .await
            .map_err(|error| error.to_string());
        let _ = sender.send(ModelCardsRefreshCompletion { result }).await;
    });
}

/// Triggers a best-effort conditional (`ETag`) refresh alongside `/model`
/// `Ctrl+R`, silently respecting suppression and single-flight locking.
pub(in crate::tui) fn start_conditional_model_cards_refresh(
    sync: Option<ModelCardsSyncService>,
    background_tasks: &mut JoinSet<()>,
) {
    let Some(sync) = sync else {
        return;
    };
    background_tasks.spawn(async move {
        if let Err(error) = sync.refresh_conditional(CancellationToken::new()).await {
            tracing::debug!(error = %error, "conditional model-cards refresh failed");
        }
    });
}
