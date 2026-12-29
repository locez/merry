use super::ConfiguredModelProvider;
use merry_provider_anthropic::{
    AnthropicProvider, AnthropicProviderConfig, AnthropicProviderError,
};

/// Creates an Anthropic provider component builder.
#[must_use]
pub fn anthropic() -> AnthropicProviderBuilder {
    AnthropicProviderBuilder::new()
}

define_provider_builder! {
    /// Builder for Anthropic provider components.
    builder: AnthropicProviderBuilder,
    error: AnthropicProviderBuildError,
    missing_config: "Anthropic provider config is missing",
    missing_model: "Anthropic model is missing",
    config: AnthropicProviderConfig,
    provider: AnthropicProvider,
    provider_error: AnthropicProviderError
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_anthropic_component_without_network() {
        let provider = anthropic()
            .api_key("sk-ant-test")
            .expect("valid key")
            .model_name("claude-test")
            .expect("valid model")
            .files_api_enabled(true)
            .build()
            .expect("component should build");
        assert_eq!(provider.model().as_str(), "claude-test");
    }
}
