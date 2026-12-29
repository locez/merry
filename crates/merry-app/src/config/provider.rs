use super::{
    ConfigError, MerryConfig, default_true, managed_provider::ProviderAlias,
    resolve_config_relative_path,
};
use merry::providers::{
    AnthropicProviderConfig, AnthropicSpeed, MAX_EXTRA_BODY_DEPTH, ModelName, ModelRetryPolicy,
    ModelRetryPolicyError, OpenAiProtocol, OpenAiProviderConfig, OpenAiServiceTier,
    ProviderExtraBody, ProviderHeaders, ProviderTierSpec, ReasoningEffort,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fmt, fs,
    path::{Path, PathBuf},
    str,
};

impl MerryConfig {
    pub fn provider_aliases(&self) -> Vec<String> {
        self.managed_providers.keys().cloned().collect()
    }

    pub fn provider_profile(&self, alias: &str) -> Result<ConfiguredProviderProfile, ConfigError> {
        let alias = ProviderAlias::new(alias)?;
        let provider = self
            .managed_providers
            .get(alias.as_str())
            .ok_or_else(|| self.missing_provider_error(alias.as_str()))?;
        let kind = parse_provider_kind(alias.as_str(), provider.kind.as_deref())?;
        if kind == ConfiguredProviderKind::ChatGptPlan {
            validate_chatgpt_plan_fields(alias.as_str(), provider)?;
        }
        let display_name = provider
            .display_name
            .clone()
            .unwrap_or_else(|| alias.as_str().to_owned());
        validate_provider_display_name(&display_name)?;
        let default_model = provider
            .default_model
            .as_deref()
            .or_else(|| {
                self.raw
                    .providers
                    .as_ref()
                    .and_then(|providers| providers.default.as_ref())
                    .filter(|default| default.provider == alias.as_str())
                    .map(|default| default.model.as_str())
            })
            .map(ModelName::new)
            .transpose()
            .map_err(|error| ConfigError::Invalid(error.to_string()))?;
        let reasoning_effort = parse_reasoning_effort(
            &format!("providers.{alias}.reasoning_effort"),
            provider.reasoning_effort.as_deref(),
        )?;
        let protocol = match kind {
            ConfiguredProviderKind::OpenAiCompatible => Some(provider.protocol.unwrap_or_default()),
            ConfiguredProviderKind::Anthropic
            | ConfiguredProviderKind::Gemini
            | ConfiguredProviderKind::ChatGptPlan => None,
        };
        let tier = parse_tier_pair(
            &format!("providers.{alias}"),
            kind,
            protocol,
            provider.service_tier.as_deref(),
            provider.speed.as_deref(),
        )?;

        Ok(ConfiguredProviderProfile {
            alias,
            display_name,
            default_model,
            kind,
            protocol,
            reasoning_effort,
            tier,
        })
    }

    pub fn provider_reasoning_effort(
        &self,
        alias: &str,
    ) -> Result<Option<ReasoningEffort>, ConfigError> {
        Ok(self.provider_profile(alias)?.reasoning_effort().cloned())
    }

    pub fn effective_provider_reasoning_effort(
        &self,
        alias: &str,
    ) -> Result<Option<ReasoningEffort>, ConfigError> {
        let default_reasoning_effort = self
            .raw
            .providers
            .as_ref()
            .and_then(|providers| providers.default.as_ref())
            .filter(|default| default.provider == alias)
            .and_then(|default| default.reasoning_effort.as_deref())
            .map(|effort| {
                parse_reasoning_effort("providers.default.reasoning_effort", Some(effort))
            })
            .transpose()?
            .flatten();

        match default_reasoning_effort {
            Some(reasoning_effort) => Ok(Some(reasoning_effort)),
            None => self.provider_reasoning_effort(alias),
        }
    }

    pub fn effective_provider_tier(
        &self,
        alias: &str,
    ) -> Result<Option<&'static str>, ConfigError> {
        let profile = self.provider_profile(alias)?;
        let default = self
            .raw
            .providers
            .as_ref()
            .and_then(|providers| providers.default.as_ref())
            .filter(|default| default.provider == alias);
        let Some(default) = default else {
            return Ok(profile.tier());
        };
        Ok(parse_tier_pair(
            "providers.default",
            profile.kind(),
            profile.protocol(),
            default.service_tier.as_deref(),
            default.speed.as_deref(),
        )?
        .or_else(|| profile.tier()))
    }

    pub fn validate_provider_settings_if_present(&self) -> Result<(), ConfigError> {
        for alias in self.managed_providers.keys() {
            let _ = self.provider_profile(alias)?;
            let _ = self.provider_by_alias(alias)?;
        }
        if self
            .raw
            .providers
            .as_ref()
            .is_some_and(|providers| providers.default.is_some())
        {
            let _ = self.default_provider()?;
        }
        Ok(())
    }

    pub fn default_provider(&self) -> Result<EffectiveDefaultProviderConfig, ConfigError> {
        let providers =
            self.raw.providers.as_ref().ok_or_else(|| {
                ConfigError::Invalid("[providers.default] is required".to_owned())
            })?;
        let default = providers
            .default
            .as_ref()
            .ok_or_else(|| ConfigError::Invalid("[providers.default] is required".to_owned()))?;
        let tier = self.effective_provider_tier(&default.provider)?;
        let provider = self
            .provider_by_alias(&default.provider)?
            .with_tier("providers.default", tier)?;
        let reasoning_effort = self.effective_provider_reasoning_effort(&default.provider)?;
        Ok(EffectiveDefaultProviderConfig {
            alias: default.provider.clone(),
            model: default.model.clone(),
            reasoning_effort,
            tier,
            provider,
        })
    }

    pub fn configured_default_provider(
        &self,
    ) -> Result<Option<EffectiveDefaultProviderConfig>, ConfigError> {
        if self
            .raw
            .providers
            .as_ref()
            .and_then(|providers| providers.default.as_ref())
            .is_none()
        {
            return Ok(None);
        }
        self.default_provider().map(Some)
    }

    pub fn provider_by_alias(&self, alias: &str) -> Result<EffectiveProviderConfig, ConfigError> {
        let provider = self
            .managed_providers
            .get(alias)
            .ok_or_else(|| self.missing_provider_error(alias))?;
        let kind = parse_provider_kind(alias, provider.kind.as_deref())?;
        let reasoning_effort = parse_reasoning_effort(
            &format!("providers.{alias}.reasoning_effort"),
            provider.reasoning_effort.as_deref(),
        )?;
        let protocol = provider.protocol.unwrap_or_default();
        let providers_dir = self.paths.managed_config_dir();
        let effective = match kind {
            ConfiguredProviderKind::ChatGptPlan => {
                validate_chatgpt_plan_fields(alias, provider)?;
                EffectiveProviderConfig::ChatGptPlan(EffectiveChatGptPlanProviderConfig {
                    alias: alias.to_owned(),
                    reasoning_effort,
                    service_tier: None,
                    base_url: provider.base_url.clone(),
                    providers_dir,
                })
            }
            ConfiguredProviderKind::OpenAiCompatible
            | ConfiguredProviderKind::Anthropic
            | ConfiguredProviderKind::Gemini => {
                if kind != ConfiguredProviderKind::Gemini && provider.thinking_budget.is_some() {
                    return Err(ConfigError::Invalid(format!(
                        "providers.{alias}.thinking_budget is only supported for gemini providers"
                    )));
                }
                if kind == ConfiguredProviderKind::Gemini {
                    reject_unsupported_fields(
                        alias,
                        "gemini",
                        &[
                            (provider.protocol.is_some(), "protocol"),
                            (provider.api_version.is_some(), "api_version"),
                            (
                                provider.default_max_output_tokens.is_some(),
                                "default_max_output_tokens",
                            ),
                        ],
                    )?;
                }
                let api_key = ApiKeySource::File(resolve_api_key_file_path(
                    alias,
                    provider,
                    &providers_dir,
                    self.paths.home(),
                )?);
                let (headers, extra_body) = parse_provider_extensions(alias, provider)?;
                match kind {
                    ConfiguredProviderKind::OpenAiCompatible => {
                        EffectiveProviderConfig::OpenAiCompatible(EffectiveOpenAiProviderConfig {
                            model: None,
                            reasoning_effort,
                            service_tier: None,
                            alias: alias.to_owned(),
                            protocol,
                            base_url: provider.base_url.clone(),
                            files_api_enabled: provider.files_api_enabled,
                            headers,
                            extra_body,
                            api_key,
                        })
                    }
                    ConfiguredProviderKind::Anthropic => {
                        EffectiveProviderConfig::Anthropic(EffectiveAnthropicProviderConfig {
                            alias: alias.to_owned(),
                            reasoning_effort,
                            speed: None,
                            base_url: provider.base_url.clone(),
                            api_version: provider.api_version.clone(),
                            default_max_output_tokens: provider.default_max_output_tokens,
                            files_api_enabled: provider.files_api_enabled,
                            headers,
                            extra_body,
                            api_key,
                        })
                    }
                    _ => EffectiveProviderConfig::Gemini(EffectiveGeminiProviderConfig {
                        alias: alias.to_owned(),
                        reasoning_effort,
                        base_url: provider.base_url.clone(),
                        thinking_budget: provider.thinking_budget,
                        files_api_enabled: provider.files_api_enabled,
                        headers,
                        extra_body,
                        api_key,
                    }),
                }
            }
        };
        let (k, p) = effective.kind_and_protocol();
        let prefix = format!("providers.{alias}");
        let tier = parse_tier_pair(
            &prefix,
            k,
            p,
            provider.service_tier.as_deref(),
            provider.speed.as_deref(),
        )?;
        effective.with_tier(&prefix, tier)
    }

    pub(super) fn validate_provider_alias(&self, alias: &str) -> Result<(), ConfigError> {
        let _ = self.provider_by_alias(alias)?;
        Ok(())
    }

    fn missing_provider_error(&self, alias: &str) -> ConfigError {
        ConfigError::Invalid(format!(
            "provider {alias:?} is not configured in {} (add it in Merry Settings or edit that file directly)",
            self.paths.managed_providers_file().display()
        ))
    }

    pub fn provider_retry_policy(&self) -> Result<Option<ModelRetryPolicy>, ConfigError> {
        let Some(providers) = self.raw.providers.as_ref() else {
            return Ok(None);
        };
        providers
            .retry
            .as_ref()
            .map(ProviderRetryToml::to_policy)
            .transpose()
    }
}

fn parse_provider_kind(
    alias: &str,
    raw: Option<&str>,
) -> Result<ConfiguredProviderKind, ConfigError> {
    match raw.unwrap_or(alias) {
        "openai-compatible" => Ok(ConfiguredProviderKind::OpenAiCompatible),
        "anthropic" => Ok(ConfiguredProviderKind::Anthropic),
        "gemini" => Ok(ConfiguredProviderKind::Gemini),
        "chatgpt-plan" => Ok(ConfiguredProviderKind::ChatGptPlan),
        other => Err(ConfigError::Invalid(format!(
            "unsupported provider type {other:?} for [providers.{alias}]"
        ))),
    }
}

fn resolve_api_key_file_path(
    alias: &str,
    provider: &NamedProviderToml,
    providers_dir: &Path,
    home: &Path,
) -> Result<PathBuf, ConfigError> {
    let path = provider.api_key_file.as_deref().ok_or_else(|| {
        ConfigError::Invalid(format!(
            "managed provider {alias:?} is missing api_key_file"
        ))
    })?;
    resolve_config_relative_path(path, providers_dir, home)
}

/// Parses one reasoning-effort config value under its own config path.
///
/// Every place that accepts a reasoning-effort string shares this, so the
/// accepted values and the diagnostic shape stay identical for providers,
/// provider defaults, and runtime compaction.
pub(super) fn parse_reasoning_effort(
    field: &str,
    value: Option<&str>,
) -> Result<Option<ReasoningEffort>, ConfigError> {
    value
        .map(ReasoningEffort::new)
        .transpose()
        .map_err(|error| ConfigError::Invalid(format!("{field} is invalid: {error}")))
}

/// Returns the protocol-level tier/speed specification for a configured provider kind.
#[must_use]
pub fn provider_tier_spec(
    kind: ConfiguredProviderKind,
    protocol: Option<OpenAiProtocol>,
) -> ProviderTierSpec {
    match kind {
        ConfiguredProviderKind::OpenAiCompatible => protocol.unwrap_or_default().tier_spec(),
        ConfiguredProviderKind::ChatGptPlan => OpenAiProviderConfig::chatgpt_plan_tier_spec(),
        ConfiguredProviderKind::Anthropic => AnthropicProviderConfig::tier_spec(),
        ConfiguredProviderKind::Gemini => ProviderTierSpec {
            param_name: "service_tier",
            options: &[],
        },
    }
}

/// Validates a tier/speed string against `kind`/`protocol` and returns its canonical option.
pub(crate) fn parse_provider_tier(
    location: &str,
    kind: ConfiguredProviderKind,
    protocol: Option<OpenAiProtocol>,
    value: &str,
) -> Result<&'static str, ConfigError> {
    let spec = provider_tier_spec(kind, protocol);
    if spec.options.is_empty() {
        return Err(ConfigError::Invalid(format!(
            "{location} is not supported for this provider"
        )));
    }
    if let Some(canonical) = spec.normalize(value) {
        return Ok(canonical);
    }
    let msg = if kind == ConfiguredProviderKind::OpenAiCompatible
        && protocol == Some(OpenAiProtocol::ChatCompletions)
        && value == OpenAiServiceTier::Ultrafast.as_str()
    {
        format!("{location} value \"ultrafast\" requires protocol = \"responses\"")
    } else {
        format!(
            "{location} is invalid: {value:?} is not supported; expected one of {}",
            spec.options.join(", ")
        )
    };
    Err(ConfigError::Invalid(msg))
}

fn parse_tier_pair(
    prefix: &str,
    kind: ConfiguredProviderKind,
    protocol: Option<OpenAiProtocol>,
    service_tier: Option<&str>,
    speed: Option<&str>,
) -> Result<Option<&'static str>, ConfigError> {
    if service_tier.is_some() && speed.is_some() {
        return Err(ConfigError::Invalid(format!(
            "{prefix} cannot set both service_tier and speed"
        )));
    }
    let (raw, bad_msg, field) = match kind {
        ConfiguredProviderKind::Gemini => (
            None,
            (service_tier.is_some() || speed.is_some())
                .then_some(": service_tier and speed are not supported for gemini providers"),
            "service_tier",
        ),
        ConfiguredProviderKind::Anthropic => (
            speed,
            service_tier.is_some().then_some(
                ".service_tier is not supported for anthropic providers; use speed instead",
            ),
            "speed",
        ),
        ConfiguredProviderKind::OpenAiCompatible | ConfiguredProviderKind::ChatGptPlan => (
            service_tier,
            speed.is_some().then_some(
                ".speed is only supported for anthropic providers; use service_tier instead",
            ),
            "service_tier",
        ),
    };
    if let Some(msg) = bad_msg {
        return Err(ConfigError::Invalid(format!("{prefix}{msg}")));
    }
    raw.map(|v| parse_provider_tier(&format!("{prefix}.{field}"), kind, protocol, v))
        .transpose()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveDefaultProviderConfig {
    pub alias: String,
    pub model: String,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub tier: Option<&'static str>,
    pub provider: EffectiveProviderConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfiguredProviderKind {
    OpenAiCompatible,
    Anthropic,
    Gemini,
    ChatGptPlan,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredProviderProfile {
    alias: ProviderAlias,
    display_name: String,
    default_model: Option<ModelName>,
    kind: ConfiguredProviderKind,
    protocol: Option<OpenAiProtocol>,
    reasoning_effort: Option<ReasoningEffort>,
    tier: Option<&'static str>,
}

impl ConfiguredProviderProfile {
    pub fn alias(&self) -> &ProviderAlias {
        &self.alias
    }

    pub fn display_name(&self) -> &str {
        &self.display_name
    }

    pub fn default_model(&self) -> Option<&ModelName> {
        self.default_model.as_ref()
    }

    pub fn kind(&self) -> ConfiguredProviderKind {
        self.kind
    }

    pub fn protocol(&self) -> Option<OpenAiProtocol> {
        self.protocol
    }

    pub fn reasoning_effort(&self) -> Option<&ReasoningEffort> {
        self.reasoning_effort.as_ref()
    }

    #[must_use]
    pub fn tier_spec(&self) -> ProviderTierSpec {
        provider_tier_spec(self.kind, self.protocol)
    }

    #[must_use]
    pub fn tier(&self) -> Option<&'static str> {
        self.tier
    }
}

/// UTF-8 secret string whose `Debug` output is always redacted and whose buffer
/// is best-effort cleared on drop.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(Vec<u8>);

impl SecretString {
    pub fn new(label: &str, value: &str) -> Result<Self, ConfigError> {
        validate_api_key_text(label, value)?;
        if value.trim() != value {
            return Err(ConfigError::Invalid(format!(
                "{label} must not have leading or trailing whitespace"
            )));
        }
        Ok(Self(value.as_bytes().to_vec()))
    }

    pub fn expose(&self) -> &str {
        str::from_utf8(&self.0).expect("SecretString is constructed from valid UTF-8")
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("<redacted>")
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

/// Source for a provider's API key: either a protected file on disk or an
/// in-memory secret loaded from a `MERRY_*` environment variable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiKeySource {
    File(PathBuf),
    Inline(SecretString),
}

impl ApiKeySource {
    pub fn resolve(&self) -> Result<String, ConfigError> {
        match self {
            Self::File(path) => read_api_key_file(path),
            Self::Inline(secret) => Ok(secret.expose().to_owned()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EffectiveProviderConfig {
    OpenAiCompatible(EffectiveOpenAiProviderConfig),
    Anthropic(EffectiveAnthropicProviderConfig),
    Gemini(EffectiveGeminiProviderConfig),
    ChatGptPlan(EffectiveChatGptPlanProviderConfig),
}

impl EffectiveProviderConfig {
    pub fn kind(&self) -> ConfiguredProviderKind {
        self.kind_and_protocol().0
    }

    pub fn base_url(&self) -> Option<&str> {
        match self {
            Self::OpenAiCompatible(c) => c.base_url.as_deref(),
            Self::ChatGptPlan(c) => c.base_url.as_deref(),
            Self::Anthropic(c) => c.base_url.as_deref(),
            Self::Gemini(c) => c.base_url.as_deref(),
        }
    }

    pub(crate) fn headers(&self) -> Option<&ProviderHeaders> {
        match self {
            Self::OpenAiCompatible(c) => Some(&c.headers),
            Self::Anthropic(c) => Some(&c.headers),
            Self::Gemini(c) => Some(&c.headers),
            Self::ChatGptPlan(_) => None,
        }
    }

    pub(crate) fn resolve_api_key(&self) -> Option<Result<String, ConfigError>> {
        match self {
            Self::OpenAiCompatible(c) => Some(c.resolve_api_key()),
            Self::Anthropic(c) => Some(c.resolve_api_key()),
            Self::Gemini(c) => Some(c.resolve_api_key()),
            Self::ChatGptPlan(_) => None,
        }
    }

    pub(crate) fn protocol(&self) -> Option<OpenAiProtocol> {
        self.kind_and_protocol().1
    }

    fn kind_and_protocol(&self) -> (ConfiguredProviderKind, Option<OpenAiProtocol>) {
        match self {
            Self::OpenAiCompatible(c) => {
                (ConfiguredProviderKind::OpenAiCompatible, Some(c.protocol))
            }
            Self::ChatGptPlan(_) => (ConfiguredProviderKind::ChatGptPlan, None),
            Self::Anthropic(_) => (ConfiguredProviderKind::Anthropic, None),
            Self::Gemini(_) => (ConfiguredProviderKind::Gemini, None),
        }
    }

    pub(crate) fn tier(&self) -> Option<&'static str> {
        match self {
            Self::OpenAiCompatible(c) => c.service_tier.map(OpenAiServiceTier::as_str),
            Self::ChatGptPlan(c) => c.service_tier.map(OpenAiServiceTier::as_str),
            Self::Anthropic(c) => c.speed.map(AnthropicSpeed::as_str),
            Self::Gemini(_) => None,
        }
    }

    /// Returns a copy with its provider-owned tier / speed updated to `tier`.
    pub fn with_tier(mut self, location: &str, tier: Option<&str>) -> Result<Self, ConfigError> {
        let (kind, protocol) = self.kind_and_protocol();
        let val = tier
            .map(|v| parse_provider_tier(location, kind, protocol, v))
            .transpose()?;
        let err = |e: &dyn fmt::Display| ConfigError::Invalid(e.to_string());
        match &mut self {
            Self::OpenAiCompatible(EffectiveOpenAiProviderConfig { service_tier, .. })
            | Self::ChatGptPlan(EffectiveChatGptPlanProviderConfig { service_tier, .. }) => {
                *service_tier = val
                    .map(OpenAiServiceTier::new)
                    .transpose()
                    .map_err(|e| err(&e))?;
            }
            Self::Anthropic(c) => {
                c.speed = val
                    .map(AnthropicSpeed::new)
                    .transpose()
                    .map_err(|e| err(&e))?;
            }
            Self::Gemini(_) => {}
        }
        Ok(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveChatGptPlanProviderConfig {
    pub alias: String,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub service_tier: Option<OpenAiServiceTier>,
    pub base_url: Option<String>,
    pub providers_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveOpenAiProviderConfig {
    pub model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub service_tier: Option<OpenAiServiceTier>,
    pub alias: String,
    pub protocol: OpenAiProtocol,
    pub base_url: Option<String>,
    pub files_api_enabled: Option<bool>,
    pub headers: ProviderHeaders,
    pub extra_body: ProviderExtraBody,
    pub api_key: ApiKeySource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveAnthropicProviderConfig {
    pub alias: String,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub speed: Option<AnthropicSpeed>,
    pub base_url: Option<String>,
    pub api_version: Option<String>,
    pub default_max_output_tokens: Option<u64>,
    pub files_api_enabled: Option<bool>,
    pub headers: ProviderHeaders,
    pub extra_body: ProviderExtraBody,
    pub api_key: ApiKeySource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveGeminiProviderConfig {
    pub alias: String,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub base_url: Option<String>,
    pub thinking_budget: Option<u32>,
    pub files_api_enabled: Option<bool>,
    pub headers: ProviderHeaders,
    pub extra_body: ProviderExtraBody,
    pub api_key: ApiKeySource,
}

macro_rules! impl_resolve_api_key {
    ($($ty:ty),+ $(,)?) => {
        $(impl $ty {
            pub fn resolve_api_key(&self) -> Result<String, ConfigError> {
                self.api_key.resolve()
            }
        })+
    };
}

impl_resolve_api_key!(
    EffectiveOpenAiProviderConfig,
    EffectiveAnthropicProviderConfig,
    EffectiveGeminiProviderConfig,
);

fn read_api_key_file(path: &Path) -> Result<String, ConfigError> {
    let value = fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    let value = value.trim().to_owned();
    validate_api_key_text(&format!("api_key_file {}", path.display()), &value)?;
    Ok(value)
}

#[derive(Debug, Deserialize, Default, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct ProvidersToml {
    pub(super) default: Option<DefaultProviderToml>,
    retry: Option<ProviderRetryToml>,
}

#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct DefaultProviderToml {
    pub(super) provider: String,
    model: String,
    reasoning_effort: Option<String>,
    service_tier: Option<String>,
    speed: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct NamedProviderToml {
    pub(super) display_name: Option<String>,
    pub(super) default_model: Option<String>,
    pub(super) reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) service_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) speed: Option<String>,
    #[serde(rename = "type")]
    pub(super) kind: Option<String>,
    pub(super) protocol: Option<OpenAiProtocol>,
    pub(super) base_url: Option<String>,
    pub(super) api_version: Option<String>,
    pub(super) default_max_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) thinking_budget: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) files_api_enabled: Option<bool>,
    pub(super) api_key_file: Option<String>,
    // Table fields must remain after all scalar fields so TOML serialization
    // never emits a scalar field after a table section.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) extra_body: BTreeMap<String, toml::Value>,
}

impl fmt::Debug for NamedProviderToml {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let header_keys: Vec<&str> = self.headers.keys().map(String::as_str).collect();
        let extra_body_keys: Vec<&str> = self.extra_body.keys().map(String::as_str).collect();
        formatter
            .debug_struct("NamedProviderToml")
            .field("display_name", &self.display_name)
            .field("default_model", &self.default_model)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("service_tier", &self.service_tier)
            .field("speed", &self.speed)
            .field("kind", &self.kind)
            .field("protocol", &self.protocol)
            .field("base_url", &self.base_url)
            .field("api_version", &self.api_version)
            .field("default_max_output_tokens", &self.default_max_output_tokens)
            .field("thinking_budget", &self.thinking_budget)
            .field("files_api_enabled", &self.files_api_enabled)
            .field("api_key_file", &self.api_key_file)
            .field("headers_keys", &header_keys)
            .field("extra_body_keys", &extra_body_keys)
            .finish()
    }
}

fn parse_provider_extensions(
    alias: &str,
    provider: &NamedProviderToml,
) -> Result<(ProviderHeaders, ProviderExtraBody), ConfigError> {
    let headers = ProviderHeaders::new(
        provider
            .headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str())),
    )
    .map_err(|error| {
        ConfigError::Invalid(format!("providers.{alias}.headers is invalid: {error}"))
    })?;
    let prefix = format!("providers.{alias}.extra_body");
    let mut fields = BTreeMap::new();
    for (key, value) in &provider.extra_body {
        fields.insert(
            key.clone(),
            toml_value_to_json(&format!("{prefix}.{key}"), value, 2)?,
        );
    }
    let extra_body = ProviderExtraBody::new(fields)
        .map_err(|error| ConfigError::Invalid(format!("{prefix} is invalid: {error}")))?;
    Ok((headers, extra_body))
}

fn toml_value_to_json(
    path: &str,
    value: &toml::Value,
    depth: usize,
) -> Result<serde_json::Value, ConfigError> {
    if matches!(value, toml::Value::Array(_) | toml::Value::Table(_))
        && depth > MAX_EXTRA_BODY_DEPTH
    {
        return Err(ConfigError::Invalid(format!(
            "{path}: extra_body exceeds maximum nesting depth of {MAX_EXTRA_BODY_DEPTH}"
        )));
    }
    match value {
        toml::Value::String(text) => Ok(serde_json::Value::String(text.clone())),
        toml::Value::Integer(int) => Ok(serde_json::Value::Number((*int).into())),
        toml::Value::Float(float) => {
            let number = serde_json::Number::from_f64(*float).ok_or_else(|| {
                ConfigError::Invalid(format!(
                    "{path}: non-finite floating-point values are not supported in extra_body"
                ))
            })?;
            Ok(serde_json::Value::Number(number))
        }
        toml::Value::Boolean(flag) => Ok(serde_json::Value::Bool(*flag)),
        toml::Value::Datetime(_) => Err(ConfigError::Invalid(format!(
            "{path}: TOML datetime values are not supported in extra_body"
        ))),
        toml::Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                out.push(toml_value_to_json(
                    &format!("{path}[{index}]"),
                    item,
                    depth + 1,
                )?);
            }
            Ok(serde_json::Value::Array(out))
        }
        toml::Value::Table(table) => {
            let mut map = serde_json::Map::with_capacity(table.len());
            for (key, child) in table {
                map.insert(
                    key.clone(),
                    toml_value_to_json(&format!("{path}.{key}"), child, depth + 1)?,
                );
            }
            Ok(serde_json::Value::Object(map))
        }
    }
}

fn reject_unsupported_fields(
    alias: &str,
    kind_label: &str,
    checks: &[(bool, &str)],
) -> Result<(), ConfigError> {
    for &(present, field) in checks {
        if present {
            return Err(ConfigError::Invalid(format!(
                "providers.{alias}.{field} is not supported for {kind_label} providers"
            )));
        }
    }
    Ok(())
}

fn validate_chatgpt_plan_fields(
    alias: &str,
    provider: &NamedProviderToml,
) -> Result<(), ConfigError> {
    reject_unsupported_fields(
        alias,
        "chatgpt-plan",
        &[
            (provider.api_key_file.is_some(), "api_key_file"),
            (provider.protocol.is_some(), "protocol"),
            (provider.api_version.is_some(), "api_version"),
            (
                provider.default_max_output_tokens.is_some(),
                "default_max_output_tokens",
            ),
            (provider.thinking_budget.is_some(), "thinking_budget"),
            (provider.files_api_enabled.is_some(), "files_api_enabled"),
            (!provider.headers.is_empty(), "headers"),
            (!provider.extra_body.is_empty(), "extra_body"),
        ],
    )?;
    if let Some(base_url) = provider.base_url.as_deref() {
        merry::providers::OpenAiProviderConfig::new("chatgpt-plan-validation-key")
            .map_err(|error| ConfigError::Invalid(error.to_string()))?
            .with_base_url(base_url)
            .map_err(|error| {
                ConfigError::Invalid(format!("providers.{alias}.base_url is invalid: {error}"))
            })?;
    }
    Ok(())
}

pub(super) fn validate_provider_display_name(value: &str) -> Result<(), ConfigError> {
    let invalid = if value.trim().is_empty() {
        Some("must not be blank")
    } else if value.trim() != value {
        Some("must not have leading or trailing whitespace")
    } else if value.chars().count() > 128 {
        Some("must be at most 128 characters")
    } else if value.chars().any(char::is_control) {
        Some("must not contain control characters")
    } else {
        None
    };
    invalid.map_or(Ok(()), |msg| {
        Err(ConfigError::Invalid(format!("provider display_name {msg}")))
    })
}

#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ProviderRetryToml {
    #[serde(default = "default_true")]
    enabled: bool,
    max_attempts: Option<usize>,
    initial_delay_ms: Option<u64>,
    max_delay_ms: Option<u64>,
    max_elapsed_ms: Option<u64>,
    jitter: Option<bool>,
    #[serde(default)]
    wait_on_quota_exhausted: Option<bool>,
}

impl ProviderRetryToml {
    fn to_policy(&self) -> Result<ModelRetryPolicy, ConfigError> {
        let d = ModelRetryPolicy::coding_agent_default();
        let ms = |opt: Option<u64>, fallback: std::time::Duration| {
            std::time::Duration::from_millis(
                opt.unwrap_or_else(|| fallback.as_millis().min(u128::from(u64::MAX)) as u64),
            )
        };
        let policy = ModelRetryPolicy::new(
            self.enabled,
            self.max_attempts.unwrap_or(d.max_attempts()),
            ms(self.initial_delay_ms, d.initial_delay()),
            ms(self.max_delay_ms, d.max_delay()),
            ms(self.max_elapsed_ms, d.max_elapsed()),
            self.jitter.unwrap_or_else(|| d.jitter()),
        )
        .map_err(|e: ModelRetryPolicyError| {
            ConfigError::Invalid(format!("providers.retry is invalid: {e}"))
        })?;
        Ok(policy.with_quota_wait_enabled(self.wait_on_quota_exhausted.unwrap_or(false)))
    }
}

pub(super) fn validate_api_key_text(label: &str, value: &str) -> Result<(), ConfigError> {
    if value.trim().is_empty() {
        Err(ConfigError::Invalid(format!("{label} must not be blank")))
    } else if value.chars().any(char::is_control) {
        Err(ConfigError::Invalid(format!(
            "{label} must not contain control characters"
        )))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests;
