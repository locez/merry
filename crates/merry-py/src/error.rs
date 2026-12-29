//! Stable error translation for the Python boundary.
//!
//! Error classification lives in [`merry::binding::diagnostics`] so Python and
//! UniFFI bindings share one authoritative diagnostic taxonomy.

use merry::binding::{MerryErrorInfo, diagnostics};
use pyo3::{
    create_exception,
    exceptions::{PyException, PyValueError},
    prelude::*,
};

create_exception!(_merry, NativeMerryError, PyException);

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add(
        "NativeMerryError",
        module.py().get_type::<NativeMerryError>(),
    )?;
    Ok(())
}

pub(crate) fn error_info_to_py(info: MerryErrorInfo) -> PyErr {
    match serde_json::to_string(&info) {
        Ok(payload) => NativeMerryError::new_err(payload),
        Err(error) => PyValueError::new_err(format!(
            "failed to serialize native Merry diagnostic: {error}"
        )),
    }
}

pub(crate) fn agent_build_error_to_py(error: merry::AgentBuildError) -> PyErr {
    error_info_to_py(diagnostics::classify_agent_build_error(&error))
}

pub(crate) fn agent_error_to_py(error: merry::AgentError) -> PyErr {
    error_info_to_py(diagnostics::classify_agent_error(&error))
}

pub(crate) fn runtime_error_to_py(error: merry::runtime::RuntimeError) -> PyErr {
    agent_error_to_py(merry::AgentError::from(error))
}

pub(crate) fn session_store_error_to_py(error: merry::SessionStoreError) -> PyErr {
    runtime_error_to_py(merry::runtime::RuntimeError::SessionStore { source: error })
}

pub(crate) fn builder_consumed_to_py() -> PyErr {
    error_info_to_py(diagnostics::builder_consumed_error_info())
}

pub(crate) fn binding_run_error_to_py(error: merry::binding::BindingRunError) -> PyErr {
    error_info_to_py(error.into_error_info())
}

#[cfg(feature = "test-utils")]
pub(crate) fn run_state_message_to_py(message: impl AsRef<str>) -> PyErr {
    error_info_to_py(diagnostics::run_state_error_info(message.as_ref()))
}

pub(crate) fn provider_message_to_py(message: impl AsRef<str>) -> PyErr {
    error_info_to_py(diagnostics::provider_config_error_info(message.as_ref()))
}

pub(crate) fn profile_build_error_to_py(
    error: merry::profiles::CodingAgentProfileBuildError,
) -> PyErr {
    error_info_to_py(diagnostics::classify_profile_build_error(&error))
}

pub(crate) fn config_message_to_py(message: impl AsRef<str>) -> PyErr {
    error_info_to_py(diagnostics::config_error_info(message.as_ref()))
}

pub(crate) fn feature_disabled_to_py(feature: &str, capability: &str) -> PyErr {
    error_info_to_py(diagnostics::feature_disabled_error_info(
        feature, capability,
    ))
}

pub(crate) fn protocol_message_to_py(message: impl AsRef<str>) -> PyErr {
    error_info_to_py(diagnostics::protocol_error_info(message.as_ref()))
}

pub(crate) fn serialization_error_to_py(error: serde_json::Error) -> PyErr {
    error_info_to_py(diagnostics::serialization_error_info(&error))
}
