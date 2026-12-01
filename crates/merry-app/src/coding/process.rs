use super::CodingRuntimeError;
#[cfg(any(test, feature = "test-utils"))]
use merry::process::ProcessSession;
use merry::process::{
    LocalProcessBackend, ProcessBackend, ProcessBackendMode, ProcessBackendOptions,
};
use serde::{Deserialize, Serialize};
use std::{path::Path, sync::Arc};

pub type ActionProcessBackend = Arc<dyn ProcessBackend>;
pub type ActionProcessBackendOptions = ProcessBackendOptions;

/// Selects whether process actions run in the workspace sandbox or on the host.
///
/// Defaults to [`SandboxMode::Workspace`] on Linux and macOS when built with
/// the `sandbox` feature, and to [`SandboxMode::Off`] otherwise (explicit
/// `--sandbox workspace` still fails closed).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxMode {
    /// Confine each action to the workspace sandbox.
    #[cfg_attr(
        all(feature = "sandbox", any(target_os = "linux", target_os = "macos")),
        default
    )]
    Workspace,
    /// Run actions in the host process environment.
    #[cfg_attr(
        not(all(feature = "sandbox", any(target_os = "linux", target_os = "macos"))),
        default
    )]
    Off,
}

impl SandboxMode {
    /// Canonical kebab-case CLI/config spelling for this sandbox mode.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::Off => "off",
        }
    }

    #[must_use]
    pub const fn uses_action_sandbox(self) -> bool {
        matches!(self, Self::Workspace)
    }

    #[must_use]
    pub const fn backend_mode(self) -> ProcessBackendMode {
        match self {
            Self::Off => ProcessBackendMode::Host,
            Self::Workspace => ProcessBackendMode::Isolated,
        }
    }
}

pub fn action_process_runner_for_mode(
    workspace_root: &Path,
    options: ActionProcessBackendOptions,
    mode: SandboxMode,
) -> Result<ActionProcessBackend, CodingRuntimeError> {
    let backend = LocalProcessBackend::new(workspace_root, mode.backend_mode(), options)?;
    Ok(Arc::new(backend))
}

#[cfg(any(test, feature = "test-utils"))]
pub fn fixed_process_backend(session: ProcessSession) -> ActionProcessBackend {
    Arc::new(LocalProcessBackend::from_session(session))
}
