mod error;
mod permission;
mod process;
mod runtime;
mod sandbox;

pub use error::CodingRuntimeError;
pub use merry::profiles::{
    CodingAutoFallback, CodingModelRoleConfig as RuntimeRoleProviderConfig, CodingPermissionMode,
    CodingPermissionPolicy, CodingSubagentsConfig,
};
pub use permission::{AutoFallback, PermissionMode, TuiFlagOverrides};
#[cfg(any(test, feature = "test-utils"))]
pub use process::fixed_process_backend;
pub use process::{
    ActionProcessBackend, ActionProcessBackendOptions, SandboxMode, action_process_runner_for_mode,
};
#[cfg(any(test, feature = "test-utils"))]
pub use runtime::build_headless_coding;
#[cfg(any(test, feature = "test-utils"))]
pub use runtime::{
    CodingRuntimeOptions, build_coding_runtime, build_headless_coding_with_policy_composition,
    resume_headless_coding,
};
pub use runtime::{
    ConfiguredWorkspaceRequest, HeadlessCodingRuntimeInput, PreparedWorkspaceInputs,
    build_coding_session_builder, build_coding_session_builder_with_memory_root,
    prepare_configured_workspace_inputs,
};
pub use sandbox::coding_agent_process_admission;

#[cfg(test)]
mod tests;
