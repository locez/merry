//! Structured FFI error model mapped 1-to-1 from [`merry::binding::diagnostics`].

use merry::binding::{
    MerryErrorDomain, MerryErrorInfo, MerryRetryability, diagnostics,
    wire::BindingProviderBuildError,
};
use thiserror::Error;

/// Provider-neutral SDK error domain matching `merry_core::MerryErrorDomain`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MerryErrorDomainKind {
    Config,
    Provider,
    Runtime,
    Tool,
    Policy,
    Context,
    Compaction,
    Sandbox,
    Internal,
}

impl From<&MerryErrorDomain> for MerryErrorDomainKind {
    fn from(domain: &MerryErrorDomain) -> Self {
        match domain {
            MerryErrorDomain::Config => Self::Config,
            MerryErrorDomain::Provider => Self::Provider,
            MerryErrorDomain::Runtime => Self::Runtime,
            MerryErrorDomain::Tool => Self::Tool,
            MerryErrorDomain::Policy => Self::Policy,
            MerryErrorDomain::Context => Self::Context,
            MerryErrorDomain::Compaction => Self::Compaction,
            MerryErrorDomain::Sandbox => Self::Sandbox,
            MerryErrorDomain::Internal => Self::Internal,
        }
    }
}

/// Provider-neutral retry guidance matching `merry_core::MerryRetryability`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MerryRetryabilityKind {
    Retryable,
    NotRetryable,
    UserActionRequired,
    Cancelled,
    Unknown,
}

impl From<&MerryRetryability> for MerryRetryabilityKind {
    fn from(retryability: &MerryRetryability) -> Self {
        match retryability {
            MerryRetryability::Retryable => Self::Retryable,
            MerryRetryability::NotRetryable => Self::NotRetryable,
            MerryRetryability::UserActionRequired => Self::UserActionRequired,
            MerryRetryability::Cancelled => Self::Cancelled,
            MerryRetryability::Unknown => Self::Unknown,
        }
    }
}

/// Structured error exported across UniFFI boundaries.
#[derive(Debug, Clone, PartialEq, Eq, Error, uniffi::Error)]
pub enum MerryFfiError {
    /// Structured Merry diagnostic carrying code, domain, retryability, and context.
    #[error("[{code}] {message}")]
    Diagnostic {
        code: String,
        domain: MerryErrorDomainKind,
        retryability: MerryRetryabilityKind,
        message: String,
        hint: Option<String>,
        context_json: Option<String>,
    },
    /// Virtual terminal session has shut down or been dropped.
    #[error("virtual terminal session is closed")]
    TerminalClosed,
    /// Virtual terminal bounded input queue is currently full.
    #[error("virtual terminal input queue is full")]
    TerminalQueueFull,
}

impl From<MerryErrorInfo> for MerryFfiError {
    fn from(info: MerryErrorInfo) -> Self {
        let context_json = if info.context().is_empty() {
            None
        } else {
            serde_json::to_string(info.context()).ok()
        };
        Self::Diagnostic {
            code: info.code().to_owned(),
            domain: MerryErrorDomainKind::from(info.domain()),
            retryability: MerryRetryabilityKind::from(info.retryability()),
            message: info.message().to_owned(),
            hint: info.hint().map(str::to_owned),
            context_json,
        }
    }
}

pub(crate) fn from_agent_build_error(error: merry::AgentBuildError) -> MerryFfiError {
    diagnostics::classify_agent_build_error(&error).into()
}

pub(crate) fn from_agent_error(error: merry::AgentError) -> MerryFfiError {
    diagnostics::classify_agent_error(&error).into()
}

pub(crate) fn from_profile_build_error(
    error: merry::profiles::CodingAgentProfileBuildError,
) -> MerryFfiError {
    diagnostics::classify_profile_build_error(&error).into()
}

pub(crate) fn from_provider_build_error(error: BindingProviderBuildError) -> MerryFfiError {
    match error {
        BindingProviderBuildError::Config(message) => config_error(message),
        BindingProviderBuildError::FeatureDisabled {
            feature,
            capability,
        } => feature_disabled(feature, capability),
        BindingProviderBuildError::Provider(message) => {
            diagnostics::provider_config_error_info(&message).into()
        }
    }
}

pub(crate) fn from_binding_run_error(error: merry::binding::BindingRunError) -> MerryFfiError {
    error.into_error_info().into()
}

pub(crate) fn builder_consumed() -> MerryFfiError {
    diagnostics::builder_consumed_error_info().into()
}

pub(crate) fn run_state_error(message: impl AsRef<str>) -> MerryFfiError {
    diagnostics::run_state_error_info(message.as_ref()).into()
}

pub(crate) fn config_error(message: impl AsRef<str>) -> MerryFfiError {
    diagnostics::config_error_info(message.as_ref()).into()
}

#[cfg(feature = "tui")]
pub(crate) fn provider_error(message: impl AsRef<str>) -> MerryFfiError {
    diagnostics::provider_config_error_info(message.as_ref()).into()
}

pub(crate) fn feature_disabled(feature: &str, capability: &str) -> MerryFfiError {
    diagnostics::feature_disabled_error_info(feature, capability).into()
}

pub(crate) fn protocol_error(message: impl AsRef<str>) -> MerryFfiError {
    diagnostics::protocol_error_info(message.as_ref()).into()
}

pub(crate) fn serialization_error(error: &serde_json::Error) -> MerryFfiError {
    diagnostics::serialization_error_info(error).into()
}

#[cfg(feature = "tui")]
pub(crate) fn runtime_error(code: &str, message: impl AsRef<str>) -> MerryFfiError {
    diagnostics::build_error_info(
        code,
        MerryErrorDomain::Runtime,
        MerryRetryability::Unknown,
        message.as_ref(),
        None,
        None,
    )
    .into()
}
