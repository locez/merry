//! Standalone `merry resume` event loop driving `SessionPickerOverlay`.

use super::{
    model::{SessionPickerCommand, SessionPickerNotice, SessionPickerSelection},
    render::{
        render_session_picker, session_picker_is_detail_pane, session_picker_pointer,
        session_picker_viewport_metrics,
    },
    state::SessionPickerOverlay,
    store::{
        SessionPickerAsyncEvent, copy_session_id_to_clipboard, delete_session_persisted,
        load_picker_entries, rename_session_persisted, spawn_fts_search, spawn_preview_load,
    },
};
use crate::{
    cli_error::{CliError, unexpected},
    config::BrandMarkMode,
    tui::{
        glyphs::primary_badge,
        terminal::{TerminalEvent, TerminalSession},
        text_interaction::MouseInput,
        theme::TuiTheme,
    },
};
use merry_app::session_list::{TuiSessionStore, now_unix_ms};
use ratatui::layout::Rect;
use std::{path::Path, time::Instant};
use tokio::sync::mpsc;

pub(crate) struct SessionPickerLaunchOptions {
    pub(crate) brand_mark: BrandMarkMode,
    pub(crate) allow_cross_workspace_resume: bool,
    pub(crate) notice: Option<SessionPickerNotice>,
    pub(crate) feedback: Option<(String, bool)>,
}

impl SessionPickerLaunchOptions {
    pub(crate) fn new(brand_mark: BrandMarkMode, allow_cross_workspace_resume: bool) -> Self {
        Self {
            brand_mark,
            allow_cross_workspace_resume,
            notice: None,
            feedback: None,
        }
    }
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
    let (async_tx, mut async_rx) = mpsc::channel::<SessionPickerAsyncEvent>(32);
    let mut tasks = tokio::task::JoinSet::new();
    let mut search_gen = 0u64;

    if let Some(id) = picker.take_pending_preview_request() {
        spawn_preview_load(&mut tasks, store.clone(), id, async_tx.clone());
    }
    let badge = primary_badge(options.brand_mark);
    draw_picker(terminal, &mut picker, theme, badge)?;

    let result = loop {
        tokio::select! {
            Some(done) = tasks.join_next(), if !tasks.is_empty() => {
                if let Err(err) = done {
                    tracing::warn!(error = %err, "session picker background task failed");
                }
            }
            Some(ev) = async_rx.recv() => {
                if let Some(id) = ev.apply(&mut picker, search_gen) {
                    spawn_preview_load(&mut tasks, store.clone(), id, async_tx.clone());
                }
                draw_picker(terminal, &mut picker, theme, badge)?;
            }
            event = terminal.next_event() => {
                let Some(event) = event.map_err(unexpected)? else {
                    break Ok(SessionPickerSelection::Quit);
                };
                let cmd = match event {
                    TerminalEvent::Key(key) => picker.handle_key(key),
                    TerminalEvent::Paste(text) => picker.handle_paste(&text),
                    TerminalEvent::MouseScrollDown(pos) | TerminalEvent::MouseScrollUp(pos) => {
                        let down = matches!(event, TerminalEvent::MouseScrollDown(_));
                        let sz = terminal.size().map_err(unexpected)?;
                        let area = Rect::new(0, 0, sz.width, sz.height);
                        let (c, m) = session_picker_viewport_metrics(area, &picker, now_unix_ms());
                        picker.sync_viewport(c, m);
                        if session_picker_is_detail_pane(area, &picker, pos) {
                            if down { picker.scroll_preview_down(3); } else { picker.scroll_preview_up(3); }
                            SessionPickerCommand::None
                        } else if down {
                            picker.scroll_down()
                        } else {
                            picker.scroll_up()
                        }
                    }
                    TerminalEvent::Mouse(MouseInput::Down(pos)) => {
                        let sz = terminal.size().map_err(unexpected)?;
                        let area = Rect::new(0, 0, sz.width, sz.height);
                        session_picker_pointer(area, &picker, pos, now_unix_ms())
                            .map_or(SessionPickerCommand::None, |p| picker.handle_pointer(p, Instant::now()))
                    }
                    TerminalEvent::Resize => {
                        draw_picker(terminal, &mut picker, theme, badge)?;
                        continue;
                    }
                    TerminalEvent::Mouse(_) => continue,
                };
                match cmd {
                    SessionPickerCommand::None => {}
                    SessionPickerCommand::Close => break Ok(SessionPickerSelection::Quit),
                    SessionPickerCommand::NewSession => break Ok(SessionPickerSelection::New),
                    SessionPickerCommand::Resume(meta) => break Ok(SessionPickerSelection::Resume(meta)),
                    SessionPickerCommand::SearchFts { query } => {
                        search_gen = search_gen.wrapping_add(1);
                        spawn_fts_search(&mut tasks, store.clone(), search_gen, query, async_tx.clone());
                    }
                    SessionPickerCommand::LoadPreview(id) => {
                        spawn_preview_load(&mut tasks, store.clone(), id, async_tx.clone());
                    }
                    SessionPickerCommand::Rename { session_id, topic } => {
                        match rename_session_persisted(store, &session_id, topic).await {
                            Ok(updated) => picker.apply_renamed_metadata(updated),
                            Err(err) => picker.set_feedback(format!("Rename failed: {err}"), true),
                        }
                    }
                    SessionPickerCommand::Delete(id) => {
                        match delete_session_persisted(store, &id).await {
                            Ok(()) => picker.apply_deleted_session(&id),
                            Err(err) => picker.set_feedback(format!("Delete failed: {err}"), true),
                        }
                    }
                    SessionPickerCommand::CopyId(id) => {
                        let (msg, err) = copy_session_id_to_clipboard(terminal, &id).await;
                        picker.set_feedback(msg, err);
                    }
                }
                if let Some(id) = picker.take_pending_preview_request() {
                    spawn_preview_load(&mut tasks, store.clone(), id, async_tx.clone());
                }
                draw_picker(terminal, &mut picker, theme, badge)?;
            }
        }
    };
    tasks.shutdown().await;
    result
}

fn draw_picker(
    terminal: &mut TerminalSession,
    picker: &mut SessionPickerOverlay,
    theme: &TuiTheme,
    badge: &str,
) -> Result<(), CliError> {
    let now = now_unix_ms();
    let sz = terminal.size().map_err(unexpected)?;
    let (c, m) = session_picker_viewport_metrics(Rect::new(0, 0, sz.width, sz.height), picker, now);
    picker.sync_viewport(c, m);
    terminal
        .draw(|f| render_session_picker(f, f.area(), picker, theme, badge, now))
        .map_err(unexpected)
}
