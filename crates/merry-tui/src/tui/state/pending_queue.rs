//! Pending-send dock focus, scrolling, and main-composer edit session helpers for [`TuiState`].

use super::{QueuePreviewState, TuiState};
use crate::tui::{
    input::TextInput,
    user_shell::{LocalShellCapture, UserShellContextState, UserShellId},
};
use merry::events::QueuedInputsView;

pub(crate) const MAX_PENDING_VISIBLE_ITEMS: usize = 4;

/// Completed user `!` shell output staged in the unified pending-send dock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StagedUserShell {
    pub(crate) id: UserShellId,
    pub(crate) command: String,
    pub(crate) status_label: String,
    pub(crate) line_count: usize,
    pub(crate) rendered_context: String,
}

impl StagedUserShell {
    pub(crate) fn from_capture(capture: &LocalShellCapture) -> Self {
        Self {
            id: capture.id,
            command: capture.command.clone(),
            status_label: capture.status_label(),
            line_count: capture.line_count(),
            rendered_context: capture.render_model_context(),
        }
    }
}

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

    pub(crate) fn staged_user_shells(&self) -> &[StagedUserShell] {
        &self.staged_user_shells
    }

    pub(crate) fn has_staged_user_shells(&self) -> bool {
        !self.staged_user_shells.is_empty()
    }

    pub(crate) fn stage_user_shell(&mut self, shell: StagedUserShell) {
        if let Some(existing) = self
            .staged_user_shells
            .iter_mut()
            .find(|item| item.id == shell.id)
        {
            *existing = shell;
        } else {
            self.staged_user_shells.push(shell);
        }
        self.clamp_pending_dock_focus();
    }

    /// Removes a staged `!` output from the dock and flips its timeline card back to `Local`.
    pub(crate) fn unstage_user_shell(&mut self, id: UserShellId) -> bool {
        let before = self.staged_user_shells.len();
        self.staged_user_shells.retain(|shell| shell.id != id);
        let removed = self.staged_user_shells.len() != before;
        let _ = self.set_user_shell_card_state(id, UserShellContextState::Local);
        self.clamp_pending_dock_focus();
        removed
    }

    /// Clears every staged `!` output from the dock and flips their timeline cards to `Local`.
    pub(crate) fn clear_staged_user_shells(&mut self) -> usize {
        let ids: Vec<UserShellId> = self
            .staged_user_shells
            .drain(..)
            .map(|shell| shell.id)
            .collect();
        let count = ids.len();
        for id in ids {
            let _ = self.set_user_shell_card_state(id, UserShellContextState::Local);
        }
        self.clamp_pending_dock_focus();
        count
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

    pub(crate) fn selected_pending_dock_item(&self) -> Option<PendingDockItemId> {
        let selected = self.pending_dock_focus.selected;
        if let Some(shell) = self.staged_user_shells.get(selected) {
            return Some(PendingDockItemId::UserShell(shell.id));
        }
        let msg_index = selected.checked_sub(self.staged_user_shells.len())?;
        self.queue_preview
            .items
            .get(msg_index)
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
        let (paused_before_edit, shell_mode_before_edit, stashed_draft) =
            match self.pending_edit.take() {
                Some(existing) => (
                    existing.paused_before_edit,
                    existing.shell_mode_before_edit,
                    existing.stashed_draft,
                ),
                None => (
                    self.queue_preview.paused,
                    self.shell_mode,
                    std::mem::take(&mut self.input),
                ),
            };
        self.load_pending_edit_item(
            id,
            index,
            text,
            paused_before_edit,
            shell_mode_before_edit,
            stashed_draft,
        );
        Some(!already_paused)
    }

    /// Cancels the active pending-queue edit, restores the stashed main draft,
    /// and returns the `paused_before_edit` state to restore.
    pub(crate) fn cancel_pending_edit(&mut self) -> Option<bool> {
        let edit = self.pending_edit.take()?;
        self.restore_after_pending_edit(
            edit.stashed_draft,
            edit.paused_before_edit,
            edit.shell_mode_before_edit,
        );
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
                edit.shell_mode_before_edit,
                edit.stashed_draft,
            );
            return Some(pending_commit(edit.id, text, removed, false));
        }
        self.restore_after_pending_edit(
            edit.stashed_draft,
            edit.paused_before_edit,
            edit.shell_mode_before_edit,
        );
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
        self.restore_after_pending_edit(
            edit.stashed_draft,
            edit.paused_before_edit,
            edit.shell_mode_before_edit,
        );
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
        shell_mode_before_edit: bool,
        stashed_draft: TextInput,
    ) {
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

    fn restore_after_pending_edit(
        &mut self,
        stashed_draft: TextInput,
        paused_before_edit: bool,
        shell_mode_before_edit: bool,
    ) {
        self.input = stashed_draft;
        self.shell_mode = shell_mode_before_edit;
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
