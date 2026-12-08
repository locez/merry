use super::ConfiguredModelProvider;
use merry_llm::{BearerTokenProvider, HttpProxyPolicy, ModelError, ModelName, ModelRetryPolicy};
use merry_provider_openai::{OpenAiProvider, OpenAiProviderConfig, OpenAiProviderError};
use std::{num::NonZeroU64, sync::Arc};
use thiserror::Error;

/// Creates an OpenAI-compatible provider component builder.
#[must_use]
pub fn openai_compatible() -> OpenAiCompatibleProviderBuilder {
    OpenAiCompatibleProviderBuilder::new()
}

/// Creates a Sign in with ChatGPT (SIWC) plan-usage provider component builder.
pub fn chatgpt_plan(
    token_provider: Arc<dyn BearerTokenProvider>,
) -> Result<OpenAiCompatibleProviderBuilder, OpenAiCompatibleProviderBuildError> {
    Ok(OpenAiCompatibleProviderBuilder::new()
        .provider_config(OpenAiProviderConfig::chatgpt_plan(token_provider)?))
}

/// Builder for OpenAI-compatible provider components.
#[derive(Clone, Default)]
pub struct OpenAiCompatibleProviderBuilder {
    config: Option<OpenAiProviderConfig>,
    model: Option<ModelName>,
    retry_policy: Option<ModelRetryPolicy>,
    context_window_tokens: Option<NonZeroU64>,
    proxy_policy: Option<HttpProxyPolicy>,
}

impl OpenAiCompatibleProviderBuilder {
    /// Creates an empty OpenAI-compatible provider builder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the full provider configuration.
    #[must_use]
    pub fn provider_config(mut self, config: OpenAiProviderConfig) -> Self {
        self.config = Some(config);
        self
    }

    /// Sets the provider API key and default OpenAI-compatible config.
    pub fn api_key(mut self, api_key: &str) -> Result<Self, OpenAiCompatibleProviderBuildError> {
        self.config = Some(OpenAiProviderConfig::new(api_key)?);
        Ok(self)
    }

    /// Sets the provider base URL on the existing provider config.
    ///
    /// Call [`OpenAiCompatibleProviderBuilder::api_key`] or
    /// [`OpenAiCompatibleProviderBuilder::provider_config`] before this method.
    pub fn base_url(mut self, base_url: &str) -> Result<Self, OpenAiCompatibleProviderBuildError> {
        let config = self
            .config
            .ok_or(OpenAiCompatibleProviderBuildError::MissingProviderConfig)?;
        self.config = Some(config.with_base_url(base_url)?);
        Ok(self)
    }

    /// Sets the provider model.
    #[must_use]
    pub fn model(mut self, model: ModelName) -> Self {
        self.model = Some(model);
        self
    }

    /// Sets and validates the provider model by name.
    pub fn model_name(mut self, model: &str) -> Result<Self, OpenAiCompatibleProviderBuildError> {
        self.model = Some(ModelName::new(model)?);
        Ok(self)
    }

    /// Sets provider-neutral retry behavior for this provider component.
    #[must_use]
    pub fn retry_policy(mut self, retry_policy: ModelRetryPolicy) -> Self {
        self.retry_policy = Some(retry_policy);
        self
    }

    /// Sets the model context window size reported by this provider component.
    #[must_use]
    pub fn context_window_tokens(mut self, tokens: NonZeroU64) -> Self {
        self.context_window_tokens = Some(tokens);
        self
    }

    /// Sets the outbound HTTP/SOCKS proxy routing policy for this provider.
    #[must_use]
    pub fn proxy_policy(mut self, proxy_policy: HttpProxyPolicy) -> Self {
        self.proxy_policy = Some(proxy_policy);
        self
    }

    /// Builds a provider-neutral configured provider component.
    pub fn build(self) -> Result<ConfiguredModelProvider, OpenAiCompatibleProviderBuildError> {
        let mut config = self
            .config
            .ok_or(OpenAiCompatibleProviderBuildError::MissingProviderConfig)?;
        if let Some(tokens) = self.context_window_tokens {
            config = config.with_context_window_tokens(tokens);
        }
        if let Some(proxy_policy) = self.proxy_policy {
            config = config.with_proxy_policy(proxy_policy);
        }
        let model = self
            .model
            .ok_or(OpenAiCompatibleProviderBuildError::MissingModel)?;
        let provider =
            ConfiguredModelProvider::primary(Arc::new(OpenAiProvider::new(config)?), model);
        Ok(if let Some(retry_policy) = self.retry_policy {
            provider.with_retry_policy(retry_policy)
        } else {
            provider
        })
    }
}

/// Errors raised while constructing an OpenAI-compatible provider component.
#[derive(Debug, Error)]
pub enum OpenAiCompatibleProviderBuildError {
    /// No provider config was supplied.
    #[error("OpenAI-compatible provider config is missing")]
    MissingProviderConfig,
    /// No model was supplied.
    #[error("OpenAI-compatible model is missing")]
    MissingModel,
    /// Provider configuration was invalid.
    #[error(transparent)]
    Provider(#[from] OpenAiProviderError),
    /// Model configuration was invalid.
    #[error(transparent)]
    Model(#[from] ModelError),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_provider_component_without_network_request() {
        let provider = openai_compatible()
            .api_key("sk-test")
            .expect("api key should be valid")
            .base_url("https://api.example.test/v1")
            .expect("base URL should be valid")
            .model_name("gpt-test")
            .expect("model should be valid")
            .retry_policy(ModelRetryPolicy::coding_agent_default())
            .build()
            .expect("provider component should build");

        assert_eq!(provider.model().as_str(), "gpt-test");
    }

    #[test]
    fn validates_provider_component_inputs() {
        assert!(matches!(
            openai_compatible().api_key(""),
            Err(OpenAiCompatibleProviderBuildError::Provider(_))
        ));
        assert!(matches!(
            openai_compatible().model_name(" "),
            Err(OpenAiCompatibleProviderBuildError::Model(_))
        ));
        assert!(matches!(
            openai_compatible().base_url("https://api.example.test/v1"),
            Err(OpenAiCompatibleProviderBuildError::MissingProviderConfig)
        ));
        assert!(matches!(
            openai_compatible()
                .api_key("sk-test")
                .expect("api key should be valid")
                .build(),
            Err(OpenAiCompatibleProviderBuildError::MissingModel)
        ));
    }

    #[test]
    fn builds_chatgpt_plan_provider_component_without_network_request() {
        use merry_llm::{AuthTokenError, BearerTokenFuture, BearerTokenRefresh};

        struct StubTokenProvider;
        impl BearerTokenProvider for StubTokenProvider {
            fn bearer_token<'a>(&'a self, _refresh: BearerTokenRefresh) -> BearerTokenFuture<'a> {
                Box::pin(async { Ok::<_, AuthTokenError>("tok-test".to_owned()) })
            }
        }

        let provider = chatgpt_plan(Arc::new(StubTokenProvider))
            .expect("chatgpt plan config should be valid")
            .base_url("https://api.example.test/v1")
            .expect("base url should be valid")
            .model_name("gpt-5.4")
            .expect("model should be valid")
            .build()
            .expect("chatgpt plan provider should build");
        assert_eq!(provider.model().as_str(), "gpt-5.4");
    }
}
