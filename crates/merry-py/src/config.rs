//! Typed provider, compaction, and interactive-settings boundary parsing for `merry-py`.

use crate::error;
use merry::{
    CitationCompactionPolicy, CompactionConfig, CompactionPrompt, GenerationConfig,
    InteractiveSettingsUpdate, ParallelToolCalls, ReasoningEffort, RuntimeModelRole, ServiceTier,
    providers::{
        AnthropicProviderConfig, ConfiguredModelProvider, OpenAiProtocol, OpenAiProviderConfig,
    },
};
use pyo3::PyErr;
use serde::{Deserialize, Deserializer};
use std::num::{NonZeroU64, NonZeroUsize};

/// Distinguishes configuration validation errors from provider construction errors
/// so the Python boundary preserves `MerryConfigError` vs `MerryProviderError`.
pub(crate) enum ProviderBuildError {
    Config(String),
    Provider(String),
}

impl ProviderBuildError {
    pub(crate) fn into_py_err(self) -> PyErr {
        match self {
            Self::Config(message) => error::config_message_to_py(message),
            Self::Provider(message) => error::provider_message_to_py(message),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeGenerationConfig {
    max_output_tokens: Option<u64>,
    parallel_tool_calls: Option<String>,
    reasoning_effort: Option<String>,
    service_tier: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeCompactionPolicy {
    retained_model_turns: Option<usize>,
    target_output_tokens: Option<u64>,
    max_accepted_output_bytes: Option<usize>,
    one_shot_retained_tool_exchanges: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeCompactionPrompt {
    instructions: Option<String>,
    user_context: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeCompactionConfig {
    enabled: bool,
    reasoning_effort: Option<String>,
    retained_model_turns: Option<usize>,
    target_output_tokens: Option<u64>,
    max_accepted_output_bytes: Option<usize>,
    one_shot_retained_tool_exchanges: Option<usize>,
    trigger_threshold_percent: Option<u8>,
    prompt: Option<NativeCompactionPrompt>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum NativeProviderConfig {
    OpenaiCompatible {
        api_key: String,
        model: String,
        base_url: Option<String>,
        protocol: Option<String>,
        context_window_tokens: Option<u64>,
    },
    Anthropic {
        api_key: String,
        model: String,
        base_url: Option<String>,
        context_window_tokens: Option<u64>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeInteractiveSettingsUpdate {
    #[serde(default, deserialize_with = "deserialize_optional_nullable")]
    context_window_tokens: Option<Option<u64>>,
    generation: Option<NativeGenerationConfig>,
    compaction: Option<NativeCompactionConfig>,
    #[serde(default, deserialize_with = "deserialize_optional_nullable")]
    compaction_provider: Option<Option<NativeProviderConfig>>,
    max_parallel_tool_calls: Option<usize>,
}

/// Distinguishes omitted JSON fields (`None`) from explicit JSON `null` (`Some(None)`).
fn deserialize_optional_nullable<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

pub(crate) fn parse_compaction_policy(payload: &str) -> Result<CitationCompactionPolicy, String> {
    let wire = serde_json::from_str::<NativeCompactionPolicy>(payload)
        .map_err(|error| format!("compaction policy payload is invalid: {error}"))?;
    build_compaction_policy(
        wire.retained_model_turns,
        wire.target_output_tokens,
        wire.max_accepted_output_bytes,
        wire.one_shot_retained_tool_exchanges,
    )
}

pub(crate) fn parse_compaction_config(payload: &str) -> Result<CompactionConfig, String> {
    let wire = serde_json::from_str::<NativeCompactionConfig>(payload)
        .map_err(|error| format!("compaction config payload is invalid: {error}"))?;
    build_compaction_config(wire)
}

fn build_compaction_policy(
    retained_model_turns: Option<usize>,
    target_output_tokens: Option<u64>,
    max_accepted_output_bytes: Option<usize>,
    one_shot_retained_tool_exchanges: Option<usize>,
) -> Result<CitationCompactionPolicy, String> {
    let defaults = CitationCompactionPolicy::default();
    let policy = CitationCompactionPolicy::new(
        target_output_tokens.or_else(|| defaults.target_output_tokens()),
        max_accepted_output_bytes.or_else(|| defaults.max_accepted_output_bytes()),
        retained_model_turns.unwrap_or_else(|| defaults.retained_model_turns()),
    )
    .map_err(|error| error.to_string())?;
    Ok(policy.with_one_shot_retained_tool_exchanges(
        one_shot_retained_tool_exchanges
            .unwrap_or_else(|| defaults.one_shot_retained_tool_exchanges()),
    ))
}

fn build_compaction_config(wire: NativeCompactionConfig) -> Result<CompactionConfig, String> {
    let policy = build_compaction_policy(
        wire.retained_model_turns,
        wire.target_output_tokens,
        wire.max_accepted_output_bytes,
        wire.one_shot_retained_tool_exchanges,
    )?;
    let reasoning = wire
        .reasoning_effort
        .as_deref()
        .map(ReasoningEffort::new)
        .transpose()
        .map_err(|error| error.to_string())?;
    let mut config = if wire.enabled {
        CompactionConfig::enabled(policy)
    } else {
        CompactionConfig::disabled().with_policy(policy)
    }
    .with_reasoning_effort(reasoning);
    if let Some(percent) = wire.trigger_threshold_percent {
        config = config
            .with_trigger_threshold_percent(percent)
            .map_err(|error| error.to_string())?;
    }
    if let Some(prompt_wire) = wire.prompt {
        let mut prompt = match prompt_wire.instructions {
            Some(instructions) => {
                CompactionPrompt::custom(instructions).map_err(|error| error.to_string())?
            }
            None => CompactionPrompt::default(),
        };
        if let Some(user_context) = prompt_wire.user_context {
            prompt = prompt
                .with_user_context(user_context)
                .map_err(|error| error.to_string())?;
        }
        config = config.with_prompt(prompt);
    }
    Ok(config)
}

pub(crate) fn build_openai_compatible_provider(
    api_key: &str,
    model: &str,
    base_url: Option<&str>,
    protocol: Option<&str>,
    context_window_tokens: Option<u64>,
) -> Result<ConfiguredModelProvider, ProviderBuildError> {
    let mut provider_config = OpenAiProviderConfig::new(api_key)
        .map_err(|error| ProviderBuildError::Provider(error.to_string()))?;
    if let Some(base_url) = base_url {
        provider_config = provider_config
            .with_base_url(base_url)
            .map_err(|error| ProviderBuildError::Provider(error.to_string()))?;
    }
    if let Some(protocol) = protocol {
        let parsed = match protocol {
            "responses" => OpenAiProtocol::Responses,
            "chat_completions" | "chat-completions" => OpenAiProtocol::ChatCompletions,
            _ => {
                return Err(ProviderBuildError::Config(format!(
                    "unsupported OpenAI-compatible protocol: {protocol}"
                )));
            }
        };
        provider_config = provider_config.with_protocol(parsed);
    }
    if let Some(tokens) = context_window_tokens {
        let tokens = NonZeroU64::new(tokens).ok_or_else(|| {
            ProviderBuildError::Config("context_window_tokens must be greater than zero".to_owned())
        })?;
        provider_config = provider_config.with_context_window_tokens(tokens);
    }
    merry::providers::openai_compatible()
        .provider_config(provider_config)
        .model_name(model)
        .map_err(|error| ProviderBuildError::Provider(error.to_string()))?
        .build()
        .map_err(|error| ProviderBuildError::Provider(error.to_string()))
}

pub(crate) fn build_anthropic_provider(
    api_key: &str,
    model: &str,
    base_url: Option<&str>,
    context_window_tokens: Option<u64>,
) -> Result<ConfiguredModelProvider, ProviderBuildError> {
    let mut provider_config = AnthropicProviderConfig::new(api_key)
        .map_err(|error| ProviderBuildError::Provider(error.to_string()))?;
    if let Some(base_url) = base_url {
        provider_config = provider_config
            .with_base_url(base_url)
            .map_err(|error| ProviderBuildError::Provider(error.to_string()))?;
    }
    if let Some(tokens) = context_window_tokens {
        let tokens = NonZeroU64::new(tokens).ok_or_else(|| {
            ProviderBuildError::Config("context_window_tokens must be greater than zero".to_owned())
        })?;
        provider_config = provider_config.with_context_window_tokens(tokens);
    }
    merry::providers::anthropic()
        .provider_config(provider_config)
        .model_name(model)
        .map_err(|error| ProviderBuildError::Provider(error.to_string()))?
        .build()
        .map_err(|error| ProviderBuildError::Provider(error.to_string()))
}

fn build_provider_from_wire(
    wire: NativeProviderConfig,
) -> Result<ConfiguredModelProvider, ProviderBuildError> {
    match wire {
        NativeProviderConfig::OpenaiCompatible {
            api_key,
            model,
            base_url,
            protocol,
            context_window_tokens,
        } => build_openai_compatible_provider(
            &api_key,
            &model,
            base_url.as_deref(),
            protocol.as_deref(),
            context_window_tokens,
        ),
        NativeProviderConfig::Anthropic {
            api_key,
            model,
            base_url,
            context_window_tokens,
        } => build_anthropic_provider(&api_key, &model, base_url.as_deref(), context_window_tokens),
    }
}

pub(crate) fn parse_interactive_settings_update(
    payload: &str,
) -> Result<InteractiveSettingsUpdate, ProviderBuildError> {
    let wire =
        serde_json::from_str::<NativeInteractiveSettingsUpdate>(payload).map_err(|error| {
            ProviderBuildError::Config(format!("interactive settings payload is invalid: {error}"))
        })?;
    let mut update = InteractiveSettingsUpdate::default();
    if let Some(tokens_opt) = wire.context_window_tokens {
        let parsed = tokens_opt
            .map(|value| {
                NonZeroU64::new(value).ok_or_else(|| {
                    ProviderBuildError::Config(
                        "context_window_tokens must be greater than zero".to_owned(),
                    )
                })
            })
            .transpose()?;
        update = update.with_context_window_tokens(parsed);
    }
    if let Some(generation) = wire.generation {
        let parallel = match generation.parallel_tool_calls.as_deref() {
            None | Some("auto") => ParallelToolCalls::Auto,
            Some("enabled") => ParallelToolCalls::Enabled,
            Some("disabled") => ParallelToolCalls::Disabled,
            Some(other) => {
                return Err(ProviderBuildError::Config(format!(
                    "unsupported parallel_tool_calls mode: {other}"
                )));
            }
        };
        let reasoning = generation
            .reasoning_effort
            .as_deref()
            .map(ReasoningEffort::new)
            .transpose()
            .map_err(|error| ProviderBuildError::Config(error.to_string()))?;
        let tier = generation
            .service_tier
            .as_deref()
            .map(ServiceTier::new)
            .transpose()
            .map_err(|error| ProviderBuildError::Config(error.to_string()))?;
        let config = GenerationConfig::new(generation.max_output_tokens, false)
            .map_err(|error| ProviderBuildError::Config(error.to_string()))?
            .with_parallel_tool_calls(parallel)
            .with_reasoning_effort(reasoning)
            .with_service_tier(tier);
        update = update.with_generation_config(config);
    }
    if let Some(compaction) = wire.compaction {
        let config = build_compaction_config(compaction).map_err(ProviderBuildError::Config)?;
        update = update.with_automatic_compaction(config);
    }
    if let Some(provider_opt) = wire.compaction_provider {
        let role_model = provider_opt
            .map(|provider_wire| {
                build_provider_from_wire(provider_wire)
                    .map(ConfiguredModelProvider::into_interactive_model)
            })
            .transpose()?;
        update = update.with_role_model(RuntimeModelRole::ContextCompaction, role_model);
    }
    if let Some(limit) = wire.max_parallel_tool_calls {
        let limit = NonZeroUsize::new(limit).ok_or_else(|| {
            ProviderBuildError::Config(
                "max_parallel_tool_calls must be greater than zero".to_owned(),
            )
        })?;
        update = update.with_max_parallel_tool_calls(limit);
    }
    Ok(update)
}
