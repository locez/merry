//! Pending-send dock focus, scrolling, staged `!` outputs, and main-composer edit helpers.

use super::{QueuePreviewState, TuiState};
use crate::tui::{
    input::TextInput,
    user_shell::{LocalShellCapture, UserShellContextState, UserShellId},
};
use merry::events::QueuedInputsView;
use std::sync::Arc;

pub(crate) const MAX_PENDING_VISIBLE_ITEMS: usize = 4;

/// Identifies the currently focused row in the unified pending-send dock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingDockItemId {
    UserShell(UserShellId),
    PendingMessage(u64),
}

/// Active main-composer edit session for a queued pending message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingEditSession {
    pub(crate) id: u64,
    pub(crate) ordinal: usize,
    pub(crate) paused_before_edit: bool,
    pub(crate) shell_mode_before_edit: bool,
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

    pub(crate) fn staged_user_shells(&self) -> &[Arc<LocalShellCapture>] {
        &self.staged_user_shells
    }

    pub(crate) fn stage_user_shell(&mut self, capture: Arc<LocalShellCapture>) {
        if let Some(slot) = self
            .staged_user_shells
            .iter_mut()
            .find(|c| c.id == capture.id)
        {
            *slot = capture;
        } else {
            self.staged_user_shells.push(capture);
        }
        self.clamp_pending_dock_focus();
    }

    /// Removes a staged `!` output from the dock and flips its timeline card back to `Local`.
    pub(crate) fn unstage_user_shell(&mut self, id: UserShellId) -> bool {
        let before = self.staged_user_shells.len();
        self.staged_user_shells.retain(|c| c.id != id);
        let _ = self.set_user_shell_card_state(id, UserShellContextState::Local);
        self.clamp_pending_dock_focus();
        self.staged_user_shells.len() != before
    }

    /// Clears every staged `!` output from the dock and flips their timeline cards to `Local`.
    pub(crate) fn clear_staged_user_shells(&mut self) {
        for capture in std::mem::take(&mut self.staged_user_shells) {
            let _ = self.set_user_shell_card_state(capture.id, UserShellContextState::Local);
        }
        self.clamp_pending_dock_focus();
    }

    pub(super) fn mark_user_shells_sent(&mut self, ids: &[UserShellId]) {
        for &id in ids {
            let _ = self.set_user_shell_card_state(id, UserShellContextState::Sent);
        }
        self.clamp_pending_dock_focus();
    }

    pub(crate) fn pending_dock_len(&self) -> usize {
        self.staged_user_shells.len() + self.queue_preview.items.len()
    }

    pub(crate) fn pending_dock_focus(&self) -> PendingDockFocus {
        self.pending_dock_focus
    }

    pub(crate) fn is_pending_dock_focused(&self) -> bool {
        self.pending_dock_focus.focused && self.pending_dock_len() > 0
    }

    pub(crate) fn toggle_pending_dock_focus(&mut self) {
        if self.is_pending_dock_focused() {
            self.unfocus_pending_dock();
        } else if self.pending_dock_len() > 0 && !self.is_editing_pending() {
            self.completion_menu = None;
            self.pending_empty_input_quit = false;
            self.pending_dock_focus.focused = true;
            self.clamp_pending_dock_focus();
        }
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

    pub(crate) fn selected_pending_dock_item(&self) -> Option<PendingDockItemId> {
        let idx = self.pending_dock_focus.selected;
        if let Some(shell) = self.staged_user_shells.get(idx) {
            return Some(PendingDockItemId::UserShell(shell.id));
        }
        self.queue_preview
            .items
            .get(idx.checked_sub(self.staged_user_shells.len())?)
            .map(|item| PendingDockItemId::PendingMessage(item.id))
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
                .position(|i| i.id == edit.id)
            {
                edit.ordinal = index + 1;
                self.queue_preview.paused = true;
            } else {
                let ordinal = edit.ordinal;
                self.pending_edit = None;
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
        self.pending_edit.as_ref().map(|e| e.id)
    }

    pub(crate) fn pending_edit_title(&self) -> Option<String> {
        self.pending_edit
            .as_ref()
            .map(|e| format!(" Edit pending #{} · Enter saves · Esc cancels ", e.ordinal))
    }

    /// Loads pending item `id` into the main composer while stashing the current draft.
    /// Returns `Some(true)` if the runtime queue was not yet paused and should be paused.
    pub(crate) fn begin_pending_edit(&mut self, id: u64) -> Option<bool> {
        if self.pending_edit.is_some() {
            return None;
        }
        let idx = self.queue_preview.items.iter().position(|i| i.id == id)?;
        let paused_before = self.queue_preview.paused;
        let stashed = std::mem::take(&mut self.input);
        self.load_pending_edit_item(id, idx, paused_before, self.shell_mode, stashed);
        Some(!paused_before)
    }

    /// Cancels the active pending-queue edit, restoring the stashed draft and returning `paused_before_edit`.
    pub(crate) fn cancel_pending_edit(&mut self) -> Option<bool> {
        let edit = self.pending_edit.take()?;
        let paused = edit.paused_before_edit;
        self.restore_after_pending_edit(edit);
        Some(paused)
    }

    /// Commits the active pending edit and optionally switches editing to `switch_to`.
    pub(crate) fn finish_pending_edit(
        &mut self,
        switch_to: Option<u64>,
    ) -> Option<PendingEditCommit> {
        let edit = self.pending_edit.take()?;
        let text = self.input.note_text();
        let removed = if text.is_empty() {
            self.queue_preview.items.retain(|i| i.id != edit.id);
            true
        } else {
            if let Some(item) = self
                .queue_preview
                .items
                .iter_mut()
                .find(|i| i.id == edit.id)
            {
                item.text = text.clone();
            }
            false
        };
        let (id, resume) = if let Some(next_id) = switch_to
            && let Some(next_idx) = self
                .queue_preview
                .items
                .iter()
                .position(|i| i.id == next_id)
        {
            self.load_pending_edit_item(
                next_id,
                next_idx,
                edit.paused_before_edit,
                edit.shell_mode_before_edit,
                edit.stashed_draft,
            );
            (edit.id, false)
        } else {
            let (id, resume) = (edit.id, !edit.paused_before_edit);
            self.restore_after_pending_edit(edit);
            (id, resume)
        };
        Some(if removed {
            PendingEditCommit::Remove { id, resume }
        } else {
            PendingEditCommit::Update { id, text, resume }
        })
    }

    fn load_pending_edit_item(
        &mut self,
        id: u64,
        index: usize,
        paused_before_edit: bool,
        shell_mode_before_edit: bool,
        stashed_draft: TextInput,
    ) {
        let text = self.queue_preview.items[index].text.clone();
        self.history_search = None;
        self.completion_menu = None;
        self.shell_mode = false;
        self.pending_empty_input_quit = false;
        self.input = TextInput::default();
        self.input.replace_text(text);
        self.pending_edit = Some(PendingEditSession {
            id,
            ordinal: index + 1,
            paused_before_edit,
            shell_mode_before_edit,
            stashed_draft,
        });
        self.queue_preview.paused = true;
        self.pending_dock_focus.focused = false;
        self.pending_dock_focus.selected = self.staged_user_shells.len() + index;
        self.clamp_pending_dock_focus();
    }

    fn restore_after_pending_edit(&mut self, edit: PendingEditSession) {
        self.input = edit.stashed_draft;
        self.shell_mode = edit.shell_mode_before_edit;
        self.pending_empty_input_quit = false;
        self.refresh_completion_menu(false);
        self.queue_preview.paused = !self.queue_preview.items.is_empty() && edit.paused_before_edit;
        self.pending_dock_focus = PendingDockFocus::default();
    }

    fn clamp_pending_dock_focus(&mut self) {
        let total = self.pending_dock_len();
        if total == 0 {
            self.pending_dock_focus = PendingDockFocus::default();
            return;
        }
        let f = &mut self.pending_dock_focus;
        f.selected = f.selected.min(total - 1);
        f.scroll_offset = f
            .scroll_offset
            .min(total.saturating_sub(MAX_PENDING_VISIBLE_ITEMS));
        if f.selected < f.scroll_offset {
            f.scroll_offset = f.selected;
        } else if f.selected >= f.scroll_offset + MAX_PENDING_VISIBLE_ITEMS {
            f.scroll_offset = f.selected + 1 - MAX_PENDING_VISIBLE_ITEMS;
        }
    }
}
