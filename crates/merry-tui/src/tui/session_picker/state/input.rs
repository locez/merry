//! Keyboard, pointer, paste, and scroll event handling for [`SessionPickerOverlay`].

use super::{PickerMode, SessionPickerOverlay};
use crate::tui::{
    input::TextInput,
    session_picker::model::{SessionPickerCommand, SessionPickerPointer, session_display_title},
};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use merry::events::SessionId;
use std::time::{Duration, Instant};

const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(450);
const PREVIEW_SCROLL_STEP: u16 = 3;

impl SessionPickerOverlay {
    pub(crate) fn handle_paste(&mut self, text: &str) -> SessionPickerCommand {
        let single_line = crate::text::single_line_paste_collapsed(text);
        if single_line.is_empty() {
            return SessionPickerCommand::None;
        }
        match &mut self.mode {
            PickerMode::Browse => {
                self.feedback = None;
                self.compact_detail_open = false;
                self.search.insert_str(&single_line);
                self.on_search_changed()
            }
            PickerMode::Rename { input, .. } => {
                input.insert_str(&single_line);
                SessionPickerCommand::None
            }
            PickerMode::ConfirmDelete { .. }
            | PickerMode::ConfirmSwitchWorkspace { .. }
            | PickerMode::Notice(_) => SessionPickerCommand::None,
        }
    }

    pub(crate) fn scroll_down(&mut self) -> SessionPickerCommand {
        if matches!(self.mode, PickerMode::Browse) {
            if self.compact_detail_open {
                self.scroll_preview_down(PREVIEW_SCROLL_STEP);
                return SessionPickerCommand::None;
            }
            self.step_selection(1);
            return self.preview_command_if_needed();
        }
        SessionPickerCommand::None
    }

    pub(crate) fn scroll_up(&mut self) -> SessionPickerCommand {
        if matches!(self.mode, PickerMode::Browse) {
            if self.compact_detail_open {
                self.scroll_preview_up(PREVIEW_SCROLL_STEP);
                return SessionPickerCommand::None;
            }
            self.step_selection(-1);
            return self.preview_command_if_needed();
        }
        SessionPickerCommand::None
    }

    pub(crate) fn scroll_preview_down(&mut self, lines: u16) {
        if matches!(self.mode, PickerMode::Browse) {
            self.preview_scroll = self
                .preview_scroll
                .saturating_add(lines.max(1))
                .min(self.preview_max_scroll);
        }
    }

    pub(crate) fn scroll_preview_up(&mut self, lines: u16) {
        if matches!(self.mode, PickerMode::Browse) {
            self.preview_scroll = self.preview_scroll.saturating_sub(lines.max(1));
        }
    }

    pub(crate) fn handle_pointer(
        &mut self,
        pointer: SessionPickerPointer,
        now: Instant,
    ) -> SessionPickerCommand {
        match pointer {
            SessionPickerPointer::Close => match self.mode {
                PickerMode::Browse => SessionPickerCommand::Close,
                PickerMode::Rename { .. }
                | PickerMode::ConfirmDelete { .. }
                | PickerMode::ConfirmSwitchWorkspace { .. }
                | PickerMode::Notice(_) => {
                    self.mode = PickerMode::Browse;
                    SessionPickerCommand::None
                }
            },
            SessionPickerPointer::DismissBackdrop => match self.mode {
                PickerMode::Browse if !self.standalone => SessionPickerCommand::Close,
                PickerMode::Browse => SessionPickerCommand::None,
                PickerMode::Rename { .. }
                | PickerMode::ConfirmDelete { .. }
                | PickerMode::ConfirmSwitchWorkspace { .. }
                | PickerMode::Notice(_) => {
                    self.mode = PickerMode::Browse;
                    SessionPickerCommand::None
                }
            },
            SessionPickerPointer::ClearSearch => self.clear_search(),
            SessionPickerPointer::ToggleScope => {
                self.toggle_scope();
                self.preview_command_if_needed()
            }
            SessionPickerPointer::CycleOrigin => {
                self.cycle_origin();
                self.preview_command_if_needed()
            }
            SessionPickerPointer::OpenDetail => {
                if self.selected_entry().is_some() {
                    self.compact_viewport = true;
                    self.compact_detail_open = true;
                    self.preview_scroll = 0;
                    self.feedback = None;
                    return self.preview_command_if_needed();
                }
                SessionPickerCommand::None
            }
            SessionPickerPointer::CloseDetail => {
                self.compact_detail_open = false;
                self.preview_scroll = 0;
                SessionPickerCommand::None
            }
            SessionPickerPointer::SelectRow(session_id) => {
                let is_double_click = self.last_click.as_ref().is_some_and(|(prev, at)| {
                    prev == &session_id && now.duration_since(*at) <= DOUBLE_CLICK_WINDOW
                });
                self.set_selected_id(Some(session_id.clone()));
                self.feedback = None;
                if is_double_click {
                    self.last_click = None;
                    return self.accept_selected();
                }
                self.last_click = Some((session_id, now));
                self.preview_command_if_needed()
            }
            SessionPickerPointer::FooterResume => self.accept_selected(),
            SessionPickerPointer::FooterNew => SessionPickerCommand::NewSession,
            SessionPickerPointer::FooterRename => {
                self.begin_rename();
                SessionPickerCommand::None
            }
            SessionPickerPointer::FooterDelete => {
                self.begin_delete();
                SessionPickerCommand::None
            }
            SessionPickerPointer::FooterCopyId => self.copy_selected_id(),
            SessionPickerPointer::RenameSave => self.commit_rename(false),
            SessionPickerPointer::RenameReset => self.commit_rename(true),
            SessionPickerPointer::RenameCancel => {
                self.mode = PickerMode::Browse;
                SessionPickerCommand::None
            }
            SessionPickerPointer::ConfirmDeleteCancel => {
                self.mode = PickerMode::Browse;
                SessionPickerCommand::None
            }
            SessionPickerPointer::ConfirmDeleteAccept => self.confirm_delete(),
            SessionPickerPointer::ConfirmSwitchCancel => {
                self.mode = PickerMode::Browse;
                SessionPickerCommand::None
            }
            SessionPickerPointer::ConfirmSwitchAccept => self.confirm_switch_workspace(),
            SessionPickerPointer::NoticeNew => {
                self.mode = PickerMode::Browse;
                SessionPickerCommand::NewSession
            }
            SessionPickerPointer::NoticeBack => {
                self.mode = PickerMode::Browse;
                SessionPickerCommand::None
            }
            SessionPickerPointer::NoticeQuit => {
                self.mode = PickerMode::Browse;
                SessionPickerCommand::Close
            }
        }
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> SessionPickerCommand {
        if key.kind == KeyEventKind::Release {
            return SessionPickerCommand::None;
        }
        match self.mode {
            PickerMode::Notice(_) => self.handle_notice_key(key),
            PickerMode::ConfirmDelete { .. } => self.handle_confirm_delete_key(key),
            PickerMode::ConfirmSwitchWorkspace { .. } => self.handle_confirm_switch_key(key),
            PickerMode::Rename { .. } => self.handle_rename_key(key),
            PickerMode::Browse => self.handle_browse_key(key),
        }
    }

    fn handle_confirm_switch_key(&mut self, key: KeyEvent) -> SessionPickerCommand {
        match key.code {
            KeyCode::Esc => {
                self.mode = PickerMode::Browse;
                SessionPickerCommand::None
            }
            KeyCode::Char('c' | 'C') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.mode = PickerMode::Browse;
                SessionPickerCommand::None
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => {
                if let PickerMode::ConfirmSwitchWorkspace {
                    confirm_focused, ..
                } = &mut self.mode
                {
                    *confirm_focused = !*confirm_focused;
                }
                SessionPickerCommand::None
            }
            KeyCode::Char('y' | 'Y') => self.confirm_switch_workspace(),
            KeyCode::Char('n' | 'N') => {
                self.mode = PickerMode::Browse;
                SessionPickerCommand::None
            }
            KeyCode::Enter => {
                let confirmed = matches!(
                    self.mode,
                    PickerMode::ConfirmSwitchWorkspace {
                        confirm_focused: true,
                        ..
                    }
                );
                if confirmed {
                    self.confirm_switch_workspace()
                } else {
                    self.mode = PickerMode::Browse;
                    SessionPickerCommand::None
                }
            }
            _ => SessionPickerCommand::None,
        }
    }

    fn confirm_switch_workspace(&mut self) -> SessionPickerCommand {
        let PickerMode::ConfirmSwitchWorkspace { metadata, .. } =
            std::mem::replace(&mut self.mode, PickerMode::Browse)
        else {
            return SessionPickerCommand::None;
        };
        SessionPickerCommand::Resume(metadata)
    }

    fn handle_notice_key(&mut self, key: KeyEvent) -> SessionPickerCommand {
        match key.code {
            KeyCode::Char('n' | 'N') => {
                self.mode = PickerMode::Browse;
                SessionPickerCommand::NewSession
            }
            KeyCode::Char('q' | 'Q') if self.standalone => {
                self.mode = PickerMode::Browse;
                SessionPickerCommand::Close
            }
            KeyCode::Char('c' | 'C') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.mode = PickerMode::Browse;
                SessionPickerCommand::Close
            }
            KeyCode::Enter | KeyCode::Esc | KeyCode::Char(' ') => {
                self.mode = PickerMode::Browse;
                SessionPickerCommand::None
            }
            _ => SessionPickerCommand::None,
        }
    }

    fn handle_confirm_delete_key(&mut self, key: KeyEvent) -> SessionPickerCommand {
        match key.code {
            KeyCode::Esc => {
                self.mode = PickerMode::Browse;
                SessionPickerCommand::None
            }
            KeyCode::Char('c' | 'C') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.mode = PickerMode::Browse;
                SessionPickerCommand::None
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => {
                if let PickerMode::ConfirmDelete {
                    confirm_focused, ..
                } = &mut self.mode
                {
                    *confirm_focused = !*confirm_focused;
                }
                SessionPickerCommand::None
            }
            KeyCode::Char('y' | 'Y') => self.confirm_delete(),
            KeyCode::Char('n' | 'N') => {
                self.mode = PickerMode::Browse;
                SessionPickerCommand::None
            }
            KeyCode::Enter => {
                let confirmed = matches!(
                    self.mode,
                    PickerMode::ConfirmDelete {
                        confirm_focused: true,
                        ..
                    }
                );
                if confirmed {
                    self.confirm_delete()
                } else {
                    self.mode = PickerMode::Browse;
                    SessionPickerCommand::None
                }
            }
            _ => SessionPickerCommand::None,
        }
    }

    fn handle_rename_key(&mut self, key: KeyEvent) -> SessionPickerCommand {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                self.mode = PickerMode::Browse;
                SessionPickerCommand::None
            }
            KeyCode::Char('c' | 'C') if control => {
                self.mode = PickerMode::Browse;
                SessionPickerCommand::None
            }
            KeyCode::Enter => self.commit_rename(false),
            _ => {
                if let PickerMode::Rename { input, .. } = &mut self.mode {
                    input.handle_key(key);
                }
                SessionPickerCommand::None
            }
        }
    }

    fn commit_rename(&mut self, reset_auto: bool) -> SessionPickerCommand {
        let PickerMode::Rename { session_id, input } =
            std::mem::replace(&mut self.mode, PickerMode::Browse)
        else {
            return SessionPickerCommand::None;
        };
        let topic = if reset_auto {
            None
        } else {
            let trimmed = input.text().trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        };
        SessionPickerCommand::Rename { session_id, topic }
    }

    fn handle_browse_key(&mut self, key: KeyEvent) -> SessionPickerCommand {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let super_key = key.modifiers.contains(KeyModifiers::SUPER);

        if self.compact_detail_open && self.compact_viewport {
            match key.code {
                KeyCode::Esc | KeyCode::Left | KeyCode::Backspace
                    if !control && !alt && !super_key =>
                {
                    self.compact_detail_open = false;
                    self.preview_scroll = 0;
                    return SessionPickerCommand::None;
                }
                KeyCode::Down if !control && !alt && !super_key => {
                    self.scroll_preview_down(1);
                    return SessionPickerCommand::None;
                }
                KeyCode::Up if !control && !alt && !super_key => {
                    self.scroll_preview_up(1);
                    return SessionPickerCommand::None;
                }
                KeyCode::PageDown if !control && !alt && !super_key => {
                    self.scroll_preview_down(6);
                    return SessionPickerCommand::None;
                }
                KeyCode::PageUp if !control && !alt && !super_key => {
                    self.scroll_preview_up(6);
                    return SessionPickerCommand::None;
                }
                _ => {}
            }
        }

        match key.code {
            KeyCode::Esc => {
                if !self.search.text().is_empty() {
                    self.clear_search()
                } else {
                    SessionPickerCommand::Close
                }
            }
            KeyCode::Char('c' | 'C') if control && !alt && !super_key => {
                SessionPickerCommand::Close
            }
            KeyCode::Enter => self.accept_selected(),
            KeyCode::Char('n' | 'N') if alt && !control && !super_key => {
                SessionPickerCommand::NewSession
            }
            KeyCode::Char('p' | 'P') if alt && !control && !super_key => {
                if !self.compact_viewport {
                    SessionPickerCommand::None
                } else if self.compact_detail_open {
                    self.compact_detail_open = false;
                    self.preview_scroll = 0;
                    SessionPickerCommand::None
                } else if self.selected_entry().is_some() {
                    self.compact_detail_open = true;
                    self.preview_scroll = 0;
                    self.preview_command_if_needed()
                } else {
                    SessionPickerCommand::None
                }
            }
            KeyCode::Down if alt && !control && !super_key => {
                self.scroll_preview_down(PREVIEW_SCROLL_STEP);
                SessionPickerCommand::None
            }
            KeyCode::Up if alt && !control && !super_key => {
                self.scroll_preview_up(PREVIEW_SCROLL_STEP);
                SessionPickerCommand::None
            }
            KeyCode::Tab => {
                self.toggle_scope();
                self.preview_command_if_needed()
            }
            KeyCode::BackTab => {
                self.cycle_origin();
                self.preview_command_if_needed()
            }
            KeyCode::Char('o' | 'O') if alt && !control && !super_key => {
                self.cycle_origin();
                self.preview_command_if_needed()
            }
            KeyCode::F(2) => {
                self.begin_rename();
                SessionPickerCommand::None
            }
            KeyCode::Char('r' | 'R') if control && !alt && !super_key => {
                self.begin_rename();
                SessionPickerCommand::None
            }
            KeyCode::Delete
                if !control
                    && !alt
                    && !super_key
                    && self.search.cursor_byte_index() == self.search.text().len() =>
            {
                self.begin_delete();
                SessionPickerCommand::None
            }
            KeyCode::Char('d' | 'D') if control && !alt && !super_key => {
                self.begin_delete();
                SessionPickerCommand::None
            }
            KeyCode::Char('y' | 'Y') if control && !alt && !super_key => self.copy_selected_id(),
            KeyCode::Down => {
                self.step_selection(1);
                self.preview_command_if_needed()
            }
            KeyCode::Up => {
                self.step_selection(-1);
                self.preview_command_if_needed()
            }
            KeyCode::Char('n' | 'N') if control && !alt && !super_key => {
                self.step_selection(1);
                self.preview_command_if_needed()
            }
            KeyCode::Char('p' | 'P') if control && !alt && !super_key => {
                self.step_selection(-1);
                self.preview_command_if_needed()
            }
            KeyCode::PageDown => {
                self.step_selection(6);
                self.preview_command_if_needed()
            }
            KeyCode::PageUp => {
                self.step_selection(-6);
                self.preview_command_if_needed()
            }
            KeyCode::Home if control => {
                self.select_edge(true);
                self.preview_command_if_needed()
            }
            KeyCode::End if control => {
                self.select_edge(false);
                self.preview_command_if_needed()
            }
            _ => {
                let before = self.search.text().to_owned();
                self.search.handle_key(key);
                if self.search.text() != before {
                    self.feedback = None;
                    self.compact_detail_open = false;
                    self.on_search_changed()
                } else {
                    SessionPickerCommand::None
                }
            }
        }
    }

    fn clear_search(&mut self) -> SessionPickerCommand {
        self.search.clear();
        self.fts_query = None;
        self.fts_matches.clear();
        self.feedback = None;
        self.ensure_valid_selection();
        self.preview_command_if_needed()
    }

    fn on_search_changed(&mut self) -> SessionPickerCommand {
        let query = self.search.text().trim().to_owned();
        if query.is_empty() {
            self.fts_query = None;
            self.fts_matches.clear();
            self.ensure_valid_selection();
            return self.preview_command_if_needed();
        }
        self.ensure_valid_selection();
        SessionPickerCommand::SearchFts { query }
    }

    fn toggle_scope(&mut self) {
        self.scope = self.scope.toggle();
        self.feedback = None;
        self.ensure_valid_selection();
    }

    fn cycle_origin(&mut self) {
        self.origin = self.origin.next();
        self.feedback = None;
        self.ensure_valid_selection();
    }

    fn accept_selected(&mut self) -> SessionPickerCommand {
        let selected = self.selected_entry().map(|entry| entry.metadata.clone());
        if let Some(metadata) = selected {
            if self.is_current(&metadata.session_id) {
                return SessionPickerCommand::Close;
            }
            if metadata.workspace_root != self.workspace_root {
                if self.allow_cross_workspace_resume {
                    let title = session_display_title(&metadata).to_owned();
                    self.feedback = None;
                    self.mode = PickerMode::ConfirmSwitchWorkspace {
                        metadata,
                        title,
                        confirm_focused: true,
                    };
                } else {
                    self.set_feedback(
                        format!(
                            "Belongs to {}; run `merry resume {}` there",
                            metadata.workspace_root.display(),
                            metadata.session_id.as_str()
                        ),
                        true,
                    );
                }
                return SessionPickerCommand::None;
            }
            return SessionPickerCommand::Resume(metadata);
        }
        if self.search.text().trim().is_empty() && self.scoped_total_count() == 0 {
            SessionPickerCommand::NewSession
        } else {
            SessionPickerCommand::None
        }
    }

    fn begin_rename(&mut self) {
        let Some(entry) = self.selected_entry() else {
            self.set_feedback("No session selected to rename", true);
            return;
        };
        let session_id = entry.metadata.session_id.clone();
        let mut input = TextInput::default();
        if let Some(topic) = entry
            .metadata
            .topic
            .as_deref()
            .map(str::trim)
            .filter(|topic| !topic.is_empty())
        {
            input.insert_str(topic);
        }
        self.feedback = None;
        self.mode = PickerMode::Rename { session_id, input };
    }

    fn begin_delete(&mut self) {
        let Some(entry) = self.selected_entry() else {
            self.set_feedback("No session selected to delete", true);
            return;
        };
        if self.is_current(&entry.metadata.session_id) {
            self.set_feedback("Cannot delete the active session", true);
            return;
        }
        if entry.in_use {
            self.set_feedback(
                "Cannot delete: session is open in another Merry window",
                true,
            );
            return;
        }
        let session_id = entry.metadata.session_id.clone();
        let title = session_display_title(&entry.metadata).to_owned();
        let mut parts = Vec::new();
        if let Some(model) = entry.metadata.model.as_deref().filter(|m| !m.is_empty()) {
            parts.push(model);
        }
        if entry.metadata.headless {
            parts.push("CLI");
        }
        let meta_summary = if parts.is_empty() {
            "Saved session".to_owned()
        } else {
            parts.join(" · ")
        };
        self.feedback = None;
        self.mode = PickerMode::ConfirmDelete {
            session_id,
            title,
            meta_summary,
            confirm_focused: false,
        };
    }

    fn confirm_delete(&mut self) -> SessionPickerCommand {
        let PickerMode::ConfirmDelete { session_id, .. } =
            std::mem::replace(&mut self.mode, PickerMode::Browse)
        else {
            return SessionPickerCommand::None;
        };
        SessionPickerCommand::Delete(session_id)
    }

    fn copy_selected_id(&mut self) -> SessionPickerCommand {
        let Some(entry) = self.selected_entry() else {
            self.set_feedback("No session selected", true);
            return SessionPickerCommand::None;
        };
        SessionPickerCommand::CopyId(entry.metadata.session_id.clone())
    }

    fn step_selection(&mut self, delta: isize) {
        let ids: Vec<SessionId> = self
            .visible_sessions()
            .into_iter()
            .map(|item| item.entry.metadata.session_id.clone())
            .collect();
        if ids.is_empty() {
            self.set_selected_id(None);
            return;
        }
        let current = self
            .selected_id
            .as_ref()
            .and_then(|selected| ids.iter().position(|id| id == selected))
            .unwrap_or(0);
        let next = if delta >= 0 {
            current.saturating_add(delta as usize).min(ids.len() - 1)
        } else {
            current.saturating_sub(delta.unsigned_abs())
        };
        self.set_selected_id(Some(ids[next].clone()));
    }

    fn select_edge(&mut self, first: bool) {
        let visible = self.visible_sessions();
        let next = if first {
            visible.first()
        } else {
            visible.last()
        }
        .map(|item| item.entry.metadata.session_id.clone());
        self.set_selected_id(next);
    }
}
