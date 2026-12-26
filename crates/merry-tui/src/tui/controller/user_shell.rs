//! Foreground user `!` shell task ownership, live streaming, and cancellation.

use super::effects::{InputHistoryController, persist_submitted_input_history};
use crate::tui::{
    config::TuiProcessConfig,
    controller::ControllerCompletion,
    runtime::TuiRuntimeSession,
    state::{TimelineItem, TuiState, UserShellRunning},
    user_shell::{UserShellError, UserShellId, next_user_shell_id, run_user_shell},
};
use merry::events::ToolCallId;
use merry::process::{ProcessOutputChunk, ProcessOutputSink};
use tokio::{sync::mpsc, task::JoinHandle};
use tokio_util::sync::CancellationToken;

/// Owned foreground `!` shell execution handle with explicit cancellation and join cleanup.
pub(in crate::tui) struct ActiveUserShell {
    id: UserShellId,
    cancel: CancellationToken,
    handle: JoinHandle<()>,
}

impl ActiveUserShell {
    pub(super) fn cancel(&self) {
        self.cancel.cancel();
    }

    pub(super) async fn join_if_matching(slot: &mut Option<Self>, id: UserShellId) {
        if slot.as_ref().is_some_and(|active| active.id == id)
            && let Some(active) = slot.take()
            && let Err(error) = active.handle.await
        {
            tracing::warn!(error = ?error, "user shell task panicked");
        }
    }

    pub(super) async fn shutdown(self) {
        self.cancel.cancel();
        if let Err(error) = self.handle.await {
            tracing::warn!(error = ?error, "user shell shutdown join failed");
        }
    }
}

pub(in crate::tui) async fn dispatch_run_user_shell(
    command: String,
    session: &TuiRuntimeSession,
    state: &mut TuiState,
    input_history: InputHistoryController<'_>,
    completion_tx: &mpsc::Sender<ControllerCompletion>,
    active: &mut Option<ActiveUserShell>,
) {
    if active.is_some() || state.is_running_user_shell() {
        state.restore_shell_draft(command);
        state.show_clipboard_feedback(
            "Shell command already running — press Ctrl+C to stop".to_owned(),
            true,
        );
        return;
    }
    let process_config = session.user_shell_process_config().clone();
    if matches!(process_config, TuiProcessConfig::Disabled) {
        state.restore_shell_draft(command);
        state.push_timeline_item(TimelineItem::Diagnostic {
            title: "Shell".to_owned(),
            body: UserShellError::Disabled.to_string(),
        });
        return;
    }

    let history_entry = format!("!{command}");
    persist_submitted_input_history(
        input_history.store,
        state,
        &history_entry,
        input_history.warning_shown,
    )
    .await;

    let id = next_user_shell_id();
    state.start_user_shell(id, &command);

    let workspace_root = session.workspace_root().to_path_buf();
    let cancel = CancellationToken::new();
    let run_cancel = cancel.clone();
    let sender = completion_tx.clone();
    let handle = tokio::spawn(async move {
        let (chunk_tx, mut chunk_rx) = mpsc::channel(32);
        let call_id_str = format!("user-shell-{}", id.0);
        let call_id = ToolCallId::new(&call_id_str).expect("numeric user shell id is valid");
        let sink = ProcessOutputSink::new(call_id, chunk_tx);
        let mut partial = UserShellRunning::new(id);
        let mut rx_open = true;

        let run_fut = run_user_shell(
            id,
            &command,
            &workspace_root,
            &process_config,
            Some(sink),
            run_cancel,
        );
        tokio::pin!(run_fut);

        let result = loop {
            tokio::select! {
                res = &mut run_fut => break res,
                chunk = chunk_rx.recv(), if rx_open => match chunk {
                    Some(chunk) => forward_chunk(id, chunk, &mut partial, &sender).await,
                    None => rx_open = false,
                }
            }
        };
        while let Ok(chunk) = chunk_rx.try_recv() {
            forward_chunk(id, chunk, &mut partial, &sender).await;
        }

        let mapped = result.map_err(|e| e.to_string()).map(|mut capture| {
            partial.apply_to_cancelled(&mut capture);
            capture
        });
        let _ = sender
            .send(ControllerCompletion::UserShellFinished { id, result: mapped })
            .await;
    });

    *active = Some(ActiveUserShell { id, cancel, handle });
}

async fn forward_chunk(
    id: UserShellId,
    chunk: ProcessOutputChunk,
    partial: &mut UserShellRunning,
    sender: &mpsc::Sender<ControllerCompletion>,
) {
    partial.append(chunk.stream, &chunk.delta);
    let _ = sender
        .send(ControllerCompletion::UserShellOutput {
            id,
            stream: chunk.stream,
            delta: chunk.delta,
        })
        .await;
}

pub(super) fn dispatch_cancel_user_shell(
    active: &mut Option<ActiveUserShell>,
    state: &mut TuiState,
) {
    if let Some(shell) = active.as_ref() {
        shell.cancel();
    } else if state.is_running_user_shell() {
        state.show_clipboard_feedback("Stopping shell command…".to_owned(), false);
    }
}
