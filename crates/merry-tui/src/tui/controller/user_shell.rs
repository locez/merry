//! Foreground user `!` shell task ownership, live streaming, and cancellation.

use super::effects::{InputHistoryController, persist_submitted_input_history};
use crate::tui::{
    config::TuiProcessConfig,
    controller::ControllerCompletion as CC,
    runtime::TuiRuntimeSession,
    state::{TimelineItem, TuiState},
    user_shell::{UserShellError, UserShellId, next_user_shell_id, run_user_shell},
};
use merry::events::ToolCallId;
use merry::process::ProcessOutputSink;
use tokio::{sync::mpsc, task::JoinHandle};
use tokio_util::sync::CancellationToken;

/// Owned foreground `!` shell execution handle with explicit cancellation and join cleanup.
pub(in crate::tui) struct ActiveUserShell {
    id: UserShellId,
    cancel: CancellationToken,
    discard_output: CancellationToken,
    handle: JoinHandle<()>,
}

impl ActiveUserShell {
    pub(super) fn cancel(&self) {
        self.cancel.cancel();
    }

    pub(super) async fn join_if_matching(slot: &mut Option<Self>, id: UserShellId) {
        if slot.as_ref().is_some_and(|a| a.id == id)
            && let Some(active) = slot.take()
            && let Err(e) = active.handle.await
        {
            tracing::warn!(error = ?e, "user shell task panicked");
        }
    }

    pub(in crate::tui) async fn shutdown(self) {
        self.cancel.cancel();
        self.discard_output.cancel();
        if let Err(e) = self.handle.await {
            tracing::warn!(error = ?e, "user shell shutdown join failed");
        }
    }
}

pub(in crate::tui) async fn dispatch_run_user_shell(
    command: String,
    session: &TuiRuntimeSession,
    state: &mut TuiState,
    hist: InputHistoryController<'_>,
    completion_tx: &mpsc::Sender<CC>,
    active: &mut Option<ActiveUserShell>,
) {
    if active.is_some() || state.is_running_user_shell() {
        state.restore_shell_draft(command);
        let msg = "Shell command already running — press Ctrl+C to stop".into();
        state.show_clipboard_feedback(msg, true);
        return;
    }
    let cfg = session.user_shell_process_config().clone();
    if matches!(cfg, TuiProcessConfig::Disabled) {
        state.restore_shell_draft(command);
        let body = UserShellError::Disabled.to_string();
        state.push_timeline_item(TimelineItem::Diagnostic {
            title: "Shell".into(),
            body,
        });
        return;
    }

    let entry = format!("!{command}");
    persist_submitted_input_history(hist.store, state, &entry, hist.warning_shown).await;

    let id = next_user_shell_id();
    state.start_user_shell(id, &command);

    let ws = session.workspace_root().to_path_buf();
    let (cancel, discard_output) = (CancellationToken::new(), CancellationToken::new());
    let (run_cancel, discard, tx) = (
        cancel.clone(),
        discard_output.clone(),
        completion_tx.clone(),
    );
    let handle = tokio::spawn(async move {
        let send = |msg| {
            let (tx, discard) = (tx.clone(), discard.clone());
            async move {
                tokio::select! { biased; () = discard.cancelled() => {}, _ = tx.send(msg) => {} }
            }
        };
        let (chunk_tx, mut chunk_rx) = mpsc::channel(32);
        let cid = ToolCallId::new(&format!("user-shell-{}", id.0)).expect("valid shell id");
        let sink = Some(ProcessOutputSink::new(cid, chunk_tx));
        let fut = run_user_shell(id, &command, &ws, &cfg, sink, run_cancel);
        tokio::pin!(fut);
        let mut open = true;
        loop {
            tokio::select! {
                res = &mut fut => {
                    while let Ok(c) = chunk_rx.try_recv() {
                        send(CC::UserShellOutput { id, stream: c.stream, delta: c.delta }).await;
                    }
                    send(CC::UserShellFinished { id, result: res.map_err(|e| e.to_string()) }).await;
                    break;
                }
                chunk = chunk_rx.recv(), if open => match chunk {
                    Some(c) => send(CC::UserShellOutput { id, stream: c.stream, delta: c.delta }).await,
                    None => open = false,
                }
            }
        }
    });
    *active = Some(ActiveUserShell {
        id,
        cancel,
        discard_output,
        handle,
    });
}

pub(super) fn dispatch_cancel_user_shell(
    active: &mut Option<ActiveUserShell>,
    state: &mut TuiState,
) {
    if let Some(shell) = active.as_ref() {
        shell.cancel();
    } else if state.is_running_user_shell() {
        state.show_clipboard_feedback("Stopping shell command…".into(), false);
    }
}
