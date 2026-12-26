//! UniFFI host-process callback adapter over [`merry::process::CallbackProcessRunner`].
//!
//! Foreign hosts implement asynchronous command execution (`start` + `cancel`),
//! optional non-`PATH` command discovery (`extra_commands`), and report
//! terminal results plus optional live output chunks. All settle-window,
//! timeout-to-background, bounded capture, and [`BackgroundProcessControl`]
//! supervision live in `merry-process`.

use merry::{
    events::ToolOutputStream,
    process::{
        BackgroundProcessControl, CallbackProcessExecutor, CallbackProcessOutput,
        CallbackProcessRequest, CallbackProcessResponder, CallbackProcessRunner,
        CallbackProcessTerminalStatus, ProcessActionIntent, ProcessRunner, ProcessRunnerContext,
        ProcessRunnerFuture,
    },
};
use std::sync::Arc;

/// Validated process action forwarded to a host [`HostProcessRunner`].
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct HostProcessRequest {
    pub request_id: String,
    pub summary: String,
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub stdin_text: Option<String>,
    pub stdout_limit_bytes: u64,
    pub stderr_limit_bytes: u64,
    pub display_name: Option<String>,
}

impl From<CallbackProcessRequest> for HostProcessRequest {
    fn from(request: CallbackProcessRequest) -> Self {
        Self {
            request_id: request.request_id,
            summary: request.summary,
            argv: request.argv,
            cwd: request.cwd,
            stdin_text: request.stdin_text,
            stdout_limit_bytes: request.stdout_limit_bytes,
            stderr_limit_bytes: request.stderr_limit_bytes,
            display_name: request.display_name,
        }
    }
}

/// Output pipe identifier for live host process output streaming.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum HostProcessOutputStream {
    Stdout,
    Stderr,
}

impl From<HostProcessOutputStream> for ToolOutputStream {
    fn from(stream: HostProcessOutputStream) -> Self {
        match stream {
            HostProcessOutputStream::Stdout => Self::Stdout,
            HostProcessOutputStream::Stderr => Self::Stderr,
        }
    }
}

/// Terminal completion status reported by a host [`HostProcessRunner`].
///
/// Hosts never synthesize `Running`: Rust owns background retention and
/// synthesizes `ProcessExitStatus::Running` when an in-flight host command
/// outlives its settle window or foreground wait timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum HostProcessTerminalStatus {
    Exited { code: i32 },
    Cancelled,
    FailedToStart,
    DomainFailed,
}

impl From<HostProcessTerminalStatus> for CallbackProcessTerminalStatus {
    fn from(status: HostProcessTerminalStatus) -> Self {
        match status {
            HostProcessTerminalStatus::Exited { code } => Self::Exited { code },
            HostProcessTerminalStatus::Cancelled => Self::Cancelled,
            HostProcessTerminalStatus::FailedToStart => Self::FailedToStart,
            HostProcessTerminalStatus::DomainFailed => Self::DomainFailed,
        }
    }
}

/// Terminal output reported by a host [`HostProcessRunner`].
///
/// Streamed capture is monotonic: if any bytes were already streamed for a
/// stream through [`ProcessExecutionResponder::emit_output`], Rust retains the
/// streamed capture and only merges `stdout_truncated` / `stderr_truncated`.
/// Non-empty `stdout` or `stderr` buffers are ingested only when nothing was
/// previously streamed for that stream (clamped to the intent byte limits).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct HostProcessOutput {
    pub status: HostProcessTerminalStatus,
    pub stdout: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr: Vec<u8>,
    pub stderr_truncated: bool,
}

impl From<HostProcessOutput> for CallbackProcessOutput {
    fn from(output: HostProcessOutput) -> Self {
        Self {
            status: output.status.into(),
            stdout: output.stdout,
            stdout_truncated: output.stdout_truncated,
            stderr: output.stderr,
            stderr_truncated: output.stderr_truncated,
        }
    }
}

/// Foreign callback interface for executing validated shell/process actions on the host.
#[uniffi::export(with_foreign)]
pub trait HostProcessRunner: Send + Sync {
    /// Starts executing `request` asynchronously on the host and settles via `responder`.
    ///
    /// Must return promptly without blocking the calling Tokio worker thread.
    fn start(&self, request: HostProcessRequest, responder: Arc<ProcessExecutionResponder>);

    /// Requests cooperative cancellation for an in-flight `request_id`
    /// (foreground interrupt, `/tasks` stop, or session teardown).
    fn cancel(&self, request_id: String);

    /// Returns optional command names directly invocable through this host
    /// runner outside the filesystem `PATH`.
    ///
    /// Called synchronously during profile composition, so implementations must
    /// return promptly without blocking the calling Tokio worker thread. The
    /// returned list is advisory (not an allowlist) and should remain stable
    /// for the lifetime of this runner to preserve prompt-cache reuse.
    fn extra_commands(&self) -> Vec<String>;
}

/// Completion and live-output handle passed to [`HostProcessRunner::start`].
///
/// Dropping the responder without calling `complete`, `fail`, or `cancel`
/// automatically fails the pending execution closed so tool calls never hang.
#[derive(uniffi::Object)]
pub struct ProcessExecutionResponder {
    inner: CallbackProcessResponder,
}

impl ProcessExecutionResponder {
    fn new(inner: CallbackProcessResponder) -> Self {
        Self { inner }
    }
}

#[uniffi::export]
impl ProcessExecutionResponder {
    /// Forwards a live stdout or stderr chunk to the TUI and bounded capture buffer.
    pub fn emit_output(&self, stream: HostProcessOutputStream, bytes: Vec<u8>) {
        self.inner
            .emit_output(ToolOutputStream::from(stream), &bytes);
    }

    /// Completes the process execution with terminal status and bounded output.
    pub fn complete(&self, output: HostProcessOutput) {
        self.inner.complete(output.into());
    }

    /// Fails the process execution with an infrastructure diagnostic.
    pub fn fail(&self, message: String) {
        self.inner.fail(message);
    }

    /// Marks the process execution as cooperatively cancelled.
    pub fn cancel(&self) {
        self.inner.cancel();
    }
}

struct FfiCallbackExecutor {
    host_runner: Arc<dyn HostProcessRunner>,
}

impl CallbackProcessExecutor for FfiCallbackExecutor {
    fn start(&self, request: CallbackProcessRequest, responder: CallbackProcessResponder) {
        self.host_runner.start(
            request.into(),
            Arc::new(ProcessExecutionResponder::new(responder)),
        );
    }

    fn cancel(&self, request_id: String) {
        self.host_runner.cancel(request_id);
    }

    fn extra_commands(&self) -> Vec<String> {
        self.host_runner.extra_commands()
    }
}

/// Adapts a foreign [`HostProcessRunner`] into Merry's [`ProcessRunner`] and
/// [`BackgroundProcessControl`] contracts via [`CallbackProcessRunner`].
pub(crate) struct HostProcessRunnerAdapter {
    runner: CallbackProcessRunner,
}

impl HostProcessRunnerAdapter {
    pub(crate) fn new(host_runner: Arc<dyn HostProcessRunner>) -> Self {
        let executor = Arc::new(FfiCallbackExecutor { host_runner });
        Self {
            runner: CallbackProcessRunner::new(executor),
        }
    }
}

impl ProcessRunner for HostProcessRunnerAdapter {
    fn run<'a>(
        &'a self,
        intent: ProcessActionIntent,
        context: ProcessRunnerContext,
    ) -> ProcessRunnerFuture<'a> {
        self.runner.run(intent, context)
    }

    fn background_control(&self) -> Option<Arc<dyn BackgroundProcessControl>> {
        self.runner.background_control()
    }

    fn extra_commands(&self) -> Vec<String> {
        self.runner.extra_commands()
    }
}
