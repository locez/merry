//! Typed provider, compaction, and interactive-settings boundary parsing for `merry-py`.
//!
//! Delegates to [`merry::binding::wire`] and maps [`BindingProviderBuildError`]
//! into Python exceptions.

use crate::error;
use merry::binding::wire::{self, BindingProviderBuildError};
use pyo3::PyErr;

pub(crate) use merry::binding::wire::{parse_compaction_config, parse_compaction_policy};

/// Python-boundary wrapper preserving `MerryConfigError` vs `MerryProviderError`.
pub(crate) struct ProviderBuildError(BindingProviderBuildError);

impl ProviderBuildError {
    pub(crate) fn into_py_err(self) -> PyErr {
        match self.0 {
            BindingProviderBuildError::Config(message) => error::config_message_to_py(message),
            BindingProviderBuildError::FeatureDisabled {
                feature,
                capability,
            } => error::feature_disabled_to_py(feature, capability),
            BindingProviderBuildError::Provider(message) => error::provider_message_to_py(message),
        }
    }
}

pub(crate) fn build_openai_compatible_provider(
    api_key: &str,
    model: &str,
    base_url: Option<&str>,
    protocol: Option<&str>,
    context_window_tokens: Option<u64>,
    service_tier: Option<&str>,
) -> Result<merry::providers::ConfiguredModelProvider, ProviderBuildError> {
    wire::build_openai_compatible_provider(
        api_key,
        model,
        base_url,
        protocol,
        service_tier,
        context_window_tokens,
        None,
    )
    .map_err(ProviderBuildError)
}

pub(crate) fn build_anthropic_provider(
    api_key: &str,
    model: &str,
    base_url: Option<&str>,
    context_window_tokens: Option<u64>,
    speed: Option<&str>,
) -> Result<merry::providers::ConfiguredModelProvider, ProviderBuildError> {
    wire::build_anthropic_provider(api_key, model, base_url, speed, context_window_tokens, None)
        .map_err(ProviderBuildError)
}

pub(crate) fn parse_interactive_settings_update(
    payload: &str,
) -> Result<merry::InteractiveSettingsUpdate, ProviderBuildError> {
    wire::parse_interactive_settings_update(payload).map_err(ProviderBuildError)
}
