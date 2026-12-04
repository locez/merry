//! Pure synchronous state machine for the Session Picker workbench.

use super::{
    model::{
        PickerFeedback, PreviewState, SessionOriginFilter, SessionPickerCommand as Cmd,
        SessionPickerEntry, SessionPickerNotice, SessionPickerPointer as Ptr, SessionPickerScope,
        session_display_title,
    },
    time::{TimeBucket, time_bucket},
};
use crate::tui::{
    fuzzy,
    input::{TextInput, TextInputViewport},
};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use merry::{SessionPreview, events::SessionId};
use merry_app::session_list::TuiSessionMetadata;
use std::{
    collections::{BTreeSet, HashMap},
    path::PathBuf,
    time::{Duration, Instant},
};

const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(450);
const PREVIEW_SCROLL_STEP: u16 = 3;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VisibleSession<'a> {
    pub(crate) entry: &'a SessionPickerEntry,
    pub(crate) is_current: bool,
    pub(crate) title_positions: Vec<usize>,
    pub(crate) matched_in_messages: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ListDisplayRow<'a> {
    BucketHeader(TimeBucket),
    Session(VisibleSession<'a>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionPickerOverlay {
    pub(super) workspace_root: PathBuf,
    current_session_id: Option<SessionId>,
    pub(super) standalone: bool,
    allow_cross_workspace_resume: bool,
    all_entries: Vec<SessionPickerEntry>,
    search: TextInput,
    pub(super) scope: SessionPickerScope,
    pub(super) origin: SessionOriginFilter,
    fts_query: Option<String>,
    fts_matches: BTreeSet<String>,
    pub(super) selected_id: Option<SessionId>,
    previews: HashMap<SessionId, PreviewState>,
    pub(super) preview_scroll: u16,
    preview_max_scroll: u16,
    compact_viewport: bool,
    pub(super) compact_detail_open: bool,
    pub(super) mode: PickerMode,
    pub(super) feedback: Option<PickerFeedback>,
    last_click: Option<(SessionId, Instant)>,
}

impl SessionPickerOverlay {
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

    pub(crate) fn with_allow_cross_workspace_resume(mut self, allow: bool) -> Self {
        self.allow_cross_workspace_resume = allow;
        self
    }

    pub(crate) fn with_notice(mut self, notice: Option<SessionPickerNotice>) -> Self {
        if let Some(n) = notice {
            self.mode = PickerMode::Notice(n);
        }
        self
    }

    pub(crate) fn with_feedback(mut self, feedback: Option<(String, bool)>) -> Self {
        if let Some((msg, err)) = feedback {
            self.set_feedback(msg, err);
        }
        self
    }

    pub(crate) fn set_feedback(&mut self, msg: impl Into<String>, is_error: bool) {
        self.feedback = Some(PickerFeedback {
            message: msg.into(),
            is_error,
        });
    }

    pub(crate) fn sync_viewport(&mut self, is_compact: bool, preview_max_scroll: u16) {
        self.compact_viewport = is_compact;
        if !is_compact {
            self.compact_detail_open = false;
        }
        self.preview_max_scroll = preview_max_scroll;
        self.preview_scroll = self.preview_scroll.min(preview_max_scroll);
    }

    pub(super) fn query(&self) -> &str {
        self.search.text()
    }
    pub(super) fn query_viewport(&self, w: usize) -> TextInputViewport {
        self.search.viewport(w)
    }
    pub(super) fn is_current(&self, id: &SessionId) -> bool {
        self.current_session_id.as_ref() == Some(id)
    }
    pub(super) fn has_headless_sessions(&self) -> bool {
        self.all_entries.iter().any(|e| e.metadata.headless)
    }
    pub(super) fn scoped_total_count(&self) -> usize {
        self.all_entries
            .iter()
            .filter(|e| self.matches_filters(e))
            .count()
    }
    pub(super) fn has_other_workspace_sessions(&self) -> bool {
        self.all_entries
            .iter()
            .any(|e| e.metadata.workspace_root != self.workspace_root)
    }
    pub(super) fn preview_for(&self, id: &SessionId) -> Option<&PreviewState> {
        self.previews.get(id)
    }

    pub(crate) fn visible_sessions(&self) -> Vec<VisibleSession<'_>> {
        let q = self.search.text().trim();
        let fts_ok = self.fts_query.as_deref() == Some(q);
        let filtered = self.all_entries.iter().filter(|e| self.matches_filters(e));
        if q.is_empty() {
            return filtered
                .map(|entry| VisibleSession {
                    is_current: self.is_current(&entry.metadata.session_id),
                    entry,
                    title_positions: Vec::new(),
                    matched_in_messages: false,
                })
                .collect();
        }
        let mut ranked: Vec<_> = filtered
            .enumerate()
            .filter_map(|(idx, entry)| {
                let m = &entry.metadata;
                let (tier, score, pos, in_msg) =
                    if let Some(hit) = fuzzy::fuzzy_match(session_display_title(m), q) {
                        (0_u8, hit.score, hit.positions, false)
                    } else if let Some(hit) = [
                        fuzzy::fuzzy_match(m.session_id.as_str(), q),
                        m.model.as_deref().and_then(|v| fuzzy::fuzzy_match(v, q)),
                        m.workspace_root
                            .file_name()
                            .and_then(|n| n.to_str())
                            .and_then(|v| fuzzy::fuzzy_match(v, q)),
                    ]
                    .into_iter()
                    .flatten()
                    .max_by_key(|h| h.score)
                    {
                        (1_u8, hit.score, Vec::new(), false)
                    } else if fts_ok && self.fts_matches.contains(m.session_id.as_str()) {
                        (2_u8, 0, Vec::new(), true)
                    } else {
                        return None;
                    };
                let item = VisibleSession {
                    is_current: self.is_current(&m.session_id),
                    entry,
                    title_positions: pos,
                    matched_in_messages: in_msg,
                };
                Some((tier, score, idx, item))
            })
            .collect();
        ranked.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        ranked.into_iter().map(|(_, _, _, item)| item).collect()
    }

    pub(super) fn display_rows(&self, now_ms: u128) -> Vec<ListDisplayRow<'_>> {
        let visible = self.visible_sessions();
        let mut rows = Vec::with_capacity(visible.len() + 3);
        let mut last = None;
        for item in visible {
            let b = time_bucket(item.entry.metadata.last_active_at_unix_ms, now_ms);
            if last != Some(b) {
                rows.push(ListDisplayRow::BucketHeader(b));
                last = Some(b);
            }
            rows.push(ListDisplayRow::Session(item));
        }
        rows
    }

    pub(super) fn selected_entry(&self) -> Option<&SessionPickerEntry> {
        let sel = self.selected_id.as_ref()?;
        self.visible_sessions()
            .into_iter()
            .find(|i| &i.entry.metadata.session_id == sel)
            .map(|i| i.entry)
    }

    pub(crate) fn take_pending_preview_request(&mut self) -> Option<SessionId> {
        let id = self.selected_entry()?.metadata.session_id.clone();
        if self.previews.contains_key(&id) {
            return None;
        }
        self.previews.insert(id.clone(), PreviewState::Loading);
        Some(id)
    }

    pub(crate) fn apply_preview_result(
        &mut self,
        id: SessionId,
        res: Result<SessionPreview, String>,
    ) {
        self.previews.insert(
            id,
            res.map_or_else(PreviewState::Unavailable, PreviewState::Loaded),
        );
    }

    pub(crate) fn apply_fts_results(&mut self, query: String, ids: Vec<SessionId>) {
        if self.search.text().trim() != query {
            return;
        }
        self.fts_query = Some(query);
        self.fts_matches = ids.into_iter().map(|id| id.as_str().to_owned()).collect();
        self.ensure_valid_selection();
    }

    pub(crate) fn apply_renamed_metadata(&mut self, updated: TuiSessionMetadata) {
        if let Some(e) = self
            .all_entries
            .iter_mut()
            .find(|e| e.metadata.session_id == updated.session_id)
        {
            e.metadata = updated.clone();
        }
        self.set_feedback(
            format!("Renamed to \"{}\"", session_display_title(&updated)),
            false,
        );
        self.ensure_valid_selection();
    }

    pub(crate) fn apply_deleted_session(&mut self, id: &SessionId) {
        let ids = self.visible_ids();
        let next = ids.iter().position(|x| x == id).and_then(|p| {
            ids.get(p + 1)
                .or_else(|| p.checked_sub(1).and_then(|k| ids.get(k)))
                .cloned()
        });
        self.all_entries.retain(|e| &e.metadata.session_id != id);
        self.previews.remove(id);
        self.fts_matches.remove(id.as_str());
        self.set_selected_id(next);
        self.ensure_valid_selection();
        self.set_feedback(format!("Deleted {}", id.as_str()), false);
    }

    pub(crate) fn handle_paste(&mut self, text: &str) -> Cmd {
        let single = crate::text::single_line_paste_collapsed(text);
        if single.is_empty() {
            return Cmd::None;
        }
        match &mut self.mode {
            PickerMode::Browse => {
                self.feedback = None;
                self.compact_detail_open = false;
                self.search.insert_str(&single);
                self.on_search_changed()
            }
            PickerMode::Rename { input, .. } => {
                input.insert_str(&single);
                Cmd::None
            }
            _ => Cmd::None,
        }
    }

    pub(crate) fn scroll_down(&mut self) -> Cmd {
        self.scroll_list_or_detail(1)
    }

    pub(crate) fn scroll_up(&mut self) -> Cmd {
        self.scroll_list_or_detail(-1)
    }

    fn scroll_list_or_detail(&mut self, step: isize) -> Cmd {
        if !matches!(self.mode, PickerMode::Browse) {
            return Cmd::None;
        }
        if self.compact_detail_open {
            if step > 0 {
                self.scroll_preview_down(PREVIEW_SCROLL_STEP);
            } else {
                self.scroll_preview_up(PREVIEW_SCROLL_STEP);
            }
            return Cmd::None;
        }
        self.move_sel(step)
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

    pub(crate) fn handle_pointer(&mut self, pointer: Ptr, now: Instant) -> Cmd {
        match pointer {
            Ptr::Close => match self.mode {
                PickerMode::Browse => Cmd::Close,
                _ => self.browse(),
            },
            Ptr::DismissBackdrop => match self.mode {
                PickerMode::Browse if !self.standalone => Cmd::Close,
                PickerMode::Browse => Cmd::None,
                _ => self.browse(),
            },
            Ptr::ClearSearch => self.clear_search(),
            Ptr::ToggleScope => {
                self.scope = self.scope.toggle();
                self.refresh_filter()
            }
            Ptr::CycleOrigin => {
                self.origin = self.origin.next();
                self.refresh_filter()
            }
            Ptr::OpenDetail if self.selected_entry().is_some() => {
                self.compact_viewport = true;
                self.compact_detail_open = true;
                self.preview_scroll = 0;
                self.feedback = None;
                self.preview_cmd()
            }
            Ptr::OpenDetail => Cmd::None,
            Ptr::CloseDetail => {
                self.compact_detail_open = false;
                self.preview_scroll = 0;
                Cmd::None
            }
            Ptr::SelectRow(id) => {
                let dbl = self.last_click.as_ref().is_some_and(|(p, at)| {
                    p == &id && now.duration_since(*at) <= DOUBLE_CLICK_WINDOW
                });
                self.set_selected_id(Some(id.clone()));
                self.feedback = None;
                if dbl {
                    self.last_click = None;
                    return self.accept_selected();
                }
                self.last_click = Some((id, now));
                self.preview_cmd()
            }
            Ptr::FooterResume => self.accept_selected(),
            Ptr::FooterNew => Cmd::NewSession,
            Ptr::FooterRename => {
                self.begin_rename();
                Cmd::None
            }
            Ptr::FooterDelete => {
                self.begin_delete();
                Cmd::None
            }
            Ptr::FooterCopyId => self.copy_selected_id(),
            Ptr::RenameSave => self.commit_rename(false),
            Ptr::RenameReset => self.commit_rename(true),
            Ptr::RenameCancel
            | Ptr::ConfirmDeleteCancel
            | Ptr::ConfirmSwitchCancel
            | Ptr::NoticeBack => self.browse(),
            Ptr::ConfirmDeleteAccept | Ptr::ConfirmSwitchAccept => self.confirm_action(),
            Ptr::NoticeNew => {
                self.mode = PickerMode::Browse;
                Cmd::NewSession
            }
            Ptr::NoticeQuit => {
                self.mode = PickerMode::Browse;
                Cmd::Close
            }
        }
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> Cmd {
        if key.kind == KeyEventKind::Release {
            return Cmd::None;
        }
        match self.mode {
            PickerMode::Notice(_) => self.handle_notice_key(key),
            PickerMode::ConfirmDelete { .. } | PickerMode::ConfirmSwitchWorkspace { .. } => {
                self.handle_confirm_key(key)
            }
            PickerMode::Rename { .. } => self.handle_rename_key(key),
            PickerMode::Browse => self.handle_browse_key(key),
        }
    }

    fn handle_confirm_key(&mut self, key: KeyEvent) -> Cmd {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc | KeyCode::Char('n' | 'N') => self.browse(),
            KeyCode::Char('c' | 'C') if ctrl => self.browse(),
            KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => {
                if let PickerMode::ConfirmDelete {
                    confirm_focused: f, ..
                }
                | PickerMode::ConfirmSwitchWorkspace {
                    confirm_focused: f, ..
                } = &mut self.mode
                {
                    *f = !*f;
                }
                Cmd::None
            }
            KeyCode::Char('y' | 'Y') => self.confirm_action(),
            KeyCode::Enter => {
                let ok = matches!(
                    self.mode,
                    PickerMode::ConfirmDelete {
                        confirm_focused: true,
                        ..
                    } | PickerMode::ConfirmSwitchWorkspace {
                        confirm_focused: true,
                        ..
                    }
                );
                if ok {
                    self.confirm_action()
                } else {
                    self.browse()
                }
            }
            _ => Cmd::None,
        }
    }

    fn handle_notice_key(&mut self, key: KeyEvent) -> Cmd {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('n' | 'N') => {
                self.mode = PickerMode::Browse;
                Cmd::NewSession
            }
            KeyCode::Char('q' | 'Q') if self.standalone => {
                self.mode = PickerMode::Browse;
                Cmd::Close
            }
            KeyCode::Char('c' | 'C') if ctrl => {
                self.mode = PickerMode::Browse;
                Cmd::Close
            }
            KeyCode::Enter | KeyCode::Esc | KeyCode::Char(' ') => self.browse(),
            _ => Cmd::None,
        }
    }

    fn handle_rename_key(&mut self, key: KeyEvent) -> Cmd {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.browse(),
            KeyCode::Char('c' | 'C') if ctrl => self.browse(),
            KeyCode::Enter => self.commit_rename(false),
            _ => {
                if let PickerMode::Rename { input, .. } = &mut self.mode {
                    input.handle_key(key);
                }
                Cmd::None
            }
        }
    }

    fn handle_browse_key(&mut self, key: KeyEvent) -> Cmd {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let sup = key.modifiers.contains(KeyModifiers::SUPER);
        if self.compact_detail_open && self.compact_viewport && !ctrl && !alt && !sup {
            match key.code {
                KeyCode::Esc | KeyCode::Left | KeyCode::Backspace => {
                    self.compact_detail_open = false;
                    self.preview_scroll = 0;
                    return Cmd::None;
                }
                KeyCode::Down => {
                    self.scroll_preview_down(1);
                    return Cmd::None;
                }
                KeyCode::Up => {
                    self.scroll_preview_up(1);
                    return Cmd::None;
                }
                KeyCode::PageDown => {
                    self.scroll_preview_down(6);
                    return Cmd::None;
                }
                KeyCode::PageUp => {
                    self.scroll_preview_up(6);
                    return Cmd::None;
                }
                _ => {}
            }
        }
        match (key.code, ctrl, alt, sup) {
            (KeyCode::Esc, _, _, _) if !self.search.text().is_empty() => self.clear_search(),
            (KeyCode::Esc, _, _, _) | (KeyCode::Char('c' | 'C'), true, false, false) => Cmd::Close,
            (KeyCode::Enter, _, _, _) => self.accept_selected(),
            (KeyCode::Char('n' | 'N'), false, true, false) => Cmd::NewSession,
            (KeyCode::Char('p' | 'P'), false, true, false) if self.compact_viewport => {
                if self.compact_detail_open {
                    self.compact_detail_open = false;
                    self.preview_scroll = 0;
                    Cmd::None
                } else if self.selected_entry().is_some() {
                    self.compact_detail_open = true;
                    self.preview_scroll = 0;
                    self.preview_cmd()
                } else {
                    Cmd::None
                }
            }
            (KeyCode::Char('p' | 'P'), false, true, false) => Cmd::None,
            (KeyCode::Down, false, true, false) => {
                self.scroll_preview_down(PREVIEW_SCROLL_STEP);
                Cmd::None
            }
            (KeyCode::Up, false, true, false) => {
                self.scroll_preview_up(PREVIEW_SCROLL_STEP);
                Cmd::None
            }
            (KeyCode::Tab, _, _, _) => {
                self.scope = self.scope.toggle();
                self.refresh_filter()
            }
            (KeyCode::BackTab, _, _, _) | (KeyCode::Char('o' | 'O'), false, true, false) => {
                self.origin = self.origin.next();
                self.refresh_filter()
            }
            (KeyCode::F(2), _, _, _) | (KeyCode::Char('r' | 'R'), true, false, false) => {
                self.begin_rename();
                Cmd::None
            }
            (KeyCode::Delete, false, false, false)
                if self.search.cursor_byte_index() == self.search.text().len() =>
            {
                self.begin_delete();
                Cmd::None
            }
            (KeyCode::Char('d' | 'D'), true, false, false) => {
                self.begin_delete();
                Cmd::None
            }
            (KeyCode::Char('y' | 'Y'), true, false, false) => self.copy_selected_id(),
            (KeyCode::Down, _, _, _) | (KeyCode::Char('n' | 'N'), true, false, false) => {
                self.move_sel(1)
            }
            (KeyCode::Up, _, _, _) | (KeyCode::Char('p' | 'P'), true, false, false) => {
                self.move_sel(-1)
            }
            (KeyCode::PageDown, _, _, _) => self.move_sel(6),
            (KeyCode::PageUp, _, _, _) => self.move_sel(-6),
            (KeyCode::Home, true, _, _) => self.select_edge(true),
            (KeyCode::End, true, _, _) => self.select_edge(false),
            _ => {
                let before = self.search.text().to_owned();
                self.search.handle_key(key);
                if self.search.text() != before {
                    self.feedback = None;
                    self.compact_detail_open = false;
                    self.on_search_changed()
                } else {
                    Cmd::None
                }
            }
        }
    }

    fn browse(&mut self) -> Cmd {
        self.mode = PickerMode::Browse;
        Cmd::None
    }

    fn refresh_filter(&mut self) -> Cmd {
        self.feedback = None;
        self.ensure_valid_selection();
        self.preview_cmd()
    }

    fn clear_search(&mut self) -> Cmd {
        self.search.clear();
        self.fts_query = None;
        self.fts_matches.clear();
        self.refresh_filter()
    }

    fn on_search_changed(&mut self) -> Cmd {
        let query = self.search.text().trim().to_owned();
        if query.is_empty() {
            self.fts_query = None;
            self.fts_matches.clear();
            self.ensure_valid_selection();
            return self.preview_cmd();
        }
        self.ensure_valid_selection();
        Cmd::SearchFts { query }
    }

    fn accept_selected(&mut self) -> Cmd {
        let Some(metadata) = self.selected_entry().map(|e| e.metadata.clone()) else {
            return if self.search.text().trim().is_empty() && self.scoped_total_count() == 0 {
                Cmd::NewSession
            } else {
                Cmd::None
            };
        };
        if self.is_current(&metadata.session_id) {
            return Cmd::Close;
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
                let msg = format!(
                    "Belongs to {}; run `merry resume {}` there",
                    metadata.workspace_root.display(),
                    metadata.session_id.as_str()
                );
                self.set_feedback(msg, true);
            }
            return Cmd::None;
        }
        Cmd::Resume(metadata)
    }

    fn begin_rename(&mut self) {
        let Some(entry) = self.selected_entry() else {
            return self.set_feedback("No session selected to rename", true);
        };
        let session_id = entry.metadata.session_id.clone();
        let mut input = TextInput::default();
        if let Some(t) = entry
            .metadata
            .topic
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            input.insert_str(t);
        }
        self.feedback = None;
        self.mode = PickerMode::Rename { session_id, input };
    }

    fn commit_rename(&mut self, reset_auto: bool) -> Cmd {
        let PickerMode::Rename { session_id, input } =
            std::mem::replace(&mut self.mode, PickerMode::Browse)
        else {
            return Cmd::None;
        };
        let topic = (!reset_auto)
            .then(|| input.text().trim())
            .filter(|t| !t.is_empty())
            .map(str::to_owned);
        Cmd::Rename { session_id, topic }
    }

    fn begin_delete(&mut self) {
        let Some(entry) = self.selected_entry() else {
            return self.set_feedback("No session selected to delete", true);
        };
        if self.is_current(&entry.metadata.session_id) {
            return self.set_feedback("Cannot delete the active session", true);
        }
        if entry.in_use {
            return self.set_feedback(
                "Cannot delete: session is open in another Merry window",
                true,
            );
        }
        let mut parts: Vec<&str> = entry
            .metadata
            .model
            .as_deref()
            .filter(|m| !m.is_empty())
            .into_iter()
            .collect();
        if entry.metadata.headless {
            parts.push("CLI");
        }
        let meta_summary = if parts.is_empty() {
            "Saved session".into()
        } else {
            parts.join(" · ")
        };
        let session_id = entry.metadata.session_id.clone();
        let title = session_display_title(&entry.metadata).to_owned();
        self.feedback = None;
        self.mode = PickerMode::ConfirmDelete {
            session_id,
            title,
            meta_summary,
            confirm_focused: false,
        };
    }

    fn confirm_action(&mut self) -> Cmd {
        match std::mem::replace(&mut self.mode, PickerMode::Browse) {
            PickerMode::ConfirmDelete { session_id, .. } => Cmd::Delete(session_id),
            PickerMode::ConfirmSwitchWorkspace { metadata, .. } => Cmd::Resume(metadata),
            _ => Cmd::None,
        }
    }

    fn copy_selected_id(&mut self) -> Cmd {
        match self.selected_entry() {
            Some(e) => Cmd::CopyId(e.metadata.session_id.clone()),
            None => {
                self.set_feedback("No session selected", true);
                Cmd::None
            }
        }
    }

    fn move_sel(&mut self, delta: isize) -> Cmd {
        let ids = self.visible_ids();
        if ids.is_empty() {
            self.set_selected_id(None);
            return Cmd::None;
        }
        let cur = self
            .selected_id
            .as_ref()
            .and_then(|s| ids.iter().position(|id| id == s))
            .unwrap_or(0);
        let next = if delta >= 0 {
            cur.saturating_add(delta as usize).min(ids.len() - 1)
        } else {
            cur.saturating_sub(delta.unsigned_abs())
        };
        self.set_selected_id(Some(ids[next].clone()));
        self.preview_cmd()
    }

    fn select_edge(&mut self, first: bool) -> Cmd {
        let visible = self.visible_sessions();
        let next = if first {
            visible.first()
        } else {
            visible.last()
        }
        .map(|i| i.entry.metadata.session_id.clone());
        self.set_selected_id(next);
        self.preview_cmd()
    }

    fn visible_ids(&self) -> Vec<SessionId> {
        self.visible_sessions()
            .into_iter()
            .map(|i| i.entry.metadata.session_id.clone())
            .collect()
    }

    fn set_selected_id(&mut self, next: Option<SessionId>) {
        if self.selected_id != next {
            self.selected_id = next;
            self.preview_scroll = 0;
            if self.selected_id.is_none() {
                self.compact_detail_open = false;
            }
        }
    }

    fn ensure_valid_selection(&mut self) {
        let ids = self.visible_ids();
        if ids.is_empty() {
            self.set_selected_id(None);
        } else if !self.selected_id.as_ref().is_some_and(|s| ids.contains(s)) {
            self.set_selected_id(Some(ids[0].clone()));
        }
    }

    fn matches_filters(&self, e: &SessionPickerEntry) -> bool {
        let scope_ok = self.scope == SessionPickerScope::AllWorkspaces
            || e.metadata.workspace_root == self.workspace_root;
        scope_ok && self.origin.matches(e.metadata.headless)
    }

    fn preview_cmd(&mut self) -> Cmd {
        self.take_pending_preview_request()
            .map_or(Cmd::None, Cmd::LoadPreview)
    }
}
