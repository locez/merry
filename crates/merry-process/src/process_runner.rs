//! Host process adapter composition.
//!
//! This module wires the concrete environment, permission, sandbox, and
//! execution components while keeping host-process details out of runtime.

mod background;
pub(crate) mod capture;
pub(crate) mod capture_decode;
mod env_isolation;
mod environment;
mod execution;
#[cfg(all(feature = "sandbox", any(target_os = "linux", target_os = "macos")))]
mod permissions;
#[cfg(all(feature = "sandbox", any(target_os = "linux", target_os = "macos")))]
mod sandbox_execution;
mod tokio_runner;
#[cfg(windows)]
mod windows_job;

pub use env_isolation::{DEFAULT_REMOVED_ENV_PREFIX, ProcessEnvIsolation};
#[cfg(all(feature = "sandbox", any(target_os = "linux", target_os = "macos")))]
pub use environment::WorkspaceProcessEnvironment;
pub use environment::action_process_path;
pub use merry_runtime::ProcessSessionPermissions;
#[cfg(all(feature = "sandbox", any(target_os = "linux", target_os = "macos")))]
pub use permissions::{WorkspaceProcessRunner, WorkspaceProcessRunnerFactory};
pub use tokio_runner::TokioProcessRunner;

pub(crate) use background::{BackgroundSupervisor, prune_exited_vec};
pub(crate) use capture::SessionLogDir;
#[cfg(all(feature = "sandbox", any(target_os = "linux", target_os = "macos")))]
pub(crate) use environment::process_current_dir;
pub(crate) use environment::validate_os_string;

#[cfg(test)]
pub(crate) mod tests;
