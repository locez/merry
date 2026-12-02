//! Local and live-swappable host-process backend implementations.

use crate::{
    ProcessBackend, ProcessBackendError, ProcessBackendMode, ProcessBackendOptions, ProcessSession,
    ProcessSessionPermissions, ProcessSessionRequest, TokioProcessRunner,
};
#[cfg(all(feature = "sandbox", any(target_os = "linux", target_os = "macos")))]
use crate::{WorkspaceProcessEnvironment, WorkspaceProcessRunner, WorkspaceProcessRunnerFactory};
#[cfg(all(feature = "sandbox", any(target_os = "linux", target_os = "macos")))]
use merry_core::CapabilityPolicy;
use merry_runtime::{
    AcceptedLocalWorkspaceProcessAdmission, PermissionRequest, PermissionedProcessRunnerFactory,
    ProcessRunner,
};
#[cfg(all(feature = "sandbox", any(target_os = "linux", target_os = "macos")))]
use merry_runtime::{HostIntegration, PathAccessRule};
#[cfg(all(feature = "sandbox", any(target_os = "linux", target_os = "macos")))]
use std::path::Path;
use std::{path::PathBuf, sync::Arc};

/// Current local host-process backend.
///
/// The backend owns the current host implementation choice. Its public
/// session contract is intentionally independent of that choice, so adding a
/// platform-specific backend does not change coding profile or runtime APIs.
#[derive(Clone)]
pub struct LocalProcessBackend {
    new_session: Arc<dyn Fn() -> ProcessSession + Send + Sync>,
    new_session_with: Arc<
        dyn Fn(ProcessSessionRequest) -> Result<ProcessSession, ProcessBackendError> + Send + Sync,
    >,
}

impl LocalProcessBackend {
    /// Creates a fixed backend from one already constructed session.
    ///
    /// This is intended for trusted adapters and deterministic test fixtures.
    /// Platform-selected production backends should use [`Self::new`] so the
    /// admission is created together with the concrete enforcement strategy.
    #[must_use]
    pub fn from_session(session: ProcessSession) -> Self {
        let child_session = session.clone();
        let scoped_session = session;
        Self {
            new_session: Arc::new(move || child_session.clone()),
            new_session_with: Arc::new(move |_request| Ok(scoped_session.clone())),
        }
    }

    #[cfg(test)]
    pub(crate) fn from_parts(
        admission: AcceptedLocalWorkspaceProcessAdmission,
        runner: Arc<dyn ProcessRunner>,
        permissioned_factory: Arc<dyn PermissionedProcessRunnerFactory>,
    ) -> Self {
        Self::from_session(ProcessSession::from_parts(
            admission,
            runner,
            permissioned_factory,
        ))
    }

    /// Creates a platform-selected local process backend.
    ///
    /// # Errors
    ///
    /// Returns a [`ProcessBackendError`] when the selected backend cannot be
    /// configured or the requested isolated behavior is unavailable.
    pub fn new(
        workspace_root: impl Into<PathBuf>,
        mode: ProcessBackendMode,
        options: ProcessBackendOptions,
    ) -> Result<Self, ProcessBackendError> {
        Self::new_with_shared_state(workspace_root, mode, options, None, None)
    }

    fn new_with_shared_state(
        workspace_root: impl Into<PathBuf>,
        mode: ProcessBackendMode,
        options: ProcessBackendOptions,
        shared_background: Option<crate::process_runner::BackgroundSupervisor>,
        shared_permissions: Option<ProcessSessionPermissions>,
    ) -> Result<Self, ProcessBackendError> {
        match mode {
            ProcessBackendMode::Host => Self::unrestricted_with_shared_state(
                workspace_root,
                options,
                shared_background,
                shared_permissions,
            ),
            ProcessBackendMode::Isolated => Self::sandboxed_with_shared_state(
                workspace_root,
                options,
                shared_background,
                shared_permissions,
            ),
        }
    }

    /// Creates the current host-process implementation without an inner
    /// operating-system sandbox.
    ///
    /// # Errors
    ///
    /// Returns a [`ProcessBackendError::Runner`] when an environment override
    /// cannot be validated by the host runner.
    pub fn unrestricted(
        workspace_root: impl Into<PathBuf>,
        options: ProcessBackendOptions,
    ) -> Result<Self, ProcessBackendError> {
        Self::unrestricted_with_shared_state(workspace_root, options, None, None)
    }

    fn unrestricted_with_shared_state(
        workspace_root: impl Into<PathBuf>,
        options: ProcessBackendOptions,
        shared_background: Option<crate::process_runner::BackgroundSupervisor>,
        shared_permissions: Option<ProcessSessionPermissions>,
    ) -> Result<Self, ProcessBackendError> {
        let workspace_root = workspace_root.into();
        let environment_overrides = options.environment_overrides;
        let env_isolation = options.env_isolation;
        let mut runner = TokioProcessRunner::new_at_workspace_root(workspace_root.clone())
            .with_env_isolation(env_isolation.clone())?
            .with_environment_overrides(environment_overrides.clone())?;
        if let Some(background) = shared_background {
            runner = runner.with_background(background);
        }
        let runner = Arc::new(runner);
        let permissioned_factory = Arc::new(UnrestrictedPermissionedProcessRunnerFactory::new(
            Arc::clone(&runner) as Arc<dyn ProcessRunner>,
        ));
        let path_rules = options.path_rules;
        let workspace_writable = options.workspace_writable;
        let permissions = shared_permissions.unwrap_or_default();
        let default_session = ProcessSession::from_parts(
            AcceptedLocalWorkspaceProcessAdmission::accept_host(),
            runner,
            permissioned_factory,
        )
        .with_session_permissions(permissions.clone())
        .with_access_policy_inputs(path_rules.clone(), workspace_writable);
        let fallback_session = default_session.clone();
        Ok(Self {
            new_session: Arc::new(move || default_session.clone()),
            new_session_with: Arc::new(move |request| {
                let Some(root_override) = request.workspace_root else {
                    return Ok(fallback_session.clone());
                };
                let runner = Arc::new(
                    TokioProcessRunner::new_at_workspace_root(root_override)
                        .with_env_isolation(env_isolation.clone())?
                        .with_environment_overrides(environment_overrides.clone())?,
                );
                let permissioned_factory =
                    Arc::new(UnrestrictedPermissionedProcessRunnerFactory::new(
                        Arc::clone(&runner) as Arc<dyn ProcessRunner>,
                    ));
                let child_permissions = match request.inherited_permissions.as_ref() {
                    Some(view) => ProcessSessionPermissions::from_inherited_view(view)?,
                    None => ProcessSessionPermissions::new(),
                };
                let mut combined_rules = path_rules.clone();
                combined_rules.extend(request.extra_path_rules);
                Ok(ProcessSession::from_parts(
                    AcceptedLocalWorkspaceProcessAdmission::accept_host(),
                    runner,
                    permissioned_factory,
                )
                .with_session_permissions(child_permissions)
                .with_access_policy_inputs(
                    combined_rules,
                    workspace_writable && request.workspace_writable,
                ))
            }),
        })
    }

    /// Creates the current isolated local-process implementation.
    ///
    /// On Linux, each action is confined with Landlock and, unless that action
    /// was granted network, a seccomp filter. On macOS, each action is confined
    /// with a Seatbelt profile. Other targets return
    /// [`ProcessBackendError::UnsupportedIsolation`].
    ///
    /// # Errors
    ///
    /// Returns a [`ProcessBackendError`] when the workspace or sandbox
    /// environment is invalid, a configured path cannot be enforced, or this
    /// target has no isolated backend.
    pub fn sandboxed(
        workspace_root: impl Into<PathBuf>,
        options: ProcessBackendOptions,
    ) -> Result<Self, ProcessBackendError> {
        Self::sandboxed_with_shared_state(workspace_root, options, None, None)
    }
}

#[cfg(all(feature = "sandbox", any(target_os = "linux", target_os = "macos")))]
impl LocalProcessBackend {
    fn sandboxed_with_shared_state(
        workspace_root: impl Into<PathBuf>,
        options: ProcessBackendOptions,
        shared_background: Option<crate::process_runner::BackgroundSupervisor>,
        shared_permissions: Option<ProcessSessionPermissions>,
    ) -> Result<Self, ProcessBackendError> {
        let workspace_root = workspace_root.into();
        let mut environment = WorkspaceProcessEnvironment::from_current_process()
            .with_host_integrations(options.host_integrations)
            .with_env_isolation(options.env_isolation)?
            .with_overrides(options.environment_overrides)?
            .validate_for_workspace(&workspace_root)?;
        if let Some(sockets) = options.gpg_agent_sockets {
            environment = environment.with_gpg_agent_sockets(sockets);
        }
        let mut rules_runner =
            WorkspaceProcessRunner::new_at_workspace_root(workspace_root.clone())
                .with_environment(environment.clone())
                .with_path_rules(options.path_rules.iter().cloned());
        if !options.workspace_writable {
            rules_runner = rules_runner.read_only_workspace();
        }
        rules_runner.ensure_sandbox_rules()?;
        Ok(Self::from_sandboxed_parts(SandboxedBackendParts {
            workspace_root,
            environment,
            path_rules: options.path_rules,
            network_policy: options.network_policy,
            denied_host_integrations: options.denied_host_integrations,
            workspace_writable: options.workspace_writable,
            shared_background,
            shared_permissions,
        }))
    }

    fn from_sandboxed_parts(parts: SandboxedBackendParts) -> Self {
        let SandboxedBackendParts {
            workspace_root,
            environment,
            path_rules,
            network_policy,
            denied_host_integrations,
            workspace_writable,
            shared_background,
            shared_permissions,
        } = parts;
        let child_workspace_root = workspace_root.clone();
        let child_environment = environment.clone();
        let child_path_rules = path_rules.clone();
        let child_denied_integrations = denied_host_integrations.clone();
        let scoped_workspace_root = workspace_root;
        let scoped_environment = environment;
        let scoped_path_rules = path_rules;
        Self {
            new_session: Arc::new(move || {
                Self::sandboxed_session(SandboxedSessionParts {
                    workspace_root: &child_workspace_root,
                    environment: &child_environment,
                    path_rules: &child_path_rules,
                    network_policy,
                    denied_host_integrations: &child_denied_integrations,
                    workspace_writable,
                    session_permissions: shared_permissions.clone().unwrap_or_default(),
                    background: shared_background.clone().unwrap_or_default(),
                })
            }),
            new_session_with: Arc::new(move |request| {
                let target_root = request
                    .workspace_root
                    .as_deref()
                    .unwrap_or(&scoped_workspace_root);
                // Intersection: a scoped session can narrow a writable backend
                // to read-only, never widen a read-only backend to writable.
                let effective_writable = workspace_writable && request.workspace_writable;
                let session_permissions = match request.inherited_permissions.as_ref() {
                    Some(view) => ProcessSessionPermissions::from_inherited_view(view)?,
                    None => ProcessSessionPermissions::new(),
                };
                let mut combined_rules =
                    Vec::with_capacity(scoped_path_rules.len() + request.extra_path_rules.len());
                combined_rules.extend(scoped_path_rules.iter().cloned());
                combined_rules.extend(request.extra_path_rules);
                let validated_env = if request.workspace_root.is_some() {
                    scoped_environment
                        .clone()
                        .validate_for_workspace(target_root)?
                } else {
                    scoped_environment.clone()
                };
                if request.workspace_root.is_some() || !combined_rules.is_empty() {
                    let mut rules_runner =
                        WorkspaceProcessRunner::new_at_workspace_root(target_root)
                            .with_environment(validated_env.clone())
                            .with_path_rules(combined_rules.iter().cloned());
                    if !effective_writable {
                        rules_runner = rules_runner.read_only_workspace();
                    }
                    rules_runner.ensure_sandbox_rules()?;
                }
                Ok(Self::sandboxed_session(SandboxedSessionParts {
                    workspace_root: target_root,
                    environment: &validated_env,
                    path_rules: &combined_rules,
                    network_policy,
                    denied_host_integrations: &denied_host_integrations,
                    workspace_writable: effective_writable,
                    session_permissions,
                    background: crate::process_runner::BackgroundSupervisor::new(),
                }))
            }),
        }
    }

    fn sandboxed_session(parts: SandboxedSessionParts<'_>) -> ProcessSession {
        let SandboxedSessionParts {
            workspace_root,
            environment,
            path_rules,
            network_policy,
            denied_host_integrations,
            workspace_writable,
            session_permissions,
            background,
        } = parts;
        let mut runner = WorkspaceProcessRunner::new_at_workspace_root(workspace_root)
            .with_environment(environment.clone())
            .with_path_rules(path_rules.iter().cloned())
            .with_background(background.clone());
        let mut permissioned_factory =
            WorkspaceProcessRunnerFactory::new_at_workspace_root(workspace_root)
                .with_environment(environment.clone())
                .with_path_rules(path_rules.iter().cloned())
                .with_network_policy(network_policy)
                .with_denied_host_integrations(denied_host_integrations.iter().copied())
                .with_background(background);
        if network_policy.is_preauthorized() {
            runner = runner.allow_network();
        }
        if !workspace_writable {
            runner = runner.read_only_workspace();
            permissioned_factory = permissioned_factory.read_only_workspace();
        }
        let runner = runner.with_session_permissions(session_permissions.clone());
        let permissioned_factory =
            permissioned_factory.with_session_permissions(session_permissions.clone());
        ProcessSession::from_parts(
            AcceptedLocalWorkspaceProcessAdmission::accept_local_workspace(),
            Arc::new(runner),
            Arc::new(permissioned_factory),
        )
        .with_session_permissions(session_permissions)
        .with_access_policy_inputs(path_rules.to_vec(), workspace_writable)
    }
}

#[cfg(all(feature = "sandbox", any(target_os = "linux", target_os = "macos")))]
struct SandboxedBackendParts {
    workspace_root: PathBuf,
    environment: WorkspaceProcessEnvironment,
    path_rules: Vec<PathAccessRule>,
    network_policy: CapabilityPolicy,
    denied_host_integrations: Vec<HostIntegration>,
    workspace_writable: bool,
    shared_background: Option<crate::process_runner::BackgroundSupervisor>,
    shared_permissions: Option<ProcessSessionPermissions>,
}

#[cfg(all(feature = "sandbox", any(target_os = "linux", target_os = "macos")))]
struct SandboxedSessionParts<'a> {
    workspace_root: &'a Path,
    environment: &'a WorkspaceProcessEnvironment,
    path_rules: &'a [PathAccessRule],
    network_policy: CapabilityPolicy,
    denied_host_integrations: &'a [HostIntegration],
    workspace_writable: bool,
    session_permissions: ProcessSessionPermissions,
    background: crate::process_runner::BackgroundSupervisor,
}

#[cfg(not(all(feature = "sandbox", any(target_os = "linux", target_os = "macos"))))]
impl LocalProcessBackend {
    fn sandboxed_with_shared_state(
        workspace_root: impl Into<PathBuf>,
        options: ProcessBackendOptions,
        shared_background: Option<crate::process_runner::BackgroundSupervisor>,
        shared_permissions: Option<ProcessSessionPermissions>,
    ) -> Result<Self, ProcessBackendError> {
        let _ = (
            workspace_root.into(),
            options,
            shared_background,
            shared_permissions,
        );
        Err(ProcessBackendError::UnsupportedIsolation {
            target_os: std::env::consts::OS,
        })
    }
}

impl ProcessBackend for LocalProcessBackend {
    fn new_session(&self) -> ProcessSession {
        (self.new_session)()
    }

    fn new_session_with(
        &self,
        request: ProcessSessionRequest,
    ) -> Result<ProcessSession, ProcessBackendError> {
        (self.new_session_with)(request)
    }
}

/// Process backend whose active mode and sandbox options can be swapped live
/// while keeping the parent session's background process supervisor and
/// live-updatable permission view intact.
///
/// Newly spawned child sessions via [`ProcessBackend::new_session_with`] read
/// the latest swapped backend automatically, while [`Self::replace`] clears
/// stale session-retained grants and returns a new parent [`ProcessSession`]
/// bound to the same background supervisor and permission view so retained
/// background processes remain inspectable/stoppable and future subagents
/// inherit only post-reload grants.
pub struct LiveProcessBackend {
    state: std::sync::RwLock<LocalProcessBackend>,
    session_background: crate::process_runner::BackgroundSupervisor,
    session_permissions: ProcessSessionPermissions,
    live_access_policy: Option<merry_runtime::LiveWorkspaceAccessPolicy>,
}

impl LiveProcessBackend {
    /// Creates a live-swappable local process backend.
    ///
    /// # Errors
    ///
    /// Returns a [`ProcessBackendError`] when the initial backend configuration
    /// is invalid or the requested isolated sandbox is unavailable.
    pub fn new(
        workspace_root: impl Into<PathBuf>,
        mode: ProcessBackendMode,
        options: ProcessBackendOptions,
    ) -> Result<Self, ProcessBackendError> {
        let workspace_root = workspace_root.into();
        let session_background = crate::process_runner::BackgroundSupervisor::new();
        let session_permissions = ProcessSessionPermissions::new();
        let backend = LocalProcessBackend::new_with_shared_state(
            workspace_root.clone(),
            mode,
            options,
            Some(session_background.clone()),
            Some(session_permissions.clone()),
        )?;
        let initial_session = backend.new_session();
        let initial_policy = live_access_policy_snapshot(&workspace_root, mode, &initial_session);
        Ok(Self {
            state: std::sync::RwLock::new(backend),
            session_background,
            session_permissions,
            live_access_policy: Some(merry_runtime::LiveWorkspaceAccessPolicy::new(
                initial_policy,
            )),
        })
    }

    /// Wraps a fixed process session (primarily for tests and custom adapters).
    #[must_use]
    pub fn from_session(session: ProcessSession) -> Self {
        Self {
            state: std::sync::RwLock::new(LocalProcessBackend::from_session(session)),
            session_background: crate::process_runner::BackgroundSupervisor::new(),
            session_permissions: ProcessSessionPermissions::new(),
            live_access_policy: None,
        }
    }

    /// Validates and installs a replacement backend configuration, returning a
    /// new parent [`ProcessSession`] sharing the existing background supervisor,
    /// live access-policy handle, and a freshly cleared session permission store.
    ///
    /// If validation fails, the active backend and retained session permissions
    /// remain unchanged.
    ///
    /// # Errors
    ///
    /// Returns a [`ProcessBackendError`] when the new configuration is invalid
    /// or the requested isolated sandbox is unavailable.
    pub fn replace(
        &self,
        workspace_root: impl Into<PathBuf>,
        mode: ProcessBackendMode,
        options: ProcessBackendOptions,
    ) -> Result<ProcessSession, ProcessBackendError> {
        let workspace_root = workspace_root.into();
        let next = LocalProcessBackend::new_with_shared_state(
            workspace_root.clone(),
            mode,
            options,
            Some(self.session_background.clone()),
            Some(self.session_permissions.clone()),
        )?;
        self.session_permissions.clear()?;
        let mut next_session = next.new_session();
        if let Some(live) = &self.live_access_policy {
            let next_policy = live_access_policy_snapshot(&workspace_root, mode, &next_session);
            live.replace(next_policy);
            next_session = next_session.with_live_access_policy(live.clone());
        }
        let mut guard = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = next;
        Ok(next_session)
    }
}

fn live_access_policy_snapshot(
    workspace_root: &std::path::Path,
    mode: ProcessBackendMode,
    session: &ProcessSession,
) -> Option<merry_runtime::WorkspaceAccessPolicy> {
    match mode {
        ProcessBackendMode::Host => None,
        ProcessBackendMode::Isolated => Some(session.workspace_access_policy(workspace_root, true)),
    }
}

impl ProcessBackend for LiveProcessBackend {
    fn new_session(&self) -> ProcessSession {
        let session = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .new_session();
        match &self.live_access_policy {
            Some(live) => session.with_live_access_policy(live.clone()),
            None => session,
        }
    }

    fn new_session_with(
        &self,
        request: ProcessSessionRequest,
    ) -> Result<ProcessSession, ProcessBackendError> {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .new_session_with(request)
    }
}

/// Permissioned runner factory for the explicit unrestricted host backend.
///
/// The host backend already runs without an OS sandbox, so a reviewed
/// capability request reuses its runner. Runtime admission and action evidence
/// remain active around the returned runner.
#[derive(Clone)]
pub struct UnrestrictedPermissionedProcessRunnerFactory {
    runner: Arc<dyn ProcessRunner>,
}

impl UnrestrictedPermissionedProcessRunnerFactory {
    /// Creates a factory that reuses the host-process runner.
    #[must_use]
    pub fn new(runner: Arc<dyn ProcessRunner>) -> Self {
        Self { runner }
    }
}

impl PermissionedProcessRunnerFactory for UnrestrictedPermissionedProcessRunnerFactory {
    fn runner_for(&self, _request: &PermissionRequest) -> Arc<dyn ProcessRunner> {
        Arc::clone(&self.runner)
    }
}
