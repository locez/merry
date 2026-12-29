use super::ConfiguredModelProvider;
use merry_llm::BearerTokenProvider;
use merry_provider_openai::{OpenAiProvider, OpenAiProviderConfig, OpenAiProviderError};
use std::sync::Arc;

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

define_provider_builder! {
    /// Builder for OpenAI-compatible provider components.
    builder: OpenAiCompatibleProviderBuilder,
    error: OpenAiCompatibleProviderBuildError,
    missing_config: "OpenAI-compatible provider config is missing",
    missing_model: "OpenAI-compatible model is missing",
    config: OpenAiProviderConfig,
    provider: OpenAiProvider,
    provider_error: OpenAiProviderError
}

#[cfg(test)]
mod tests {
    use super::*;
    use merry_llm::ModelRetryPolicy;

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
            .files_api_enabled(true)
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
