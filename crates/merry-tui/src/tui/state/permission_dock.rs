//! Dedicated permission approval dock slot helpers for [`TuiState`].

use super::TuiState;
use crate::{permission_prompt::PermissionReviewView, tui::permission_dock::PermissionDockState};

impl TuiState {
    pub(crate) fn permission_dock(&self) -> Option<&PermissionDockState> {
        self.permission_dock.as_ref()
    }

    pub(crate) fn permission_dock_mut(&mut self) -> Option<&mut PermissionDockState> {
        self.permission_dock.as_mut()
    }

    #[cfg(test)]
    pub(crate) fn open_permission_review(&mut self, approval_id: String, body: String) {
        self.open_permission_review_view(PermissionReviewView::from_plain_text(approval_id, body));
    }

    /// Opens or updates the dedicated permission approval dock without touching
    /// `OverlayState.stack`. Same-ID updates refresh `queue_previews` silently in place;
    /// new-ID transitions reset all per-item UI state cleanly.
    pub(crate) fn open_permission_review_view(&mut self, view: PermissionReviewView) {
        self.completion_menu = None;
        self.pending_empty_input_quit = false;
        if let Some(dock) = self.permission_dock.as_mut() {
            dock.update_view(view);
        } else {
            self.permission_dock = Some(PermissionDockState::from_view(view));
        }
    }

    /// Reclaims the dedicated permission approval dock once the FIFO queue is drained.
    pub(crate) fn dismiss_permission_review(&mut self) {
        self.permission_dock = None;
    }

    /// Clears any in-flight permission submission lock (called on every resolution exit branch).
    pub(crate) fn clear_permission_submitting(&mut self) {
        if let Some(dock) = self.permission_dock.as_mut() {
            dock.clear_submitting();
        }
    }
}
