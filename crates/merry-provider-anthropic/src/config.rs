use crate::AnthropicProviderError;
use merry_core::{HttpProxyPolicy, ProviderName};
use merry_llm::{
    MediaCapabilities, ModelCapabilities, ModelCard, ModelModalities, ProviderExtraBody,
    ProviderHeaders, ProviderTierSpec, ReasoningInputReplay,
    provider_support::{redact_secret, validate_required_config_text},
};
use serde::{Deserialize, Serialize};
use std::{fmt, num::NonZeroU64};

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
const DEFAULT_API_VERSION: &str = "2023-06-01";
const DEFAULT_PROVIDER_NAME: &str = "anthropic";
const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 32_000;
const DEFAULT_MEDIA: MediaCapabilities = MediaCapabilities {
    input_modalities: ModelModalities {
        text: true,
        image: true,
        pdf: true,
        audio: false,
        video: false,
    },
    supports_files_api: true,
    supports_remote_urls: true,
    supports_tool_result_media: true,
    supports_assistant_media: false,
    max_inline_request_bytes: Some(32 * 1024 * 1024),
    max_inline_part_bytes: Some(32 * 1024 * 1024),
    max_inline_image_bytes: Some(5 * 1024 * 1024),
    max_media_items_per_request: Some(100),
};
const ANTHROPIC_SPEED_OPTIONS: &[&str] = &["fast", "standard"];

/// Anthropic Messages API `speed` parameter (`"fast"` / `"standard"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnthropicSpeed {
    Fast,
    Standard,
}

impl AnthropicSpeed {
    pub fn new(value: &str) -> Result<Self, AnthropicProviderError> {
        match value {
            "fast" => Ok(Self::Fast),
            "standard" => Ok(Self::Standard),
            _ => Err(AnthropicProviderError::invalid_config(format!(
                "AnthropicSpeed {value:?} is not supported; expected one of {}",
                ANTHROPIC_SPEED_OPTIONS.join(", ")
            ))),
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Standard => "standard",
        }
    }
}

impl fmt::Display for AnthropicSpeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Public Anthropic Messages provider configuration.
#[derive(Clone)]
pub struct AnthropicProviderConfig {
    api_key: String,
    base_url: String,
    api_version: String,
    default_max_output_tokens: NonZeroU64,
    provider_name: ProviderName,
    capabilities: ModelCapabilities,
    files_api_enabled: bool,
    speed: Option<AnthropicSpeed>,
    headers: ProviderHeaders,
    extra_body: ProviderExtraBody,
    proxy_policy: HttpProxyPolicy,
}

impl AnthropicProviderConfig {
    /// Creates a validated config with Anthropic API defaults.
    pub fn new(api_key: &str) -> Result<Self, AnthropicProviderError> {
        validate_required_text("api_key", api_key)?;
        Ok(Self {
            api_key: api_key.to_owned(),
            base_url: DEFAULT_BASE_URL.to_owned(),
            api_version: DEFAULT_API_VERSION.to_owned(),
            default_max_output_tokens: NonZeroU64::new(DEFAULT_MAX_OUTPUT_TOKENS)
                .expect("default output-token limit is non-zero"),
            provider_name: ProviderName::new(DEFAULT_PROVIDER_NAME).map_err(|error| {
                AnthropicProviderError::invalid_config(format!(
                    "default provider name is invalid: {error}"
                ))
            })?,
            capabilities: ModelCapabilities::new(true, true, true, true, None, None)
                .map(|caps| {
                    caps.with_reasoning_input_replay(ReasoningInputReplay::ReplayBlocksOnly)
                        .with_tool_choice_none_invalidates_messages_cache(true)
                        .with_media(DEFAULT_MEDIA)
                })
                .map_err(|error| {
                    AnthropicProviderError::invalid_config(format!(
                        "default capabilities are invalid: {error}"
                    ))
                })?,
            files_api_enabled: true,
            speed: None,
            headers: ProviderHeaders::default(),
            extra_body: ProviderExtraBody::default(),
            proxy_policy: HttpProxyPolicy::SystemEnv,
        })
    }

    /// Returns the static protocol-level `speed` specification for Anthropic Messages.
    #[must_use]
    pub const fn tier_spec() -> ProviderTierSpec {
        ProviderTierSpec {
            param_name: "speed",
            options: ANTHROPIC_SPEED_OPTIONS,
        }
    }

    #[must_use]
    pub fn api_key_redacted(&self) -> String {
        redact_secret(&self.api_key)
    }

    pub(crate) fn api_key(&self) -> &str {
        &self.api_key
    }

    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    #[must_use]
    pub fn api_version(&self) -> &str {
        &self.api_version
    }

    #[must_use]
    pub fn default_max_output_tokens(&self) -> NonZeroU64 {
        self.default_max_output_tokens
    }

    #[must_use]
    pub fn provider_name(&self) -> &ProviderName {
        &self.provider_name
    }

    #[must_use]
    pub fn capabilities(&self) -> &ModelCapabilities {
        &self.capabilities
    }

    /// Returns whether Anthropic Files API uploads are enabled for this config.
    #[must_use]
    pub fn files_api_enabled(&self) -> bool {
        self.files_api_enabled
    }

    /// Returns the configured Anthropic `speed` mode, if any.
    #[must_use]
    pub fn speed(&self) -> Option<AnthropicSpeed> {
        self.speed
    }

    /// Returns custom HTTP headers configured for this provider.
    #[must_use]
    pub fn headers(&self) -> &ProviderHeaders {
        &self.headers
    }

    /// Returns static JSON `extra_body` extensions merged into inference requests.
    #[must_use]
    pub fn extra_body(&self) -> &ProviderExtraBody {
        &self.extra_body
    }

    /// Returns the outbound HTTP/SOCKS proxy routing policy.
    #[must_use]
    pub fn proxy_policy(&self) -> &HttpProxyPolicy {
        &self.proxy_policy
    }

    pub fn with_base_url(mut self, base_url: &str) -> Result<Self, AnthropicProviderError> {
        validate_base_url(base_url)?;
        self.base_url = base_url.to_owned();
        Ok(self)
    }

    pub fn with_api_version(mut self, version: &str) -> Result<Self, AnthropicProviderError> {
        validate_required_text("api_version", version)?;
        self.api_version = version.to_owned();
        Ok(self)
    }

    #[must_use]
    pub fn with_default_max_output_tokens(mut self, limit: NonZeroU64) -> Self {
        self.default_max_output_tokens = limit;
        self
    }

    pub fn with_provider_name(mut self, name: &str) -> Result<Self, AnthropicProviderError> {
        self.provider_name = ProviderName::new(name).map_err(|error| {
            AnthropicProviderError::invalid_config(format!("provider_name is invalid: {error}"))
        })?;
        Ok(self)
    }

    #[must_use]
    pub fn with_capabilities(mut self, capabilities: ModelCapabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// Returns a config declaring the provider/model context window size in tokens.
    #[must_use]
    pub fn with_context_window_tokens(mut self, tokens: NonZeroU64) -> Self {
        self.capabilities = self.capabilities.with_max_input_tokens(tokens);
        self
    }

    /// Enables or disables Anthropic Files API uploads for this configuration.
    #[must_use]
    pub fn with_files_api_enabled(mut self, enabled: bool) -> Self {
        self.files_api_enabled = enabled;
        let mut media = *self.capabilities.media();
        media.supports_files_api = enabled;
        self.capabilities = self.capabilities.with_media(media);
        self
    }

    /// Folds model-card modalities and structured-output capabilities into this config.
    #[must_use]
    pub fn with_model_card(mut self, card: &ModelCard) -> Self {
        self.capabilities = self.capabilities.with_model_card(card);
        self
    }

    /// Returns a config with an optional Anthropic Messages `speed` override.
    #[must_use]
    pub fn with_speed(mut self, speed: Option<AnthropicSpeed>) -> Self {
        self.speed = speed;
        self
    }

    /// Returns a config with validated custom HTTP headers.
    #[must_use]
    pub fn with_headers(mut self, headers: ProviderHeaders) -> Self {
        self.headers = headers;
        self
    }

    /// Returns a config with validated static JSON `extra_body` extensions.
    #[must_use]
    pub fn with_extra_body(mut self, extra_body: ProviderExtraBody) -> Self {
        self.extra_body = extra_body;
        self
    }

    /// Returns a config with an explicit outbound HTTP/SOCKS proxy policy.
    #[must_use]
    pub fn with_proxy_policy(mut self, proxy_policy: HttpProxyPolicy) -> Self {
        self.proxy_policy = proxy_policy;
        self
    }
}

impl fmt::Debug for AnthropicProviderConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AnthropicProviderConfig")
            .field("api_key", &"<redacted>")
            .field("base_url", &self.base_url)
            .field("api_version", &self.api_version)
            .field("default_max_output_tokens", &self.default_max_output_tokens)
            .field("provider_name", &self.provider_name)
            .field("capabilities", &self.capabilities)
            .field("speed", &self.speed)
            .field("headers", &self.headers)
            .field("extra_body", &self.extra_body)
            .field("proxy_policy", &self.proxy_policy)
            .finish()
    }
}

fn validate_required_text(field: &'static str, value: &str) -> Result<(), AnthropicProviderError> {
    validate_required_config_text(field, value).map_err(AnthropicProviderError::invalid_config)
}

fn validate_base_url(base_url: &str) -> Result<(), AnthropicProviderError> {
    validate_required_text("base_url", base_url)?;
    let url = reqwest::Url::parse(base_url).map_err(|error| {
        AnthropicProviderError::invalid_config(format!("base_url is invalid: {error}"))
    })?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || url.query().is_some()
        || url.fragment().is_some()
        || base_url
            .split_once("://")
            .is_none_or(|(_, authority)| authority.starts_with('/'))
    {
        return Err(AnthropicProviderError::invalid_config(
            "base_url must be an http(s) URL with a host and no query or fragment",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults_are_valid_and_debug_is_redacted() {
        let config = AnthropicProviderConfig::new("sk-ant-test").expect("valid config");
        assert_eq!(config.base_url(), DEFAULT_BASE_URL);
        assert_eq!(config.api_version(), DEFAULT_API_VERSION);
        assert_eq!(config.default_max_output_tokens().get(), 32_000);
        assert_eq!(config.provider_name().as_str(), "anthropic");
        assert!(config.capabilities().supports_parallel_tool_calls());
        assert!(config.capabilities().replays_reasoning_input());
        assert_eq!(
            config.capabilities().reasoning_input_replay(),
            ReasoningInputReplay::ReplayBlocksOnly
        );
        let debug = format!("{config:?}");
        assert!(!debug.contains("sk-ant-test"));
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn config_rejects_invalid_secrets_versions_and_urls() {
        for key in ["", " key", "key ", "bad\nkey"] {
            assert!(AnthropicProviderConfig::new(key).is_err());
        }
        assert!(
            AnthropicProviderConfig::new("key")
                .and_then(|config| config.with_base_url("ftp://example.com"))
                .is_err()
        );
        assert!(
            AnthropicProviderConfig::new("key")
                .and_then(|config| config.with_base_url("https://example.com?secret=1"))
                .is_err()
        );
        assert!(
            AnthropicProviderConfig::new("key")
                .and_then(|config| config.with_api_version(" "))
                .is_err()
        );
    }
}
