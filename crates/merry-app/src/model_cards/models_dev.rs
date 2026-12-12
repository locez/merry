//! Tolerant streaming parser converting `https://models.dev/api.json` payloads
//! directly into Merry's pruned `model-cards.json` `"providers"` entries.

use super::store::{StrKeySeed, write_model_entry, write_provider_open};
use merry::providers::{
    ModelCard, ModelCost, ModelModalities, ModelStatus, ReasoningCapability, ReasoningEffort,
    TokenCostMicros,
};
use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use std::{
    collections::HashSet,
    fmt,
    io::{self, Read, Write},
    num::NonZeroU64,
};
use tokio_util::sync::CancellationToken;

const MAX_PROVIDERS: usize = 512;
const MAX_TOTAL_MODELS: usize = 30_000;

#[cfg_attr(test, derive(Debug))]
pub(super) enum StreamParseError {
    Cancelled,
    Write(io::Error),
    Payload(String),
}

macro_rules! ignore_non_map_values {
    () => {
        fn visit_bool<E>(self, _: bool) -> Result<(), E> {
            Ok(())
        }
        fn visit_i64<E>(self, _: i64) -> Result<(), E> {
            Ok(())
        }
        fn visit_u64<E>(self, _: u64) -> Result<(), E> {
            Ok(())
        }
        fn visit_f64<E>(self, _: f64) -> Result<(), E> {
            Ok(())
        }
        fn visit_str<E>(self, _: &str) -> Result<(), E> {
            Ok(())
        }
        fn visit_unit<E>(self) -> Result<(), E> {
            Ok(())
        }
        fn visit_none<E>(self) -> Result<(), E> {
            Ok(())
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(())
        }
    };
}

/// Streams a `models.dev/api.json` payload from `reader` and writes pruned
/// `"<provider>":{ "<model_id>": <ModelCard>, ... }` entries directly into
/// `writer`, returning the total number of written models.
pub(super) fn stream_models_dev_to_writer<R: Read, W: Write>(
    reader: R,
    writer: &mut W,
    cancel: &CancellationToken,
) -> Result<usize, StreamParseError> {
    let mut write_error: Option<io::Error> = None;
    let mut cancelled = false;
    let mut de = serde_json::Deserializer::from_reader(reader);
    let parsed = ModelsDevRootSeed {
        writer,
        cancel,
        write_error: &mut write_error,
        cancelled: &mut cancelled,
    }
    .deserialize(&mut de)
    .and_then(|count| {
        de.end()?;
        Ok(count)
    });

    if cancelled {
        return Err(StreamParseError::Cancelled);
    }
    if let Some(error) = write_error {
        return Err(StreamParseError::Write(error));
    }
    parsed.map_err(|error| StreamParseError::Payload(format!("malformed JSON: {error}")))
}

struct ModelsDevRootSeed<'a, W> {
    writer: &'a mut W,
    cancel: &'a CancellationToken,
    write_error: &'a mut Option<io::Error>,
    cancelled: &'a mut bool,
}

impl<'de, W: Write> DeserializeSeed<'de> for ModelsDevRootSeed<'_, W> {
    type Value = usize;
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<usize, D::Error> {
        d.deserialize_map(self)
    }
}

impl<'de, W: Write> Visitor<'de> for ModelsDevRootSeed<'_, W> {
    type Value = usize;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("top-level JSON object keyed by provider")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<usize, A::Error> {
        let mut seen_providers: HashSet<String> = HashSet::new();
        let mut seen_models: HashSet<String> = HashSet::new();
        let mut total_models = 0_usize;
        let mut first_provider = true;

        while let Some(provider_key) = map.next_key::<String>()? {
            if self.cancel.is_cancelled() {
                *self.cancelled = true;
                return Err(de::Error::custom("cancelled"));
            }
            let normalized_provider = provider_key.trim().to_ascii_lowercase();
            if normalized_provider.is_empty()
                || seen_providers.len() >= MAX_PROVIDERS
                || total_models >= MAX_TOTAL_MODELS
                || seen_providers.contains(&normalized_provider)
            {
                let _ = map.next_value::<IgnoredAny>()?;
                continue;
            }

            seen_models.clear();
            let mut wrote_open = false;
            map.next_value_seed(ProviderObjectSeed {
                normalized_provider: &normalized_provider,
                writer: self.writer,
                write_error: self.write_error,
                first_provider: &mut first_provider,
                wrote_open: &mut wrote_open,
                seen_models: &mut seen_models,
                total_models: &mut total_models,
            })?;

            if wrote_open {
                if let Err(err) = self.writer.write_all(b"}") {
                    *self.write_error = Some(err);
                    return Err(de::Error::custom("write error"));
                }
                seen_providers.insert(normalized_provider);
            }
        }
        Ok(total_models)
    }
}

struct ProviderObjectSeed<'a, W> {
    normalized_provider: &'a str,
    writer: &'a mut W,
    write_error: &'a mut Option<io::Error>,
    first_provider: &'a mut bool,
    wrote_open: &'a mut bool,
    seen_models: &'a mut HashSet<String>,
    total_models: &'a mut usize,
}

impl<'de, W: Write> DeserializeSeed<'de> for ProviderObjectSeed<'_, W> {
    type Value = ();
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de, W: Write> Visitor<'de> for ProviderObjectSeed<'_, W> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("provider entry JSON value")
    }
    ignore_non_map_values!();

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while let Some(is_models) = map.next_key_seed(StrKeySeed(|k: &str| k == "models"))? {
            if is_models {
                map.next_value_seed(ModelsMapSeed {
                    normalized_provider: self.normalized_provider,
                    writer: self.writer,
                    write_error: self.write_error,
                    first_provider: self.first_provider,
                    wrote_open: self.wrote_open,
                    seen_models: self.seen_models,
                    total_models: self.total_models,
                })?;
            } else {
                let _ = map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(())
    }
}

struct ModelsMapSeed<'a, W> {
    normalized_provider: &'a str,
    writer: &'a mut W,
    write_error: &'a mut Option<io::Error>,
    first_provider: &'a mut bool,
    wrote_open: &'a mut bool,
    seen_models: &'a mut HashSet<String>,
    total_models: &'a mut usize,
}

impl<'de, W: Write> DeserializeSeed<'de> for ModelsMapSeed<'_, W> {
    type Value = ();
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de, W: Write> Visitor<'de> for ModelsMapSeed<'_, W> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("models JSON value")
    }
    ignore_non_map_values!();

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while let Some(model_id) = map.next_key::<String>()? {
            let trimmed_id = model_id.trim();
            if trimmed_id.is_empty()
                || *self.total_models >= MAX_TOTAL_MODELS
                || self.seen_models.contains(trimmed_id)
            {
                let _ = map.next_value::<IgnoredAny>()?;
                continue;
            }
            let model_val: Value = map.next_value()?;
            let Some(card) = parse_model_entry(&model_val) else {
                continue;
            };
            let first_model = !*self.wrote_open;
            if let Err(err) = (|| -> io::Result<()> {
                if first_model {
                    write_provider_open(
                        self.writer,
                        self.normalized_provider,
                        *self.first_provider,
                    )?;
                    *self.wrote_open = true;
                    *self.first_provider = false;
                }
                write_model_entry(self.writer, trimmed_id, &card, first_model)
            })() {
                *self.write_error = Some(err);
                return Err(de::Error::custom("write error"));
            }
            self.seen_models.insert(trimmed_id.to_owned());
            *self.total_models += 1;
        }
        Ok(())
    }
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
