//! Public configuration for the OpenAI-compatible provider.

use crate::OpenAiProviderError;
use merry_core::{HttpProxyPolicy, ProviderName};
use merry_llm::{
    BearerTokenProvider, ModelCapabilities, ServiceTier,
    provider_support::{redact_secret, validate_required_config_text},
};
use serde::{Deserialize, Serialize};
use std::{fmt, sync::Arc};

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
const DEFAULT_PROVIDER_NAME: &str = "openai-compatible";
const CHATGPT_PLAN_PROVIDER_NAME: &str = "chatgpt";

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
    /// Returns whether a request on this protocol may carry `service_tier`.
    ///
    /// The `ultrafast` tier is exposed by the OpenAI Responses API only; Chat
    /// Completions rejects it, so it is not a portable openai-compatible tier.
    #[must_use]
    pub const fn supports_service_tier(self, service_tier: ServiceTier) -> bool {
        match service_tier {
            ServiceTier::Ultrafast => matches!(self, Self::Responses),
            ServiceTier::Auto
            | ServiceTier::Default
            | ServiceTier::Fast
            | ServiceTier::Flex
            | ServiceTier::Priority
            | ServiceTier::Scale => true,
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
    protocol: OpenAiProtocol,
    proxy_policy: HttpProxyPolicy,
}

impl OpenAiProviderConfig {
    /// Creates a validated provider config with OpenAI-compatible defaults.
    pub fn new(api_key: &str) -> Result<Self, OpenAiProviderError> {
        validate_required_text("api_key", api_key)?;

        Ok(Self {
            auth: OpenAiAuth::ApiKey(api_key.to_owned()),
            base_url: DEFAULT_BASE_URL.to_owned(),
            organization: None,
            project: None,
            provider_name: ProviderName::new(DEFAULT_PROVIDER_NAME).map_err(|error| {
                OpenAiProviderError::invalid_config(format!(
                    "default provider name is invalid: {error}"
                ))
            })?,
            capabilities: default_capabilities()?,
            custom_capabilities: false,
            protocol: OpenAiProtocol::Responses,
            proxy_policy: HttpProxyPolicy::SystemEnv,
        })
    }

    /// Creates a validated provider config for Sign in with ChatGPT (SIWC) plan usage.
    ///
    /// Defaults to `https://api.openai.com/v1`, [`OpenAiProtocol::Responses`],
    /// and provider name `"chatgpt"`.
    pub fn chatgpt_plan(
        token_provider: Arc<dyn BearerTokenProvider>,
    ) -> Result<Self, OpenAiProviderError> {
        Ok(Self {
            auth: OpenAiAuth::ChatGptPlan(token_provider),
            base_url: DEFAULT_BASE_URL.to_owned(),
            organization: None,
            project: None,
            provider_name: ProviderName::new(CHATGPT_PLAN_PROVIDER_NAME).map_err(|error| {
                OpenAiProviderError::invalid_config(format!(
                    "default provider name is invalid: {error}"
                ))
            })?,
            capabilities: default_capabilities()?,
            custom_capabilities: false,
            protocol: OpenAiProtocol::Responses,
            proxy_policy: HttpProxyPolicy::SystemEnv,
        })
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

    /// Returns the selected OpenAI-compatible wire protocol.
    #[must_use]
    pub fn protocol(&self) -> OpenAiProtocol {
        self.protocol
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
        self.sync_default_reasoning_replay();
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

    /// Returns a config using the selected OpenAI-compatible wire protocol.
    pub fn with_protocol(mut self, protocol: OpenAiProtocol) -> Result<Self, OpenAiProviderError> {
        if self.is_chatgpt_plan() && protocol != OpenAiProtocol::Responses {
            return Err(OpenAiProviderError::invalid_config(
                "ChatGPT plan auth only supports the Responses protocol",
            ));
        }
        self.protocol = protocol;
        self.sync_default_reasoning_replay();
        Ok(self)
    }

    /// Returns a config with an explicit outbound HTTP/SOCKS proxy policy.
    #[must_use]
    pub fn with_proxy_policy(mut self, proxy_policy: HttpProxyPolicy) -> Self {
        self.proxy_policy = proxy_policy;
        self
    }

    fn sync_default_reasoning_replay(&mut self) {
        if !self.custom_capabilities {
            self.capabilities = std::mem::take(&mut self.capabilities).with_reasoning_input_replay(
                default_replays_reasoning_input(self.protocol, &self.base_url),
            );
        }
    }
}

fn default_replays_reasoning_input(protocol: OpenAiProtocol, base_url: &str) -> bool {
    matches!(protocol, OpenAiProtocol::ChatCompletions) && !is_official_openai_base_url(base_url)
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
            .field("proxy_policy", &self.proxy_policy)
            .finish()
    }
}

fn default_capabilities() -> Result<ModelCapabilities, OpenAiProviderError> {
    ModelCapabilities::new(true, true, true, true, None, None).map_err(|error| {
        OpenAiProviderError::invalid_config(format!("default capabilities are invalid: {error}"))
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
