mod output;

pub(in crate::process) use output::NormalizedStream;
pub use output::{
    CapturedProcessStream, ProcessExecutionEvidence, ProcessExitStatus, ProcessRunnerError,
    ProcessRunnerOutput, process_output_head_tail_split,
};

use super::BackgroundProcessControl;
use super::validation::{
    ProcessActionError, summarize_intent, validate_argv, validate_cwd, validate_output_limit,
    validate_stdin_text, validate_timeout_secs,
};
use crate::{PermissionRequest, RequestedCapability};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::{fmt, future::Future, pin::Pin, sync::Arc};
use tokio_util::sync::CancellationToken;

/// Maximum accepted byte length for one argv item in a process intent.
///
/// Sized for inline shell/Python scripts (`64 KiB`), staying safely below
/// Linux's `128 KiB` `MAX_ARG_STRLEN` while matching [`MAX_PROCESS_STDIN_TEXT_BYTES`].
pub const MAX_PROCESS_ARG_BYTES: usize = 64 * 1024;
/// Maximum accepted number of argv items in a process intent.
pub const MAX_PROCESS_ARGV_ITEMS: usize = 256;
/// Maximum accepted byte length for a workspace-relative process cwd.
pub const MAX_PROCESS_CWD_BYTES: usize = 4096;
/// Maximum accepted byte length for inline stdin text.
pub const MAX_PROCESS_STDIN_TEXT_BYTES: usize = 64 * 1024;
/// Maximum accepted captured byte limit per process output stream.
pub const MAX_PROCESS_OUTPUT_LIMIT_BYTES: usize = 1024 * 1024;
/// Default foreground wait timeout in seconds before handing off to background.
pub const DEFAULT_PROCESS_WAIT_TIMEOUT_SECS: u64 = 120;
/// Maximum accepted foreground wait timeout in seconds for one `run_process` call.
pub const MAX_PROCESS_WAIT_TIMEOUT_SECS: u64 = 3600;

/// Minimal process environment override policy for SP1.
///
/// This describes environment changes requested by the tool call. It does not
/// decide whether the selected process runner inherits its own current
/// environment; that is part of the runner/sandbox boundary chosen by the
/// runtime builder.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessEnvPolicy {
    /// No tool-requested environment overrides.
    #[default]
    Empty,
    /// Test-only stand-in for a future non-empty environment policy.
    #[cfg(test)]
    NonEmptyForTest,
}

impl ProcessEnvPolicy {
    /// Creates the no environment override policy.
    #[must_use]
    pub const fn empty() -> Self {
        Self::Empty
    }
}

/// Explicit admission for the process runner used by the local workspace lane.
///
/// This value is intentionally small and declarative. It records that the
/// caller has selected Merry's local-workspace process profile and accepted
/// the process risk for that profile; it is not proof that any process is
/// actually confined. A host adapter may materialize this profile with a
/// platform-native mechanism, or report that isolation is unavailable. Runtime
/// code treats it as construction-time admission for the configured process
/// runner boundary;
/// argv classification remains a risk signal rather than an executable
/// allowlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcceptedLocalWorkspaceProcessAdmission {
    sandbox_profile: LocalWorkspaceProcessSandboxProfile,
    permission_profile_id: ProcessPermissionProfileId,
}

impl AcceptedLocalWorkspaceProcessAdmission {
    /// Creates admission for the local workspace process profile.
    ///
    /// Calling this explicitly accepts validated process intents for the
    /// declared profile. The selected runner still enforces filesystem,
    /// network, and host-integration capabilities.
    #[must_use]
    pub const fn accept_local_workspace() -> Self {
        Self {
            sandbox_profile: LocalWorkspaceProcessSandboxProfile::LocalWorkspace,
            permission_profile_id: ProcessPermissionProfileId::LOCAL_WORKSPACE,
        }
    }

    /// Creates admission for the explicit unrestricted host process profile.
    ///
    /// The runtime still records and audits the process action, but the host
    /// process backend does not add an operating-system sandbox in this mode.
    /// Review policy remains a separate runtime setting; host admission does
    /// not imply fully trusted execution.
    #[must_use]
    pub const fn accept_host() -> Self {
        Self {
            sandbox_profile: LocalWorkspaceProcessSandboxProfile::Host,
            permission_profile_id: ProcessPermissionProfileId::LOCAL_WORKSPACE_HOST,
        }
    }

    #[cfg(test)]
    pub(crate) const fn for_test_permission_profile_id(
        permission_profile_id: ProcessPermissionProfileId,
    ) -> Self {
        Self {
            sandbox_profile: LocalWorkspaceProcessSandboxProfile::LocalWorkspace,
            permission_profile_id,
        }
    }

    /// Returns the declared sandbox profile for this admission.
    #[must_use]
    pub const fn sandbox_profile(self) -> LocalWorkspaceProcessSandboxProfile {
        self.sandbox_profile
    }

    /// Returns the permission profile admitted by this construction-time grant.
    #[must_use]
    pub const fn permission_profile_id(self) -> ProcessPermissionProfileId {
        self.permission_profile_id
    }
}

/// Declared sandbox/profile associated with local workspace process admission.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalWorkspaceProcessSandboxProfile {
    /// Local workspace process profile.
    LocalWorkspace,
    /// Explicit unrestricted host process profile.
    Host,
}

impl LocalWorkspaceProcessSandboxProfile {
    /// Returns the stable profile label used in process composition identity.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LocalWorkspace => "local-workspace",
            Self::Host => "host",
        }
    }
}

/// Stable identifier for a runtime-owned process permission profile.
///
/// Permission profiles describe filesystem, network, and side-effect
/// capability. They are separate from concrete command classification and from
/// model-visible tool profiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProcessPermissionProfileId(&'static str);

impl ProcessPermissionProfileId {
    /// Read-only process lane for bounded inspection commands.
    pub const READ_ONLY: Self = Self("process.read_only");
    /// Local workspace process lane.
    pub const LOCAL_WORKSPACE: Self = Self("process.local_workspace");
    /// Local workspace process lane accepted for the unrestricted host profile.
    pub const LOCAL_WORKSPACE_HOST: Self = Self("process.local_workspace.host");
    /// Read-only shell wrapper lane for plain command sequences under a real shell runner.
    pub const SHELL_READ_ONLY: Self = Self("process.shell.read_only");
    /// Process lane admitted by an explicit permission request review.
    pub const APPROVED_PERMISSION_REQUEST: Self = Self("process.permission_request.approved");

    /// Returns the stable profile identifier string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

impl Serialize for ProcessPermissionProfileId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str((*self).as_str())
    }
}

impl<'de> Deserialize<'de> for ProcessPermissionProfileId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        match value.as_str() {
            "process.read_only" => Ok(Self::READ_ONLY),
            "process.local_workspace" => Ok(Self::LOCAL_WORKSPACE),
            "process.local_workspace.host" => Ok(Self::LOCAL_WORKSPACE_HOST),
            "process.shell.read_only" => Ok(Self::SHELL_READ_ONLY),
            "process.permission_request.approved" => Ok(Self::APPROVED_PERMISSION_REQUEST),
            _ => Err(serde::de::Error::custom(format!(
                "unsupported process permission profile id `{value}`"
            ))),
        }
    }
}

impl fmt::Display for ProcessPermissionProfileId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Boxed process runner future used for object-safe runtime process boundaries.
///
/// The runner boundary is runtime-owned and provider-neutral. It accepts only a
/// validated [`ProcessActionIntent`] and a cancellation-aware context.
pub type ProcessRunnerFuture<'a> = Pin<Box<dyn Future<Output = ProcessRunnerResult> + Send + 'a>>;

/// Result returned by a runtime-owned process runner.
pub type ProcessRunnerResult = Result<ProcessRunnerOutput, ProcessRunnerError>;

/// Live incremental output chunk emitted while a process action is running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessOutputChunk {
    /// Tool call that owns the running process.
    pub call_id: merry_core::ToolCallId,
    /// Which output pipe produced the chunk.
    pub stream: merry_core::ToolOutputStream,
    /// Lossy UTF-8 text chunk.
    pub delta: String,
}

/// Non-blocking sink for forwarding bounded live process output chunks to UI observers.
#[derive(Debug, Clone)]
pub struct ProcessOutputSink {
    call_id: merry_core::ToolCallId,
    sender: tokio::sync::mpsc::Sender<ProcessOutputChunk>,
}

impl ProcessOutputSink {
    /// Creates a live output sink bound to one active tool call.
    #[must_use]
    pub fn new(
        call_id: merry_core::ToolCallId,
        sender: tokio::sync::mpsc::Sender<ProcessOutputChunk>,
    ) -> Self {
        Self { call_id, sender }
    }

    /// Emits a bounded chunk without ever blocking the process reader task.
    pub fn emit(&self, stream: merry_core::ToolOutputStream, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        const MAX_LIVE_CHUNK_BYTES: usize = 4096;
        let slice = &bytes[..bytes.len().min(MAX_LIVE_CHUNK_BYTES)];
        let delta = String::from_utf8_lossy(slice).into_owned();
        let _ = self.sender.try_send(ProcessOutputChunk {
            call_id: self.call_id.clone(),
            stream,
            delta,
        });
    }
}

/// Context passed to a process runner.
#[derive(Debug, Clone, Default)]
pub struct ProcessRunnerContext {
    cancellation_token: CancellationToken,
    output_sink: Option<ProcessOutputSink>,
}

impl ProcessRunnerContext {
    /// Creates a process runner context with the provided cancellation token.
    #[must_use]
    pub fn new(cancellation_token: CancellationToken) -> Self {
        Self {
            cancellation_token,
            output_sink: None,
        }
    }

    /// Attaches a non-blocking live output sink for streaming stdout/stderr progress.
    #[must_use]
    pub fn with_output_sink(mut self, sink: ProcessOutputSink) -> Self {
        self.output_sink = Some(sink);
        self
    }

    /// Returns the cancellation token for this process action.
    #[must_use]
    pub fn cancellation_token(&self) -> &CancellationToken {
        &self.cancellation_token
    }

    /// Returns the optional live output sink for streaming stdout/stderr progress.
    #[must_use]
    pub fn output_sink(&self) -> Option<&ProcessOutputSink> {
        self.output_sink.as_ref()
    }
}

/// Object-safe runtime process runner boundary.
///
/// Implementations for SP2 are fakes or adapters supplied by tests and higher
/// layers. This trait must not imply shell execution, raw shell parsing, or
/// provider-specific behavior.
pub trait ProcessRunner: Send + Sync {
    /// Runs a validated process intent and returns provider-neutral output.
    fn run<'a>(
        &'a self,
        intent: ProcessActionIntent,
        context: ProcessRunnerContext,
    ) -> ProcessRunnerFuture<'a>;

    /// Returns the session board that retains this runner's background processes.
    ///
    /// Runners that do not keep processes after `run` returns leave this empty.
    fn background_control(&self) -> Option<Arc<dyn BackgroundProcessControl>> {
        None
    }

    /// Returns optional command names directly invocable through this runner
    /// outside the host filesystem `PATH` (for example in-process host shell
    /// builtins or virtual commands).
    ///
    /// This list is advisory rather than an allowlist; runners that rely solely
    /// on the host `PATH` leave it empty.
    fn extra_commands(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Factory for runners created from approved permission requests.
///
/// Implementations translate a runtime-approved request into the concrete
/// process backend/profile for that exact action. Adapters consume read-only
/// session snapshots; runtime owns retention and capability lifetimes through
/// `SessionPermissionedProcessRunnerFactory`. An adapter never records grants
/// or grants authority beyond the runtime-approved request.
pub trait PermissionedProcessRunnerFactory: Send + Sync {
    /// Validates the request against the backend's hard capability policy.
    ///
    /// Backends that do not have additional policy constraints may keep the
    /// default only when they can enforce every capability in the request
    /// through their existing runner. A backend that cannot materialize a
    /// requested path or network grant must reject it. A validation failure
    /// must happen before any reviewer or process side effect is started.
    fn validate_request(&self, _request: &PermissionRequest) -> Result<(), ProcessRunnerError> {
        Ok(())
    }

    /// Returns whether the backend already enforces every capability in the
    /// request for the current process session.
    ///
    /// This query covers capability state only; it does not authorize the
    /// requested action. Implementations must return `false` for capabilities
    /// that are action-scoped, such as network access, or when the backend
    /// cannot prove that the requested access is covered.
    fn request_capabilities_are_satisfied(
        &self,
        _request: &PermissionRequest,
    ) -> Result<bool, ProcessRunnerError> {
        Ok(false)
    }

    /// Returns whether any requested path targets built-in Merry protected
    /// metadata (`providers/`, `MERRY_API_KEY_FILE`, or a `ProductReadOnly`
    /// write target), so runtime keeps approval single-action (`Once`) and
    /// defaults interactive review UIs to `Deny`.
    fn targets_protected_metadata(&self, _request: &PermissionRequest) -> bool {
        false
    }

    /// Infers explicit workspace-external paths not already authorized by a sandboxed backend.
    fn infer_missing_path_capabilities(
        &self,
        _intent: &ProcessActionIntent,
    ) -> Result<Vec<crate::RequestedPathCapability>, ProcessRunnerError> {
        Ok(Vec::new())
    }

    /// Returns whether this backend enforces an OS filesystem sandbox.
    fn enforces_filesystem_sandbox(&self) -> bool {
        false
    }

    /// Prepares one validated action and its normalized path evidence without
    /// changing permission state. Adapters can share a single filesystem view
    /// across validation and materialization. The default retains no paths.
    fn prepare_approved_request(
        &self,
        request: &PermissionRequest,
    ) -> Result<super::PreparedProcessPermission, ProcessRunnerError> {
        self.validate_request(request)?;
        Ok(super::PreparedProcessPermission::new(
            self.runner_for(request),
            Vec::new(),
        ))
    }

    /// Creates the process runner for one approved permission request, without
    /// mutating session state. Runtime handles retention after successful preparation.
    fn runner_for(&self, request: &PermissionRequest) -> Arc<dyn ProcessRunner>;

    /// Creates the process runner for one approved permission request under an
    /// explicit [`merry_core::ApprovalScope`].
    ///
    /// [`merry_core::ApprovalScope::Once`] must not retain any session grant.
    /// [`merry_core::ApprovalScope::Session`] retains eligible capabilities
    /// when backed by a session-scoped permission store.
    fn runner_for_decision(
        &self,
        request: &PermissionRequest,
        _scope: merry_core::ApprovalScope,
    ) -> Arc<dyn ProcessRunner> {
        self.runner_for(request)
    }
}

/// Compatibility factory that always returns the same runner.
#[derive(Clone)]
pub struct StaticPermissionedProcessRunnerFactory {
    runner: Arc<dyn ProcessRunner>,
}

impl StaticPermissionedProcessRunnerFactory {
    /// Creates a static runner factory.
    #[must_use]
    pub fn new(runner: Arc<dyn ProcessRunner>) -> Self {
        Self { runner }
    }
}

impl PermissionedProcessRunnerFactory for StaticPermissionedProcessRunnerFactory {
    fn validate_request(&self, request: &PermissionRequest) -> Result<(), ProcessRunnerError> {
        if request
            .requested()
            .iter()
            .any(|capability| matches!(capability, RequestedCapability::Path(_)))
        {
            return Err(ProcessRunnerError::infrastructure(
                "static permissioned process runner cannot enforce requested path capabilities",
            ));
        }
        if request
            .requested()
            .iter()
            .any(|capability| matches!(capability, RequestedCapability::HostIntegration(_)))
        {
            return Err(ProcessRunnerError::infrastructure(
                "static permissioned process runner cannot enforce requested host integrations",
            ));
        }
        Ok(())
    }

    fn runner_for(&self, _request: &PermissionRequest) -> Arc<dyn ProcessRunner> {
        Arc::clone(&self.runner)
    }
}

/// Provider-neutral, typed intent for a local process action.
///
/// The argv vector is intentionally open and does not enumerate allowed
/// commands. This value is proposal evidence only in SP1; it is not an
/// executor and must not be treated as authorization to spawn a process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessActionIntent {
    summary: String,
    argv: Vec<String>,
    cwd: Option<String>,
    env_policy: ProcessEnvPolicy,
    stdin_text: Option<String>,
    stdout_limit_bytes: usize,
    stderr_limit_bytes: usize,
    #[serde(default)]
    background: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
}

impl ProcessActionIntent {
    /// Creates a validated process action intent.
    pub fn new(
        argv: Vec<String>,
        cwd: Option<String>,
        env_policy: ProcessEnvPolicy,
        stdin_text: Option<String>,
        stdout_limit_bytes: usize,
        stderr_limit_bytes: usize,
    ) -> Result<Self, ProcessActionError> {
        validate_argv(&argv)?;
        let cwd = validate_cwd(cwd)?;
        validate_stdin_text(stdin_text.as_deref())?;
        validate_output_limit("stdout_limit_bytes", stdout_limit_bytes)?;
        validate_output_limit("stderr_limit_bytes", stderr_limit_bytes)?;
        let summary = summarize_intent(&argv, cwd.as_deref());

        Ok(Self {
            summary,
            argv,
            cwd,
            env_policy,
            stdin_text,
            stdout_limit_bytes,
            stderr_limit_bytes,
            background: false,
            timeout_secs: None,
            display_name: None,
        })
    }

    /// Keeps the process after the tool returns when `background` is true.
    ///
    /// The default waits until the process exits or reaches its wait timeout.
    /// A retained background process stays until stopped or the owning session ends.
    #[must_use]
    pub fn with_background(mut self, background: bool) -> Self {
        self.background = background;
        self
    }

    /// Sets an optional foreground wait timeout in seconds (`1..=MAX_PROCESS_WAIT_TIMEOUT_SECS`).
    ///
    /// When a foreground command is still running after this timeout, the runner
    /// does not kill it; it retains the process in the background and returns
    /// its id and partial output so the calling LLM can decide how to proceed.
    pub fn with_timeout_secs(
        mut self,
        timeout_secs: Option<u64>,
    ) -> Result<Self, ProcessActionError> {
        self.timeout_secs = validate_timeout_secs(timeout_secs)?;
        Ok(self)
    }

    /// Attaches an optional short human-readable label for a retained process.
    #[must_use]
    pub fn with_display_name(mut self, display_name: Option<String>) -> Self {
        self.display_name = display_name.and_then(|value| {
            let normalized = value.split_whitespace().collect::<Vec<_>>().join(" ");
            if normalized.is_empty() {
                None
            } else {
                Some(normalized.chars().take(80).collect())
            }
        });
        self
    }

    /// Returns a compact deterministic summary of the process intent.
    #[must_use]
    pub fn summary(&self) -> &str {
        &self.summary
    }

    /// Returns the exact argv vector.
    #[must_use]
    pub fn argv(&self) -> &[String] {
        &self.argv
    }

    /// Returns the workspace-relative cwd, or `None` for the workspace root.
    #[must_use]
    pub fn cwd(&self) -> Option<&str> {
        self.cwd.as_deref()
    }

    /// Returns the typed environment policy.
    #[must_use]
    pub const fn env_policy(&self) -> ProcessEnvPolicy {
        self.env_policy
    }

    /// Returns optional inline stdin text.
    #[must_use]
    pub fn stdin_text(&self) -> Option<&str> {
        self.stdin_text.as_deref()
    }

    /// Returns whether the runner should retain the process after the tool returns.
    #[must_use]
    pub const fn background(&self) -> bool {
        self.background
    }

    /// Returns the explicit foreground wait timeout override in seconds, if set.
    #[must_use]
    pub const fn timeout_secs(&self) -> Option<u64> {
        self.timeout_secs
    }

    /// Returns the effective foreground wait timeout in seconds.
    #[must_use]
    pub const fn effective_wait_timeout_secs(&self) -> u64 {
        match self.timeout_secs {
            Some(secs) => secs,
            None => DEFAULT_PROCESS_WAIT_TIMEOUT_SECS,
        }
    }

    /// Returns the optional human-readable display name for this process.
    #[must_use]
    pub fn display_name(&self) -> Option<&str> {
        self.display_name.as_deref()
    }

    /// Returns the stdout capture limit in bytes.
    #[must_use]
    pub const fn stdout_limit_bytes(&self) -> usize {
        self.stdout_limit_bytes
    }

    /// Returns the stderr capture limit in bytes.
    #[must_use]
    pub const fn stderr_limit_bytes(&self) -> usize {
        self.stderr_limit_bytes
    }
}
