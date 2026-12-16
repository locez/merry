//! Model catalog discovery, SWR caching, and connection-test helpers for provider effects.

use super::super::{
    controller::{ModelDiscoveryCompletion, ModelDiscoveryKind},
    provider_overlay::{
        ModelDiscoveryFailure, ModelListItem, ModelPickerOverlay, ModelPickerTarget,
        ProviderFormValues,
    },
    state::TuiState,
};
use crate::{
    cli_error::{CliError, unexpected},
    config::{ConfiguredProviderKind, ProviderAlias},
    provider_management::{
        ProviderDiscoveryDraft, ProviderManagementError, ProviderManagementService,
    },
};
use std::time::Duration;
use tokio::{sync::mpsc, task::JoinSet};
use tokio_util::sync::CancellationToken;

/// Owns active model-discovery cancellation and stale-result generation state,
/// shared between the live TUI controller and the first-run Provider Setup modal.
pub(in crate::tui) struct ModelDiscoveryController {
    tx: mpsc::Sender<ModelDiscoveryCompletion>,
    generation: u64,
    token: Option<CancellationToken>,
}

impl ModelDiscoveryController {
    pub(in crate::tui) fn new(tx: mpsc::Sender<ModelDiscoveryCompletion>) -> Self {
        Self {
            tx,
            generation: 0,
            token: None,
        }
    }

    pub(in crate::tui) fn generation(&self) -> u64 {
        self.generation
    }

    pub(in crate::tui) fn cancel(&mut self) {
        if let Some(token) = self.token.take() {
            token.cancel();
        }
    }

    pub(in crate::tui) fn begin(
        &mut self,
    ) -> (
        u64,
        CancellationToken,
        mpsc::Sender<ModelDiscoveryCompletion>,
    ) {
        self.cancel();
        self.generation = self.generation.wrapping_add(1);
        let token = CancellationToken::new();
        self.token = Some(token.clone());
        (self.generation, token, self.tx.clone())
    }
}

impl Drop for ModelDiscoveryController {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Cached provider model catalogs younger than this open immediately without
/// forcing a background network refresh (users can still press Ctrl+R / F5).
const MODEL_CACHE_TTL: Duration = Duration::from_secs(300);

pub(super) async fn open_model_picker(
    alias: &str,
    target: ModelPickerTarget,
    management: &ProviderManagementService,
    discovery: &mut ModelDiscoveryController,
    model_cards: Option<&merry_app::model_cards::ModelCardRegistry>,
    state: &mut TuiState,
    background_tasks: &mut JoinSet<()>,
) -> Result<(), CliError> {
    let alias_id = ProviderAlias::new(alias).map_err(unexpected)?;
    let config = management
        .config()
        .ok_or_else(|| unexpected("no provider config is loaded"))?;
    let profile = config
        .provider_profile(alias_id.as_str())
        .map_err(unexpected)?;
    let is_anthropic = profile.kind() == ConfiguredProviderKind::Anthropic;

    // Multi-provider QuickSwitch: aggregate cached & seeded models across ALL
    // configured providers so users can fuzzy-jump across providers in one step.
    if matches!(target, ModelPickerTarget::QuickSwitch) {
        let all_profiles = management.profiles().map_err(unexpected)?;
        if all_profiles.len() > 1 {
            let mut provider_tabs = Vec::with_capacity(all_profiles.len());
            let mut ordered_profiles = Vec::with_capacity(all_profiles.len());
            // Put active provider first so its models sit at the top of "All".
            for p in &all_profiles {
                if p.alias().as_str() == alias_id.as_str() {
                    ordered_profiles.push(p.clone());
                }
            }
            for p in &all_profiles {
                if p.alias().as_str() != alias_id.as_str() {
                    ordered_profiles.push(p.clone());
                }
            }

            let mut all_models = Vec::new();
            let mut all_contexts = Vec::new();
            let mut active_cache_fresh = false;
            for p in &ordered_profiles {
                let p_alias = p.alias().as_str();
                let p_display = p.display_name();
                provider_tabs.push((p_alias.to_owned(), p_display.to_owned()));
                let entry = management
                    .load_model_cache_entry(p.alias())
                    .await
                    .ok()
                    .flatten();
                if p_alias == alias_id.as_str()
                    && entry.as_ref().is_some_and(|e| {
                        e.is_fresh(MODEL_CACHE_TTL) && !e.catalog.models().is_empty()
                    })
                {
                    active_cache_fresh = true;
                }
                let cached = entry
                    .map(|e| model_list_items(e.catalog))
                    .unwrap_or_default();
                let seeded = seed_model_items(
                    cached,
                    &[
                        state.preferences().model_for_provider(p_alias),
                        p.default_model().map(|m| m.as_str()),
                    ],
                );
                let base_url = config
                    .provider_by_alias(p_alias)
                    .ok()
                    .and_then(|eff| eff.base_url().map(str::to_owned));
                let kind = Some(p.kind());
                for item in seeded {
                    all_models.push(item.with_provider(p_alias, p_display));
                    all_contexts.push((kind, base_url.clone()));
                }
            }
            if let Some(model_cards) = model_cards {
                super::model_cards::enrich_model_items_with_contexts(
                    &mut all_models,
                    &all_contexts,
                    model_cards,
                )
                .await;
            }
            let active_model = state
                .preferences()
                .model_for_provider(alias_id.as_str())
                .or_else(|| profile.default_model().map(|m| m.as_str()))
                .map(str::to_owned);
            let picker = ModelPickerOverlay::with_target(
                alias_id.as_str().to_owned(),
                profile.display_name().to_owned(),
                all_models,
                !active_cache_fresh,
                ModelPickerTarget::QuickSwitch,
            )
            .with_providers(provider_tabs)
            .with_active_selection(Some(alias_id.as_str()), active_model.as_deref());
            state.open_model_picker_overlay(picker);
            if !active_cache_fresh {
                start_model_discovery(
                    alias_id,
                    is_anthropic,
                    management,
                    discovery,
                    background_tasks,
                );
            }
            return Ok(());
        }
    }

    let entry = management
        .load_model_cache_entry(&alias_id)
        .await
        .map_err(unexpected)?;
    let cache_fresh = entry
        .as_ref()
        .is_some_and(|e| e.is_fresh(MODEL_CACHE_TTL) && !e.catalog.models().is_empty());
    let cached = entry
        .map(|e| model_list_items(e.catalog))
        .unwrap_or_default();
    let mut initial_models = seed_model_items(
        cached,
        &[
            state.preferences().model_for_provider(alias_id.as_str()),
            profile.default_model().map(|model| model.as_str()),
        ],
    );
    if let Some(model_cards) = model_cards {
        let base_url = config
            .provider_by_alias(alias_id.as_str())
            .ok()
            .and_then(|eff| eff.base_url().map(str::to_owned));
        super::model_cards::enrich_model_items(
            &mut initial_models,
            model_cards,
            Some(profile.kind()),
            base_url.as_deref(),
        )
        .await;
    }
    let active_model = state
        .preferences()
        .model_for_provider(alias_id.as_str())
        .or_else(|| profile.default_model().map(|m| m.as_str()))
        .map(str::to_owned);
    let picker = ModelPickerOverlay::with_target(
        alias_id.as_str().to_owned(),
        profile.display_name().to_owned(),
        initial_models,
        !cache_fresh,
        target,
    )
    .with_active_selection(Some(alias_id.as_str()), active_model.as_deref());
    state.open_model_picker_overlay(picker);
    if !cache_fresh {
        start_model_discovery(
            alias_id,
            is_anthropic,
            management,
            discovery,
            background_tasks,
        );
    }
    Ok(())
}

pub(super) fn start_model_discovery(
    alias: ProviderAlias,
    is_anthropic: bool,
    management: &ProviderManagementService,
    discovery: &mut ModelDiscoveryController,
    background_tasks: &mut JoinSet<()>,
) {
    let (generation, token, model_discovery_tx) = discovery.begin();
    let provider_management = management.clone();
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
                kind: ModelDiscoveryKind::Catalog {
                    alias: alias_text,
                    result,
                },
            })
            .await;
    });
}

pub(super) fn start_saved_provider_connection_test(
    alias_str: &str,
    management: &ProviderManagementService,
    discovery: &mut ModelDiscoveryController,
    state: &mut TuiState,
    background_tasks: &mut JoinSet<()>,
) {
    let alias = match ProviderAlias::new(alias_str) {
        Ok(alias) => alias,
        Err(error) => {
            state.set_provider_form_notice(Some(format!("✗ {error}")));
            return;
        }
    };
    let is_anthropic = management
        .config()
        .and_then(|config| config.provider_profile(alias.as_str()).ok())
        .is_some_and(|profile| profile.kind() == ConfiguredProviderKind::Anthropic);
    let (generation, token, tx) = discovery.begin();
    let provider_management = management.clone();
    background_tasks.spawn(async move {
        let notice = format_connection_test_result(
            provider_management.discover_and_cache(&alias, token).await,
            is_anthropic,
        );
        let _ = tx
            .send(ModelDiscoveryCompletion {
                generation,
                kind: ModelDiscoveryKind::ConnectionTest(notice),
            })
            .await;
    });
}

pub(super) fn start_provider_connection_test(
    original_alias: Option<&str>,
    values: &ProviderFormValues,
    management: &ProviderManagementService,
    discovery: &mut ModelDiscoveryController,
    state: &mut TuiState,
    background_tasks: &mut JoinSet<()>,
) {
    let is_managed = original_alias
        .and_then(|a| ProviderAlias::new(a).ok())
        .is_none_or(|a| management.editable_provider(&a).is_ok());

    let is_anthropic = values.kind == ConfiguredProviderKind::Anthropic;

    if !is_managed && let Some(alias) = original_alias.and_then(|a| ProviderAlias::new(a).ok()) {
        let (generation, token, tx) = discovery.begin();
        let provider_management = management.clone();
        background_tasks.spawn(async move {
            let notice = format_connection_test_result(
                provider_management.discover_and_cache(&alias, token).await,
                is_anthropic,
            );
            let _ = tx
                .send(ModelDiscoveryCompletion {
                    generation,
                    kind: ModelDiscoveryKind::ConnectionTest(notice),
                })
                .await;
        });
        return;
    }

    let draft = match provider_discovery_draft(original_alias, values) {
        Ok(draft) => draft,
        Err(error) => {
            state.set_provider_form_notice(Some(format!("✗ {error}")));
            return;
        }
    };
    let (generation, token, tx) = discovery.begin();
    let provider_management = management.clone();
    background_tasks.spawn(async move {
        let notice = format_connection_test_result(
            provider_management.discover_from_draft(draft, token).await,
            is_anthropic,
        );
        let _ = tx
            .send(ModelDiscoveryCompletion {
                generation,
                kind: ModelDiscoveryKind::ConnectionTest(notice),
            })
            .await;
    });
}

pub(in crate::tui) fn format_connection_test_result(
    result: Result<merry::providers::ModelCatalog, ProviderManagementError>,
    is_anthropic: bool,
) -> String {
    match result {
        Ok(catalog) => {
            let count = catalog.models().len();
            if count == 1 {
                "✓ Connected (1 model available)".to_owned()
            } else {
                format!("✓ Connected ({count} models available)")
            }
        }
        Err(error) => match map_management_discovery_error(error, is_anthropic) {
            ModelDiscoveryFailure::Unsupported(_) => {
                "✓ Reachable (endpoint has no /models catalog; enter model ID manually)".to_owned()
            }
            ModelDiscoveryFailure::Error(message) => format!("✗ Connection failed: {message}"),
        },
    }
}

pub(in crate::tui) fn provider_discovery_draft(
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

pub(super) fn start_form_model_discovery(
    alias: String,
    is_anthropic: bool,
    draft: ProviderDiscoveryDraft,
    management: &ProviderManagementService,
    discovery: &mut ModelDiscoveryController,
    background_tasks: &mut JoinSet<()>,
) {
    let (generation, token, model_discovery_tx) = discovery.begin();
    let provider_management = management.clone();
    background_tasks.spawn(async move {
        let result = provider_management
            .discover_from_draft(draft, token)
            .await
            .map(model_list_items)
            .map_err(|error| map_management_discovery_error(error, is_anthropic));
        let _ = model_discovery_tx
            .send(ModelDiscoveryCompletion {
                generation,
                kind: ModelDiscoveryKind::Catalog { alias, result },
            })
            .await;
    });
}

pub(in crate::tui) async fn load_form_seed_models(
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

pub(in crate::tui) fn seed_model_items(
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

pub(in crate::tui) fn map_catalog_discovery_error(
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

pub(in crate::tui) fn map_management_discovery_error(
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

pub(in crate::tui) fn model_list_items(
    catalog: merry::providers::ModelCatalog,
) -> Vec<ModelListItem> {
    catalog
        .into_models()
        .into_iter()
        .map(|model| {
            let card = model.card().cloned();
            ModelListItem::new(model.id().as_str(), model.owner()).with_card(card)
        })
        .collect()
}
