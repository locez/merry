//! Pure synchronous state machine for the Session Picker workbench.
//!
//! Strictly lower-triangular: depends only on `model`, `time`, `tui::input`,
//! `tui::fuzzy`, and `crossterm` (no `ratatui`, no `tokio`, no IO, no `TuiState`).

use super::{
    model::{
        PickerFeedback, PreviewState, SessionOriginFilter, SessionPickerCommand,
        SessionPickerEntry, SessionPickerNotice, SessionPickerPointer, SessionPickerScope,
        session_display_title,
    },
    time::{TimeBucket, time_bucket},
};
use crate::tui::{
    fuzzy,
    input::{TextInput, TextInputViewport},
};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use merry::SessionPreview;
use merry::events::SessionId;
use merry_app::session_list::TuiSessionMetadata;
use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(450);

/// Sub-mode active inside the Session Picker modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PickerMode {
    Browse,
    Rename {
        session_id: SessionId,
        input: TextInput,
    },
    ConfirmDelete {
        session_id: SessionId,
        title: String,
        meta_summary: String,
        confirm_focused: bool,
    },
    ConfirmSwitchWorkspace {
        metadata: TuiSessionMetadata,
        title: String,
        confirm_focused: bool,
    },
    Notice(SessionPickerNotice),
}

/// One filtered session row ready for rendering, including optional fuzzy match
/// highlight positions on the display title.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VisibleSession<'a> {
    pub(crate) entry: &'a SessionPickerEntry,
    pub(crate) is_current: bool,
    pub(crate) title_positions: Vec<usize>,
    pub(crate) matched_in_messages: bool,
}

/// Grouped visual row in the left session list pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ListDisplayRow<'a> {
    BucketHeader(TimeBucket),
    Session(VisibleSession<'a>),
}

/// Self-contained Session Picker state shared by standalone `merry resume` and
/// the in-session `/resume` overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionPickerOverlay {
    workspace_root: PathBuf,
    current_session_id: Option<SessionId>,
    standalone: bool,
    allow_cross_workspace_resume: bool,
    all_entries: Vec<SessionPickerEntry>,
    search: TextInput,
    scope: SessionPickerScope,
    origin: SessionOriginFilter,
    fts_query: Option<String>,
    fts_matches: BTreeSet<String>,
    selected_id: Option<SessionId>,
    previews: HashMap<SessionId, PreviewState>,
    mode: PickerMode,
    feedback: Option<PickerFeedback>,
    last_click: Option<(SessionId, Instant)>,
}

impl SessionPickerOverlay {
    /// Creates a new Session Picker populated with `entries`.
    #[must_use]
    pub(crate) fn new(
        workspace_root: PathBuf,
        entries: Vec<SessionPickerEntry>,
        current_session_id: Option<SessionId>,
        standalone: bool,
    ) -> Self {
        let mut picker = Self {
            workspace_root,
            current_session_id,
            standalone,
            allow_cross_workspace_resume: false,
            all_entries: entries,
            search: TextInput::default(),
            scope: SessionPickerScope::CurrentWorkspace,
            origin: SessionOriginFilter::All,
            fts_query: None,
            fts_matches: BTreeSet::new(),
            selected_id: None,
            previews: HashMap::new(),
            mode: PickerMode::Browse,
            feedback: None,
            last_click: None,
        };
        picker.ensure_valid_selection();
        picker
    }

    #[must_use]
    pub(crate) fn with_allow_cross_workspace_resume(mut self, allow: bool) -> Self {
        self.allow_cross_workspace_resume = allow;
        self
    }

    #[must_use]
    pub(crate) fn with_notice(mut self, notice: Option<SessionPickerNotice>) -> Self {
        if let Some(notice) = notice {
            self.mode = PickerMode::Notice(notice);
        }
        self
    }

    #[must_use]
    pub(crate) fn with_feedback(mut self, feedback: Option<(String, bool)>) -> Self {
        if let Some((message, is_error)) = feedback {
            self.set_feedback(message, is_error);
        }
        self
    }

    #[must_use]
    pub(crate) fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    #[must_use]
    pub(crate) const fn is_standalone(&self) -> bool {
        self.standalone
    }

    #[must_use]
    pub(crate) const fn scope(&self) -> SessionPickerScope {
        self.scope
    }

    #[must_use]
    pub(crate) const fn origin(&self) -> SessionOriginFilter {
        self.origin
    }

    #[must_use]
    pub(crate) fn query(&self) -> &str {
        self.search.text()
    }

    #[must_use]
    pub(crate) fn query_viewport(&self, width: usize) -> TextInputViewport {
        self.search.viewport(width)
    }

    #[must_use]
    pub(crate) const fn mode(&self) -> &PickerMode {
        &self.mode
    }

    #[must_use]
    pub(crate) fn feedback(&self) -> Option<&PickerFeedback> {
        self.feedback.as_ref()
    }

    pub(crate) fn set_feedback(&mut self, message: impl Into<String>, is_error: bool) {
        self.feedback = Some(PickerFeedback {
            message: message.into(),
            is_error,
        });
    }

    #[must_use]
    pub(crate) fn is_current(&self, session_id: &SessionId) -> bool {
        self.current_session_id
            .as_ref()
            .is_some_and(|current| current == session_id)
    }

    /// Total number of sessions matching the active scope and origin filters
    /// before text search is applied.
    #[must_use]
    pub(crate) fn scoped_total_count(&self) -> usize {
        self.all_entries
            .iter()
            .filter(|entry| self.matches_filters(entry))
            .count()
    }

    /// Returns true when sessions exist in other workspaces even if the current
    /// workspace list is empty.
    #[must_use]
    pub(crate) fn has_other_workspace_sessions(&self) -> bool {
        self.all_entries
            .iter()
            .any(|entry| entry.metadata.workspace_root != self.workspace_root)
    }

    /// Computes filtered and ranked sessions for the current scope, origin,
    /// fuzzy query, and latest FTS5 results.
    #[must_use]
    pub(crate) fn visible_sessions(&self) -> Vec<VisibleSession<'_>> {
        let query = self.search.text().trim();
        let fts_ready = self
            .fts_query
            .as_deref()
            .is_some_and(|cached| cached == query);

        if query.is_empty() {
            return self
                .all_entries
                .iter()
                .filter(|entry| self.matches_filters(entry))
                .map(|entry| VisibleSession {
                    is_current: self.is_current(&entry.metadata.session_id),
                    entry,
                    title_positions: Vec::new(),
                    matched_in_messages: false,
                })
                .collect();
        }

        let mut ranked = Vec::new();
        for (original_index, entry) in self
            .all_entries
            .iter()
            .filter(|entry| self.matches_filters(entry))
            .enumerate()
        {
            let title = session_display_title(&entry.metadata);
            let title_match = fuzzy::fuzzy_match(title, query);
            let id_match = fuzzy::fuzzy_match(entry.metadata.session_id.as_str(), query);
            let model_match = entry
                .metadata
                .model
                .as_deref()
                .and_then(|model| fuzzy::fuzzy_match(model, query));
            let workspace_match = entry
                .metadata
                .workspace_root
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| fuzzy::fuzzy_match(name, query));
            let fts_hit = fts_ready
                && self
                    .fts_matches
                    .contains(entry.metadata.session_id.as_str());

            let (tier, score, title_positions, matched_in_messages) =
                if let Some(matched) = title_match {
                    (0_u8, matched.score, matched.positions, false)
                } else if let Some(best_meta) = [id_match, model_match, workspace_match]
                    .into_iter()
                    .flatten()
                    .max_by_key(|matched| matched.score)
                {
                    (1_u8, best_meta.score, Vec::new(), false)
                } else if fts_hit {
                    (2_u8, 0, Vec::new(), true)
                } else {
                    continue;
                };

            ranked.push((
                tier,
                score,
                original_index,
                VisibleSession {
                    is_current: self.is_current(&entry.metadata.session_id),
                    entry,
                    title_positions,
                    matched_in_messages,
                },
            ));
        }

        ranked.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| right.1.cmp(&left.1))
                .then_with(|| left.2.cmp(&right.2))
        });
        ranked.into_iter().map(|(_, _, _, item)| item).collect()
    }

    /// Builds grouped display rows (`TODAY` / `YESTERDAY` / `EARLIER` + session cards).
    #[must_use]
    pub(crate) fn display_rows(&self, now_unix_ms: u128) -> Vec<ListDisplayRow<'_>> {
        let visible = self.visible_sessions();
        let mut rows = Vec::with_capacity(visible.len() + 3);
        let mut last_bucket = None;
        for item in visible {
            let bucket = time_bucket(item.entry.metadata.last_active_at_unix_ms, now_unix_ms);
            if last_bucket != Some(bucket) {
                rows.push(ListDisplayRow::BucketHeader(bucket));
                last_bucket = Some(bucket);
            }
            rows.push(ListDisplayRow::Session(item));
        }
        rows
    }

    #[must_use]
    pub(crate) fn selected_session_id(&self) -> Option<&SessionId> {
        self.selected_id.as_ref()
    }

    #[must_use]
    pub(crate) fn selected_entry(&self) -> Option<&SessionPickerEntry> {
        let selected = self.selected_id.as_ref()?;
        self.visible_sessions()
            .into_iter()
            .find(|item| &item.entry.metadata.session_id == selected)
            .map(|item| item.entry)
    }

    #[must_use]
    pub(crate) fn preview_for(&self, session_id: &SessionId) -> Option<&PreviewState> {
        self.previews.get(session_id)
    }

    /// Returns a `LoadPreview` command when the currently selected session has
    /// no cached or in-flight preview yet.
    pub(crate) fn take_pending_preview_request(&mut self) -> Option<SessionId> {
        let session_id = self.selected_entry()?.metadata.session_id.clone();
        if self.previews.contains_key(&session_id) {
            return None;
        }
        self.previews
            .insert(session_id.clone(), PreviewState::Loading);
        Some(session_id)
    }

    pub(crate) fn apply_preview_result(
        &mut self,
        session_id: SessionId,
        result: Result<SessionPreview, String>,
    ) {
        let state = match result {
            Ok(preview) => PreviewState::Loaded(preview),
            Err(message) => PreviewState::Unavailable(message),
        };
        self.previews.insert(session_id, state);
    }

    pub(crate) fn apply_fts_results(&mut self, query: String, ids: Vec<SessionId>) {
        if self.search.text().trim() != query {
            return;
        }
        self.fts_query = Some(query);
        self.fts_matches = ids
            .into_iter()
            .map(|session_id| session_id.as_str().to_owned())
            .collect();
        self.ensure_valid_selection();
    }

    pub(crate) fn apply_renamed_metadata(&mut self, updated: TuiSessionMetadata) {
        if let Some(entry) = self
            .all_entries
            .iter_mut()
            .find(|entry| entry.metadata.session_id == updated.session_id)
        {
            entry.metadata = updated.clone();
        }
        let label = session_display_title(&updated).to_owned();
        self.set_feedback(format!("Renamed to \"{label}\""), false);
        self.ensure_valid_selection();
    }

    pub(crate) fn apply_deleted_session(&mut self, session_id: &SessionId) {
        let visible_ids: Vec<SessionId> = self
            .visible_sessions()
            .into_iter()
            .map(|item| item.entry.metadata.session_id.clone())
            .collect();
        let next_selected = visible_ids
            .iter()
            .position(|id| id == session_id)
            .and_then(|pos| {
                visible_ids
                    .get(pos + 1)
                    .or_else(|| pos.checked_sub(1).and_then(|prev| visible_ids.get(prev)))
                    .cloned()
            });

        self.all_entries
            .retain(|entry| &entry.metadata.session_id != session_id);
        self.previews.remove(session_id);
        self.fts_matches.remove(session_id.as_str());
        self.selected_id = next_selected;
        self.ensure_valid_selection();
        self.set_feedback(format!("Deleted {}", session_id.as_str()), false);
    }

    pub(crate) fn handle_paste(&mut self, text: &str) -> SessionPickerCommand {
        let single_line = crate::text::single_line_paste_collapsed(text);
        if single_line.is_empty() {
            return SessionPickerCommand::None;
        }
        match &mut self.mode {
            PickerMode::Browse => {
                self.feedback = None;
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
            self.step_selection(1);
            return self.preview_command_if_needed();
        }
        SessionPickerCommand::None
    }

    pub(crate) fn scroll_up(&mut self) -> SessionPickerCommand {
        if matches!(self.mode, PickerMode::Browse) {
            self.step_selection(-1);
            return self.preview_command_if_needed();
        }
        SessionPickerCommand::None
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
            SessionPickerPointer::ToggleScope => {
                self.toggle_scope();
                self.preview_command_if_needed()
            }
            SessionPickerPointer::CycleOrigin => {
                self.cycle_origin();
                self.preview_command_if_needed()
            }
            SessionPickerPointer::SelectRow(session_id) => {
                let is_double_click = self.last_click.as_ref().is_some_and(|(prev, at)| {
                    prev == &session_id && now.duration_since(*at) <= DOUBLE_CLICK_WINDOW
                });
                self.selected_id = Some(session_id.clone());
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
            KeyCode::Enter => {
                let PickerMode::Rename { session_id, input } =
                    std::mem::replace(&mut self.mode, PickerMode::Browse)
                else {
                    return SessionPickerCommand::None;
                };
                let trimmed = input.text().trim();
                let topic = (!trimmed.is_empty()).then(|| trimmed.to_owned());
                SessionPickerCommand::Rename { session_id, topic }
            }
            _ => {
                if let PickerMode::Rename { input, .. } = &mut self.mode {
                    input.handle_key(key);
                }
                SessionPickerCommand::None
            }
        }
    }

    fn handle_browse_key(&mut self, key: KeyEvent) -> SessionPickerCommand {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let super_key = key.modifiers.contains(KeyModifiers::SUPER);

        match key.code {
            KeyCode::Esc => {
                if !self.search.text().is_empty() {
                    self.search.clear();
                    self.fts_query = None;
                    self.fts_matches.clear();
                    self.feedback = None;
                    self.ensure_valid_selection();
                    self.preview_command_if_needed()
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
                    self.on_search_changed()
                } else {
                    SessionPickerCommand::None
                }
            }
        }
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
        let origin = if entry.metadata.headless {
            "headless"
        } else {
            "TUI"
        };
        let model = entry.metadata.model.as_deref().unwrap_or("-");
        let session_id = entry.metadata.session_id.clone();
        let title = session_display_title(&entry.metadata).to_owned();
        let meta_summary = format!("{model} · {origin}");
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
            self.selected_id = None;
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
        self.selected_id = Some(ids[next].clone());
    }

    fn select_edge(&mut self, first: bool) {
        let visible = self.visible_sessions();
        self.selected_id = if first {
            visible.first()
        } else {
            visible.last()
        }
        .map(|item| item.entry.metadata.session_id.clone());
    }

    fn ensure_valid_selection(&mut self) {
        let ids: Vec<SessionId> = self
            .visible_sessions()
            .into_iter()
            .map(|item| item.entry.metadata.session_id.clone())
            .collect();
        if ids.is_empty() {
            self.selected_id = None;
            return;
        }
        if let Some(selected) = &self.selected_id
            && ids.iter().any(|id| id == selected)
        {
            return;
        }
        self.selected_id = Some(ids[0].clone());
    }

    fn matches_filters(&self, entry: &SessionPickerEntry) -> bool {
        let scope_ok = match self.scope {
            SessionPickerScope::CurrentWorkspace => {
                entry.metadata.workspace_root == self.workspace_root
            }
            SessionPickerScope::AllWorkspaces => true,
        };
        scope_ok && self.origin.matches(entry.metadata.headless)
    }

    fn preview_command_if_needed(&mut self) -> SessionPickerCommand {
        self.take_pending_preview_request()
            .map(SessionPickerCommand::LoadPreview)
            .unwrap_or(SessionPickerCommand::None)
    }
}
