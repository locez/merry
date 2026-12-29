use super::ConfiguredModelProvider;
use merry_provider_gemini::{GeminiProvider, GeminiProviderConfig, GeminiProviderError};

/// Creates a Google Gemini provider component builder.
#[must_use]
pub fn gemini() -> GeminiProviderBuilder {
    GeminiProviderBuilder::new()
}

define_provider_builder! {
    /// Builder for Google Gemini provider components.
    builder: GeminiProviderBuilder,
    error: GeminiProviderBuildError,
    missing_config: "Gemini provider config is missing",
    missing_model: "Gemini model is missing",
    config: GeminiProviderConfig,
    provider: GeminiProvider,
    provider_error: GeminiProviderError
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_gemini_component_without_network() {
        let provider = gemini()
            .api_key("test-gemini-key")
            .expect("valid key")
            .model_name("gemini-2.5-pro")
            .expect("valid model")
            .files_api_enabled(false)
            .build()
            .expect("component should build");
        assert_eq!(provider.model().as_str(), "gemini-2.5-pro");
    }
}
