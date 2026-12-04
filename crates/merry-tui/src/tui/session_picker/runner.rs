//! Standalone `merry resume` event loop driving `SessionPickerOverlay`.
//!
//! Strictly lower-triangular: composes `model`, `state`, `render`, `store`,
//! `tui::terminal`, `tui::theme`, `tui::glyphs`, and `tui::clipboard` (no
//! `TuiState` or `controller`).

use super::{
    model::{SessionPickerCommand, SessionPickerNotice, SessionPickerSelection},
    render::{
        render_session_picker, session_picker_is_detail_pane, session_picker_pointer,
        session_picker_viewport_metrics,
    },
    state::SessionPickerOverlay,
    store::{
        delete_session_persisted, load_picker_entries, load_session_preview,
        rename_session_persisted, search_session_ids,
    },
};
use crate::{
    cli_error::{CliError, unexpected},
    config::BrandMarkMode,
    tui::{
        clipboard::write_system_clipboard,
        glyphs::primary_badge,
        terminal::{TerminalEvent, TerminalSession},
        text_interaction::MouseInput,
        theme::TuiTheme,
    },
};
use merry::events::SessionId;
use merry_app::session_list::{TuiSessionStore, now_unix_ms};
use ratatui::layout::Rect;
use std::{path::Path, time::Instant};
use tokio::sync::mpsc;

/// Configuration passed into standalone `pick_session`.
#[derive(Debug, Clone)]
pub(crate) struct SessionPickerLaunchOptions {
    pub(crate) brand_mark: BrandMarkMode,
    pub(crate) allow_cross_workspace_resume: bool,
    pub(crate) notice: Option<SessionPickerNotice>,
    pub(crate) feedback: Option<(String, bool)>,
}

enum AsyncPickerEvent {
    FtsResults {
        generation: u64,
        query: String,
        ids: Vec<SessionId>,
    },
    PreviewLoaded {
        session_id: SessionId,
        result: Result<merry::SessionPreview, String>,
    },
}

pub(crate) async fn pick_session(
    terminal: &mut TerminalSession,
    store: &TuiSessionStore,
    workspace_root: &Path,
    theme: &TuiTheme,
    options: SessionPickerLaunchOptions,
) -> Result<SessionPickerSelection, CliError> {
    let entries = load_picker_entries(store, None).await?;
    let mut picker = SessionPickerOverlay::new(workspace_root.to_path_buf(), entries, None, true)
        .with_allow_cross_workspace_resume(options.allow_cross_workspace_resume)
        .with_notice(options.notice)
        .with_feedback(options.feedback);

    let (async_tx, mut async_rx) = mpsc::channel::<AsyncPickerEvent>(16);
    let mut background_tasks = tokio::task::JoinSet::new();
    let mut search_generation = 0_u64;

    if let Some(session_id) = picker.take_pending_preview_request() {
        spawn_preview_load(
            &mut background_tasks,
            store.clone(),
            session_id,
            async_tx.clone(),
        );
    }

    let badge = primary_badge(options.brand_mark);
    draw_picker(terminal, &mut picker, theme, badge)?;

    let result = loop {
        tokio::select! {
            Some(task_result) = background_tasks.join_next(), if !background_tasks.is_empty() => {
                if let Err(error) = task_result {
                    tracing::warn!(error = %error, "session picker background task failed");
                }
            }
            Some(async_event) = async_rx.recv() => {
                match async_event {
                    AsyncPickerEvent::FtsResults { generation, query, ids } => {
                        if generation == search_generation {
                            picker.apply_fts_results(query, ids);
                            if let Some(session_id) = picker.take_pending_preview_request() {
                                spawn_preview_load(
                                    &mut background_tasks,
                                    store.clone(),
                                    session_id,
                                    async_tx.clone(),
                                );
                            }
                            draw_picker(terminal, &mut picker, theme, badge)?;
                        }
                    }
                    AsyncPickerEvent::PreviewLoaded { session_id, result } => {
                        picker.apply_preview_result(session_id, result);
                        draw_picker(terminal, &mut picker, theme, badge)?;
                    }
                }
            }
            event = terminal.next_event() => {
                let Some(event) = event.map_err(unexpected)? else {
                    break Ok(SessionPickerSelection::Quit);
                };
                let command = match event {
                    TerminalEvent::Key(key) => picker.handle_key(key),
                    TerminalEvent::Paste(text) => picker.handle_paste(&text),
                    TerminalEvent::MouseScrollDown(position) => {
                        let size = terminal.size().map_err(unexpected)?;
                        let area = Rect::new(0, 0, size.width, size.height);
                        let (is_compact, max_scroll) =
                            session_picker_viewport_metrics(area, &picker, now_unix_ms());
                        picker.sync_viewport(is_compact, max_scroll);
                        if session_picker_is_detail_pane(area, &picker, position) {
                            picker.scroll_preview_down(3);
                            SessionPickerCommand::None
                        } else {
                            picker.scroll_down()
                        }
                    }
                    TerminalEvent::MouseScrollUp(position) => {
                        let size = terminal.size().map_err(unexpected)?;
                        let area = Rect::new(0, 0, size.width, size.height);
                        let (is_compact, max_scroll) =
                            session_picker_viewport_metrics(area, &picker, now_unix_ms());
                        picker.sync_viewport(is_compact, max_scroll);
                        if session_picker_is_detail_pane(area, &picker, position) {
                            picker.scroll_preview_up(3);
                            SessionPickerCommand::None
                        } else {
                            picker.scroll_up()
                        }
                    }
                    TerminalEvent::Mouse(MouseInput::Down(position)) => {
                        let size = terminal.size().map_err(unexpected)?;
                        let area = Rect::new(0, 0, size.width, size.height);
                        if let Some(pointer) =
                            session_picker_pointer(area, &picker, position, now_unix_ms())
                        {
                            picker.handle_pointer(pointer, Instant::now())
                        } else {
                            SessionPickerCommand::None
                        }
                    }
                    TerminalEvent::Resize => {
                        draw_picker(terminal, &mut picker, theme, badge)?;
                        continue;
                    }
                    TerminalEvent::Mouse(_) => continue,
                };

                if let Some(selection) = execute_standalone_command(
                    command,
                    &mut picker,
                    store,
                    terminal,
                    &mut background_tasks,
                    &async_tx,
                    &mut search_generation,
                )
                .await?
                {
                    break Ok(selection);
                }

                if let Some(session_id) = picker.take_pending_preview_request() {
                    spawn_preview_load(
                        &mut background_tasks,
                        store.clone(),
                        session_id,
                        async_tx.clone(),
                    );
                }
                draw_picker(terminal, &mut picker, theme, badge)?;
            }
        }
    };

    background_tasks.shutdown().await;
    result
}

async fn execute_standalone_command(
    command: SessionPickerCommand,
    picker: &mut SessionPickerOverlay,
    store: &TuiSessionStore,
    terminal: &mut TerminalSession,
    background_tasks: &mut tokio::task::JoinSet<()>,
    async_tx: &mpsc::Sender<AsyncPickerEvent>,
    search_generation: &mut u64,
) -> Result<Option<SessionPickerSelection>, CliError> {
    match command {
        SessionPickerCommand::None => Ok(None),
        SessionPickerCommand::Close => Ok(Some(SessionPickerSelection::Quit)),
        SessionPickerCommand::NewSession => Ok(Some(SessionPickerSelection::New)),
        SessionPickerCommand::Resume(metadata) => {
            Ok(Some(SessionPickerSelection::Resume(metadata)))
        }
        SessionPickerCommand::SearchFts { query } => {
            *search_generation = search_generation.wrapping_add(1);
            let generation = *search_generation;
            let store = store.clone();
            let tx = async_tx.clone();
            background_tasks.spawn(async move {
                let ids = search_session_ids(&store, &query).await;
                let _ = tx
                    .send(AsyncPickerEvent::FtsResults {
                        generation,
                        query,
                        ids,
                    })
                    .await;
            });
            Ok(None)
        }
        SessionPickerCommand::LoadPreview(session_id) => {
            spawn_preview_load(
                background_tasks,
                store.clone(),
                session_id,
                async_tx.clone(),
            );
            Ok(None)
        }
        SessionPickerCommand::Rename { session_id, topic } => {
            match rename_session_persisted(store, &session_id, topic).await {
                Ok(updated) => picker.apply_renamed_metadata(updated),
                Err(error) => picker.set_feedback(format!("Rename failed: {error}"), true),
            }
            Ok(None)
        }
        SessionPickerCommand::Delete(session_id) => {
            match delete_session_persisted(store, &session_id).await {
                Ok(()) => picker.apply_deleted_session(&session_id),
                Err(error) => picker.set_feedback(format!("Delete failed: {error}"), true),
            }
            Ok(None)
        }
        SessionPickerCommand::CopyId(session_id) => {
            let text = session_id.as_str().to_owned();
            let system = write_system_clipboard(&text).await;
            let osc = terminal.copy_text(&text);
            if system.is_ok() || osc.is_ok() {
                picker.set_feedback(format!("Copied {text}"), false);
            } else {
                picker.set_feedback("Copy failed: clipboard is unavailable", true);
            }
            Ok(None)
        }
    }
}

fn spawn_preview_load(
    background_tasks: &mut tokio::task::JoinSet<()>,
    store: TuiSessionStore,
    session_id: SessionId,
    tx: mpsc::Sender<AsyncPickerEvent>,
) {
    background_tasks.spawn(async move {
        let result = load_session_preview(&store, &session_id).await;
        let _ = tx
            .send(AsyncPickerEvent::PreviewLoaded { session_id, result })
            .await;
    });
}

fn draw_picker(
    terminal: &mut TerminalSession,
    picker: &mut SessionPickerOverlay,
    theme: &TuiTheme,
    brand_badge: &str,
) -> Result<(), CliError> {
    let now = now_unix_ms();
    let size = terminal.size().map_err(unexpected)?;
    let area = Rect::new(0, 0, size.width, size.height);
    let (is_compact, max_scroll) = session_picker_viewport_metrics(area, picker, now);
    picker.sync_viewport(is_compact, max_scroll);
    terminal
        .draw(|frame| {
            render_session_picker(frame, frame.area(), picker, theme, brand_badge, now);
        })
        .map_err(unexpected)
}
