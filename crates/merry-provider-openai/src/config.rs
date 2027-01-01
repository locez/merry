//! Public configuration for the OpenAI-compatible provider.

use crate::OpenAiProviderError;
use merry_core::{HttpProxyPolicy, ProviderName};
use merry_llm::{
    BearerTokenProvider, MediaCapabilities, ModelCapabilities, ModelCard, ModelModalities,
    ProviderExtraBody, ProviderHeaders, ProviderTierSpec, ReasoningInputReplay,
    provider_support::{redact_secret, validate_required_config_text},
};
use serde::{Deserialize, Serialize};
use std::{fmt, sync::Arc};

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
const DEFAULT_PROVIDER_NAME: &str = "openai-compatible";
const CHATGPT_PLAN_PROVIDER_NAME: &str = "chatgpt";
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
    max_inline_request_bytes: Some(50 * 1024 * 1024),
    max_inline_part_bytes: Some(20 * 1024 * 1024),
    max_inline_image_bytes: None,
    max_media_items_per_request: None,
};

const RESPONSES_TIER_OPTIONS: &[&str] = &[
    "ultrafast",
    "fast",
    "priority",
    "flex",
    "default",
    "auto",
    "scale",
];
const CHAT_COMPLETIONS_TIER_OPTIONS: &[&str] =
    &["fast", "priority", "flex", "default", "auto", "scale"];
const CHATGPT_PLAN_TIER_OPTIONS: &[&str] = &["ultrafast", "priority", "default"];

/// OpenAI / ChatGPT Plan `service_tier` value selecting request processing priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenAiServiceTier {
    Ultrafast,
    Fast,
    Priority,
    Flex,
    Default,
    Auto,
    Scale,
}

impl OpenAiServiceTier {
    pub fn new(value: &str) -> Result<Self, OpenAiProviderError> {
        match value {
            "ultrafast" => Ok(Self::Ultrafast),
            "fast" => Ok(Self::Fast),
            "priority" => Ok(Self::Priority),
            "flex" => Ok(Self::Flex),
            "default" => Ok(Self::Default),
            "auto" => Ok(Self::Auto),
            "scale" => Ok(Self::Scale),
            _ => Err(OpenAiProviderError::invalid_config(format!(
                "OpenAiServiceTier {value:?} is not supported; expected one of {}",
                RESPONSES_TIER_OPTIONS.join(", ")
            ))),
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ultrafast => "ultrafast",
            Self::Fast => "fast",
            Self::Priority => "priority",
            Self::Flex => "flex",
            Self::Default => "default",
            Self::Auto => "auto",
            Self::Scale => "scale",
        }
    }
}

impl fmt::Display for OpenAiServiceTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// OpenAI-compatible wire protocol used by the provider.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenAiProtocol {
    /// OpenAI Responses API at `/responses`.
    #[default]
    Responses,
    /// OpenAI Chat Completions API at `/chat/completions`.
    ChatCompletions,
}

impl OpenAiProtocol {
    /// Returns the protocol-level `service_tier` specification for this OpenAI wire protocol.
    #[must_use]
    pub const fn tier_spec(self) -> ProviderTierSpec {
        ProviderTierSpec {
            param_name: "service_tier",
            options: match self {
                Self::Responses => RESPONSES_TIER_OPTIONS,
                Self::ChatCompletions => CHAT_COMPLETIONS_TIER_OPTIONS,
            },
        }
    }
}

/// Authentication mechanism used by [`OpenAiProviderConfig`].
#[derive(Clone)]
pub enum OpenAiAuth {
    /// Static API key sent via `Authorization: Bearer <key>`.
    ApiKey(String),
    /// Sign in with ChatGPT (SIWC) plan-usage bearer token provider.
    ChatGptPlan(Arc<dyn BearerTokenProvider>),
}

impl fmt::Debug for OpenAiAuth {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ApiKey(_) => formatter.write_str("OpenAiAuth::ApiKey(<redacted>)"),
            Self::ChatGptPlan(_) => {
                formatter.write_str("OpenAiAuth::ChatGptPlan(<chatgpt-plan-auth>)")
            }
        }
    }
}

/// OpenAI-compatible provider configuration.
#[derive(Clone)]
pub struct OpenAiProviderConfig {
    auth: OpenAiAuth,
    base_url: String,
    organization: Option<String>,
    project: Option<String>,
    provider_name: ProviderName,
    capabilities: ModelCapabilities,
    custom_capabilities: bool,
    files_api_enabled: Option<bool>,
    structured_output_override: Option<bool>,
    protocol: OpenAiProtocol,
    service_tier: Option<OpenAiServiceTier>,
    headers: ProviderHeaders,
    extra_body: ProviderExtraBody,
    proxy_policy: HttpProxyPolicy,
}

impl OpenAiProviderConfig {
    fn from_auth(auth: OpenAiAuth, name: &str) -> Result<Self, OpenAiProviderError> {
        let provider_name = ProviderName::new(name)
            .map_err(|e| OpenAiProviderError::invalid_config(format!("provider name: {e}")))?;
        let mut config = Self {
            auth,
            base_url: DEFAULT_BASE_URL.to_owned(),
            organization: None,
            project: None,
            provider_name,
            capabilities: default_capabilities()?,
            custom_capabilities: false,
            files_api_enabled: None,
            structured_output_override: None,
            protocol: OpenAiProtocol::Responses,
            service_tier: None,
            headers: ProviderHeaders::default(),
            extra_body: ProviderExtraBody::default(),
            proxy_policy: HttpProxyPolicy::SystemEnv,
        };
        config.sync_default_capabilities();
        Ok(config)
    }

    /// Creates a validated provider config with OpenAI-compatible defaults.
    pub fn new(api_key: &str) -> Result<Self, OpenAiProviderError> {
        validate_required_text("api_key", api_key)?;
        Self::from_auth(
            OpenAiAuth::ApiKey(api_key.to_owned()),
            DEFAULT_PROVIDER_NAME,
        )
    }

    /// Creates a validated provider config for Sign in with ChatGPT (SIWC) plan usage.
    pub fn chatgpt_plan(
        token_provider: Arc<dyn BearerTokenProvider>,
    ) -> Result<Self, OpenAiProviderError> {
        Self::from_auth(
            OpenAiAuth::ChatGptPlan(token_provider),
            CHATGPT_PLAN_PROVIDER_NAME,
        )
    }

    /// Returns the static `service_tier` specification for Sign in with ChatGPT plan usage.
    #[must_use]
    pub const fn chatgpt_plan_tier_spec() -> ProviderTierSpec {
        ProviderTierSpec {
            param_name: "service_tier",
            options: CHATGPT_PLAN_TIER_OPTIONS,
        }
    }

    /// Returns the `service_tier` specification supported by this provider configuration.
    #[must_use]
    pub fn tier_spec(&self) -> ProviderTierSpec {
        if self.is_chatgpt_plan() {
            Self::chatgpt_plan_tier_spec()
        } else {
            self.protocol.tier_spec()
        }
    }

    /// Returns the configured authentication mode.
    #[must_use]
    pub fn auth(&self) -> &OpenAiAuth {
        &self.auth
    }

    /// Returns whether this config uses Sign in with ChatGPT plan-usage authentication.
    #[must_use]
    pub fn is_chatgpt_plan(&self) -> bool {
        matches!(self.auth, OpenAiAuth::ChatGptPlan(_))
    }

    /// Returns a redacted API key for diagnostics, or `None` when using dynamic
    /// ChatGPT plan authentication.
    #[must_use]
    pub fn api_key_redacted(&self) -> Option<String> {
        match &self.auth {
            OpenAiAuth::ApiKey(api_key) => Some(redact_secret(api_key)),
            OpenAiAuth::ChatGptPlan(_) => None,
        }
    }

    /// Returns the base URL used for Responses requests.
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Returns the optional organization header value.
    #[must_use]
    pub fn organization(&self) -> Option<&str> {
        self.organization.as_deref()
    }

    /// Returns the optional project header value.
    #[must_use]
    pub fn project(&self) -> Option<&str> {
        self.project.as_deref()
    }

    /// Returns the Merry-owned provider name.
    #[must_use]
    pub fn provider_name(&self) -> &ProviderName {
        &self.provider_name
    }

    /// Returns the provider capability declaration.
    #[must_use]
    pub fn capabilities(&self) -> &ModelCapabilities {
        &self.capabilities
    }

    /// Returns whether OpenAI Files API uploads are enabled for this config.
    #[must_use]
    pub fn files_api_enabled(&self) -> bool {
        self.files_api_enabled
            .unwrap_or(!self.is_chatgpt_plan() && is_official_openai_base_url(&self.base_url))
    }

    /// Returns the selected OpenAI-compatible wire protocol.
    #[must_use]
    pub fn protocol(&self) -> OpenAiProtocol {
        self.protocol
    }

    /// Returns the configured OpenAI `service_tier`, if any.
    #[must_use]
    pub fn service_tier(&self) -> Option<OpenAiServiceTier> {
        self.service_tier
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

    /// Returns a config with a validated replacement base URL.
    pub fn with_base_url(mut self, base_url: &str) -> Result<Self, OpenAiProviderError> {
        validate_base_url(base_url)?;
        self.base_url = base_url.to_owned();
        self.sync_default_capabilities();
        Ok(self)
    }

    /// Returns a config with a validated organization value.
    pub fn with_organization(mut self, organization: &str) -> Result<Self, OpenAiProviderError> {
        if self.is_chatgpt_plan() {
            return Err(OpenAiProviderError::invalid_config(
                "organization is not supported for ChatGPT plan auth",
            ));
        }
        validate_required_text("organization", organization)?;
        self.organization = Some(organization.to_owned());
        Ok(self)
    }

    /// Returns a config with a validated project value.
    pub fn with_project(mut self, project: &str) -> Result<Self, OpenAiProviderError> {
        if self.is_chatgpt_plan() {
            return Err(OpenAiProviderError::invalid_config(
                "project is not supported for ChatGPT plan auth",
            ));
        }
        validate_required_text("project", project)?;
        self.project = Some(project.to_owned());
        Ok(self)
    }

    /// Returns a config with a validated Merry-owned provider name.
    pub fn with_provider_name(mut self, provider_name: &str) -> Result<Self, OpenAiProviderError> {
        self.provider_name = ProviderName::new(provider_name).map_err(|error| {
            OpenAiProviderError::invalid_config(format!("provider_name is invalid: {error}"))
        })?;
        Ok(self)
    }

    /// Returns a config with a replacement capability declaration.
    #[must_use]
    pub fn with_capabilities(mut self, capabilities: ModelCapabilities) -> Self {
        self.capabilities = capabilities;
        self.custom_capabilities = true;
        self
    }

    /// Returns a config declaring the provider/model context window size in tokens.
    #[must_use]
    pub fn with_context_window_tokens(mut self, tokens: std::num::NonZeroU64) -> Self {
        self.capabilities = self.capabilities.with_max_input_tokens(tokens);
        self
    }

    /// Enables or disables OpenAI Files API uploads for this configuration.
    #[must_use]
    pub fn with_files_api_enabled(mut self, enabled: bool) -> Self {
        self.files_api_enabled = Some(enabled);
        if !self.custom_capabilities {
            let mut media = *self.capabilities.media();
            media.supports_files_api = enabled;
            self.capabilities = self.capabilities.with_media(media);
        }
        self
    }

    /// Folds model-card modalities and structured-output capabilities into this config.
    #[must_use]
    pub fn with_model_card(mut self, card: &ModelCard) -> Self {
        self.capabilities = self.capabilities.with_model_card(card);
        if card.supports_structured_output.is_some() {
            self.structured_output_override = card.supports_structured_output;
        }
        self
    }

    /// Returns a config using the selected OpenAI-compatible wire protocol.
    pub fn with_protocol(mut self, protocol: OpenAiProtocol) -> Result<Self, OpenAiProviderError> {
        if self.is_chatgpt_plan() && protocol != OpenAiProtocol::Responses {
            return Err(OpenAiProviderError::invalid_config(
                "ChatGPT plan auth only supports the Responses protocol",
            ));
        }
        self.protocol = protocol;
        if let Some(tier) = self.service_tier {
            self.validate_service_tier(tier)?;
        }
        self.sync_default_capabilities();
        Ok(self)
    }

    /// Returns a config with a validated OpenAI `service_tier` override.
    pub fn with_service_tier(
        mut self,
        service_tier: Option<OpenAiServiceTier>,
    ) -> Result<Self, OpenAiProviderError> {
        if let Some(tier) = service_tier {
            self.validate_service_tier(tier)?;
        }
        self.service_tier = service_tier;
        Ok(self)
    }

    fn validate_service_tier(&self, tier: OpenAiServiceTier) -> Result<(), OpenAiProviderError> {
        let spec = self.tier_spec();
        if spec.supports(tier.as_str()) {
            return Ok(());
        }
        let scope = if self.is_chatgpt_plan() {
            "ChatGPT plan"
        } else if self.protocol == OpenAiProtocol::ChatCompletions {
            "OpenAI Chat Completions"
        } else {
            "OpenAI Responses"
        };
        let opts = spec.options.join(", ");
        Err(OpenAiProviderError::invalid_config(format!(
            "service_tier {:?} is not supported for {scope}; expected one of {opts}",
            tier.as_str()
        )))
    }

    /// Returns a config with validated custom HTTP headers.
    pub fn with_headers(mut self, headers: ProviderHeaders) -> Result<Self, OpenAiProviderError> {
        if self.is_chatgpt_plan() && !headers.is_empty() {
            return Err(OpenAiProviderError::invalid_config(
                "custom headers are not supported for ChatGPT plan auth",
            ));
        }
        self.headers = headers;
        Ok(self)
    }

    /// Returns a config with validated static JSON `extra_body` extensions.
    pub fn with_extra_body(
        mut self,
        extra_body: ProviderExtraBody,
    ) -> Result<Self, OpenAiProviderError> {
        if self.is_chatgpt_plan() && !extra_body.is_empty() {
            return Err(OpenAiProviderError::invalid_config(
                "extra_body is not supported for ChatGPT plan auth",
            ));
        }
        self.extra_body = extra_body;
        Ok(self)
    }

    /// Returns a config with an explicit outbound HTTP/SOCKS proxy policy.
    #[must_use]
    pub fn with_proxy_policy(mut self, proxy_policy: HttpProxyPolicy) -> Self {
        self.proxy_policy = proxy_policy;
        self
    }

    fn sync_default_capabilities(&mut self) {
        if !self.custom_capabilities {
            let official_api =
                !self.is_chatgpt_plan() && is_official_openai_base_url(&self.base_url);
            let mut media = *self.capabilities.media();
            media.supports_files_api = self.files_api_enabled();
            self.capabilities = std::mem::take(&mut self.capabilities)
                .with_reasoning_input_replay(default_reasoning_replay(
                    self.protocol,
                    &self.base_url,
                ))
                .with_structured_output(self.structured_output_override.unwrap_or(official_api))
                .with_json_object(official_api)
                .with_media(media);
        }
    }
}

fn default_reasoning_replay(protocol: OpenAiProtocol, base_url: &str) -> ReasoningInputReplay {
    match protocol {
        OpenAiProtocol::Responses => ReasoningInputReplay::ReplayBlocksOnly,
        OpenAiProtocol::ChatCompletions if is_official_openai_base_url(base_url) => {
            ReasoningInputReplay::None
        }
        OpenAiProtocol::ChatCompletions => ReasoningInputReplay::PlainText,
    }
}

fn is_official_openai_base_url(base_url: &str) -> bool {
    reqwest::Url::parse(base_url).is_ok_and(|url| {
        url.host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case("api.openai.com"))
    })
}

impl fmt::Debug for OpenAiProviderConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenAiProviderConfig")
            .field("auth", &self.auth)
            .field("base_url", &self.base_url)
            .field("organization", &self.organization)
            .field("project", &self.project)
            .field("provider_name", &self.provider_name)
            .field("capabilities", &self.capabilities)
            .field("protocol", &self.protocol)
            .field("service_tier", &self.service_tier)
            .field("headers", &self.headers)
            .field("extra_body", &self.extra_body)
            .field("proxy_policy", &self.proxy_policy)
            .finish()
    }
}

fn default_capabilities() -> Result<ModelCapabilities, OpenAiProviderError> {
    ModelCapabilities::new(true, true, true, true, None, None)
        .map(|caps| caps.with_media(DEFAULT_MEDIA))
        .map_err(|error| {
            OpenAiProviderError::invalid_config(format!(
                "default capabilities are invalid: {error}"
            ))
        })
}

fn validate_required_text(field: &'static str, value: &str) -> Result<(), OpenAiProviderError> {
    validate_required_config_text(field, value).map_err(OpenAiProviderError::invalid_config)
}

fn validate_base_url(base_url: &str) -> Result<(), OpenAiProviderError> {
    validate_required_text("base_url", base_url)?;
    let url = reqwest::Url::parse(base_url).map_err(|error| {
        OpenAiProviderError::invalid_config(format!("base_url is invalid: {error}"))
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(OpenAiProviderError::invalid_config(
            "base_url must use http or https",
        ));
    }
    if base_url
        .split_once("://")
        .is_none_or(|(_, authority)| authority.starts_with('/'))
    {
        return Err(OpenAiProviderError::invalid_config(
            "base_url must include a host",
        ));
    }
    if url.host_str().is_none() {
        return Err(OpenAiProviderError::invalid_config(
            "base_url must include a host",
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(OpenAiProviderError::invalid_config(
            "base_url must not include a query or fragment",
        ));
    }

    Ok(())
}
