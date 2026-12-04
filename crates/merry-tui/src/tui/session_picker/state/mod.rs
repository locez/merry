//! Pure synchronous state machine for the Session Picker workbench.
//!
//! Strictly lower-triangular: depends only on `model`, `time`, `tui::input`,
//! `tui::fuzzy`, and `crossterm` (no `ratatui`, no `tokio`, no IO, no `TuiState`).

mod input;

use super::{
    model::{
        PickerFeedback, PreviewState, SessionOriginFilter, SessionPickerCommand,
        SessionPickerEntry, SessionPickerNotice, SessionPickerScope, session_display_title,
    },
    time::{TimeBucket, time_bucket},
};
use crate::tui::{
    fuzzy,
    input::{TextInput, TextInputViewport},
};
use merry::SessionPreview;
use merry::events::SessionId;
use merry_app::session_list::TuiSessionMetadata;
use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    time::Instant,
};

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

/// Grouped visual row in the session list pane.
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
    preview_scroll: u16,
    preview_max_scroll: u16,
    compact_viewport: bool,
    compact_detail_open: bool,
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
            preview_scroll: 0,
            preview_max_scroll: u16::MAX,
            compact_viewport: false,
            compact_detail_open: false,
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
    pub(crate) const fn preview_scroll(&self) -> u16 {
        self.preview_scroll
    }

    #[must_use]
    pub(crate) const fn is_compact_detail_open(&self) -> bool {
        self.compact_detail_open
    }

    /// Synchronizes viewport-dependent bounds computed by the renderer so
    /// preview scrolling clamps cleanly and compact-only detail mode clears
    /// automatically when resizing back to a wider layout.
    pub(crate) fn sync_viewport(&mut self, is_compact: bool, preview_max_scroll: u16) {
        self.compact_viewport = is_compact;
        if !is_compact {
            self.compact_detail_open = false;
        }
        self.preview_max_scroll = preview_max_scroll;
        self.preview_scroll = self.preview_scroll.min(preview_max_scroll);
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

    /// Returns true when any loaded session originated from headless CLI mode,
    /// allowing the UI to hide the origin filter chip for TUI-only users.
    #[must_use]
    pub(crate) fn has_headless_sessions(&self) -> bool {
        self.all_entries.iter().any(|entry| entry.metadata.headless)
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
        self.set_selected_id(next_selected);
        self.ensure_valid_selection();
        self.set_feedback(format!("Deleted {}", session_id.as_str()), false);
    }

    pub(super) fn set_selected_id(&mut self, next: Option<SessionId>) {
        if self.selected_id != next {
            self.selected_id = next;
            self.preview_scroll = 0;
            if self.selected_id.is_none() {
                self.compact_detail_open = false;
            }
        }
    }

    pub(super) fn ensure_valid_selection(&mut self) {
        let ids: Vec<SessionId> = self
            .visible_sessions()
            .into_iter()
            .map(|item| item.entry.metadata.session_id.clone())
            .collect();
        if ids.is_empty() {
            self.set_selected_id(None);
            return;
        }
        if let Some(selected) = &self.selected_id
            && ids.iter().any(|id| id == selected)
        {
            return;
        }
        self.set_selected_id(Some(ids[0].clone()));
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

    pub(super) fn preview_command_if_needed(&mut self) -> SessionPickerCommand {
        self.take_pending_preview_request()
            .map(SessionPickerCommand::LoadPreview)
            .unwrap_or(SessionPickerCommand::None)
    }
}
