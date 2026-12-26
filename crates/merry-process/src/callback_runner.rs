//! Callback-driven host process runner and Rust-owned background supervision.
//!
//! Host embedders (such as foreign-language runtimes or remote/SSH executors)
//! implement only [`CallbackProcessExecutor`] (`start` + `cancel`) and settle
//! executions through [`CallbackProcessResponder`]. Rust owns settle windows,
//! foreground timeout handoff-to-background, pure-RAM bounded head/tail capture,
//! and [`BackgroundProcessControl`] (`list` / `read_window` / `stop`).

use crate::process_runner::{
    capture::{
        DEFAULT_INLINE_CAP_BYTES, DEFAULT_MAX_EXITED_RETAINED, DEFAULT_TAIL_RAM_BYTES,
        StreamCapture, execute_read_window, lock_unpoisoned,
    },
    prune_exited_vec,
};
use merry_core::ToolOutputStream;
use merry_runtime::{
    BackgroundProcessControl, BackgroundProcessFuture, BackgroundProcessId,
    BackgroundProcessLookupError, BackgroundProcessState, BackgroundProcessStop,
    BackgroundProcessSummary, BackgroundReadQuery, BackgroundReadResult, CapturedProcessStream,
    ProcessActionIntent, ProcessExitStatus, ProcessOutputSink, ProcessRunner, ProcessRunnerContext,
    ProcessRunnerError, ProcessRunnerFuture, ProcessRunnerOutput,
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// Settle window for explicit `background: true` commands before retaining.
const BACKGROUND_SETTLE: Duration = Duration::from_secs(1);

/// Validated process action forwarded to a [`CallbackProcessExecutor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallbackProcessRequest {
    /// Unique identifier used to correlate cancellation callbacks.
    pub request_id: String,
    /// Human-readable command summary.
    pub summary: String,
    /// Command argv vector (`argv[0]` is executable).
    pub argv: Vec<String>,
    /// Optional working directory override.
    pub cwd: Option<String>,
    /// Optional UTF-8 standard input text.
    pub stdin_text: Option<String>,
    /// Maximum stdout bytes retained in bounded capture.
    pub stdout_limit_bytes: u64,
    /// Maximum stderr bytes retained in bounded capture.
    pub stderr_limit_bytes: u64,
    /// Optional human-readable label for `/tasks` display.
    pub display_name: Option<String>,
}

/// Terminal completion status reported by a [`CallbackProcessExecutor`].
///
/// Executors never synthesize `Running`: Rust owns background retention and
/// synthesizes `ProcessExitStatus::Running` when an in-flight command outlives
/// its settle window or foreground wait timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallbackProcessTerminalStatus {
    /// Process exited with the reported exit code.
    Exited {
        /// Exit code reported by the host process.
        code: i32,
    },
    /// Process was cooperatively cancelled.
    Cancelled,
    /// Process failed to launch.
    FailedToStart,
    /// Process failed with a domain-level error.
    DomainFailed,
}

impl From<CallbackProcessTerminalStatus> for ProcessExitStatus {
    fn from(status: CallbackProcessTerminalStatus) -> Self {
        match status {
            CallbackProcessTerminalStatus::Exited { code } => Self::Exited(code),
            CallbackProcessTerminalStatus::Cancelled => Self::Cancelled,
            CallbackProcessTerminalStatus::FailedToStart => Self::FailedToStart,
            CallbackProcessTerminalStatus::DomainFailed => Self::DomainFailed,
        }
    }
}

/// Terminal output reported by a [`CallbackProcessExecutor`].
///
/// When no bytes were streamed through [`CallbackProcessResponder::emit_output`],
/// non-empty `stdout`/`stderr` buffers populate the capture. Once bytes have
/// already been streamed, Rust preserves the streamed capture for monotonic
/// offset reads and only merges `stdout_truncated`/`stderr_truncated`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallbackProcessOutput {
    /// Terminal completion status.
    pub status: CallbackProcessTerminalStatus,
    /// Final stdout bytes used only when no stdout chunks were streamed.
    pub stdout: Vec<u8>,
    /// Whether host stdout was truncated.
    pub stdout_truncated: bool,
    /// Final stderr bytes used only when no stderr chunks were streamed.
    pub stderr: Vec<u8>,
    /// Whether host stderr was truncated.
    pub stderr_truncated: bool,
}

/// Host callback interface for executing validated process actions asynchronously.
pub trait CallbackProcessExecutor: Send + Sync {
    /// Starts executing `request` asynchronously and settles via `responder`.
    ///
    /// Must return promptly without blocking the calling Tokio worker thread.
    fn start(&self, request: CallbackProcessRequest, responder: CallbackProcessResponder);

    /// Requests cooperative cancellation for an in-flight `request_id`
    /// (foreground interrupt, `/tasks` stop, or session teardown).
    fn cancel(&self, request_id: String);

    /// Returns optional command names directly invocable through this host
    /// executor outside the filesystem `PATH`.
    fn extra_commands(&self) -> Vec<String> {
        Vec::new()
    }
}

struct SlotState {
    live_sink: Option<ProcessOutputSink>,
    terminal: Option<Result<CallbackProcessTerminalStatus, ProcessRunnerError>>,
    killed_by_supervisor: bool,
}

struct ExecutionSlot {
    request_id: String,
    state: Mutex<SlotState>,
    stdout: Arc<StreamCapture>,
    stderr: Arc<StreamCapture>,
    state_notify: Arc<Notify>,
}

impl ExecutionSlot {
    fn new(request_id: String, live_sink: Option<ProcessOutputSink>) -> Self {
        Self {
            request_id,
            state: Mutex::new(SlotState {
                live_sink,
                terminal: None,
                killed_by_supervisor: false,
            }),
            stdout: Arc::new(StreamCapture::new(
                DEFAULT_INLINE_CAP_BYTES,
                DEFAULT_TAIL_RAM_BYTES,
            )),
            stderr: Arc::new(StreamCapture::new(
                DEFAULT_INLINE_CAP_BYTES,
                DEFAULT_TAIL_RAM_BYTES,
            )),
            state_notify: Arc::new(Notify::new()),
        }
    }

    fn emit_output(&self, stream: ToolOutputStream, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let sink = {
            let guard = lock_unpoisoned(&self.state);
            if guard.terminal.is_some() {
                return;
            }
            match stream {
                ToolOutputStream::Stdout => self.stdout.push_ram(bytes),
                ToolOutputStream::Stderr => self.stderr.push_ram(bytes),
            }
            guard.live_sink.clone()
        };
        if let Some(sink) = sink {
            sink.emit(stream, bytes);
        }
        self.state_notify.notify_waiters();
    }

    fn detach_live_sink(&self) {
        lock_unpoisoned(&self.state).live_sink = None;
    }

    fn settle_output(&self, output: CallbackProcessOutput) {
        {
            let mut guard = lock_unpoisoned(&self.state);
            if guard.terminal.is_some() {
                return;
            }
            self.stdout
                .apply_final(&output.stdout, output.stdout_truncated);
            self.stderr
                .apply_final(&output.stderr, output.stderr_truncated);
            guard.live_sink = None;
            guard.terminal = Some(Ok(output.status));
        }
        self.state_notify.notify_waiters();
    }

    fn settle_error(&self, error: ProcessRunnerError) {
        {
            let mut guard = lock_unpoisoned(&self.state);
            if guard.terminal.is_some() {
                return;
            }
            self.stdout.mark_eof();
            self.stderr.mark_eof();
            guard.live_sink = None;
            guard.terminal = Some(Err(error));
        }
        self.state_notify.notify_waiters();
    }

    async fn wait_until_settled(&self) {
        loop {
            let notified = self.state_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if lock_unpoisoned(&self.state).terminal.is_some() {
                return;
            }
            notified.await;
        }
    }

    fn snapshot_terminal(
        &self,
        stdout_limit: usize,
        stderr_limit: usize,
    ) -> Option<Result<ProcessRunnerOutputParts, ProcessRunnerError>> {
        let guard = lock_unpoisoned(&self.state);
        let terminal = guard.terminal.as_ref()?;
        match terminal {
            Ok(status) => Some(Ok(ProcessRunnerOutputParts {
                status: ProcessExitStatus::from(*status),
                stdout: self.stdout.snapshot_captured(stdout_limit),
                stderr: self.stderr.snapshot_captured(stderr_limit),
            })),
            Err(error) => Some(Err(error.clone())),
        }
    }

    fn snapshot_running_capture(
        &self,
        stdout_limit: usize,
        stderr_limit: usize,
    ) -> (CapturedProcessStream, CapturedProcessStream) {
        let _guard = lock_unpoisoned(&self.state);
        (
            self.stdout.snapshot_captured(stdout_limit),
            self.stderr.snapshot_captured(stderr_limit),
        )
    }

    fn background_state(&self) -> BackgroundProcessState {
        let guard = lock_unpoisoned(&self.state);
        if guard.killed_by_supervisor {
            return BackgroundProcessState::Killed;
        }
        match guard.terminal.as_ref() {
            None => BackgroundProcessState::Running { pid: 0 },
            Some(Ok(CallbackProcessTerminalStatus::Exited { code })) => {
                BackgroundProcessState::Exited { code: *code }
            }
            Some(Ok(CallbackProcessTerminalStatus::Cancelled)) => BackgroundProcessState::Killed,
            Some(Ok(
                CallbackProcessTerminalStatus::FailedToStart
                | CallbackProcessTerminalStatus::DomainFailed,
            ))
            | Some(Err(_)) => BackgroundProcessState::Exited { code: -1 },
        }
    }

    fn mark_killed_if_running(&self) -> bool {
        let mut guard = lock_unpoisoned(&self.state);
        if guard.killed_by_supervisor || guard.terminal.is_some() {
            return false;
        }
        guard.killed_by_supervisor = true;
        guard.live_sink = None;
        guard.terminal = Some(Ok(CallbackProcessTerminalStatus::Cancelled));
        self.stdout.mark_eof();
        self.stderr.mark_eof();
        true
    }
}

struct ProcessRunnerOutputParts {
    status: ProcessExitStatus,
    stdout: CapturedProcessStream,
    stderr: CapturedProcessStream,
}

/// Completion and live-output handle passed to [`CallbackProcessExecutor::start`].
///
/// Dropping the responder without calling `complete`, `fail`, or `cancel`
/// automatically fails the pending execution closed so tool calls never hang.
pub struct CallbackProcessResponder {
    slot: Arc<ExecutionSlot>,
}

impl CallbackProcessResponder {
    fn new(slot: Arc<ExecutionSlot>) -> Self {
        Self { slot }
    }

    /// Forwards a live stdout or stderr chunk to the sink and bounded capture buffer.
    pub fn emit_output(&self, stream: ToolOutputStream, bytes: &[u8]) {
        self.slot.emit_output(stream, bytes);
    }

    /// Completes the process execution with terminal status and bounded output.
    pub fn complete(&self, output: CallbackProcessOutput) {
        self.slot.settle_output(output);
    }

    /// Fails the process execution with an infrastructure diagnostic.
    pub fn fail(&self, message: impl Into<String>) {
        self.slot
            .settle_error(ProcessRunnerError::infrastructure(message.into()));
    }

    /// Marks the process execution as cooperatively cancelled.
    pub fn cancel(&self) {
        self.slot.settle_error(ProcessRunnerError::Cancelled);
    }
}

impl Drop for CallbackProcessResponder {
    fn drop(&mut self) {
        self.slot.settle_error(ProcessRunnerError::infrastructure(
            "host process runner dropped responder without completing",
        ));
    }
}

struct RetainedCallbackProcess {
    id: BackgroundProcessId,
    display_name: Option<String>,
    command: String,
    cwd: Option<String>,
    slot: Arc<ExecutionSlot>,
}

impl RetainedCallbackProcess {
    fn summary(&self) -> BackgroundProcessSummary {
        summary_for_slot(
            &self.id,
            self.display_name.as_ref(),
            &self.command,
            self.cwd.as_ref(),
            &self.slot,
        )
    }
}

fn summary_for_slot(
    id: &BackgroundProcessId,
    display_name: Option<&String>,
    command: &str,
    cwd: Option<&String>,
    slot: &ExecutionSlot,
) -> BackgroundProcessSummary {
    BackgroundProcessSummary::new(
        id.clone(),
        command.to_owned(),
        cwd.cloned(),
        slot.background_state(),
    )
    .with_display_name(display_name.cloned())
    .with_output_bytes(slot.stdout.total_written(), slot.stderr.total_written())
}

struct CallbackBackgroundSupervisorInner {
    executor: Arc<dyn CallbackProcessExecutor>,
    next_id: AtomicU64,
    processes: Mutex<Vec<RetainedCallbackProcess>>,
}

impl Drop for CallbackBackgroundSupervisorInner {
    fn drop(&mut self) {
        let processes = std::mem::take(
            self.processes
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for process in processes {
            if process.slot.mark_killed_if_running() {
                process.slot.state_notify.notify_waiters();
                self.executor.cancel(process.slot.request_id.clone());
            }
        }
    }
}

/// Rust-owned background process supervisor for [`CallbackProcessRunner`].
#[derive(Clone)]
pub struct CallbackBackgroundSupervisor {
    inner: Arc<CallbackBackgroundSupervisorInner>,
}

impl CallbackBackgroundSupervisor {
    fn new(executor: Arc<dyn CallbackProcessExecutor>) -> Self {
        Self {
            inner: Arc::new(CallbackBackgroundSupervisorInner {
                executor,
                next_id: AtomicU64::new(0),
                processes: Mutex::new(Vec::new()),
            }),
        }
    }

    fn retain(
        &self,
        intent: &ProcessActionIntent,
        explicit_background: bool,
        slot: Arc<ExecutionSlot>,
    ) -> BackgroundProcessId {
        let number = self.inner.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let prefix = if explicit_background { "bg" } else { "proc" };
        let id = BackgroundProcessId::new(format!("{prefix}-{number}"))
            .expect("minted host background process id is valid");
        let entry = RetainedCallbackProcess {
            id: id.clone(),
            display_name: intent.display_name().map(str::to_owned),
            command: intent.summary().to_owned(),
            cwd: intent.cwd().map(str::to_owned),
            slot,
        };
        let mut processes = lock_unpoisoned(&self.inner.processes);
        processes.push(entry);
        prune_exited_vec(&mut processes, DEFAULT_MAX_EXITED_RETAINED, |item| {
            matches!(
                item.slot.background_state(),
                BackgroundProcessState::Running { .. }
            )
        });
        id
    }
}

impl BackgroundProcessControl for CallbackBackgroundSupervisor {
    fn list(&self) -> Vec<BackgroundProcessSummary> {
        let processes = lock_unpoisoned(&self.inner.processes);
        processes
            .iter()
            .map(RetainedCallbackProcess::summary)
            .collect()
    }

    fn read_window<'a>(
        &'a self,
        id: &'a BackgroundProcessId,
        query: BackgroundReadQuery,
        cancel: CancellationToken,
    ) -> BackgroundProcessFuture<'a, Result<BackgroundReadResult, BackgroundProcessLookupError>>
    {
        Box::pin(async move {
            let (id, display_name, command, cwd, slot) = {
                let processes = lock_unpoisoned(&self.inner.processes);
                let Some(process) = processes.iter().find(|item| item.id == *id) else {
                    let known = processes.iter().map(|item| item.id.clone()).collect();
                    return Err(BackgroundProcessLookupError::new(id.clone(), known));
                };
                (
                    process.id.clone(),
                    process.display_name.clone(),
                    process.command.clone(),
                    process.cwd.clone(),
                    Arc::clone(&process.slot),
                )
            };
            let result = execute_read_window(
                &slot.stdout,
                &slot.stderr,
                &slot.state_notify,
                || summary_for_slot(&id, display_name.as_ref(), &command, cwd.as_ref(), &slot),
                query,
                cancel,
            )
            .await;
            Ok(result)
        })
    }

    fn stop(
        &self,
        id: &BackgroundProcessId,
    ) -> Result<BackgroundProcessStop, BackgroundProcessLookupError> {
        let (summary, cancel_action) = {
            let processes = lock_unpoisoned(&self.inner.processes);
            let Some(process) = processes.iter().find(|item| item.id == *id) else {
                let known = processes.iter().map(|item| item.id.clone()).collect();
                return Err(BackgroundProcessLookupError::new(id.clone(), known));
            };
            let changed = process.slot.mark_killed_if_running();
            let action = changed.then(|| {
                (
                    process.slot.request_id.clone(),
                    Arc::clone(&process.slot.state_notify),
                )
            });
            (process.summary(), action)
        };
        let changed = cancel_action.is_some();
        if let Some((request_id, state_notify)) = cancel_action {
            state_notify.notify_waiters();
            self.inner.executor.cancel(request_id);
        }
        Ok(BackgroundProcessStop::new(summary, changed))
    }
}

/// Adapts a [`CallbackProcessExecutor`] into Merry's [`ProcessRunner`] and
/// [`BackgroundProcessControl`] contracts.
pub struct CallbackProcessRunner {
    executor: Arc<dyn CallbackProcessExecutor>,
    supervisor: Arc<CallbackBackgroundSupervisor>,
    next_request_id: AtomicU64,
}

impl CallbackProcessRunner {
    /// Creates a new callback runner backed by `executor` with an owned
    /// [`CallbackBackgroundSupervisor`].
    #[must_use]
    pub fn new(executor: Arc<dyn CallbackProcessExecutor>) -> Self {
        let supervisor = Arc::new(CallbackBackgroundSupervisor::new(Arc::clone(&executor)));
        Self {
            executor,
            supervisor,
            next_request_id: AtomicU64::new(0),
        }
    }

    fn mint_request_id(&self) -> String {
        let seq = self.next_request_id.fetch_add(1, Ordering::Relaxed) + 1;
        format!("host-proc-{seq}")
    }
}

struct ForegroundCancelGuard {
    executor: Arc<dyn CallbackProcessExecutor>,
    slot: Arc<ExecutionSlot>,
    armed: bool,
}

impl ForegroundCancelGuard {
    fn new(executor: Arc<dyn CallbackProcessExecutor>, slot: Arc<ExecutionSlot>) -> Self {
        Self {
            executor,
            slot,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ForegroundCancelGuard {
    fn drop(&mut self) {
        if self.armed && self.slot.mark_killed_if_running() {
            self.slot.state_notify.notify_waiters();
            self.executor.cancel(self.slot.request_id.clone());
        }
    }
}

impl ProcessRunner for CallbackProcessRunner {
    fn run<'a>(
        &'a self,
        intent: ProcessActionIntent,
        context: ProcessRunnerContext,
    ) -> ProcessRunnerFuture<'a> {
        Box::pin(async move {
            let explicit_background = intent.background();
            let request_id = self.mint_request_id();
            let live_sink = if explicit_background {
                None
            } else {
                context.output_sink().cloned()
            };
            let slot = Arc::new(ExecutionSlot::new(request_id.clone(), live_sink));
            let request = CallbackProcessRequest {
                request_id: request_id.clone(),
                summary: intent.summary().to_owned(),
                argv: intent.argv().to_vec(),
                cwd: intent.cwd().map(str::to_owned),
                stdin_text: intent.stdin_text().map(str::to_owned),
                stdout_limit_bytes: u64::try_from(intent.stdout_limit_bytes()).unwrap_or(u64::MAX),
                stderr_limit_bytes: u64::try_from(intent.stderr_limit_bytes()).unwrap_or(u64::MAX),
                display_name: intent.display_name().map(str::to_owned),
            };
            let responder = CallbackProcessResponder::new(Arc::clone(&slot));
            self.executor.start(request, responder);
            let mut cancel_guard =
                ForegroundCancelGuard::new(Arc::clone(&self.executor), Arc::clone(&slot));

            let wait_timeout_secs =
                (!explicit_background).then(|| intent.effective_wait_timeout_secs());
            let wait_window = match wait_timeout_secs {
                Some(secs) => Duration::from_secs(secs),
                None => BACKGROUND_SETTLE,
            };

            let timed_out = tokio::select! {
                biased;
                _ = context.cancellation_token().cancelled() => {
                    cancel_guard.disarm();
                    if slot.mark_killed_if_running() {
                        slot.state_notify.notify_waiters();
                        self.executor.cancel(request_id);
                    }
                    return Err(ProcessRunnerError::Cancelled);
                }
                _ = slot.wait_until_settled() => false,
                _ = tokio::time::sleep(wait_window) => true,
            };

            if !timed_out {
                cancel_guard.disarm();
                let parts = slot
                    .snapshot_terminal(intent.stdout_limit_bytes(), intent.stderr_limit_bytes())
                    .unwrap_or_else(|| {
                        Err(ProcessRunnerError::infrastructure(
                            "host process execution settled without terminal state",
                        ))
                    })?;
                return ProcessRunnerOutput::from_captured_streams(
                    &intent,
                    parts.status,
                    parts.stdout,
                    parts.stderr,
                )
                .map_err(|err| ProcessRunnerError::infrastructure(err.to_string()));
            }

            // Still running past the settle window or foreground wait timeout:
            // detach foreground live sink, re-check cancellation, then hand off.
            slot.detach_live_sink();
            if context.cancellation_token().is_cancelled() {
                cancel_guard.disarm();
                if slot.mark_killed_if_running() {
                    slot.state_notify.notify_waiters();
                    self.executor.cancel(request_id);
                }
                return Err(ProcessRunnerError::Cancelled);
            }
            let bg_id = self
                .supervisor
                .retain(&intent, explicit_background, Arc::clone(&slot));
            cancel_guard.disarm();
            let (stdout, stderr) = slot
                .snapshot_running_capture(intent.stdout_limit_bytes(), intent.stderr_limit_bytes());
            let mut output = ProcessRunnerOutput::from_captured_streams(
                &intent,
                ProcessExitStatus::Running,
                stdout,
                stderr,
            )
            .map_err(|err| ProcessRunnerError::infrastructure(err.to_string()))?
            .with_background_process_id(bg_id);
            if let Some(secs) = wait_timeout_secs {
                output = output.with_wait_timed_out_secs(secs);
            }
            Ok(output)
        })
    }

    fn background_control(&self) -> Option<Arc<dyn BackgroundProcessControl>> {
        Some(Arc::clone(&self.supervisor) as Arc<dyn BackgroundProcessControl>)
    }

    fn extra_commands(&self) -> Vec<String> {
        self.executor.extra_commands()
    }
}

#[cfg(test)]
#[path = "callback_runner_tests.rs"]
mod tests;
