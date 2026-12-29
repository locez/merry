//! Provider, compaction, and interactive settings wire codecs for foreign bindings.

use crate::{
    AgentSettingsUpdate, CitationCompactionPolicy, CompactionConfig, RuntimeModelRole,
    providers::{ConfiguredModelProvider, ProviderExtraBody, ProviderHeaders},
};
use merry_core::HttpProxyPolicy;
use serde::{Deserialize, Deserializer};
use std::{
    collections::BTreeMap,
    num::{NonZeroU64, NonZeroUsize},
};

/// Distinguishes configuration validation failures, disabled optional features,
/// and provider construction failures when constructing providers across FFI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindingProviderBuildError {
    /// Invalid configuration input (e.g. unsupported protocol or zero tokens).
    Config(String),
    /// Required optional Cargo feature is compiled out.
    FeatureDisabled {
        /// Cargo feature name (e.g. `"anthropic"`).
        feature: &'static str,
        /// Human-readable capability label.
        capability: &'static str,
    },
    /// Provider adapter rejected the configuration (e.g. blank API key or URL).
    Provider(String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeGenerationConfig {
    max_output_tokens: Option<u64>,
    parallel_tool_calls: Option<String>,
    reasoning_effort: Option<String>,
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
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
enum NativeProxyPolicy {
    SystemEnv {},
    Disabled {},
    Explicit { url: String },
}

impl NativeProxyPolicy {
    fn into_merry(self) -> Result<HttpProxyPolicy, BindingProviderBuildError> {
        match self {
            Self::SystemEnv {} => Ok(HttpProxyPolicy::SystemEnv),
            Self::Disabled {} => Ok(HttpProxyPolicy::Disabled),
            Self::Explicit { url } => HttpProxyPolicy::explicit(url)
                .map_err(|error| BindingProviderBuildError::Config(error.to_string())),
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum NativeProviderConfig {
    OpenaiCompatible {
        api_key: String,
        model: String,
        base_url: Option<String>,
        protocol: Option<String>,
        service_tier: Option<String>,
        context_window_tokens: Option<u64>,
        proxy_policy: Option<NativeProxyPolicy>,
        headers: Option<BTreeMap<String, String>>,
        extra_body: Option<BTreeMap<String, serde_json::Value>>,
        files_api_enabled: Option<bool>,
    },
    Anthropic {
        api_key: String,
        model: String,
        base_url: Option<String>,
        speed: Option<String>,
        context_window_tokens: Option<u64>,
        proxy_policy: Option<NativeProxyPolicy>,
        headers: Option<BTreeMap<String, String>>,
        extra_body: Option<BTreeMap<String, serde_json::Value>>,
        files_api_enabled: Option<bool>,
    },
    Gemini {
        api_key: String,
        model: String,
        base_url: Option<String>,
        thinking_budget: Option<u32>,
        context_window_tokens: Option<u64>,
        proxy_policy: Option<NativeProxyPolicy>,
        headers: Option<BTreeMap<String, String>>,
        extra_body: Option<BTreeMap<String, serde_json::Value>>,
        files_api_enabled: Option<bool>,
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

/// Parses a JSON [`CitationCompactionPolicy`] override payload.
pub fn parse_compaction_policy(payload: &str) -> Result<CitationCompactionPolicy, String> {
    let wire = serde_json::from_str::<NativeCompactionPolicy>(payload)
        .map_err(|error| format!("compaction policy payload is invalid: {error}"))?;
    build_compaction_policy(
        wire.retained_model_turns,
        wire.target_output_tokens,
        wire.max_accepted_output_bytes,
        wire.one_shot_retained_tool_exchanges,
    )
}

/// Parses a JSON [`CompactionConfig`] payload.
pub fn parse_compaction_config(payload: &str) -> Result<CompactionConfig, String> {
    let wire = serde_json::from_str::<NativeCompactionConfig>(payload)
        .map_err(|error| format!("compaction config payload is invalid: {error}"))?;
    build_compaction_config(wire)
}

/// Builds a validated [`CitationCompactionPolicy`] from optional overrides.
pub(crate) fn build_compaction_policy(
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
    crate::binding::config::build_compaction_config(crate::binding::config::CompactionConfigInput {
        enabled: wire.enabled,
        reasoning_effort: wire.reasoning_effort,
        retained_model_turns: wire.retained_model_turns,
        target_output_tokens: wire.target_output_tokens,
        max_accepted_output_bytes: wire.max_accepted_output_bytes,
        one_shot_retained_tool_exchanges: wire.one_shot_retained_tool_exchanges,
        trigger_threshold_percent: wire.trigger_threshold_percent,
        prompt: wire
            .prompt
            .map(|prompt| crate::binding::config::CompactionPromptInput {
                instructions: prompt.instructions,
                user_context: prompt.user_context,
            }),
    })
}

/// Parses and validates a JSON object of custom HTTP headers into [`ProviderHeaders`].
pub fn parse_provider_headers_json(
    payload: &str,
) -> Result<ProviderHeaders, BindingProviderBuildError> {
    let entries = serde_json::from_str::<BTreeMap<String, String>>(payload).map_err(|error| {
        BindingProviderBuildError::Config(format!("provider headers payload is invalid: {error}"))
    })?;
    ProviderHeaders::new(entries)
        .map_err(|error| BindingProviderBuildError::Config(error.to_string()))
}

/// Parses and validates a JSON object of static request-body extensions into [`ProviderExtraBody`].
pub fn parse_provider_extra_body_json(
    payload: &str,
) -> Result<ProviderExtraBody, BindingProviderBuildError> {
    let fields =
        serde_json::from_str::<BTreeMap<String, serde_json::Value>>(payload).map_err(|error| {
            BindingProviderBuildError::Config(format!(
                "provider extra_body payload is invalid: {error}"
            ))
        })?;
    ProviderExtraBody::new(fields)
        .map_err(|error| BindingProviderBuildError::Config(error.to_string()))
}

#[cfg(any(
    feature = "openai-compatible",
    feature = "anthropic",
    feature = "gemini"
))]
fn parse_context_window(
    tokens: Option<u64>,
) -> Result<Option<NonZeroU64>, BindingProviderBuildError> {
    tokens
        .map(|v| {
            NonZeroU64::new(v).ok_or_else(|| {
                BindingProviderBuildError::Config(
                    "context_window_tokens must be greater than zero".to_owned(),
                )
            })
        })
        .transpose()
}

#[cfg(any(
    feature = "openai-compatible",
    feature = "anthropic",
    feature = "gemini"
))]
macro_rules! finish_wire_provider {
    ($builder:path, $cfg:expr, $model:expr, $base_url:expr, $ctx:expr, $proxy:expr, $files_api:expr, $headers:expr, $extra_body:expr $(, $fallible:ident)?) => {{
        let mut cfg = $cfg;
        if let Some(url) = $base_url {
            cfg = cfg
                .with_base_url(url)
                .map_err(|e| BindingProviderBuildError::Provider(e.to_string()))?;
        }
        if let Some(nz) = parse_context_window($ctx)? {
            cfg = cfg.with_context_window_tokens(nz);
        }
        if let Some(policy) = $proxy {
            cfg = cfg.with_proxy_policy(policy.clone());
        }
        if let Some(enabled) = $files_api {
            cfg = cfg.with_files_api_enabled(enabled);
        }
        if let Some(headers) = $headers {
            cfg = finish_wire_provider!(@ext cfg.with_headers(headers.clone()) $(, $fallible)?);
        }
        if let Some(extra_body) = $extra_body {
            cfg = finish_wire_provider!(@ext cfg.with_extra_body(extra_body.clone()) $(, $fallible)?);
        }
        $builder()
            .provider_config(cfg)
            .model_name($model)
            .map_err(|e| BindingProviderBuildError::Provider(e.to_string()))?
            .build()
            .map_err(|e| BindingProviderBuildError::Provider(e.to_string()))
    }};
    (@ext $expr:expr, fallible_ext) => {
        $expr.map_err(|e| BindingProviderBuildError::Config(e.to_string()))?
    };
    (@ext $expr:expr) => {
        $expr
    };
}

#[cfg(feature = "openai-compatible")]
// Internal helper shared by OpenAI-compatible and ChatGPT plan builders; flat args avoid a wrapper struct.
#[allow(clippy::too_many_arguments)]
fn finish_openai_provider(
    mut cfg: crate::providers::OpenAiProviderConfig,
    model: &str,
    base_url: Option<&str>,
    service_tier: Option<&str>,
    context_window_tokens: Option<u64>,
    proxy_policy: Option<&HttpProxyPolicy>,
    headers: Option<&ProviderHeaders>,
    extra_body: Option<&ProviderExtraBody>,
    files_api_enabled: Option<bool>,
) -> Result<ConfiguredModelProvider, BindingProviderBuildError> {
    if let Some(tier) = service_tier {
        let parsed = crate::providers::OpenAiServiceTier::new(tier)
            .map_err(|e| BindingProviderBuildError::Config(e.to_string()))?;
        cfg = cfg
            .with_service_tier(Some(parsed))
            .map_err(|e| BindingProviderBuildError::Config(e.to_string()))?;
    }
    finish_wire_provider!(
        crate::providers::openai_compatible,
        cfg,
        model,
        base_url,
        context_window_tokens,
        proxy_policy,
        files_api_enabled,
        headers,
        extra_body,
        fallible_ext
    )
}

/// Builds an OpenAI-compatible [`ConfiguredModelProvider`], failing closed when
/// the `openai-compatible` feature is disabled.
#[cfg(feature = "openai-compatible")]
// Keep binding builder ABI flat for PyO3/UniFFI callers without extra wrapper structs.
#[allow(clippy::too_many_arguments)]
pub fn build_openai_compatible_provider(
    api_key: &str,
    model: &str,
    base_url: Option<&str>,
    protocol: Option<&str>,
    service_tier: Option<&str>,
    context_window_tokens: Option<u64>,
    proxy_policy: Option<&HttpProxyPolicy>,
    headers: Option<&ProviderHeaders>,
    extra_body: Option<&ProviderExtraBody>,
    files_api_enabled: Option<bool>,
) -> Result<ConfiguredModelProvider, BindingProviderBuildError> {
    use crate::providers::{OpenAiProtocol, OpenAiProviderConfig};

    let mut cfg = OpenAiProviderConfig::new(api_key)
        .map_err(|e| BindingProviderBuildError::Provider(e.to_string()))?;
    if let Some(protocol) = protocol {
        let parsed = match protocol {
            "responses" => OpenAiProtocol::Responses,
            "chat_completions" | "chat-completions" => OpenAiProtocol::ChatCompletions,
            _ => {
                return Err(BindingProviderBuildError::Config(format!(
                    "unsupported OpenAI-compatible protocol: {protocol}"
                )));
            }
        };
        cfg = cfg
            .with_protocol(parsed)
            .map_err(|e| BindingProviderBuildError::Provider(e.to_string()))?;
    }
    finish_openai_provider(
        cfg,
        model,
        base_url,
        service_tier,
        context_window_tokens,
        proxy_policy,
        headers,
        extra_body,
        files_api_enabled,
    )
}

/// Fail-closed stub when the `openai-compatible` feature is disabled.
#[cfg(not(feature = "openai-compatible"))]
// Match the enabled-feature signature for binding callers.
#[allow(clippy::too_many_arguments)]
pub fn build_openai_compatible_provider(
    _api_key: &str,
    _model: &str,
    _base_url: Option<&str>,
    _protocol: Option<&str>,
    _service_tier: Option<&str>,
    _context_window_tokens: Option<u64>,
    _proxy_policy: Option<&HttpProxyPolicy>,
    _headers: Option<&ProviderHeaders>,
    _extra_body: Option<&ProviderExtraBody>,
    _files_api_enabled: Option<bool>,
) -> Result<ConfiguredModelProvider, BindingProviderBuildError> {
    Err(BindingProviderBuildError::FeatureDisabled {
        feature: "openai-compatible",
        capability: "OpenAI-compatible provider",
    })
}

/// Builds a Sign in with ChatGPT (SIWC) plan-usage [`ConfiguredModelProvider`],
/// failing closed when the `openai-compatible` feature is disabled.
#[cfg(feature = "openai-compatible")]
pub fn build_chatgpt_plan_provider(
    token_provider: std::sync::Arc<dyn crate::BearerTokenProvider>,
    model: &str,
    base_url: Option<&str>,
    service_tier: Option<&str>,
    context_window_tokens: Option<u64>,
    proxy_policy: Option<&HttpProxyPolicy>,
    files_api_enabled: Option<bool>,
) -> Result<ConfiguredModelProvider, BindingProviderBuildError> {
    let cfg = crate::providers::OpenAiProviderConfig::chatgpt_plan(token_provider)
        .map_err(|e| BindingProviderBuildError::Provider(e.to_string()))?;
    finish_openai_provider(
        cfg,
        model,
        base_url,
        service_tier,
        context_window_tokens,
        proxy_policy,
        None,
        None,
        files_api_enabled,
    )
}

/// Fail-closed stub when the `openai-compatible` feature is disabled.
#[cfg(not(feature = "openai-compatible"))]
pub fn build_chatgpt_plan_provider(
    _token_provider: std::sync::Arc<dyn crate::BearerTokenProvider>,
    _model: &str,
    _base_url: Option<&str>,
    _service_tier: Option<&str>,
    _context_window_tokens: Option<u64>,
    _proxy_policy: Option<&HttpProxyPolicy>,
    _files_api_enabled: Option<bool>,
) -> Result<ConfiguredModelProvider, BindingProviderBuildError> {
    Err(BindingProviderBuildError::FeatureDisabled {
        feature: "openai-compatible",
        capability: "ChatGPT plan provider",
    })
}

/// Builds an Anthropic [`ConfiguredModelProvider`], failing closed when
/// the `anthropic` feature is disabled.
#[cfg(feature = "anthropic")]
// Keep binding builder ABI flat for PyO3/UniFFI callers without extra wrapper structs.
#[allow(clippy::too_many_arguments)]
pub fn build_anthropic_provider(
    api_key: &str,
    model: &str,
    base_url: Option<&str>,
    speed: Option<&str>,
    context_window_tokens: Option<u64>,
    proxy_policy: Option<&HttpProxyPolicy>,
    headers: Option<&ProviderHeaders>,
    extra_body: Option<&ProviderExtraBody>,
    files_api_enabled: Option<bool>,
) -> Result<ConfiguredModelProvider, BindingProviderBuildError> {
    use crate::providers::{AnthropicProviderConfig, AnthropicSpeed};

    let mut cfg = AnthropicProviderConfig::new(api_key)
        .map_err(|e| BindingProviderBuildError::Provider(e.to_string()))?;
    if let Some(speed) = speed {
        let parsed = AnthropicSpeed::new(speed)
            .map_err(|e| BindingProviderBuildError::Config(e.to_string()))?;
        cfg = cfg.with_speed(Some(parsed));
    }
    finish_wire_provider!(
        crate::providers::anthropic,
        cfg,
        model,
        base_url,
        context_window_tokens,
        proxy_policy,
        files_api_enabled,
        headers,
        extra_body
    )
}

/// Fail-closed stub when the `anthropic` feature is disabled.
#[cfg(not(feature = "anthropic"))]
// Match the enabled-feature signature for binding callers.
#[allow(clippy::too_many_arguments)]
pub fn build_anthropic_provider(
    _api_key: &str,
    _model: &str,
    _base_url: Option<&str>,
    _speed: Option<&str>,
    _context_window_tokens: Option<u64>,
    _proxy_policy: Option<&HttpProxyPolicy>,
    _headers: Option<&ProviderHeaders>,
    _extra_body: Option<&ProviderExtraBody>,
    _files_api_enabled: Option<bool>,
) -> Result<ConfiguredModelProvider, BindingProviderBuildError> {
    Err(BindingProviderBuildError::FeatureDisabled {
        feature: "anthropic",
        capability: "Anthropic provider",
    })
}

/// Borrowed inputs for constructing a Google Gemini provider across foreign bindings.
#[derive(Debug, Clone, Copy)]
pub struct GeminiProviderInput<'a> {
    pub api_key: &'a str,
    pub model: &'a str,
    pub base_url: Option<&'a str>,
    pub thinking_budget: Option<u32>,
    pub context_window_tokens: Option<u64>,
    pub proxy_policy: Option<&'a HttpProxyPolicy>,
    pub headers: Option<&'a ProviderHeaders>,
    pub extra_body: Option<&'a ProviderExtraBody>,
    pub files_api_enabled: Option<bool>,
}

/// Builds a Google Gemini [`ConfiguredModelProvider`], failing closed when
/// the `gemini` feature is disabled.
#[cfg(feature = "gemini")]
pub fn build_gemini_provider(
    input: GeminiProviderInput<'_>,
) -> Result<ConfiguredModelProvider, BindingProviderBuildError> {
    let cfg = crate::providers::GeminiProviderConfig::new(input.api_key)
        .map_err(|e| BindingProviderBuildError::Provider(e.to_string()))?
        .with_thinking_budget(input.thinking_budget);
    finish_wire_provider!(
        crate::providers::gemini,
        cfg,
        input.model,
        input.base_url,
        input.context_window_tokens,
        input.proxy_policy,
        input.files_api_enabled,
        input.headers,
        input.extra_body
    )
}

/// Fail-closed stub when the `gemini` feature is disabled.
#[cfg(not(feature = "gemini"))]
pub fn build_gemini_provider(
    _input: GeminiProviderInput<'_>,
) -> Result<ConfiguredModelProvider, BindingProviderBuildError> {
    Err(BindingProviderBuildError::FeatureDisabled {
        feature: "gemini",
        capability: "Gemini provider",
    })
}

type WireCommon = (
    Option<HttpProxyPolicy>,
    Option<ProviderHeaders>,
    Option<ProviderExtraBody>,
);

fn parse_wire_common(
    proxy_policy: Option<NativeProxyPolicy>,
    headers: Option<BTreeMap<String, String>>,
    extra_body: Option<BTreeMap<String, serde_json::Value>>,
) -> Result<WireCommon, BindingProviderBuildError> {
    let proxy = proxy_policy
        .map(NativeProxyPolicy::into_merry)
        .transpose()?;
    let headers = headers
        .map(ProviderHeaders::new)
        .transpose()
        .map_err(|error| BindingProviderBuildError::Config(error.to_string()))?;
    let extra_body = extra_body
        .map(ProviderExtraBody::new)
        .transpose()
        .map_err(|error| BindingProviderBuildError::Config(error.to_string()))?;
    Ok((proxy, headers, extra_body))
}

fn build_provider_from_wire(
    wire: NativeProviderConfig,
) -> Result<ConfiguredModelProvider, BindingProviderBuildError> {
    match wire {
        NativeProviderConfig::OpenaiCompatible {
            api_key,
            model,
            base_url,
            protocol,
            service_tier,
            context_window_tokens,
            proxy_policy,
            headers,
            extra_body,
            files_api_enabled,
        } => {
            let (proxy, headers, extra_body) =
                parse_wire_common(proxy_policy, headers, extra_body)?;
            build_openai_compatible_provider(
                &api_key,
                &model,
                base_url.as_deref(),
                protocol.as_deref(),
                service_tier.as_deref(),
                context_window_tokens,
                proxy.as_ref(),
                headers.as_ref(),
                extra_body.as_ref(),
                files_api_enabled,
            )
        }
        NativeProviderConfig::Anthropic {
            api_key,
            model,
            base_url,
            speed,
            context_window_tokens,
            proxy_policy,
            headers,
            extra_body,
            files_api_enabled,
        } => {
            let (proxy, headers, extra_body) =
                parse_wire_common(proxy_policy, headers, extra_body)?;
            build_anthropic_provider(
                &api_key,
                &model,
                base_url.as_deref(),
                speed.as_deref(),
                context_window_tokens,
                proxy.as_ref(),
                headers.as_ref(),
                extra_body.as_ref(),
                files_api_enabled,
            )
        }
        NativeProviderConfig::Gemini {
            api_key,
            model,
            base_url,
            thinking_budget,
            context_window_tokens,
            proxy_policy,
            headers,
            extra_body,
            files_api_enabled,
        } => {
            let (proxy, headers, extra_body) =
                parse_wire_common(proxy_policy, headers, extra_body)?;
            build_gemini_provider(GeminiProviderInput {
                api_key: &api_key,
                model: &model,
                base_url: base_url.as_deref(),
                thinking_budget,
                context_window_tokens,
                proxy_policy: proxy.as_ref(),
                headers: headers.as_ref(),
                extra_body: extra_body.as_ref(),
                files_api_enabled,
            })
        }
    }
}

/// Parses a tri-state JSON [`AgentSettingsUpdate`] payload.
pub fn parse_interactive_settings_update(
    payload: &str,
) -> Result<AgentSettingsUpdate, BindingProviderBuildError> {
    let wire =
        serde_json::from_str::<NativeInteractiveSettingsUpdate>(payload).map_err(|error| {
            BindingProviderBuildError::Config(format!(
                "interactive settings payload is invalid: {error}"
            ))
        })?;
    let mut update = AgentSettingsUpdate::default();
    if let Some(tokens_opt) = wire.context_window_tokens {
        let parsed = tokens_opt
            .map(|value| {
                NonZeroU64::new(value).ok_or_else(|| {
                    BindingProviderBuildError::Config(
                        "context_window_tokens must be greater than zero".to_owned(),
                    )
                })
            })
            .transpose()?;
        update = update.with_context_window_tokens(parsed);
    }
    if let Some(generation) = wire.generation {
        let config = crate::binding::config::build_generation_config(
            generation.max_output_tokens,
            generation.parallel_tool_calls.as_deref(),
            generation.reasoning_effort.as_deref(),
        )
        .map_err(BindingProviderBuildError::Config)?;
        update = update.with_generation_config(config);
    }
    if let Some(compaction) = wire.compaction {
        let config =
            build_compaction_config(compaction).map_err(BindingProviderBuildError::Config)?;
        update = update.with_automatic_compaction(config);
    }
    if let Some(provider_opt) = wire.compaction_provider {
        let role_model = provider_opt
            .map(|provider_wire| {
                build_provider_from_wire(provider_wire)
                    .map(ConfiguredModelProvider::into_agent_model)
            })
            .transpose()?;
        update = update.with_role_model(RuntimeModelRole::ContextCompaction, role_model);
    }
    if let Some(limit) = wire.max_parallel_tool_calls {
        let limit = NonZeroUsize::new(limit).ok_or_else(|| {
            BindingProviderBuildError::Config(
                "max_parallel_tool_calls must be greater than zero".to_owned(),
            )
        })?;
        update = update.with_max_parallel_tool_calls(limit);
    }
    Ok(update)
}
