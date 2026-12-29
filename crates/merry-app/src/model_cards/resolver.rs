//! Deterministic streaming model-card resolution, provider inference, and field merging.

use super::{
    ModelCardLookupRequest, ModelCardWindowSource, ResolvedModelCard,
    store::{CacheReadError, StrKeySeed, stream_cache_document},
};
use crate::config::ConfiguredProviderKind;
use merry::providers::ModelCard;
use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, Visitor};
use std::{borrow::Cow, collections::HashMap, fmt, fs::File, io::BufReader, path::Path};

/// Priority order of canonical model labs when resolving bare model IDs on
/// generic OpenAI-compatible proxies/gateways.
const CANONICAL_LABS: &[&str] = &[
    "openai",
    "anthropic",
    "google",
    "xai",
    "deepseek",
    "qwen",
    "alibaba",
    "moonshotai",
    "zhipuai",
    "minimax",
    "mistral",
    "meta-llama",
];

pub(super) fn has_active_registry_query(requests: &[ModelCardLookupRequest<'_>]) -> bool {
    requests
        .iter()
        .any(|req| !req.model.trim().is_empty() && !is_loopback_endpoint(req.ctx.base_url))
}

pub(super) fn merge_provider_only(
    requests: &[ModelCardLookupRequest<'_>],
) -> Vec<Option<ResolvedModelCard>> {
    requests
        .iter()
        .map(|req| merge_cards(req.ctx.provider_card, None))
        .collect()
}

pub(super) fn merge_cards(
    provider_card: Option<&ModelCard>,
    registry_card: Option<ModelCard>,
) -> Option<ResolvedModelCard> {
    let provider_card = provider_card.filter(|card| !card.is_empty());
    let registry_card = registry_card.filter(|card| !card.is_empty());

    match (provider_card, registry_card) {
        (Some(primary), Some(fallback)) => {
            let window_source = if primary.effective_context_window().is_some() {
                Some(ModelCardWindowSource::ProviderCatalog)
            } else if fallback.effective_context_window().is_some() {
                Some(ModelCardWindowSource::Registry)
            } else {
                None
            };
            Some(ResolvedModelCard {
                card: primary.merge_fallback(&fallback),
                window_source,
            })
        }
        (Some(primary), None) => Some(ResolvedModelCard {
            window_source: primary
                .effective_context_window()
                .map(|_| ModelCardWindowSource::ProviderCatalog),
            card: primary.clone(),
        }),
        (None, Some(fallback)) => Some(ResolvedModelCard {
            window_source: fallback
                .effective_context_window()
                .map(|_| ModelCardWindowSource::Registry),
            card: fallback,
        }),
        (None, None) => None,
    }
}

pub(super) fn resolve_plan_from_path(
    path: &Path,
    expected_source_url: &str,
    plan: &BatchLookupPlan,
) -> Vec<Option<ModelCard>> {
    let target_count = plan.targets.len();
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return vec![None; target_count];
        }
        Err(error) => {
            tracing::debug!(path = %path.display(), error = %error, "ignoring unreadable model-cards cache");
            return vec![None; target_count];
        }
    };
    let mut states: Vec<TargetMatchState> = (0..target_count)
        .map(|_| TargetMatchState::default())
        .collect();
    let mut actions = Vec::new();
    match stream_cache_document(
        BufReader::new(file),
        expected_source_url,
        ProvidersMapSeed {
            plan,
            states: &mut states,
            actions: &mut actions,
        },
    ) {
        Ok(_) => states
            .into_iter()
            .map(TargetMatchState::into_card)
            .collect(),
        Err(CacheReadError::HeaderMismatch) => vec![None; target_count],
        Err(CacheReadError::Parse(error)) => {
            tracing::debug!(path = %path.display(), error = %error, "ignoring corrupt model-cards cache");
            vec![None; target_count]
        }
    }
}

/// Rank ordering where smaller tuples have strictly higher priority:
/// - Tier 1: `(1, 0, 0..=2)` inferred provider (`exact < lower < stripped`)
/// - Tier 2: `(2, 0, 0..=2)` vendor prefix (`bare < bare_lower < bare_stripped`)
/// - Tier 3: `(3, lab_idx, 0..=2)` canonical lab (`bare < bare_lower < bare_stripped`)
type TierRank = (u8, usize, u8);

struct LookupTarget {
    model: String,
    model_lower: String,
    model_stripped: Option<String>,
    bare: String,
    bare_lower: String,
    bare_stripped: Option<String>,
    inferred_slot: Option<usize>,
    vendor_slot: Option<usize>,
}

pub(super) struct BatchLookupPlan {
    targets: Vec<Option<LookupTarget>>,
    named_providers: HashMap<String, usize>,
    candidate_models: HashMap<String, Vec<usize>>,
}

impl BatchLookupPlan {
    pub(super) fn new(requests: &[ModelCardLookupRequest<'_>]) -> Self {
        let mut named_providers: HashMap<String, usize> = HashMap::new();
        let mut intern_provider = |key: &str| -> usize {
            if let Some(&slot) = named_providers.get(key) {
                return slot;
            }
            let slot = named_providers.len();
            named_providers.insert(key.to_owned(), slot);
            slot
        };

        let mut targets = Vec::with_capacity(requests.len());
        let mut candidate_models: HashMap<String, Vec<usize>> = HashMap::new();

        for (target_idx, req) in requests.iter().enumerate() {
            let trimmed = req.model.trim();
            if trimmed.is_empty() || is_loopback_endpoint(req.ctx.base_url) {
                targets.push(None);
                continue;
            }

            let model = trimmed.to_owned();
            let model_lower = model.to_ascii_lowercase();
            let model_stripped = strip_date_or_tag_suffix(&model_lower).map(str::to_owned);
            let (prefix, bare_str) = split_vendor_prefix(trimmed);
            let bare = bare_str.to_owned();
            let bare_lower = bare.to_ascii_lowercase();
            let bare_stripped = strip_date_or_tag_suffix(&bare_lower).map(str::to_owned);

            let inferred_slot = infer_provider_key(req.ctx.provider_kind, req.ctx.base_url)
                .map(&mut intern_provider);
            let vendor_slot = prefix.map(|v| intern_provider(normalize_vendor_alias(v).as_ref()));

            let mut add = |candidate: &str| {
                let entry = candidate_models.entry(candidate.to_owned()).or_default();
                if entry.last().copied() != Some(target_idx) {
                    entry.push(target_idx);
                }
            };
            add(&model);
            add(&bare);
            add(&bare_lower);
            if let Some(ref s) = bare_stripped {
                add(s);
            }
            if inferred_slot.is_some() {
                add(&model_lower);
                if let Some(ref s) = model_stripped {
                    add(s);
                }
            }

            targets.push(Some(LookupTarget {
                model,
                model_lower,
                model_stripped,
                bare,
                bare_lower,
                bare_stripped,
                inferred_slot,
                vendor_slot,
            }));
        }

        Self {
            targets,
            named_providers,
            candidate_models,
        }
    }

    fn classify_provider(&self, key: &str) -> ProviderMatch {
        ProviderMatch {
            named_slot: self.named_providers.get(key).copied(),
            lab_idx: CANONICAL_LABS.iter().position(|&lab| lab == key),
        }
    }
}

#[derive(Clone, Copy)]
struct ProviderMatch {
    named_slot: Option<usize>,
    lab_idx: Option<usize>,
}

#[derive(Default)]
enum Tier4State {
    #[default]
    Empty,
    Unique {
        provider_seq: usize,
        is_exact_model: bool,
        card: Box<ModelCard>,
    },
    Ambiguous,
}

#[derive(Default)]
struct TargetMatchState {
    best_tiered: Option<(TierRank, ModelCard)>,
    tier4: Tier4State,
}

impl TargetMatchState {
    fn into_card(self) -> Option<ModelCard> {
        if let Some((_, card)) = self.best_tiered {
            return Some(card);
        }
        match self.tier4 {
            Tier4State::Unique { card, .. } => Some(*card),
            Tier4State::Empty | Tier4State::Ambiguous => None,
        }
    }
}

#[derive(Clone, Copy)]
enum MatchAction {
    Tiered {
        target_idx: usize,
        rank: TierRank,
    },
    Tier4 {
        target_idx: usize,
        provider_seq: usize,
        is_exact_model: bool,
    },
}

fn match_subrank(candidate: &str, exact: &str, lower: &str, stripped: Option<&str>) -> Option<u8> {
    if candidate == exact {
        Some(0)
    } else if candidate == lower {
        Some(1)
    } else if stripped == Some(candidate) {
        Some(2)
    } else {
        None
    }
}

fn evaluate_tiered_rank(
    target: &LookupTarget,
    provider: ProviderMatch,
    model_id: &str,
) -> Option<TierRank> {
    let mut best: Option<TierRank> = None;

    if target.inferred_slot.is_some()
        && target.inferred_slot == provider.named_slot
        && let Some(sub) = match_subrank(
            model_id,
            &target.model,
            &target.model_lower,
            target.model_stripped.as_deref(),
        )
    {
        best = Some((1, 0, sub));
    }

    if target.vendor_slot.is_some()
        && target.vendor_slot == provider.named_slot
        && let Some(sub) = match_subrank(
            model_id,
            &target.bare,
            &target.bare_lower,
            target.bare_stripped.as_deref(),
        )
    {
        let rank = (2, 0, sub);
        if best.is_none_or(|prev| rank < prev) {
            best = Some(rank);
        }
    }

    if let Some(lab_idx) = provider.lab_idx
        && let Some(sub) = match_subrank(
            model_id,
            &target.bare,
            &target.bare_lower,
            target.bare_stripped.as_deref(),
        )
    {
        let rank = (3, lab_idx, sub);
        if best.is_none_or(|prev| rank < prev) {
            best = Some(rank);
        }
    }

    best
}

struct ProvidersMapSeed<'a> {
    plan: &'a BatchLookupPlan,
    states: &'a mut [TargetMatchState],
    actions: &'a mut Vec<MatchAction>,
}

impl<'de> DeserializeSeed<'de> for ProvidersMapSeed<'_> {
    type Value = ();
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for ProvidersMapSeed<'_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("providers JSON object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut provider_seq = 0_usize;
        while let Some(provider_match) =
            map.next_key_seed(StrKeySeed(|k: &str| self.plan.classify_provider(k)))?
        {
            map.next_value_seed(ProviderModelsMapSeed {
                plan: self.plan,
                provider_match,
                provider_seq,
                states: self.states,
                actions: self.actions,
            })?;
            provider_seq += 1;
        }
        Ok(())
    }
}

struct ProviderModelsMapSeed<'a> {
    plan: &'a BatchLookupPlan,
    provider_match: ProviderMatch,
    provider_seq: usize,
    states: &'a mut [TargetMatchState],
    actions: &'a mut Vec<MatchAction>,
}

impl<'de> DeserializeSeed<'de> for ProviderModelsMapSeed<'_> {
    type Value = ();
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for ProviderModelsMapSeed<'_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("provider models JSON object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while map
            .next_key_seed(StrKeySeed(|model_id: &str| {
                collect_model_actions(
                    self.plan,
                    self.provider_match,
                    self.provider_seq,
                    model_id,
                    self.states,
                    self.actions,
                );
            }))?
            .is_some()
        {
            let Some((&last_action, rest_actions)) = self.actions.split_last() else {
                let _ = map.next_value::<IgnoredAny>()?;
                continue;
            };
            let card: ModelCard = map.next_value()?;
            for &action in rest_actions {
                apply_match_action(self.states, action, card.clone());
            }
            apply_match_action(self.states, last_action, card);
        }
        Ok(())
    }
}

fn collect_model_actions(
    plan: &BatchLookupPlan,
    provider_match: ProviderMatch,
    provider_seq: usize,
    model_id: &str,
    states: &mut [TargetMatchState],
    actions: &mut Vec<MatchAction>,
) {
    actions.clear();
    let Some(target_indices) = plan.candidate_models.get(model_id) else {
        return;
    };
    for &target_idx in target_indices {
        let Some(target) = plan.targets[target_idx].as_ref() else {
            continue;
        };
        let state = &mut states[target_idx];
        if let Some(rank) = evaluate_tiered_rank(target, provider_match, model_id) {
            if state
                .best_tiered
                .as_ref()
                .is_none_or(|(prev_rank, _)| rank < *prev_rank)
            {
                actions.push(MatchAction::Tiered { target_idx, rank });
            }
            continue;
        }
        if state.best_tiered.is_some() {
            continue;
        }
        let is_exact = model_id == target.model;
        let is_bare = model_id == target.bare;
        if !is_exact && !is_bare {
            continue;
        }
        match &state.tier4 {
            Tier4State::Empty => actions.push(MatchAction::Tier4 {
                target_idx,
                provider_seq,
                is_exact_model: is_exact,
            }),
            Tier4State::Unique {
                provider_seq: prev_seq,
                is_exact_model,
                ..
            } => {
                if *prev_seq == provider_seq {
                    if is_exact && !*is_exact_model {
                        actions.push(MatchAction::Tier4 {
                            target_idx,
                            provider_seq,
                            is_exact_model: true,
                        });
                    }
                } else {
                    state.tier4 = Tier4State::Ambiguous;
                }
            }
            Tier4State::Ambiguous => {}
        }
    }
}

fn apply_match_action(states: &mut [TargetMatchState], action: MatchAction, card: ModelCard) {
    match action {
        MatchAction::Tiered { target_idx, rank } => {
            let state = &mut states[target_idx];
            state.best_tiered = Some((rank, card));
            state.tier4 = Tier4State::Empty;
        }
        MatchAction::Tier4 {
            target_idx,
            provider_seq,
            is_exact_model,
        } => {
            states[target_idx].tier4 = Tier4State::Unique {
                provider_seq,
                is_exact_model,
                card: Box::new(card),
            };
        }
    }
}

fn split_vendor_prefix(model: &str) -> (Option<&str>, &str) {
    match model.split_once('/') {
        Some((vendor, rest)) if !vendor.is_empty() && !rest.is_empty() => (Some(vendor), rest),
        _ => (None, model),
    }
}

fn normalize_vendor_alias(vendor: &str) -> Cow<'_, str> {
    let lower = vendor.trim().to_ascii_lowercase();
    match lower.as_str() {
        "x-ai" | "xai" => Cow::Borrowed("xai"),
        "z-ai" | "zhipu" | "zhipuai" => Cow::Borrowed("zhipuai"),
        "moonshot" | "moonshotai" => Cow::Borrowed("moonshotai"),
        "google" | "gemini" => Cow::Borrowed("google"),
        "openai" => Cow::Borrowed("openai"),
        "anthropic" => Cow::Borrowed("anthropic"),
        "deepseek" => Cow::Borrowed("deepseek"),
        "qwen" => Cow::Borrowed("qwen"),
        "minimax" => Cow::Borrowed("minimax"),
        "mistral" | "mistralai" => Cow::Borrowed("mistral"),
        "meta" | "meta-llama" => Cow::Borrowed("meta-llama"),
        _ => Cow::Owned(lower),
    }
}

fn strip_date_or_tag_suffix(model: &str) -> Option<&str> {
    let base = model.split('@').next().unwrap_or(model);
    if base != model && !base.is_empty() {
        return Some(base);
    }
    // Strip trailing `-YYYYMMDD` or `-YYYY-MM-DD`.
    if let Some((prefix, suffix)) = base.rsplit_once('-')
        && suffix.len() == 8
        && suffix.bytes().all(|b| b.is_ascii_digit())
        && !prefix.is_empty()
    {
        return Some(prefix);
    }
    if base.len() > 11 {
        let split_at = base.len() - 11;
        let (prefix, tail) = base.split_at(split_at);
        let bytes = tail.as_bytes();
        if bytes[0] == b'-'
            && bytes[5] == b'-'
            && bytes[8] == b'-'
            && bytes[1..5].iter().all(u8::is_ascii_digit)
            && bytes[6..8].iter().all(u8::is_ascii_digit)
            && bytes[9..11].iter().all(u8::is_ascii_digit)
            && !prefix.is_empty()
        {
            return Some(prefix);
        }
    }
    None
}

fn infer_provider_key(
    kind: Option<ConfiguredProviderKind>,
    base_url: Option<&str>,
) -> Option<&'static str> {
    if let Some(url) = base_url.and_then(|raw| reqwest::Url::parse(raw).ok())
        && let Some(host) = url.host_str()
    {
        let host = host.to_ascii_lowercase();
        if host == "api.openai.com" || host.ends_with(".openai.com") || host == "chatgpt.com" {
            return Some("openai");
        }
        if host == "api.anthropic.com" || host.ends_with(".anthropic.com") {
            return Some("anthropic");
        }
        if host == "openrouter.ai" || host.ends_with(".openrouter.ai") {
            return Some("openrouter");
        }
        if host == "api.deepseek.com" || host.ends_with(".deepseek.com") {
            return Some("deepseek");
        }
        if host == "api.x.ai" || host.ends_with(".x.ai") {
            return Some("xai");
        }
        if host == "generativelanguage.googleapis.com" {
            return Some("google");
        }
        if host == "api.groq.com" {
            return Some("groq");
        }
        if host == "api.together.xyz" {
            return Some("togetherai");
        }
        if host == "api.fireworks.ai" {
            return Some("fireworks-ai");
        }
        if host == "api.mistral.ai" {
            return Some("mistral");
        }
        if host == "api.moonshot.cn" || host == "api.moonshot.ai" {
            return Some("moonshotai");
        }
    }
    match kind {
        Some(ConfiguredProviderKind::ChatGptPlan) => Some("openai"),
        Some(ConfiguredProviderKind::Anthropic) if base_url.is_none() => Some("anthropic"),
        Some(ConfiguredProviderKind::Gemini) if base_url.is_none() => Some("google"),
        _ => None,
    }
}

fn is_loopback_endpoint(base_url: Option<&str>) -> bool {
    let Some(url) = base_url.and_then(|raw| reqwest::Url::parse(raw).ok()) else {
        return false;
    };
    matches!(
        url.host_str(),
        Some("localhost" | "127.0.0.1" | "::1" | "[::1]")
    )
}
