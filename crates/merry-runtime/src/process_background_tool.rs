//! Runtime-intrinsic model tools for processes retained by `run_process`.

mod format;
#[cfg(test)]
mod tests;

use self::format::{ReadFormatInput, format_list, format_read_result, format_stop};
use crate::{
    BackgroundProcessControl, BackgroundProcessId, BackgroundProcessLookupError,
    BackgroundProcessState, BackgroundProcessSummary, BackgroundReadQuery, BackgroundReadRange,
    BackgroundReadResult, BackgroundReadStream, ProcessCommandToolError, RegisteredTool,
    RuntimeError, ToolActionKind, ToolExecutionContext, ToolExecutionOutcome,
    runtime::{ExternalWaitGuard, RuntimeInner, diagnostic_from_text},
    tool::RuntimeIntrinsicTool,
};
use merry_core::{PendingToolCall, RuntimeJournalEvent};
use merry_tools_macros::tool;
use schemars::JsonSchema;
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex as StdMutex, PoisonError},
    time::Duration,
};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

const INVALID_ARGUMENTS: &str = "background_process_invalid_arguments";
const NOT_FOUND: &str = "background_process_not_found";
const UNAVAILABLE: &str = "background_process_unavailable";

const MIN_READ_MAX_BYTES: usize = 256;
const DEFAULT_READ_MAX_BYTES: usize = 16 * 1024;
const MAX_READ_MAX_BYTES: usize = 64 * 1024;
const MAX_READ_WAIT_SECS: u64 = 3600;
const COALESCE_WINDOW_ON_WAIT: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum BackgroundReadMode {
    #[default]
    Delta,
    Tail,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum BackgroundReadStreamInput {
    #[default]
    Both,
    Stdout,
    Stderr,
}

impl BackgroundReadStreamInput {
    const fn into_stream(self) -> BackgroundReadStream {
        match self {
            Self::Both => BackgroundReadStream::Both,
            Self::Stdout => BackgroundReadStream::Stdout,
            Self::Stderr => BackgroundReadStream::Stderr,
        }
    }
}

#[tool(
    crate = "crate",
    name = "read_background_process",
    description = "Inspect or wait on background processes retained by run_process. Omit process_id to list retained ids, states, live byte totals, and commands. Provide process_id to read incremental new output from this session's cursor (`mode: \"delta\"`, default) or the latest bounded tail (`mode: \"tail\"`). Pass wait_secs (up to 3600) to wait for new output, or wait_for_exit: true with wait_secs > 0 to wait for completion without busy-polling. When large output spills to a session log file on disk, the result names that log path so you can inspect it directly via run_process with rg, tail, sed, or head."
)]
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReadBackgroundProcessInput {
    #[schemars(
        description = "Id reported by a background run_process result. Omit or leave blank to list retained processes (cannot be combined with mode, stream, max_bytes, wait_secs, or wait_for_exit)."
    )]
    #[serde(default)]
    process_id: Option<String>,
    #[schemars(
        description = "Read mode when process_id is provided: `delta` (default) reads unread output since this session's cursor and jumps to the latest tail on overflow; `tail` reads the latest bounded tail window without advancing the delta cursor."
    )]
    #[serde(default)]
    mode: Option<BackgroundReadMode>,
    #[schemars(
        description = "Output stream(s) to read and wait on: `both` (default), `stdout`, or `stderr`."
    )]
    #[serde(default)]
    stream: Option<BackgroundReadStreamInput>,
    #[schemars(
        description = "Maximum combined UTF-8 byte budget returned across the selected stream(s) (256..=65536, default 16384).",
        range(min = MIN_READ_MAX_BYTES, max = MAX_READ_MAX_BYTES)
    )]
    #[serde(default)]
    max_bytes: Option<usize>,
    #[schemars(
        description = "Seconds to wait for new output or process exit before returning (0..=3600, default 0 returns immediately).",
        range(min = 0, max = MAX_READ_WAIT_SECS)
    )]
    #[serde(default)]
    wait_secs: Option<u64>,
    #[schemars(
        description = "When true, wait up to wait_secs until the process exits instead of returning on first new output (default false; requires wait_secs > 0)."
    )]
    #[serde(default)]
    wait_for_exit: Option<bool>,
}

#[tool(
    crate = "crate",
    name = "stop_background_process",
    description = "Stop one background process group by the id from a background run_process result. A process that has already exited or been killed reports that state."
)]
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct StopBackgroundProcessInput {
    #[schemars(
        description = "Id reported by a background run_process result.",
        length(min = 1, max = 64)
    )]
    process_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedReadAction {
    List,
    Read(ValidatedReadRequest),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ValidatedReadRequest {
    id: BackgroundProcessId,
    mode: BackgroundReadMode,
    stream: BackgroundReadStream,
    max_bytes: usize,
    wait_secs: u64,
    wait_for_exit: bool,
}

fn parse_read_request(input: ReadBackgroundProcessInput) -> Result<ParsedReadAction, String> {
    let Some(raw_id) = input
        .process_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        if input.mode.is_some()
            || input.stream.is_some()
            || input.max_bytes.is_some()
            || input.wait_secs.is_some()
            || input.wait_for_exit.is_some()
        {
            return Err(
                "list mode (omitted or blank process_id) cannot be combined with mode, stream, max_bytes, wait_secs, or wait_for_exit"
                    .to_owned(),
            );
        }
        return Ok(ParsedReadAction::List);
    };

    let id = BackgroundProcessId::new(raw_id)?;
    let max_bytes = input.max_bytes.unwrap_or(DEFAULT_READ_MAX_BYTES);
    if !(MIN_READ_MAX_BYTES..=MAX_READ_MAX_BYTES).contains(&max_bytes) {
        return Err(format!(
            "max_bytes must be within {MIN_READ_MAX_BYTES}..={MAX_READ_MAX_BYTES}"
        ));
    }
    let wait_secs = input.wait_secs.unwrap_or(0);
    if wait_secs > MAX_READ_WAIT_SECS {
        return Err(format!("wait_secs must be within 0..={MAX_READ_WAIT_SECS}"));
    }
    let wait_for_exit = input.wait_for_exit.unwrap_or(false);
    if wait_for_exit && wait_secs == 0 {
        return Err("wait_for_exit requires wait_secs > 0".to_owned());
    }

    Ok(ParsedReadAction::Read(ValidatedReadRequest {
        id,
        mode: input.mode.unwrap_or_default(),
        stream: input.stream.unwrap_or_default().into_stream(),
        max_bytes,
        wait_secs,
        wait_for_exit,
    }))
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct StreamCursors {
    stdout_offset: u64,
    stderr_offset: u64,
    terminal_reported: bool,
}

/// Session-scoped incremental delta cursors for model `read_background_process` calls.
#[derive(Debug, Default)]
pub(crate) struct ModelBackgroundCursorTable {
    entries: StdMutex<HashMap<BackgroundProcessId, Arc<AsyncMutex<StreamCursors>>>>,
}

impl ModelBackgroundCursorTable {
    fn entry(&self, id: &BackgroundProcessId) -> Arc<AsyncMutex<StreamCursors>> {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(
            entries
                .entry(id.clone())
                .or_insert_with(|| Arc::new(AsyncMutex::new(StreamCursors::default()))),
        )
    }

    pub(crate) async fn seed(
        &self,
        id: &BackgroundProcessId,
        stdout_offset: u64,
        stderr_offset: u64,
    ) {
        let entry = self.entry(id);
        let mut cursor = entry.lock().await;
        cursor.stdout_offset = cursor.stdout_offset.max(stdout_offset);
        cursor.stderr_offset = cursor.stderr_offset.max(stderr_offset);
    }

    pub(crate) async fn mark_stopped(&self, id: &BackgroundProcessId) {
        self.entry(id).lock().await.terminal_reported = true;
    }

    pub(crate) fn remove(&self, id: &BackgroundProcessId) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id);
    }

    pub(crate) fn prune_against_live(&self, live: &[BackgroundProcessSummary]) {
        let live_ids: HashSet<&BackgroundProcessId> = live.iter().map(|row| row.id()).collect();
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|id, _| live_ids.contains(id));
    }

    #[cfg(test)]
    fn contains(&self, id: &BackgroundProcessId) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(id)
    }
}

/// Registers the read-only background process tool.
pub fn read_background_process_tool() -> Result<RegisteredTool, ProcessCommandToolError> {
    let spec =
        ReadBackgroundProcessInput::tool_spec().map_err(|error| ProcessCommandToolError::Core {
            source: error.into(),
        })?;
    Ok(RegisteredTool::intrinsic_with_kind(
        spec,
        RuntimeIntrinsicTool::ReadBackgroundProcess,
        ToolActionKind::ReadOnly,
    )
    .with_parallel_safe_execution())
}

/// Registers the tool that stops one retained background process group.
pub fn stop_background_process_tool() -> Result<RegisteredTool, ProcessCommandToolError> {
    let spec =
        StopBackgroundProcessInput::tool_spec().map_err(|error| ProcessCommandToolError::Core {
            source: error.into(),
        })?;
    Ok(
        RegisteredTool::intrinsic(spec, RuntimeIntrinsicTool::StopBackgroundProcess)
            .with_parallel_safe_execution(),
    )
}

pub(crate) async fn execute_read_background_process_tool_call(
    inner: &Arc<RuntimeInner>,
    pending: &PendingToolCall,
    context: ToolExecutionContext,
) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
    if context.cancellation_token().is_cancelled() {
        return Err(cancelled(inner, pending));
    }
    let action = match pending
        .arguments()
        .deserialize_as::<ReadBackgroundProcessInput>()
        .map_err(|e| e.to_string())
        .and_then(parse_read_request)
    {
        Ok(action) => action,
        Err(msg) => {
            return commit_outcome(
                inner,
                pending,
                &context,
                failed(INVALID_ARGUMENTS, msg),
                false,
            )
            .await;
        }
    };
    let Some(control) = inner.background_control.as_ref() else {
        return commit_outcome(inner, pending, &context, unavailable(), false).await;
    };

    let req = match action {
        ParsedReadAction::List => {
            let processes = control.list();
            inner.background_cursors.prune_against_live(&processes);
            return commit_outcome(
                inner,
                pending,
                &context,
                ToolExecutionOutcome::succeeded_text(format_list(&processes)),
                false,
            )
            .await;
        }
        ParsedReadAction::Read(req) => req,
    };

    let cursor_entry =
        (req.mode == BackgroundReadMode::Delta).then(|| inner.background_cursors.entry(&req.id));
    let mut cursor_guard = match cursor_entry.as_ref() {
        Some(entry) => tokio::select! {
            biased;
            () = context.cancellation_token().cancelled() => return Err(cancelled(inner, pending)),
            guard = entry.lock() => Some(guard),
        },
        None => None,
    };

    let (range, previously_terminal_reported) = match cursor_guard.as_deref() {
        Some(c) => (
            BackgroundReadRange::FromOffsets {
                stdout_offset: c.stdout_offset,
                stderr_offset: c.stderr_offset,
                prefer_tail_on_overflow: true,
            },
            c.terminal_reported,
        ),
        None => (BackgroundReadRange::Tail, false),
    };
    let query = BackgroundReadQuery {
        stream: req.stream,
        range,
        max_bytes: req.max_bytes,
        wait_timeout: Duration::from_secs(req.wait_secs),
        wait_for_exit: req.wait_for_exit,
        coalesce_window: if req.wait_secs > 0 {
            COALESCE_WINDOW_ON_WAIT
        } else {
            Duration::ZERO
        },
    };

    let Some(completed) =
        execute_read_window(inner, control.as_ref(), &req.id, query, &context).await
    else {
        return Err(cancelled(inner, pending));
    };
    let (read_result, yielded_for_steer) = *completed;

    match read_result {
        Ok(result) => {
            let text = format_read_result(&ReadFormatInput {
                result: &result,
                mode: req.mode,
                stream: req.stream,
                yielded_for_steer,
                previously_terminal_reported,
            });
            let events = commit_outcome(
                inner,
                pending,
                &context,
                ToolExecutionOutcome::succeeded_text(text),
                false,
            )
            .await?;

            // Advance the delta cursor strictly after durable commit so hard
            // cancellation never consumes unread bytes.
            if let Some(cursor) = cursor_guard.as_deref_mut() {
                if matches!(
                    req.stream,
                    BackgroundReadStream::Both | BackgroundReadStream::Stdout
                ) {
                    cursor.stdout_offset = cursor.stdout_offset.max(result.stdout.next_offset);
                }
                if matches!(
                    req.stream,
                    BackgroundReadStream::Both | BackgroundReadStream::Stderr
                ) {
                    cursor.stderr_offset = cursor.stderr_offset.max(result.stderr.next_offset);
                }
                if !matches!(
                    result.summary.state(),
                    BackgroundProcessState::Running { .. }
                ) {
                    cursor.terminal_reported = true;
                }
            }
            Ok(events)
        }
        Err(error) => {
            drop(cursor_guard);
            inner.background_cursors.remove(&req.id);
            commit_outcome(
                inner,
                pending,
                &context,
                failed(NOT_FOUND, error.message()),
                false,
            )
            .await
        }
    }
}

pub(crate) async fn execute_stop_background_process_tool_call(
    inner: &Arc<RuntimeInner>,
    pending: &PendingToolCall,
    context: ToolExecutionContext,
) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
    if context.cancellation_token().is_cancelled() {
        return Err(cancelled(inner, pending));
    }
    let id = match pending
        .arguments()
        .deserialize_as::<StopBackgroundProcessInput>()
        .map_err(|e| e.to_string())
        .and_then(|input| BackgroundProcessId::new(input.process_id.trim()))
    {
        Ok(id) => id,
        Err(msg) => {
            return commit_outcome(
                inner,
                pending,
                &context,
                failed(INVALID_ARGUMENTS, msg),
                false,
            )
            .await;
        }
    };
    let Some(control) = inner.background_control.as_ref() else {
        return commit_outcome(inner, pending, &context, unavailable(), false).await;
    };
    if context.cancellation_token().is_cancelled() {
        return Err(cancelled(inner, pending));
    }

    // Once `control.stop(&id)` executes, commit with `preserves_control_state = true`
    // even if cancellation fires afterward so the runtime records the kill state.
    let outcome = match control.stop(&id) {
        Ok(stopped) => {
            inner.background_cursors.mark_stopped(&id).await;
            ToolExecutionOutcome::succeeded_text(format_stop(&stopped))
        }
        Err(error) => {
            inner.background_cursors.remove(&id);
            failed(NOT_FOUND, error.message())
        }
    };
    commit_outcome(inner, pending, &context, outcome, true).await
}

type ReadWindowCompletion = (
    Result<BackgroundReadResult, BackgroundProcessLookupError>,
    bool,
);

async fn execute_read_window(
    inner: &RuntimeInner,
    control: &dyn BackgroundProcessControl,
    id: &BackgroundProcessId,
    query: BackgroundReadQuery,
    context: &ToolExecutionContext,
) -> Option<Box<ReadWindowCompletion>> {
    let cancel_token = context.cancellation_token();
    if query.wait_timeout.is_zero() {
        let read_cancel = cancel_token.child_token();
        return tokio::select! {
            biased;
            () = cancel_token.cancelled() => {
                read_cancel.cancel();
                None
            }
            result = control.read_window(id, query, read_cancel.clone()) => {
                Some(Box::new((result, false)))
            }
        };
    }

    let wait_started = tokio::time::Instant::now();
    let _wait_guard = ExternalWaitGuard::enter(&inner.wait_tracker);
    let slot_yield = inner.slot_controller().map(|ctrl| ctrl.begin_yield());
    let wait_cancel = cancel_token.child_token();
    let steer_token = context.steer_notify();

    let completed = tokio::select! {
        biased;
        () = cancel_token.cancelled() => {
            wait_cancel.cancel();
            None
        }
        () = wait_for_steer(steer_token), if steer_token.is_some() => {
            wait_cancel.cancel();
            let immediate_query = BackgroundReadQuery {
                wait_timeout: Duration::ZERO,
                wait_for_exit: false,
                coalesce_window: Duration::ZERO,
                ..query
            };
            let snap_cancel = cancel_token.child_token();
            let snap = tokio::select! {
                biased;
                () = cancel_token.cancelled() => {
                    snap_cancel.cancel();
                    None
                }
                result = control.read_window(id, immediate_query, snap_cancel.clone()) => Some(result),
            };
            snap.map(|mut res| {
                if let Ok(read) = res.as_mut() {
                    let elapsed_ms =
                        u64::try_from(wait_started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    read.waited_ms = read.waited_ms.max(elapsed_ms);
                }
                Box::new((res, true))
            })
        }
        result = control.read_window(id, query, wait_cancel.clone()) => {
            Some(Box::new((result, false)))
        }
    };

    match completed {
        None => {
            if let Some(guard) = slot_yield {
                guard.finish_without_reacquire();
            }
            None
        }
        Some(done) => {
            if let Some(guard) = slot_yield
                && !guard
                    .finish_and_reacquire(cancel_token, Some(&inner.wait_tracker))
                    .await
            {
                return None;
            }
            Some(done)
        }
    }
}

async fn wait_for_steer(steer_token: Option<&CancellationToken>) {
    match steer_token {
        Some(token) => token.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

async fn commit_outcome(
    inner: &RuntimeInner,
    pending: &PendingToolCall,
    context: &ToolExecutionContext,
    outcome: ToolExecutionOutcome,
    preserves_control_state: bool,
) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
    let (status, content, diagnostic, execution_evidence) = outcome.into_parts();
    let mut session = inner.session.lock().await;
    if context.cancellation_token().is_cancelled() && !preserves_control_state {
        return Err(cancelled(inner, pending));
    }
    session.submit_tool_execution_outcome(
        pending.id(),
        status,
        content,
        diagnostic,
        execution_evidence,
    )
}

fn cancelled(inner: &RuntimeInner, pending: &PendingToolCall) -> RuntimeError {
    RuntimeError::ToolExecutionCancelled {
        session_id: inner.session_id.clone(),
        call_id: pending.id().clone(),
    }
}

fn unavailable() -> ToolExecutionOutcome {
    failed(
        UNAVAILABLE,
        "Background process control is not available in this runtime.".to_owned(),
    )
}

fn failed(code: &'static str, message: String) -> ToolExecutionOutcome {
    let diagnostic = diagnostic_from_text(code, &message);
    ToolExecutionOutcome::failed_text(message, diagnostic)
}
