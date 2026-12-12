//! Deterministic model-card resolution, provider inference, and field merging.

use super::{ModelCardLookupContext, ModelCardWindowSource, ModelCardsIndex, ResolvedModelCard};
use crate::config::ConfiguredProviderKind;
use merry::providers::ModelCard;
use std::{borrow::Cow, collections::BTreeMap};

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

pub(super) fn resolve_card(
    index: &ModelCardsIndex,
    model: &str,
    ctx: ModelCardLookupContext<'_>,
) -> Option<ResolvedModelCard> {
    let provider_card = ctx.provider_card.filter(|card| !card.is_empty());
    let registry_card = if is_loopback_endpoint(ctx.base_url) {
        None
    } else {
        lookup_registry_card(index, model, ctx.provider_kind, ctx.base_url)
    };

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
                card: primary.merge_fallback(fallback),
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
            card: fallback.clone(),
        }),
        (None, None) => None,
    }
}

fn lookup_registry_card<'a>(
    index: &'a ModelCardsIndex,
    raw_model: &str,
    kind: Option<ConfiguredProviderKind>,
    base_url: Option<&str>,
) -> Option<&'a ModelCard> {
    let model = raw_model.trim();
    if model.is_empty() || index.providers.is_empty() {
        return None;
    }

    // 1. Exact match under inferred provider key (host / provider kind).
    if let Some(inferred) = infer_provider_key(kind, base_url)
        && let Some(models) = index.providers.get(inferred)
        && let Some(card) = find_in_provider_models(models, model)
    {
        return Some(card);
    }

    // 2. Vendor-prefixed model ID (`vendor/model`, e.g. `anthropic/claude-opus-4-6`).
    let (prefix, bare) = split_vendor_prefix(model);
    if let Some(vendor) = prefix {
        let vendor_key = normalize_vendor_alias(vendor);
        if let Some(models) = index.providers.get(vendor_key.as_ref())
            && let Some(card) = find_in_provider_models(models, bare)
        {
            return Some(card);
        }
    }

    // 3. Deterministic canonical lab priority scan for bare / normalized IDs.
    for lab in CANONICAL_LABS {
        if let Some(models) = index.providers.get(*lab)
            && let Some(card) = find_in_provider_models(models, bare)
        {
            return Some(card);
        }
    }

    // 4. Full-table fallback ONLY when exact model ID matches uniquely across
    //    the registry (prevents arbitrary alphabetical third-party mismatch).
    let mut unique: Option<&ModelCard> = None;
    for models in index.providers.values() {
        if let Some(card) = models.get(model).or_else(|| models.get(bare)) {
            if unique.is_some() {
                return None;
            }
            unique = Some(card);
        }
    }
    unique
}

fn find_in_provider_models<'a>(
    models: &'a BTreeMap<String, ModelCard>,
    model: &str,
) -> Option<&'a ModelCard> {
    if let Some(card) = models.get(model) {
        return Some(card);
    }
    let lower = model.to_ascii_lowercase();
    if let Some(card) = models.get(&lower) {
        return Some(card);
    }
    if let Some(stripped) = strip_date_or_tag_suffix(&lower)
        && let Some(card) = models.get(stripped)
    {
        return Some(card);
    }
    None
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
