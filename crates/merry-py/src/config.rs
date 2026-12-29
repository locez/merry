//! Typed provider, compaction, and interactive-settings boundary parsing for `merry-py`.
//!
//! Delegates to [`merry::binding::wire`] and maps [`BindingProviderBuildError`]
//! into Python exceptions.

use crate::error;
use merry::{
    binding::wire::{self, BindingProviderBuildError},
    providers::{ProviderExtraBody, ProviderHeaders},
};
use pyo3::PyErr;

pub(crate) use merry::binding::wire::{parse_compaction_config, parse_compaction_policy};

/// Map a [`BindingProviderBuildError`] into its Python exception domain.
pub(crate) fn provider_err(err: BindingProviderBuildError) -> PyErr {
    match err {
        BindingProviderBuildError::Config(msg) => error::config_message_to_py(msg),
        BindingProviderBuildError::FeatureDisabled {
            feature,
            capability,
        } => error::feature_disabled_to_py(feature, capability),
        BindingProviderBuildError::Provider(msg) => error::provider_message_to_py(msg),
    }
}

pub(crate) fn parse_provider_extensions(
    headers_json: Option<&str>,
    extra_body_json: Option<&str>,
) -> Result<(Option<ProviderHeaders>, Option<ProviderExtraBody>), PyErr> {
    let headers = headers_json
        .map(wire::parse_provider_headers_json)
        .transpose()
        .map_err(provider_err)?;
    let extra_body = extra_body_json
        .map(wire::parse_provider_extra_body_json)
        .transpose()
        .map_err(provider_err)?;
    Ok((headers, extra_body))
}

pub(crate) fn parse_interactive_settings_update(
    payload: &str,
) -> Result<merry::AgentSettingsUpdate, PyErr> {
    wire::parse_interactive_settings_update(payload).map_err(provider_err)
}
