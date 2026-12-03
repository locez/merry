//! Session-bound desktop headless browser spawner.
//!
//! Tracks the owning [`crate::ProcessSession`]'s live sandbox mode so headless
//! Chromium runs inside [`crate::BrowserSandboxProfile`] whenever desktop
//! `--sandbox workspace` is active (with `feature = "sandbox"`), runs directly
//! on the host under `--sandbox off (unrestricted)`, and never registers the
//! browser process in the user-visible `BackgroundSupervisor`.

use crate::{ProcessBackendMode, ProcessEnvIsolation, confinement};
use merry_runtime::ProcessRunnerError;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, RwLock},
};

/// Spawns private headless browser child processes according to the owning
/// process session's live sandbox mode.
#[derive(Debug, Clone)]
pub struct BrowserProcessSpawner {
    live_sandbox_mode: Arc<RwLock<ProcessBackendMode>>,
    denied_paths: Vec<PathBuf>,
    env_isolation: ProcessEnvIsolation,
}

impl BrowserProcessSpawner {
    pub(crate) fn new(
        live_sandbox_mode: Arc<RwLock<ProcessBackendMode>>,
        workspace_root: PathBuf,
        mut product_private_paths: Vec<PathBuf>,
        env_isolation: ProcessEnvIsolation,
    ) -> Self {
        let mut denied_paths = Vec::with_capacity(product_private_paths.len() + 1);
        denied_paths.push(workspace_root);
        denied_paths.append(&mut product_private_paths);
        Self {
            live_sandbox_mode,
            denied_paths,
            env_isolation,
        }
    }

    /// Returns the currently active sandbox mode observed by this spawner.
    #[must_use]
    pub fn current_mode(&self) -> ProcessBackendMode {
        *self
            .live_sandbox_mode
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Spawns a private headless browser child process.
    ///
    /// In [`ProcessBackendMode::Isolated`], confines the process with
    /// `BrowserSandboxProfile` (zero workspace, zero `$HOME`, zero `providers/`)
    /// or fails closed when OS sandboxing is unavailable. In
    /// [`ProcessBackendMode::Host`], spawns directly on the host without a fake
    /// sandbox while still stripping isolated environment variables.
    pub async fn spawn(
        &self,
        executable: &Path,
        args: &[String],
        profile_dir: Option<&Path>,
    ) -> Result<tokio::process::Child, ProcessRunnerError> {
        match self.current_mode() {
            ProcessBackendMode::Host => {
                let mut cmd = tokio::process::Command::new(executable);
                for name in self.env_isolation.resolve_removed_names() {
                    cmd.env_remove(name);
                }
                cmd.args(args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true);
                cmd.spawn().map_err(|source| {
                    ProcessRunnerError::infrastructure(format!(
                        "failed spawning Chrome/Chromium ({}): {source}",
                        executable.display()
                    ))
                })
            }
            ProcessBackendMode::Isolated => {
                let Some(profile_dir) = profile_dir else {
                    return Err(ProcessRunnerError::infrastructure(
                        "sandboxed browser launch requires an isolated temporary profile directory",
                    ));
                };
                confinement::spawn_sandboxed_browser(
                    executable,
                    args,
                    profile_dir,
                    &self.denied_paths,
                    &self.env_isolation,
                )
                .await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LiveProcessBackend, ProcessBackend, ProcessBackendOptions, ProcessSessionRequest};
    use merry_core::CapabilityPolicy;
    use merry_runtime::NetworkAccessDecision;

    #[test]
    fn live_backend_replace_updates_spawner_mode_and_child_network_policy() {
        let temp = tempfile::tempdir().expect("tempdir");
        let backend = LiveProcessBackend::new(
            temp.path(),
            ProcessBackendMode::Host,
            ProcessBackendOptions::new()
                .with_network_policy(CapabilityPolicy::Ask)
                .with_allowed_domains(["docs.rs"]),
        )
        .expect("live host backend");

        let parent_session = backend.new_session();
        let child_session = backend
            .new_session_with(ProcessSessionRequest::new())
            .expect("child session");
        let parent_spawner = parent_session.browser_spawner(temp.path());
        let child_spawner = child_session.browser_spawner(temp.path());
        let child_net = child_session.live_network_access_policy();

        assert_eq!(parent_spawner.current_mode(), ProcessBackendMode::Host);
        assert_eq!(child_spawner.current_mode(), ProcessBackendMode::Host);
        assert_eq!(
            child_net.snapshot().evaluate_host("docs.rs", &[]),
            NetworkAccessDecision::Allow
        );

        // Live-update network policy to Deny and remove docs.rs: running child
        // session must observe the new baseline immediately.
        let _ = backend
            .replace_preserving_session_grants(
                temp.path(),
                ProcessBackendMode::Host,
                ProcessBackendOptions::new().with_network_policy(CapabilityPolicy::Deny),
            )
            .expect("replace preserving session grants");
        assert_eq!(
            child_net.snapshot().evaluate_host("docs.rs", &[]),
            NetworkAccessDecision::Deny
        );

        // Live-update back to Ask + new allowed domain: child observes immediately.
        let _ = backend
            .replace_preserving_session_grants(
                temp.path(),
                ProcessBackendMode::Host,
                ProcessBackendOptions::new()
                    .with_network_policy(CapabilityPolicy::Ask)
                    .with_allowed_domains(["crates.io"]),
            )
            .expect("replace with crates.io");
        assert_eq!(
            child_net.snapshot().evaluate_host("crates.io", &[]),
            NetworkAccessDecision::Allow
        );
        assert_eq!(
            child_net.snapshot().evaluate_host("docs.rs", &[]),
            NetworkAccessDecision::RequireReview
        );
    }

    #[cfg(not(feature = "sandbox"))]
    #[tokio::test]
    async fn browser_spawner_without_sandbox_feature_fails_closed_in_isolated_mode() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mode = Arc::new(RwLock::new(ProcessBackendMode::Isolated));
        let spawner = BrowserProcessSpawner::new(
            Arc::clone(&mode),
            temp.path().to_path_buf(),
            Vec::new(),
            ProcessEnvIsolation::default(),
        );
        let err = spawner
            .spawn(
                Path::new("/bin/sh"),
                &["-c".to_owned(), "true".to_owned()],
                Some(temp.path()),
            )
            .await
            .expect_err("isolated browser spawn must fail closed without sandbox feature");
        assert!(
            err.to_string().contains("sandbox"),
            "expected sandbox unavailable error, got: {err}"
        );

        *mode.write().expect("mode lock") = ProcessBackendMode::Host;
        assert_eq!(spawner.current_mode(), ProcessBackendMode::Host);
    }
}
