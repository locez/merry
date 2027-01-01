//! Session-scoped ownership for processes that outlive one tool call.
//!
//! `runner_for` builds a fresh runner and drops it when the call returns.
//! A child stored only on that runner would die with the call. The factory
//! and each long-lived runner therefore share this supervisor and drop it
//! with the session.

#[cfg(all(test, unix))]
use super::capture::CaptureConfig;
use super::capture::{
    AbortOnDropHandle, SessionLogDir, StreamCapture, drain_capture, execute_read_window,
    lock_unpoisoned,
};
use merry_runtime::{
    BackgroundProcessControl, BackgroundProcessFuture, BackgroundProcessId,
    BackgroundProcessLookupError, BackgroundProcessState, BackgroundProcessStop,
    BackgroundProcessSummary, BackgroundReadQuery, BackgroundReadResult, ProcessActionIntent,
    ProcessExitStatus, ProcessOutputSink, ProcessRunnerContext, ProcessRunnerError,
    ProcessRunnerOutput, ToolOutputStream,
};
use std::{
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::AsyncRead,
    process::Child,
    sync::{Notify, oneshot},
};
use tokio_util::sync::CancellationToken;

/// How long a background command may run before the tool returns.
///
/// A process that exits inside this window is reported as a normal exit, so a
/// startup failure stays visible. A process that is still alive is retained.
const BACKGROUND_SETTLE: Duration = Duration::from_secs(1);

/// How long to collect output after a background command exits.
///
/// A shell that backgrounds another process can leave a pipe open. Waiting
/// indefinitely for EOF would block completion or hang background exit state.
const BACKGROUND_EXIT_OUTPUT_WAIT: Duration = Duration::from_millis(200);

/// Evicts the oldest non-running entries once exited count exceeds `max_exited_retained`.
pub(crate) fn prune_exited_vec<T>(
    processes: &mut Vec<T>,
    max_exited_retained: usize,
    mut is_running: impl FnMut(&T) -> bool,
) {
    let exited_count = processes.iter().filter(|item| !is_running(item)).count();
    let mut to_remove = exited_count.saturating_sub(max_exited_retained);
    if to_remove == 0 {
        return;
    }
    processes.retain(|item| {
        if to_remove > 0 && !is_running(item) {
            to_remove -= 1;
            false
        } else {
            true
        }
    });
}

#[derive(Debug, Clone)]
pub(crate) struct BackgroundSupervisor {
    inner: Arc<SupervisorInner>,
}

#[derive(Debug)]
struct SupervisorInner {
    next_id: AtomicU64,
    log_dir: Arc<SessionLogDir>,
    processes: Mutex<Vec<RetainedProcess>>,
}

struct RetainedShared {
    life: Mutex<Life>,
    stdout: Arc<StreamCapture>,
    stderr: Arc<StreamCapture>,
    state_notify: Arc<Notify>,
    staged_gpg_home: Mutex<Option<crate::gpg::StagedGpgHome>>,
}

#[derive(Clone)]
struct RetainedMeta {
    id: BackgroundProcessId,
    display_name: Option<String>,
    command: String,
    cwd: Option<String>,
    pid: u32,
}

impl RetainedMeta {
    fn summary(&self, life: Life, shared: &RetainedShared) -> BackgroundProcessSummary {
        BackgroundProcessSummary::new(
            self.id.clone(),
            self.command.clone(),
            self.cwd.clone(),
            match life {
                Life::Running => BackgroundProcessState::Running { pid: self.pid },
                Life::Exited(code) => BackgroundProcessState::Exited { code },
                Life::Killed => BackgroundProcessState::Killed,
            },
        )
        .with_display_name(self.display_name.clone())
        .with_output_bytes(shared.stdout.total_written(), shared.stderr.total_written())
    }
}

struct RetainedProcess {
    meta: RetainedMeta,
    shared: Arc<RetainedShared>,
    stop_tx: Option<oneshot::Sender<()>>,
    #[cfg(windows)]
    windows_job: Option<Arc<super::windows_job::WindowsProcessJob>>,
    _waiter: AbortOnDropHandle<()>,
}

#[derive(Debug, Clone, Copy)]
enum Life {
    Running,
    Exited(i32),
    Killed,
}

impl std::fmt::Debug for RetainedProcess {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RetainedProcess")
            .field("id", &self.meta.id)
            .field("pid", &self.meta.pid)
            .finish_non_exhaustive()
    }
}

impl RetainedProcess {
    fn summary(&self) -> BackgroundProcessSummary {
        self.meta
            .summary(*lock_unpoisoned(&self.shared.life), &self.shared)
    }
}

impl BackgroundSupervisor {
    pub(crate) fn new() -> Self {
        Self::with_log_dir(Arc::new(SessionLogDir::new()))
    }

    pub(crate) fn with_log_dir(log_dir: Arc<SessionLogDir>) -> Self {
        Self {
            inner: Arc::new(SupervisorInner {
                next_id: AtomicU64::new(0),
                log_dir,
                processes: Mutex::new(Vec::new()),
            }),
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn with_config(config: CaptureConfig) -> Self {
        Self::with_log_dir(Arc::new(SessionLogDir::with_config(config)))
    }

    pub(crate) fn log_dir(&self) -> &Arc<SessionLogDir> {
        &self.inner.log_dir
    }

    fn mint_id(&self, explicit_background: bool) -> BackgroundProcessId {
        let number = self.inner.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let prefix = if explicit_background { "bg" } else { "proc" };
        BackgroundProcessId::new(format!("{prefix}-{number}"))
            .expect("minted retained process id is valid")
    }

    fn retain(&self, process: RetainedProcess) {
        let mut processes = lock_unpoisoned(&self.inner.processes);
        processes.push(process);
        prune_exited_vec(
            &mut processes,
            self.inner.log_dir.config().max_exited_retained,
            |item| matches!(*lock_unpoisoned(&item.shared.life), Life::Running),
        );
    }
}

impl Default for BackgroundSupervisor {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for SupervisorInner {
    fn drop(&mut self) {
        let processes = std::mem::take(
            self.processes
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for mut process in processes {
            let mut life = lock_unpoisoned(&process.shared.life);
            let was_running = matches!(*life, Life::Running);
            if was_running {
                *life = Life::Killed;
            }
            drop(life);
            if was_running {
                #[cfg(windows)]
                if let Some(job) = process.windows_job.as_ref() {
                    job.terminate();
                }
                kill_tree(Some(process.meta.pid));
                if let Some(tx) = process.stop_tx.take() {
                    let _ = tx.send(());
                }
                process.shared.state_notify.notify_waiters();
            }
            let _ = lock_unpoisoned(&process.shared.staged_gpg_home).take();
        }
    }
}

/// Owned child process, stdio pipes, and display label passed into [`finish_process`].
pub(super) struct SpawnedProcess<Stdout, Stderr> {
    pub(super) child: Child,
    #[cfg(windows)]
    pub(super) windows_job: Option<super::windows_job::WindowsProcessJob>,
    pub(super) staged_gpg_home: Option<crate::gpg::StagedGpgHome>,
    pub(super) stdout: Stdout,
    pub(super) stderr: Stderr,
    pub(super) program_for_error: String,
}

/// Waits for a spawned process up to its background settle window or foreground
/// wait timeout, retaining it in `BackgroundSupervisor` without killing it if it
/// is still alive when the wait window elapses.
pub(super) async fn finish_process<Stdout, Stderr>(
    spawned: SpawnedProcess<Stdout, Stderr>,
    intent: ProcessActionIntent,
    context: ProcessRunnerContext,
    supervisor: BackgroundSupervisor,
) -> Result<ProcessRunnerOutput, ProcessRunnerError>
where
    Stdout: AsyncRead + Unpin + Send + 'static,
    Stderr: AsyncRead + Unpin + Send + 'static,
{
    let SpawnedProcess {
        mut child,
        #[cfg(windows)]
        windows_job,
        staged_gpg_home,
        stdout,
        stderr,
        program_for_error,
    } = spawned;
    let explicit_background = intent.background();
    let wait_timeout_secs = (!explicit_background).then(|| intent.effective_wait_timeout_secs());
    let wait_window = match wait_timeout_secs {
        Some(secs) => Duration::from_secs(secs),
        None => BACKGROUND_SETTLE,
    };

    let log_dir = Arc::clone(supervisor.log_dir());
    let config = log_dir.config();
    let log_prefix = log_dir.next_prefix(explicit_background);
    let stdout_capture = Arc::new(StreamCapture::new(
        config.inline_cap_bytes,
        config.tail_ram_bytes,
    ));
    let stderr_capture = Arc::new(StreamCapture::new(
        config.inline_cap_bytes,
        config.tail_ram_bytes,
    ));
    let state_notify = Arc::new(Notify::new());
    let live_sink = if explicit_background {
        None
    } else {
        context
            .output_sink()
            .cloned()
            .map(|sink| Arc::new(Mutex::new(Some(sink))))
    };
    let stdout_task = AbortOnDropHandle::new(tokio::spawn(drain_capture(
        stdout,
        Arc::clone(&stdout_capture),
        Arc::clone(&log_dir),
        log_prefix.clone(),
        ToolOutputStream::Stdout,
        live_sink.clone(),
        Arc::clone(&state_notify),
    )));
    let stderr_task = AbortOnDropHandle::new(tokio::spawn(drain_capture(
        stderr,
        Arc::clone(&stderr_capture),
        log_dir,
        log_prefix,
        ToolOutputStream::Stderr,
        live_sink.clone(),
        Arc::clone(&state_notify),
    )));

    let settled = tokio::select! {
        biased;
        () = context.cancellation_token().cancelled() => Settle::Cancelled,
        status = child.wait() => Settle::Exited(status),
        () = tokio::time::sleep(wait_window) => Settle::StillRunning,
    };

    match settled {
        Settle::Cancelled => {
            detach_live_sink(&live_sink);
            terminate_and_abort(
                &mut child,
                #[cfg(windows)]
                windows_job.as_ref(),
                stdout_task,
                stderr_task,
            )
            .await;
            Err(ProcessRunnerError::Cancelled)
        }
        Settle::Exited(status) => {
            let status = status.map_err(|source| {
                ProcessRunnerError::infrastructure(format!(
                    "failed to wait for process executable `{program_for_error}`: {source}"
                ))
            })?;
            if explicit_background {
                collect_exit_output(stdout_task, stderr_task).await?;
            } else {
                join_exit_output(stdout_task, stderr_task).await?;
            }
            detach_live_sink(&live_sink);
            finish_exited(&intent, status, &stdout_capture, &stderr_capture)
        }
        Settle::StillRunning => {
            detach_live_sink(&live_sink);
            let bail_error = if context.cancellation_token().is_cancelled() {
                Some(ProcessRunnerError::Cancelled)
            } else {
                crate::confinement::setup_failure(&stderr_capture.head_bytes())
                    .map(ProcessRunnerError::infrastructure)
            };
            let Some(pid) = (if bail_error.is_none() {
                child.id()
            } else {
                None
            }) else {
                terminate_and_abort(
                    &mut child,
                    #[cfg(windows)]
                    windows_job.as_ref(),
                    stdout_task,
                    stderr_task,
                )
                .await;
                return Err(bail_error.unwrap_or_else(|| {
                    ProcessRunnerError::infrastructure("background process started without a pid")
                }));
            };
            let stdout_captured = stdout_capture.snapshot_captured(intent.stdout_limit_bytes());
            let stderr_captured = stderr_capture.snapshot_captured(intent.stderr_limit_bytes());
            let mut output = match ProcessRunnerOutput::from_captured_streams(
                &intent,
                ProcessExitStatus::Running,
                stdout_captured,
                stderr_captured,
            ) {
                Ok(output) => output,
                Err(source) => {
                    terminate_and_abort(
                        &mut child,
                        #[cfg(windows)]
                        windows_job.as_ref(),
                        stdout_task,
                        stderr_task,
                    )
                    .await;
                    return Err(ProcessRunnerError::infrastructure(source.to_string()));
                }
            };
            let command = display_command(&intent);
            let cwd = intent.cwd().map(str::to_owned);
            let id = supervisor.mint_id(explicit_background);
            let display_name = intent
                .display_name()
                .map(str::to_owned)
                .or_else(|| fallback_display_name(&command));
            output = output
                .with_running_pid(pid)
                .with_background_process_id(id.clone());
            if let Some(secs) = wait_timeout_secs {
                output = output.with_wait_timed_out_secs(secs);
            }
            let shared = Arc::new(RetainedShared {
                life: Mutex::new(Life::Running),
                stdout: stdout_capture,
                stderr: stderr_capture,
                state_notify,
                staged_gpg_home: Mutex::new(staged_gpg_home),
            });
            let (stop_tx, stop_rx) = oneshot::channel();
            let waiter = AbortOnDropHandle::new(tokio::spawn(run_background_waiter(
                child,
                stdout_task,
                stderr_task,
                stop_rx,
                Arc::clone(&shared),
                Arc::downgrade(&supervisor.inner),
            )));
            supervisor.retain(RetainedProcess {
                meta: RetainedMeta {
                    id,
                    display_name,
                    command,
                    cwd,
                    pid,
                },
                shared,
                stop_tx: Some(stop_tx),
                #[cfg(windows)]
                windows_job: windows_job.map(Arc::new),
                _waiter: waiter,
            });
            tracing::debug!(
                pid,
                wait_timeout_secs,
                "retained still-running process in background supervisor"
            );
            Ok(output)
        }
    }
}

struct WaiterEofGuard {
    shared: Arc<RetainedShared>,
    armed: bool,
}

impl Drop for WaiterEofGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = lock_unpoisoned(&self.shared.staged_gpg_home).take();
            self.shared.stdout.mark_eof();
            self.shared.stderr.mark_eof();
            self.shared.state_notify.notify_waiters();
        }
    }
}

async fn run_background_waiter(
    mut child: Child,
    stdout_reader: AbortOnDropHandle<Result<(), ProcessRunnerError>>,
    stderr_reader: AbortOnDropHandle<Result<(), ProcessRunnerError>>,
    mut stop_rx: oneshot::Receiver<()>,
    shared: Arc<RetainedShared>,
    supervisor: Weak<SupervisorInner>,
) {
    // Declared BEFORE moving readers so reverse drop order aborts readers first
    // and then guarantees EOF + wakeup even if `prune_exited_vec` aborts this task.
    let mut eof_guard = WaiterEofGuard {
        shared: Arc::clone(&shared),
        armed: true,
    };
    let (mut stdout_reader, mut stderr_reader) = (stdout_reader, stderr_reader);

    enum WaitOutcome {
        Exited(std::io::Result<std::process::ExitStatus>),
        Stopped,
    }

    let outcome = tokio::select! {
        biased;
        _ = &mut stop_rx => WaitOutcome::Stopped,
        status = child.wait() => WaitOutcome::Exited(status),
    };

    let final_life = match outcome {
        WaitOutcome::Exited(status) => {
            let readers = async {
                let _ = (&mut stdout_reader).await;
                let _ = (&mut stderr_reader).await;
            };
            tokio::select! {
                biased;
                () = readers => {}
                () = tokio::time::sleep(BACKGROUND_EXIT_OUTPUT_WAIT) => {}
                _ = &mut stop_rx => {}
            }
            stdout_reader.abort_and_wait().await;
            stderr_reader.abort_and_wait().await;
            Life::Exited(status.ok().and_then(|value| value.code()).unwrap_or(-1))
        }
        WaitOutcome::Stopped => {
            stdout_reader.abort_and_wait().await;
            stderr_reader.abort_and_wait().await;
            let _ = child.start_kill();
            let _ = child.wait().await;
            Life::Killed
        }
    };
    let _ = lock_unpoisoned(&shared.staged_gpg_home).take();
    shared.stdout.mark_eof();
    shared.stderr.mark_eof();
    {
        let mut life = lock_unpoisoned(&shared.life);
        if matches!(*life, Life::Running) {
            *life = final_life;
        }
    }
    shared.state_notify.notify_waiters();
    eof_guard.armed = false;

    if let Some(inner) = supervisor.upgrade() {
        let mut processes = lock_unpoisoned(&inner.processes);
        prune_exited_vec(
            &mut processes,
            inner.log_dir.config().max_exited_retained,
            |item| matches!(*lock_unpoisoned(&item.shared.life), Life::Running),
        );
    }
}

async fn terminate_and_abort(
    child: &mut Child,
    #[cfg(windows)] windows_job: Option<&super::windows_job::WindowsProcessJob>,
    stdout_task: AbortOnDropHandle<Result<(), ProcessRunnerError>>,
    stderr_task: AbortOnDropHandle<Result<(), ProcessRunnerError>>,
) {
    #[cfg(windows)]
    if let Some(job) = windows_job {
        job.terminate();
    }
    kill_child_group(child);
    let _ = child.wait().await;
    stdout_task.abort_and_wait().await;
    stderr_task.abort_and_wait().await;
}

fn detach_live_sink(slot: &Option<Arc<Mutex<Option<ProcessOutputSink>>>>) {
    if let Some(slot) = slot {
        *lock_unpoisoned(slot) = None;
    }
}

async fn join_exit_output(
    stdout_task: AbortOnDropHandle<Result<(), ProcessRunnerError>>,
    stderr_task: AbortOnDropHandle<Result<(), ProcessRunnerError>>,
) -> Result<(), ProcessRunnerError> {
    let stdout_result = stdout_task.await.map_err(|source| {
        ProcessRunnerError::infrastructure(format!("process stdout reader task failed: {source}"))
    });
    match stdout_result {
        Ok(Ok(())) => {}
        Ok(Err(error)) | Err(error) => {
            stderr_task.abort_and_wait().await;
            return Err(error);
        }
    }
    stderr_task.await.map_err(|source| {
        ProcessRunnerError::infrastructure(format!("process stderr reader task failed: {source}"))
    })??;
    Ok(())
}

enum Settle {
    Cancelled,
    Exited(std::io::Result<std::process::ExitStatus>),
    StillRunning,
}

async fn collect_exit_output(
    mut stdout_task: AbortOnDropHandle<Result<(), ProcessRunnerError>>,
    mut stderr_task: AbortOnDropHandle<Result<(), ProcessRunnerError>>,
) -> Result<(), ProcessRunnerError> {
    let readers = async {
        (&mut stdout_task).await.map_err(|source| {
            ProcessRunnerError::infrastructure(format!(
                "process stdout reader task failed: {source}"
            ))
        })??;
        (&mut stderr_task).await.map_err(|source| {
            ProcessRunnerError::infrastructure(format!(
                "process stderr reader task failed: {source}"
            ))
        })??;
        Ok(())
    };
    let result = tokio::select! {
        biased;
        result = readers => result,
        () = tokio::time::sleep(BACKGROUND_EXIT_OUTPUT_WAIT) => Ok(()),
    };
    stdout_task.abort_and_wait().await;
    stderr_task.abort_and_wait().await;
    result
}

fn finish_exited(
    intent: &ProcessActionIntent,
    status: std::process::ExitStatus,
    stdout_capture: &StreamCapture,
    stderr_capture: &StreamCapture,
) -> Result<ProcessRunnerOutput, ProcessRunnerError> {
    if let Some(message) = crate::confinement::setup_failure(&stderr_capture.head_bytes()) {
        return Err(ProcessRunnerError::infrastructure(message));
    }
    let status = status
        .code()
        .map(ProcessExitStatus::Exited)
        .unwrap_or(ProcessExitStatus::DomainFailed);
    let stdout = stdout_capture.snapshot_captured(intent.stdout_limit_bytes());
    let stderr = stderr_capture.snapshot_captured(intent.stderr_limit_bytes());
    ProcessRunnerOutput::from_captured_streams(intent, status, stdout, stderr)
        .map_err(|source| ProcessRunnerError::infrastructure(source.to_string()))
}

impl BackgroundProcessControl for BackgroundSupervisor {
    fn list(&self) -> Vec<BackgroundProcessSummary> {
        let processes = lock_unpoisoned(&self.inner.processes);
        processes.iter().map(RetainedProcess::summary).collect()
    }

    fn read_window<'a>(
        &'a self,
        id: &'a BackgroundProcessId,
        query: BackgroundReadQuery,
        cancel: CancellationToken,
    ) -> BackgroundProcessFuture<'a, Result<BackgroundReadResult, BackgroundProcessLookupError>>
    {
        Box::pin(async move {
            let (meta, shared) = {
                let processes = lock_unpoisoned(&self.inner.processes);
                let Some(process) = processes.iter().find(|p| &p.meta.id == id) else {
                    return Err(missing(id, &processes));
                };
                (process.meta.clone(), Arc::clone(&process.shared))
            };
            Ok(execute_read_window(
                &shared.stdout,
                &shared.stderr,
                &shared.state_notify,
                || meta.summary(*lock_unpoisoned(&shared.life), &shared),
                query,
                cancel,
            )
            .await)
        })
    }

    fn stop(
        &self,
        id: &BackgroundProcessId,
    ) -> Result<BackgroundProcessStop, BackgroundProcessLookupError> {
        struct StopAction {
            pid: u32,
            #[cfg(windows)]
            windows_job: Option<Arc<super::windows_job::WindowsProcessJob>>,
            stop_tx: Option<oneshot::Sender<()>>,
            state_notify: Arc<Notify>,
        }

        let (summary, action) = {
            let mut processes = lock_unpoisoned(&self.inner.processes);
            let Some(process) = processes.iter_mut().find(|p| &p.meta.id == id) else {
                return Err(missing(id, &processes));
            };
            let mut life = lock_unpoisoned(&process.shared.life);
            if !matches!(*life, Life::Running) {
                let current = *life;
                drop(life);
                return Ok(BackgroundProcessStop::new(
                    process.meta.summary(current, &process.shared),
                    false,
                ));
            }
            *life = Life::Killed;
            drop(life);
            let summary = process.meta.summary(Life::Killed, &process.shared);
            let action = StopAction {
                pid: process.meta.pid,
                #[cfg(windows)]
                windows_job: process.windows_job.clone(),
                stop_tx: process.stop_tx.take(),
                state_notify: Arc::clone(&process.shared.state_notify),
            };
            (summary, action)
        };
        #[cfg(windows)]
        if let Some(job) = action.windows_job.as_ref() {
            job.terminate();
        }
        kill_tree(Some(action.pid));
        if let Some(tx) = action.stop_tx {
            let _ = tx.send(());
        }
        action.state_notify.notify_waiters();
        Ok(BackgroundProcessStop::new(summary, true))
    }
}

fn missing(
    id: &BackgroundProcessId,
    processes: &[RetainedProcess],
) -> BackgroundProcessLookupError {
    BackgroundProcessLookupError::new(
        id.clone(),
        processes.iter().map(|p| p.meta.id.clone()).collect(),
    )
}

const DISPLAY_COMMAND_LIMIT: usize = 240;
const FALLBACK_DISPLAY_NAME_LIMIT: usize = 24;

fn fallback_display_name(command: &str) -> Option<String> {
    let first_segment = command
        .split([';', '\n', '|'])
        .next()
        .unwrap_or(command)
        .split("&&")
        .next()
        .unwrap_or(command)
        .trim();
    let tokens: Vec<&str> = first_segment.split_whitespace().take(2).collect();
    if tokens.is_empty() {
        return None;
    }
    let candidate = tokens.join(" ");
    if candidate.chars().count() <= FALLBACK_DISPLAY_NAME_LIMIT {
        Some(candidate)
    } else {
        let mut truncated: String = candidate
            .chars()
            .take(FALLBACK_DISPLAY_NAME_LIMIT.saturating_sub(1))
            .collect();
        truncated.push('…');
        Some(truncated)
    }
}

fn display_command(intent: &ProcessActionIntent) -> String {
    let raw = unwrap_shell_display_command(intent.argv());
    if raw.chars().count() <= DISPLAY_COMMAND_LIMIT {
        raw
    } else {
        let mut truncated = raw.chars().take(DISPLAY_COMMAND_LIMIT).collect::<String>();
        truncated.push_str("...");
        truncated
    }
}

fn unwrap_shell_display_command(argv: &[String]) -> String {
    match argv {
        [_, no_profile, non_interactive, flag, script]
            if no_profile.eq_ignore_ascii_case("-NoProfile")
                && non_interactive.eq_ignore_ascii_case("-NonInteractive")
                && flag.eq_ignore_ascii_case("-Command") =>
        {
            script.clone()
        }
        [_, no_profile, flag, script]
            if no_profile.eq_ignore_ascii_case("-NoProfile")
                && flag.eq_ignore_ascii_case("-Command") =>
        {
            script.clone()
        }
        [_, flag, script]
            if matches!(flag.as_str(), "-lc" | "-c") || flag.eq_ignore_ascii_case("/C") =>
        {
            script.clone()
        }
        _ => argv.join(" "),
    }
}

pub(super) fn kill_child_group(child: &mut Child) {
    kill_tree(child.id());
    let _ = child.start_kill();
}

fn kill_tree(pid: Option<u32>) {
    #[cfg(unix)]
    {
        let Some(pid) = pid else {
            return;
        };
        let Some(pid) = rustix::process::Pid::from_raw(pid as rustix::process::RawPid) else {
            return;
        };
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

#[cfg(test)]
mod display_tests {
    use super::unwrap_shell_display_command;

    #[test]
    fn unwrap_shell_display_command_handles_unix_and_windows_wrappers() {
        assert_eq!(
            unwrap_shell_display_command(&[
                "bash".to_owned(),
                "-lc".to_owned(),
                "cargo test".to_owned(),
            ]),
            "cargo test"
        );
        assert_eq!(
            unwrap_shell_display_command(&[
                "pwsh".to_owned(),
                "-NoProfile".to_owned(),
                "-NonInteractive".to_owned(),
                "-Command".to_owned(),
                "cargo test".to_owned(),
            ]),
            "cargo test"
        );
        assert_eq!(
            unwrap_shell_display_command(&[
                "powershell.exe".to_owned(),
                "-NoProfile".to_owned(),
                "-Command".to_owned(),
                "Get-ChildItem".to_owned(),
            ]),
            "Get-ChildItem"
        );
        assert_eq!(
            unwrap_shell_display_command(&[
                "cmd.exe".to_owned(),
                "/C".to_owned(),
                "dir".to_owned(),
            ]),
            "dir"
        );
    }
}
