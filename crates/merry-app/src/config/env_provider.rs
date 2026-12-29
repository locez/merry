//! Environment-variable provider configuration (`MERRY_*`).
//!
//! Keeps Merry's own model provider settings strictly inside the `MERRY_*`
//! namespace so workspace commands remain unaffected while `merry-process`
//! strips all inherited `MERRY_*` variables from child processes by default.

use super::{
    ConfigError,
    managed_provider::ProviderAlias,
    paths::resolve_user_path,
    provider::{
        ApiKeySource, ConfiguredProviderKind, EffectiveAnthropicProviderConfig,
        EffectiveGeminiProviderConfig, EffectiveOpenAiProviderConfig, EffectiveProviderConfig,
        SecretString, parse_provider_tier,
    },
};
use merry::paths::normalize_path_lexically;
use merry::providers::{
    AnthropicProviderConfig, AnthropicSpeed, ModelName, OpenAiProtocol, OpenAiProviderConfig,
    OpenAiServiceTier, ProviderExtraBody, ProviderHeaders, ReasoningEffort,
};
use std::{
    env,
    num::NonZeroU64,
    path::{Path, PathBuf},
};

pub(crate) const ENV_PROVIDER: &str = "MERRY_PROVIDER";
pub(crate) const ENV_MODEL: &str = "MERRY_MODEL";
pub(crate) const ENV_PROVIDER_TYPE: &str = "MERRY_PROVIDER_TYPE";
pub(crate) const ENV_PROVIDER_PROTOCOL: &str = "MERRY_PROVIDER_PROTOCOL";
pub(crate) const ENV_BASE_URL: &str = "MERRY_BASE_URL";
pub(crate) const ENV_API_KEY: &str = "MERRY_API_KEY";
pub(crate) const ENV_API_KEY_FILE: &str = "MERRY_API_KEY_FILE";
pub(crate) const ENV_REASONING_EFFORT: &str = "MERRY_REASONING_EFFORT";
pub(crate) const ENV_SERVICE_TIER: &str = "MERRY_SERVICE_TIER";
pub(crate) const ENV_CONTEXT_WINDOW_TOKENS: &str = "MERRY_CONTEXT_WINDOW_TOKENS";
pub(crate) const ENV_ANTHROPIC_API_VERSION: &str = "MERRY_ANTHROPIC_API_VERSION";
pub(crate) const ENV_ANTHROPIC_MAX_OUTPUT_TOKENS: &str = "MERRY_ANTHROPIC_MAX_OUTPUT_TOKENS";
pub(crate) const ENV_GEMINI_API_KEY: &str = "GEMINI_API_KEY";

const INLINE_ENV_PROVIDER_ALIAS: &str = "env";

/// Validated inline provider defined purely through `MERRY_*` environment
/// variables, without requiring `config.toml` or `providers.toml` on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EnvInlineProvider(EffectiveProviderConfig);

impl EnvInlineProvider {
    pub(crate) fn effective_provider(&self) -> &EffectiveProviderConfig {
        &self.0
    }

    pub(crate) fn api_key_file(&self) -> Option<&Path> {
        let source = match &self.0 {
            EffectiveProviderConfig::OpenAiCompatible(cfg) => &cfg.api_key,
            EffectiveProviderConfig::Anthropic(cfg) => &cfg.api_key,
            EffectiveProviderConfig::Gemini(cfg) => &cfg.api_key,
            EffectiveProviderConfig::ChatGptPlan(_) => return None,
        };
        match source {
            ApiKeySource::File(path) => Some(path.as_path()),
            ApiKeySource::Inline(_) => None,
        }
    }
}

/// Mutually exclusive provider target resolved from `MERRY_*` environment
/// variables.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum EnvProviderTarget {
    /// Inherit provider selection from disk config / preferences / CLI flags.
    #[default]
    Inherit,
    /// Select a named provider alias via `MERRY_PROVIDER`.
    Named(ProviderAlias),
    /// Construct an ephemeral standalone provider from inline `MERRY_*` vars.
    Inline(EnvInlineProvider),
}

/// Validated `MERRY_*` provider selection and overrides parsed from the host
/// process environment.
///
/// Two strictly mutually exclusive modes prevent ambiguity:
/// - **Named mode**: `MERRY_PROVIDER` selects a managed provider alias from
///   `providers.toml`, optionally overriding model/generation/context settings.
/// - **Inline mode**: setting any connection variable (`MERRY_API_KEY`,
///   `MERRY_API_KEY_FILE`, `MERRY_BASE_URL`, `MERRY_PROVIDER_TYPE`,
///   `MERRY_PROVIDER_PROTOCOL`, or `MERRY_ANTHROPIC_*`) constructs a standalone
///   ephemeral provider in memory without touching disk config.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnvProviderConfig {
    target: EnvProviderTarget,
    model: Option<ModelName>,
    reasoning_effort: Option<ReasoningEffort>,
    service_tier: Option<String>,
    context_window_tokens: Option<NonZeroU64>,
}

impl EnvProviderConfig {
    /// Parses `MERRY_*` provider settings from the current process environment.
    pub fn from_env(home: &Path, cwd: Option<&Path>) -> Result<Self, ConfigError> {
        Self::from_lookup(home, cwd, |name| match env::var(name) {
            Ok(value) => Ok(Some(value)),
            Err(env::VarError::NotPresent) => Ok(None),
            Err(env::VarError::NotUnicode(_)) => {
                Err(ConfigError::Invalid(format!("{name} must be valid UTF-8")))
            }
        })
    }

    /// Parses `MERRY_*` provider settings from an explicit lookup closure
    /// (deterministic for tests without mutating process-global env).
    pub(crate) fn from_lookup<F>(
        home: &Path,
        cwd: Option<&Path>,
        lookup: F,
    ) -> Result<Self, ConfigError>
    where
        F: Fn(&str) -> Result<Option<String>, ConfigError>,
    {
        let raw_provider = lookup(ENV_PROVIDER)?;
        let raw_model = lookup(ENV_MODEL)?;
        let raw_type = lookup(ENV_PROVIDER_TYPE)?;
        let raw_protocol = lookup(ENV_PROVIDER_PROTOCOL)?;
        let raw_base_url = lookup(ENV_BASE_URL)?;
        let raw_api_key = lookup(ENV_API_KEY)?;
        let raw_api_key_file = lookup(ENV_API_KEY_FILE)?;
        let raw_reasoning_effort = lookup(ENV_REASONING_EFFORT)?;
        let raw_service_tier = lookup(ENV_SERVICE_TIER)?;
        let raw_context_window = lookup(ENV_CONTEXT_WINDOW_TOKENS)?;
        let raw_anthropic_version = lookup(ENV_ANTHROPIC_API_VERSION)?;
        let raw_anthropic_max_tokens = lookup(ENV_ANTHROPIC_MAX_OUTPUT_TOKENS)?;
        let raw_gemini_api_key = if raw_type.as_deref() == Some("gemini") {
            lookup(ENV_GEMINI_API_KEY)?
        } else {
            None
        };

        let raw_inline = RawInlineEnv {
            provider_type: raw_type.as_deref(),
            protocol: raw_protocol.as_deref(),
            base_url: raw_base_url.as_deref(),
            api_key: raw_api_key.as_deref(),
            api_key_file: raw_api_key_file.as_deref(),
            gemini_api_key: raw_gemini_api_key.as_deref(),
            anthropic_version: raw_anthropic_version.as_deref(),
            anthropic_max_tokens: raw_anthropic_max_tokens.as_deref(),
        };

        let provider_alias = raw_provider
            .as_deref()
            .map(|value| {
                ProviderAlias::new(value)
                    .map_err(|error| ConfigError::Invalid(format!("{ENV_PROVIDER}: {error}")))
            })
            .transpose()?;

        let model = raw_model
            .as_deref()
            .map(|value| {
                ModelName::new(value).map_err(|error| {
                    ConfigError::Invalid(format!("{ENV_MODEL} is invalid: {error}"))
                })
            })
            .transpose()?;
        let reasoning_effort = raw_reasoning_effort
            .as_deref()
            .map(|value| {
                ReasoningEffort::new(value).map_err(|error| {
                    ConfigError::Invalid(format!("{ENV_REASONING_EFFORT} is invalid: {error}"))
                })
            })
            .transpose()?;
        let service_tier = raw_service_tier
            .as_deref()
            .map(|value| {
                if value.trim().is_empty() || value.chars().any(char::is_control) {
                    return Err(ConfigError::Invalid(format!(
                        "{ENV_SERVICE_TIER} must be non-blank and free of control characters"
                    )));
                }
                Ok(value.to_owned())
            })
            .transpose()?;
        let context_window_tokens = raw_context_window
            .as_deref()
            .map(|value| parse_positive_u64(ENV_CONTEXT_WINDOW_TOKENS, value))
            .transpose()?;

        let target = match (provider_alias, raw_inline.is_present()) {
            (Some(_), true) => {
                return Err(ConfigError::Invalid(format!(
                    "{ENV_PROVIDER} cannot be combined with inline provider variables ({ENV_API_KEY}, {ENV_API_KEY_FILE}, {ENV_BASE_URL}, {ENV_PROVIDER_TYPE}, {ENV_PROVIDER_PROTOCOL}, {ENV_ANTHROPIC_API_VERSION}, {ENV_ANTHROPIC_MAX_OUTPUT_TOKENS}); choose either a configured provider alias or an inline environment provider"
                )));
            }
            (Some(alias), false) => EnvProviderTarget::Named(alias),
            (None, true) => EnvProviderTarget::Inline(parse_inline_provider(
                home,
                cwd,
                raw_inline,
                reasoning_effort.clone(),
                service_tier.as_deref(),
            )?),
            (None, false) => EnvProviderTarget::Inherit,
        };

        Ok(Self {
            target,
            model,
            reasoning_effort,
            service_tier,
            context_window_tokens,
        })
    }

    pub(crate) fn target(&self) -> &EnvProviderTarget {
        &self.target
    }

    pub(crate) fn model(&self) -> Option<&ModelName> {
        self.model.as_ref()
    }

    pub(crate) fn reasoning_effort(&self) -> Option<&ReasoningEffort> {
        self.reasoning_effort.as_ref()
    }

    pub(crate) fn service_tier(&self) -> Option<&str> {
        self.service_tier.as_deref()
    }

    pub(crate) fn context_window_tokens(&self) -> Option<NonZeroU64> {
        self.context_window_tokens
    }

    /// Returns any host secret file paths referenced by env config so they can
    /// be added to `HostPathPolicy::denied`.
    pub(crate) fn denied_secret_paths(&self) -> Vec<PathBuf> {
        match &self.target {
            EnvProviderTarget::Inline(inline) => inline
                .api_key_file()
                .map(|path| vec![path.to_path_buf()])
                .unwrap_or_default(),
            EnvProviderTarget::Inherit | EnvProviderTarget::Named(_) => Vec::new(),
        }
    }

    /// Resolves `MERRY_API_KEY_FILE` from the current process environment when
    /// set so surfaces that do not construct an inline env provider (such as
    /// the desktop TUI) still protect that secret file in `HostPathPolicy`.
    #[must_use]
    pub fn denied_secret_paths_from_env(home: &Path, cwd: Option<&Path>) -> Vec<PathBuf> {
        let Ok(raw) = env::var(ENV_API_KEY_FILE) else {
            return Vec::new();
        };
        resolve_env_secret_file(&raw, home, cwd)
            .map(|path| vec![path])
            .unwrap_or_default()
    }
}

struct RawInlineEnv<'a> {
    provider_type: Option<&'a str>,
    protocol: Option<&'a str>,
    base_url: Option<&'a str>,
    api_key: Option<&'a str>,
    api_key_file: Option<&'a str>,
    gemini_api_key: Option<&'a str>,
    anthropic_version: Option<&'a str>,
    anthropic_max_tokens: Option<&'a str>,
}

impl RawInlineEnv<'_> {
    fn is_present(&self) -> bool {
        self.provider_type.is_some()
            || self.protocol.is_some()
            || self.base_url.is_some()
            || self.api_key.is_some()
            || self.api_key_file.is_some()
            || self.anthropic_version.is_some()
            || self.anthropic_max_tokens.is_some()
    }
}

fn parse_inline_provider(
    home: &Path,
    cwd: Option<&Path>,
    raw: RawInlineEnv<'_>,
    reasoning_effort: Option<ReasoningEffort>,
    service_tier: Option<&str>,
) -> Result<EnvInlineProvider, ConfigError> {
    let kind = match raw.provider_type.unwrap_or("openai-compatible") {
        "openai-compatible" => ConfiguredProviderKind::OpenAiCompatible,
        "anthropic" => ConfiguredProviderKind::Anthropic,
        "gemini" => ConfiguredProviderKind::Gemini,
        other => {
            return Err(ConfigError::Invalid(format!(
                "{ENV_PROVIDER_TYPE} has unsupported value {other:?}; expected \"openai-compatible\", \"anthropic\", or \"gemini\""
            )));
        }
    };

    let api_key = match (raw.api_key, raw.api_key_file) {
        (Some(_), Some(_)) => {
            return Err(ConfigError::Invalid(format!(
                "{ENV_API_KEY} and {ENV_API_KEY_FILE} cannot both be set"
            )));
        }
        (Some(key), None) => ApiKeySource::Inline(SecretString::new(ENV_API_KEY, key)?),
        (None, Some(path_text)) => {
            ApiKeySource::File(resolve_env_secret_file(path_text, home, cwd)?)
        }
        (None, None) if kind == ConfiguredProviderKind::Gemini => {
            let key = raw.gemini_api_key.ok_or_else(|| {
                ConfigError::Invalid(format!(
                    "inline gemini provider requires {ENV_API_KEY}, {ENV_API_KEY_FILE}, or {ENV_GEMINI_API_KEY}"
                ))
            })?;
            ApiKeySource::Inline(SecretString::new(ENV_GEMINI_API_KEY, key)?)
        }
        (None, None) => {
            return Err(ConfigError::Invalid(format!(
                "inline environment provider requires {ENV_API_KEY} or {ENV_API_KEY_FILE}"
            )));
        }
    };

    let base_url = raw
        .base_url
        .map(|value| {
            if value.trim().is_empty() {
                return Err(ConfigError::Invalid(format!(
                    "{ENV_BASE_URL} must not be blank"
                )));
            }
            Ok(value.to_owned())
        })
        .transpose()?;

    match kind {
        ConfiguredProviderKind::OpenAiCompatible => {
            if raw.anthropic_version.is_some() || raw.anthropic_max_tokens.is_some() {
                return Err(ConfigError::Invalid(format!(
                    "{ENV_ANTHROPIC_API_VERSION} and {ENV_ANTHROPIC_MAX_OUTPUT_TOKENS} are only valid when {ENV_PROVIDER_TYPE}=\"anthropic\""
                )));
            }
            let protocol = match raw.protocol {
                None | Some("responses") => OpenAiProtocol::Responses,
                Some("chat_completions") => OpenAiProtocol::ChatCompletions,
                Some(other) => {
                    return Err(ConfigError::Invalid(format!(
                        "{ENV_PROVIDER_PROTOCOL} has unsupported value {other:?}; expected \"responses\" or \"chat_completions\""
                    )));
                }
            };
            if let Some(url) = base_url.as_deref() {
                OpenAiProviderConfig::new("env-provider-validation-key")
                    .map_err(|error| ConfigError::Invalid(error.to_string()))?
                    .with_protocol(protocol)
                    .map_err(|error| ConfigError::Invalid(error.to_string()))?
                    .with_base_url(url)
                    .map_err(|error| {
                        ConfigError::Invalid(format!("{ENV_BASE_URL} is invalid: {error}"))
                    })?;
            }
            let service_tier = service_tier
                .map(|raw_tier| {
                    let v = parse_provider_tier(ENV_SERVICE_TIER, kind, Some(protocol), raw_tier)?;
                    OpenAiServiceTier::new(v).map_err(|e| ConfigError::Invalid(e.to_string()))
                })
                .transpose()?;
            Ok(EnvInlineProvider(
                EffectiveProviderConfig::OpenAiCompatible(EffectiveOpenAiProviderConfig {
                    model: None,
                    reasoning_effort,
                    service_tier,
                    alias: INLINE_ENV_PROVIDER_ALIAS.to_owned(),
                    protocol,
                    base_url,
                    files_api_enabled: None,
                    headers: ProviderHeaders::default(),
                    extra_body: ProviderExtraBody::default(),
                    api_key,
                }),
            ))
        }
        ConfiguredProviderKind::Anthropic => {
            if raw.protocol.is_some() {
                return Err(ConfigError::Invalid(format!(
                    "{ENV_PROVIDER_PROTOCOL} is only supported when {ENV_PROVIDER_TYPE}=\"openai-compatible\""
                )));
            }
            let speed = service_tier
                .map(|raw_tier| {
                    let v = parse_provider_tier(ENV_SERVICE_TIER, kind, None, raw_tier)?;
                    AnthropicSpeed::new(v).map_err(|e| ConfigError::Invalid(e.to_string()))
                })
                .transpose()?;
            let api_version = raw
                .anthropic_version
                .map(|value| {
                    if value.trim().is_empty() || value.chars().any(char::is_control) {
                        return Err(ConfigError::Invalid(format!(
                            "{ENV_ANTHROPIC_API_VERSION} must be non-blank and free of control characters"
                        )));
                    }
                    Ok(value.to_owned())
                })
                .transpose()?;
            let default_max_output_tokens = raw
                .anthropic_max_tokens
                .map(|value| {
                    parse_positive_u64(ENV_ANTHROPIC_MAX_OUTPUT_TOKENS, value).map(NonZeroU64::get)
                })
                .transpose()?;
            if let Some(url) = base_url.as_deref() {
                AnthropicProviderConfig::new("env-provider-validation-key")
                    .map_err(|error| ConfigError::Invalid(error.to_string()))?
                    .with_base_url(url)
                    .map_err(|error| {
                        ConfigError::Invalid(format!("{ENV_BASE_URL} is invalid: {error}"))
                    })?;
            }
            Ok(EnvInlineProvider(EffectiveProviderConfig::Anthropic(
                EffectiveAnthropicProviderConfig {
                    alias: INLINE_ENV_PROVIDER_ALIAS.to_owned(),
                    reasoning_effort,
                    speed,
                    base_url,
                    api_version,
                    default_max_output_tokens,
                    files_api_enabled: None,
                    headers: ProviderHeaders::default(),
                    extra_body: ProviderExtraBody::default(),
                    api_key,
                },
            )))
        }
        ConfiguredProviderKind::Gemini => {
            if raw.protocol.is_some()
                || raw.anthropic_version.is_some()
                || raw.anthropic_max_tokens.is_some()
                || service_tier.is_some()
            {
                return Err(ConfigError::Invalid(format!(
                    "{ENV_PROVIDER_PROTOCOL}, {ENV_ANTHROPIC_API_VERSION}, {ENV_ANTHROPIC_MAX_OUTPUT_TOKENS}, and {ENV_SERVICE_TIER} are not supported when {ENV_PROVIDER_TYPE}=\"gemini\""
                )));
            }
            #[cfg(feature = "gemini")]
            if let Some(url) = base_url.as_deref() {
                merry::providers::GeminiProviderConfig::new("env-provider-validation-key")
                    .map_err(|error| ConfigError::Invalid(error.to_string()))?
                    .with_base_url(url)
                    .map_err(|error| {
                        ConfigError::Invalid(format!("{ENV_BASE_URL} is invalid: {error}"))
                    })?;
            }
            Ok(EnvInlineProvider(EffectiveProviderConfig::Gemini(
                EffectiveGeminiProviderConfig {
                    alias: INLINE_ENV_PROVIDER_ALIAS.to_owned(),
                    reasoning_effort,
                    base_url,
                    thinking_budget: None,
                    files_api_enabled: None,
                    headers: ProviderHeaders::default(),
                    extra_body: ProviderExtraBody::default(),
                    api_key,
                },
            )))
        }
        ConfiguredProviderKind::ChatGptPlan => Err(ConfigError::Invalid(format!(
            "{ENV_PROVIDER_TYPE}=\"chatgpt-plan\" is not supported for inline API-key environment providers"
        ))),
    }
}

fn parse_positive_u64(name: &str, value: &str) -> Result<NonZeroU64, ConfigError> {
    let parsed = value.trim().parse::<u64>().map_err(|_| {
        ConfigError::Invalid(format!("{name} must be a positive integer, got {value:?}"))
    })?;
    NonZeroU64::new(parsed)
        .ok_or_else(|| ConfigError::Invalid(format!("{name} must be greater than zero")))
}

fn resolve_env_secret_file(
    value: &str,
    home: &Path,
    cwd: Option<&Path>,
) -> Result<PathBuf, ConfigError> {
    if value.trim().is_empty() || value.chars().any(char::is_control) {
        return Err(ConfigError::Invalid(format!(
            "{ENV_API_KEY_FILE} must be a non-blank path without control characters"
        )));
    }
    let path = Path::new(value);
    if path.is_absolute() || value.starts_with("~/") || value.starts_with("~\\") {
        let resolved = resolve_user_path(value, home, home)?;
        return Ok(normalize_path_lexically(&resolved));
    }
    let base = cwd.ok_or_else(|| {
        ConfigError::Invalid(format!(
            "{ENV_API_KEY_FILE} must be absolute or start with ~/ when no working directory is available"
        ))
    })?;
    Ok(normalize_path_lexically(&base.join(path)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn lookup_from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Result<Option<String>, ConfigError> {
        let map: BTreeMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |name| Ok(map.get(name).cloned())
    }

    #[test]
    fn parses_inline_openai_compatible_env_provider_and_redacts_secret() {
        let env_cfg = EnvProviderConfig::from_lookup(
            Path::new("/home/alice"),
            Some(Path::new("/work")),
            lookup_from(&[
                (ENV_API_KEY, "sk-env-secret"),
                (ENV_BASE_URL, "https://api.example.test/v1"),
                (ENV_PROVIDER_PROTOCOL, "chat_completions"),
                (ENV_MODEL, "gpt-4.1-mini"),
                (ENV_REASONING_EFFORT, "medium"),
                (ENV_SERVICE_TIER, "flex"),
                (ENV_CONTEXT_WINDOW_TOKENS, "128000"),
            ]),
        )
        .expect("inline openai-compatible env config should parse");

        assert_eq!(env_cfg.model().map(ModelName::as_str), Some("gpt-4.1-mini"));
        assert_eq!(
            env_cfg.reasoning_effort().map(ReasoningEffort::as_str),
            Some("medium")
        );
        assert_eq!(env_cfg.service_tier(), Some("flex"));
        assert_eq!(
            env_cfg.context_window_tokens().map(NonZeroU64::get),
            Some(128_000)
        );
        let debug = format!("{env_cfg:?}");
        assert!(!debug.contains("sk-env-secret"));
        let EnvProviderTarget::Inline(inline) = env_cfg.target() else {
            panic!("expected inline target");
        };
        let EffectiveProviderConfig::OpenAiCompatible(cfg) = inline.effective_provider() else {
            panic!("expected openai-compatible");
        };
        assert_eq!(cfg.protocol, OpenAiProtocol::ChatCompletions);
        assert_eq!(
            cfg.resolve_api_key().expect("key resolves"),
            "sk-env-secret"
        );
    }

    #[test]
    fn parses_inline_anthropic_env_provider_with_key_file_denied() {
        let env_cfg = EnvProviderConfig::from_lookup(
            Path::new("/home/alice"),
            Some(Path::new("/work")),
            lookup_from(&[
                (ENV_PROVIDER_TYPE, "anthropic"),
                (ENV_API_KEY_FILE, "/run/secrets/anthropic.key"),
                (ENV_MODEL, "claude-sonnet-4-5"),
                (ENV_ANTHROPIC_API_VERSION, "2023-06-01"),
                (ENV_ANTHROPIC_MAX_OUTPUT_TOKENS, "4096"),
                (ENV_SERVICE_TIER, "fast"),
            ]),
        )
        .expect("inline anthropic env config should parse");

        assert_eq!(
            env_cfg.denied_secret_paths(),
            vec![PathBuf::from("/run/secrets/anthropic.key")]
        );
        let EnvProviderTarget::Inline(inline) = env_cfg.target() else {
            panic!("expected inline target");
        };
        let EffectiveProviderConfig::Anthropic(cfg) = inline.effective_provider() else {
            panic!("expected anthropic");
        };
        assert_eq!(cfg.api_version.as_deref(), Some("2023-06-01"));
        assert_eq!(cfg.default_max_output_tokens, Some(4096));
        assert_eq!(cfg.speed, Some(AnthropicSpeed::Fast));
    }

    #[test]
    fn rejects_conflicting_named_and_inline_env_provider_settings() {
        let err = EnvProviderConfig::from_lookup(
            Path::new("/home/alice"),
            Some(Path::new("/work")),
            lookup_from(&[(ENV_PROVIDER, "opencode"), (ENV_API_KEY, "sk-test")]),
        )
        .expect_err("named alias + inline api key must fail closed");
        assert!(err.to_string().contains(ENV_PROVIDER), "{err}");
    }

    #[test]
    fn rejects_both_api_key_and_api_key_file() {
        let err = EnvProviderConfig::from_lookup(
            Path::new("/home/alice"),
            Some(Path::new("/work")),
            lookup_from(&[
                (ENV_API_KEY, "sk-test"),
                (ENV_API_KEY_FILE, "/run/secrets/key"),
            ]),
        )
        .expect_err("both api_key and api_key_file must fail closed");
        assert!(err.to_string().contains(ENV_API_KEY_FILE), "{err}");
    }

    #[test]
    fn rejects_anthropic_protocol_or_service_tier_mismatch() {
        let protocol_err = EnvProviderConfig::from_lookup(
            Path::new("/home/alice"),
            Some(Path::new("/work")),
            lookup_from(&[
                (ENV_PROVIDER_TYPE, "anthropic"),
                (ENV_PROVIDER_PROTOCOL, "responses"),
                (ENV_API_KEY, "sk-ant"),
            ]),
        )
        .expect_err("protocol must be rejected for anthropic");
        assert!(
            protocol_err.to_string().contains(ENV_PROVIDER_PROTOCOL),
            "{protocol_err}"
        );

        let tier_err = EnvProviderConfig::from_lookup(
            Path::new("/home/alice"),
            Some(Path::new("/work")),
            lookup_from(&[
                (ENV_PROVIDER_TYPE, "openai-compatible"),
                (ENV_PROVIDER_PROTOCOL, "chat_completions"),
                (ENV_SERVICE_TIER, "ultrafast"),
                (ENV_API_KEY, "sk-test"),
            ]),
        )
        .expect_err("ultrafast tier must be rejected for chat_completions");
        assert!(
            tier_err
                .to_string()
                .contains("requires protocol = \"responses\""),
            "{tier_err}"
        );
    }

    #[test]
    fn parses_named_env_provider_overrides() {
        let env_cfg = EnvProviderConfig::from_lookup(
            Path::new("/home/alice"),
            Some(Path::new("/work")),
            lookup_from(&[
                (ENV_PROVIDER, "opencode"),
                (ENV_MODEL, "deepseek-v4-pro"),
                (ENV_REASONING_EFFORT, "high"),
            ]),
        )
        .expect("named env overrides should parse");

        assert!(matches!(
            env_cfg.target(),
            EnvProviderTarget::Named(alias) if alias.as_str() == "opencode"
        ));
        assert_eq!(
            env_cfg.model().map(ModelName::as_str),
            Some("deepseek-v4-pro")
        );
        assert_eq!(
            env_cfg.reasoning_effort().map(ReasoningEffort::as_str),
            Some("high")
        );
    }
}
