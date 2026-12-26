//! Pending-send dock focus, scrolling, and main-composer edit session helpers for [`TuiState`].

use super::{QueuePreviewState, TuiState};
use crate::tui::input::TextInput;
use merry::events::QueuedInputsView;

pub(crate) const MAX_PENDING_VISIBLE_ITEMS: usize = 4;

/// Active main-composer edit session for a queued pending message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingEditSession {
    pub(crate) id: u64,
    pub(crate) ordinal: usize,
    pub(crate) paused_before_edit: bool,
    /// Main composer draft stashed before loading the pending message.
    pub(crate) stashed_draft: TextInput,
}

/// Keyboard focus and scroll state for the pending-send dock above the composer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PendingDockFocus {
    pub(crate) focused: bool,
    pub(crate) selected: usize,
    pub(crate) scroll_offset: usize,
}

/// Outcome of committing an active pending-queue edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PendingEditCommit {
    Update { id: u64, text: String, resume: bool },
    Remove { id: u64, resume: bool },
}

impl TuiState {
    pub(crate) fn queue_preview(&self) -> &QueuePreviewState {
        &self.queue_preview
    }

    pub(crate) fn has_queue_preview_items(&self) -> bool {
        !self.queue_preview.is_empty()
    }

    pub(crate) fn pending_dock_len(&self) -> usize {
        self.queue_preview.items.len()
    }

    pub(crate) fn pending_dock_focus(&self) -> PendingDockFocus {
        self.pending_dock_focus
    }

    pub(crate) fn is_pending_dock_focused(&self) -> bool {
        self.pending_dock_focus.focused && self.pending_dock_len() > 0
    }

    /// Whether the pending dock must keep at least 2 rows even in cramped viewports.
    pub(crate) fn is_pending_dock_protected(&self) -> bool {
        self.pending_dock_len() > 0 && (self.is_pending_dock_focused() || self.is_editing_pending())
    }

    pub(crate) fn toggle_pending_dock_focus(&mut self) {
        if self.is_pending_dock_focused() {
            self.unfocus_pending_dock();
            return;
        }
        if self.pending_dock_len() == 0 || self.is_editing_pending() {
            return;
        }
        self.completion_menu = None;
        self.pending_empty_input_quit = false;
        self.pending_dock_focus.focused = true;
        self.clamp_pending_dock_focus();
    }

    pub(crate) fn unfocus_pending_dock(&mut self) {
        if self.pending_dock_focus.focused {
            self.pending_dock_focus = PendingDockFocus::default();
        }
    }

    pub(crate) fn move_pending_dock_selection(&mut self, delta: isize) {
        let total = self.pending_dock_len();
        if total == 0 {
            self.pending_dock_focus = PendingDockFocus::default();
            return;
        }
        self.pending_dock_focus.selected = self
            .pending_dock_focus
            .selected
            .saturating_add_signed(delta)
            .min(total - 1);
        self.clamp_pending_dock_focus();
    }

    pub(crate) fn selected_pending_item_id(&self) -> Option<u64> {
        self.queue_preview
            .items
            .get(self.pending_dock_focus.selected)
            .map(|item| item.id)
    }

    /// Optimistically removes the focused pending item, clamping selection and
    /// exiting dock focus if the dock becomes empty.
    pub(crate) fn remove_selected_pending_item(&mut self) -> Option<u64> {
        let id = self.selected_pending_item_id()?;
        self.remove_pending_item_preview(id);
        Some(id)
    }

    /// Optimistically removes a pending item by id and clamps dock focus.
    pub(crate) fn remove_pending_item_preview(&mut self, id: u64) {
        self.queue_preview.items.retain(|item| item.id != id);
        if self.queue_preview.items.is_empty() {
            self.queue_preview.paused = false;
        }
        self.clamp_pending_dock_focus();
    }

    pub(crate) fn update_queue_preview(&mut self, inputs: QueuedInputsView) {
        self.queue_preview = QueuePreviewState::from_inputs(inputs);
        if let Some(edit) = self.pending_edit.as_mut() {
            if let Some(index) = self
                .queue_preview
                .items
                .iter()
                .position(|item| item.id == edit.id)
            {
                edit.ordinal = index + 1;
                // Keep optimistic pause active until the edit finishes so an
                // in-flight `paused: false` snapshot cannot clobber it.
                self.queue_preview.paused = true;
            } else {
                let ordinal = edit.ordinal;
                self.pending_edit = None;
                // Leave the edited text in the main composer rather than discarding it
                // when the runtime accepted the item before pause landed.
                self.show_clipboard_feedback(
                    format!(
                        "Pending #{ordinal} was already sent; your edits remain in the input box."
                    ),
                    false,
                );
            }
        }
        self.clamp_pending_dock_focus();
    }

    pub(crate) fn is_editing_pending(&self) -> bool {
        self.pending_edit.is_some()
    }

    pub(crate) fn editing_pending_id(&self) -> Option<u64> {
        self.pending_edit.as_ref().map(|edit| edit.id)
    }

    pub(crate) fn pending_edit_title(&self) -> Option<String> {
        let edit = self.pending_edit.as_ref()?;
        Some(format!(
            " Edit pending #{} · Enter saves · Esc cancels ",
            edit.ordinal
        ))
    }

    /// Loads pending item `id` into the main composer while stashing the current draft.
    ///
    /// Returns `Some(true)` if the runtime queue was not yet paused and should be
    /// paused immediately, `Some(false)` if already paused, or `None` if `id` is
    /// missing or already being edited.
    pub(crate) fn begin_pending_edit(&mut self, id: u64) -> Option<bool> {
        if self.editing_pending_id() == Some(id) {
            return None;
        }
        let (index, text) = self.find_pending_item(id)?;
        let already_paused = self.pending_edit.is_some() || self.queue_preview.paused;
        let (paused_before_edit, stashed_draft) = match self.pending_edit.take() {
            Some(existing) => (existing.paused_before_edit, existing.stashed_draft),
            None => (self.queue_preview.paused, std::mem::take(&mut self.input)),
        };
        self.load_pending_edit_item(id, index, text, paused_before_edit, stashed_draft);
        Some(!already_paused)
    }

    /// Cancels the active pending-queue edit, restores the stashed main draft,
    /// and returns the `paused_before_edit` state to restore.
    pub(crate) fn cancel_pending_edit(&mut self) -> Option<bool> {
        let edit = self.pending_edit.take()?;
        self.restore_after_pending_edit(edit.stashed_draft, edit.paused_before_edit);
        Some(edit.paused_before_edit)
    }

    /// Commits the current pending edit and immediately switches main-composer
    /// editing to `next_id`, preserving `stashed_draft` and `paused_before_edit`.
    pub(crate) fn switch_pending_edit(&mut self, next_id: u64) -> Option<PendingEditCommit> {
        let edit = self.pending_edit.take()?;
        let text = self.input.note_text();
        let removed = self.apply_pending_edit_preview(edit.id, &text);
        if let Some((next_index, next_text)) = self.find_pending_item(next_id) {
            self.load_pending_edit_item(
                next_id,
                next_index,
                next_text,
                edit.paused_before_edit,
                edit.stashed_draft,
            );
            return Some(pending_commit(edit.id, text, removed, false));
        }
        self.restore_after_pending_edit(edit.stashed_draft, edit.paused_before_edit);
        Some(pending_commit(
            edit.id,
            text,
            removed,
            !edit.paused_before_edit,
        ))
    }

    /// Commits the active pending-queue edit, restores the stashed main draft,
    /// and returns the runtime update/remove action with `resume = !paused_before_edit`.
    pub(crate) fn commit_pending_edit(&mut self) -> Option<PendingEditCommit> {
        let edit = self.pending_edit.take()?;
        let text = self.input.note_text();
        let removed = self.apply_pending_edit_preview(edit.id, &text);
        self.restore_after_pending_edit(edit.stashed_draft, edit.paused_before_edit);
        Some(pending_commit(
            edit.id,
            text,
            removed,
            !edit.paused_before_edit,
        ))
    }

    fn find_pending_item(&self, id: u64) -> Option<(usize, String)> {
        self.queue_preview
            .items
            .iter()
            .enumerate()
            .find(|(_, item)| item.id == id)
            .map(|(index, item)| (index, item.text.clone()))
    }

    fn load_pending_edit_item(
        &mut self,
        id: u64,
        index: usize,
        text: String,
        paused_before_edit: bool,
        stashed_draft: TextInput,
    ) {
        self.history_search = None;
        self.completion_menu = None;
        self.pending_empty_input_quit = false;
        self.input = TextInput::default();
        self.input.replace_text(text);
        self.pending_edit = Some(PendingEditSession {
            id,
            ordinal: index + 1,
            paused_before_edit,
            stashed_draft,
        });
        self.queue_preview.paused = true;
        self.pending_dock_focus.focused = false;
        self.pending_dock_focus.selected = index;
        self.clamp_pending_dock_focus();
    }

    fn restore_after_pending_edit(&mut self, stashed_draft: TextInput, paused_before_edit: bool) {
        self.input = stashed_draft;
        self.pending_empty_input_quit = false;
        self.refresh_completion_menu();
        self.queue_preview.paused = !self.queue_preview.items.is_empty() && paused_before_edit;
        self.pending_dock_focus = PendingDockFocus::default();
    }

    fn apply_pending_edit_preview(&mut self, id: u64, text: &str) -> bool {
        if text.is_empty() {
            self.queue_preview.items.retain(|item| item.id != id);
            true
        } else {
            if let Some(item) = self
                .queue_preview
                .items
                .iter_mut()
                .find(|item| item.id == id)
            {
                item.text = text.to_owned();
            }
            false
        }
    }

    fn clamp_pending_dock_focus(&mut self) {
        let total = self.pending_dock_len();
        if total == 0 {
            self.pending_dock_focus = PendingDockFocus::default();
            return;
        }
        self.pending_dock_focus.selected = self.pending_dock_focus.selected.min(total - 1);
        let max_start = total.saturating_sub(MAX_PENDING_VISIBLE_ITEMS);
        self.pending_dock_focus.scroll_offset =
            self.pending_dock_focus.scroll_offset.min(max_start);
        if self.pending_dock_focus.selected < self.pending_dock_focus.scroll_offset {
            self.pending_dock_focus.scroll_offset = self.pending_dock_focus.selected;
        } else if self.pending_dock_focus.selected
            >= self.pending_dock_focus.scroll_offset + MAX_PENDING_VISIBLE_ITEMS
        {
            self.pending_dock_focus.scroll_offset =
                self.pending_dock_focus.selected + 1 - MAX_PENDING_VISIBLE_ITEMS;
        }
    }
}

fn pending_commit(id: u64, text: String, removed: bool, resume: bool) -> PendingEditCommit {
    if removed {
        PendingEditCommit::Remove { id, resume }
    } else {
        PendingEditCommit::Update { id, text, resume }
    }
}
