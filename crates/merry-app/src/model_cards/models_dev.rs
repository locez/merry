//! Tolerant parser converting `https://models.dev/api.json` payloads into
//! Merry's pruned `ModelCard` index.

use super::ModelCardsError;
use merry::providers::{
    ModelCard, ModelCost, ModelModalities, ModelStatus, ReasoningCapability, ReasoningEffort,
    TokenCostMicros,
};
use serde_json::Value;
use std::{collections::BTreeMap, num::NonZeroU64};

const MAX_PROVIDERS: usize = 512;
const MAX_TOTAL_MODELS: usize = 30_000;

/// Parses a `models.dev/api.json` payload into `provider_key -> model_id -> ModelCard`.
pub(super) fn parse_models_dev_api_json(
    bytes: &[u8],
) -> Result<BTreeMap<String, BTreeMap<String, ModelCard>>, ModelCardsError> {
    let root: Value = serde_json::from_slice(bytes)
        .map_err(|error| ModelCardsError::Payload(format!("malformed JSON: {error}")))?;
    let Some(providers_obj) = root.as_object() else {
        return Err(ModelCardsError::Payload(
            "expected top-level JSON object keyed by provider".to_owned(),
        ));
    };

    let mut providers = BTreeMap::new();
    let mut total_models = 0_usize;

    for (provider_key, provider_val) in providers_obj.iter().take(MAX_PROVIDERS) {
        let Some(models_obj) = provider_val.get("models").and_then(Value::as_object) else {
            continue;
        };
        let normalized_provider = provider_key.trim().to_ascii_lowercase();
        if normalized_provider.is_empty() {
            continue;
        }
        let mut parsed_models = BTreeMap::new();
        for (model_id, model_val) in models_obj {
            if total_models >= MAX_TOTAL_MODELS {
                break;
            }
            let trimmed_id = model_id.trim();
            if trimmed_id.is_empty() {
                continue;
            }
            if let Some(card) = parse_model_entry(model_val) {
                parsed_models.insert(trimmed_id.to_owned(), card);
                total_models += 1;
            }
        }
        if !parsed_models.is_empty() {
            providers.insert(normalized_provider, parsed_models);
        }
    }

    Ok(providers)
}

fn parse_model_entry(val: &Value) -> Option<ModelCard> {
    let obj = val.as_object()?;
    let options = obj.get("options").and_then(Value::as_object);
    let capabilities = obj.get("capabilities").and_then(Value::as_object);

    let display_name = obj
        .get("name")
        .and_then(Value::as_str)
        .and_then(ModelCard::sanitize_display_name);

    let limit = obj.get("limit").and_then(Value::as_object);
    let context_window = limit
        .and_then(|l| l.get("context"))
        .and_then(as_nonzero_u64);
    let max_input_tokens = limit.and_then(|l| l.get("input")).and_then(as_nonzero_u64);
    let max_output_tokens = limit.and_then(|l| l.get("output")).and_then(as_nonzero_u64);

    let reasoning = parse_reasoning(obj, options, capabilities);

    let modalities = obj.get("modalities").and_then(Value::as_object);
    let input_modalities = modalities
        .and_then(|m| m.get("input"))
        .and_then(parse_modalities);
    let output_modalities = modalities
        .and_then(|m| m.get("output"))
        .and_then(parse_modalities);

    let flag = |key: &str| {
        obj.get(key)
            .and_then(Value::as_bool)
            .or_else(|| options.and_then(|o| o.get(key)).and_then(Value::as_bool))
            .or_else(|| {
                capabilities
                    .and_then(|c| c.get(key))
                    .and_then(Value::as_bool)
            })
    };

    let supports_tool_call = flag("tool_call");
    let supports_structured_output = flag("structured_output");
    let supports_attachments = flag("attachment");
    let cost = obj.get("cost").and_then(parse_cost);
    let status = obj
        .get("status")
        .and_then(Value::as_str)
        .and_then(ModelStatus::parse);

    let card = ModelCard {
        display_name,
        context_window,
        max_input_tokens,
        max_output_tokens,
        reasoning,
        input_modalities,
        output_modalities,
        supports_tool_call,
        supports_structured_output,
        supports_attachments,
        cost,
        status,
    };
    (!card.is_empty()).then_some(card)
}

fn parse_reasoning(
    obj: &serde_json::Map<String, Value>,
    options: Option<&serde_json::Map<String, Value>>,
    capabilities: Option<&serde_json::Map<String, Value>>,
) -> Option<ReasoningCapability> {
    let raw_reasoning = capabilities
        .and_then(|c| c.get("reasoning"))
        .or_else(|| obj.get("reasoning"))
        .or_else(|| options.and_then(|o| o.get("reasoning")));

    let mut supported = match raw_reasoning {
        Some(Value::Bool(flag)) => Some(*flag),
        Some(Value::Object(map)) => map.get("supported").and_then(Value::as_bool).or(Some(true)),
        _ => None,
    };

    let mut supported_efforts = Vec::new();
    let mut default_effort = None;

    let effort_sources = [
        raw_reasoning
            .and_then(Value::as_object)
            .and_then(|m| m.get("effort")),
        obj.get("reasoning_options")
            .and_then(Value::as_object)
            .and_then(|m| m.get("effort")),
        obj.get("reasoning_options"),
        obj.get("supported_reasoning_levels"),
    ];
    for source in effort_sources.into_iter().flatten() {
        collect_efforts(source, &mut supported_efforts);
        if default_effort.is_none()
            && let Some(raw_default) = source
                .as_object()
                .and_then(|m| m.get("default").or_else(|| m.get("default_effort")))
                .and_then(Value::as_str)
        {
            default_effort = ReasoningEffort::new(raw_default).ok();
        }
    }

    if default_effort.is_none()
        && let Some(raw_default) = raw_reasoning
            .and_then(Value::as_object)
            .and_then(|m| m.get("default").or_else(|| m.get("default_effort")))
            .and_then(Value::as_str)
    {
        default_effort = ReasoningEffort::new(raw_default).ok();
    }

    if supported.is_none() && (!supported_efforts.is_empty() || default_effort.is_some()) {
        supported = Some(true);
    }

    supported.map(|supported| {
        if supported {
            ReasoningCapability {
                supported: true,
                supported_efforts,
                default_effort,
            }
        } else {
            ReasoningCapability {
                supported: false,
                supported_efforts: Vec::new(),
                default_effort: None,
            }
        }
    })
}

fn collect_efforts(value: &Value, out: &mut Vec<ReasoningEffort>) {
    let Some(items) = value.as_array() else {
        return;
    };
    for item in items {
        let raw = item
            .as_str()
            .or_else(|| item.get("effort").and_then(Value::as_str));
        if let Some(effort) = raw.and_then(|text| ReasoningEffort::new(text).ok())
            && !out.contains(&effort)
        {
            out.push(effort);
        }
    }
}

fn parse_modalities(value: &Value) -> Option<ModelModalities> {
    let items = value.as_array()?;
    ModelModalities::from_labels(items.iter().filter_map(Value::as_str))
}

fn parse_cost(value: &Value) -> Option<ModelCost> {
    let obj = value.as_object()?;
    let read = |key: &str| {
        obj.get(key)
            .and_then(Value::as_f64)
            .and_then(TokenCostMicros::from_usd_per_million)
    };
    let cost = ModelCost {
        input: read("input"),
        output: read("output"),
        cache_read: read("cache_read"),
        cache_write: read("cache_write"),
        reasoning: read("reasoning"),
    };
    (!cost.is_empty()).then_some(cost)
}

fn as_nonzero_u64(value: &Value) -> Option<NonZeroU64> {
    value.as_u64().and_then(NonZeroU64::new)
}
