//! FIFO permission review queue, read-only queue previews, full-queue pruning, and resolution.

use super::{
    LocalProcessController, PermissionResolutionOutcome, TuiRuntimeSession,
    helpers::permission_review_view,
};
use crate::cli_error::{CliError, unexpected};
use crate::coding::PermissionMode;
use crate::permission_prompt::{
    PermissionOptionAction, PermissionQueueSummary, PermissionReviewPresentation,
    PermissionReviewView, PermissionSandboxSummary,
};
use merry::permissions::{ApprovalScope, PermissionReviewRequest, PermissionReviewResponseError};

impl TuiRuntimeSession {
    pub(crate) fn permission_review_presentation(&self) -> PermissionReviewPresentation {
        let sandbox_mode = match self.local_process.as_ref() {
            Some(
                LocalProcessController::CliConfig { active_sandbox, .. }
                | LocalProcessController::Direct { active_sandbox, .. },
            ) => active_sandbox.sandbox_mode,
            None => crate::tui::resolve_effective_sandbox(
                self.flag_overrides,
                &self.last_applied_preferences,
                self.configured_sandbox_mode,
            ),
        };
        let effective_permission_mode = crate::tui::resolve_effective_permission_mode(
            self.flag_overrides,
            &self.last_applied_preferences,
            self.configured_permission_mode,
        );
        PermissionReviewPresentation::new(
            Some(PermissionSandboxSummary::from_mode(
                sandbox_mode,
                self.workspace_writable,
            )),
            matches!(effective_permission_mode, PermissionMode::Auto),
        )
        .with_workspace_persistence(self.local_process.is_some())
    }

    fn front_permission_review_view(&self) -> Option<PermissionReviewView> {
        let front = self.pending_permission_reviews.front()?;
        let presentation = self.permission_review_presentation();
        let previews = self
            .pending_permission_reviews
            .iter()
            .map(PermissionQueueSummary::from_request)
            .collect();
        Some(permission_review_view(front, previews, presentation))
    }

    /// Enqueues a non-cancelled permission request and returns the refreshed front
    /// view (with updated FIFO `queue_previews`) so the UI updates cleanly in place.
    pub(crate) fn enqueue_permission_review(
        &mut self,
        request: PermissionReviewRequest,
    ) -> Option<PermissionReviewView> {
        if request.is_cancelled() {
            return None;
        }
        self.pending_permission_reviews.push_back(request);
        self.front_permission_review_view()
    }

    /// Removes cancelled requests across the entire FIFO queue and emits the latest
    /// front view (or `None` when the queue drains) whenever any item was pruned.
    pub(crate) fn prune_cancelled_permission_reviews(
        &mut self,
    ) -> Option<Option<PermissionReviewView>> {
        let before = self.pending_permission_reviews.len();
        self.pending_permission_reviews
            .retain(|request| !request.is_cancelled());
        (self.pending_permission_reviews.len() != before)
            .then(|| self.front_permission_review_view())
    }

    /// Prunes any cancelled items and returns the current front view (if any).
    pub(crate) fn current_permission_review_view(&mut self) -> Option<PermissionReviewView> {
        self.pending_permission_reviews
            .retain(|request| !request.is_cancelled());
        self.front_permission_review_view()
    }

    pub(crate) async fn resolve_permission_review(
        &mut self,
        approval_id: &str,
        action: PermissionOptionAction,
        note: Option<String>,
    ) -> Result<PermissionResolutionOutcome, CliError> {
        let Some(request) = self.pending_permission_reviews.pop_front() else {
            return Ok(PermissionResolutionOutcome {
                next_view: None,
                warning: None,
            });
        };
        if request.approval_id() != approval_id {
            self.pending_permission_reviews.push_front(request);
            return Err(unexpected(
                "permission review overlay did not match pending request",
            ));
        }
        if request.is_cancelled() {
            return Ok(PermissionResolutionOutcome {
                next_view: self.current_permission_review_view(),
                warning: None,
            });
        }
        let mut warning = None;
        let result = match action {
            PermissionOptionAction::AllowOnce => request.approve_with_scope_and_note(
                ApprovalScope::Once,
                "Approved once by the Merry permission review UI.",
                note,
            ),
            PermissionOptionAction::AllowSession => request.approve_with_scope_and_note(
                ApprovalScope::Session,
                "Approved for session by the Merry permission review UI.",
                note,
            ),
            PermissionOptionAction::AllowWorkspace => {
                match self
                    .workspace_permissions_store
                    .record_approved_request_async(
                        self.workspace_root.clone(),
                        request.request().clone(),
                        request.host_fallback_reason().cloned(),
                        note.clone(),
                        self.host_path_policy.clone(),
                    )
                    .await
                {
                    Ok(updated) => match self.reload_workspace_permissions(updated).await {
                        Ok(true) => request.approve_with_scope_and_note(
                            ApprovalScope::Once,
                            "Approved and saved for this workspace by the Merry permission review UI.",
                            None,
                        ),
                        Ok(false) => request.approve_with_scope_and_note(
                            ApprovalScope::Session,
                            "Approved and saved for this workspace by the Merry permission review UI.",
                            None,
                        ),
                        Err(error) => {
                            warning = Some(format!(
                                "Saved to workspace-permissions.json, but live sandbox reload failed (falling back to session grant): {error}"
                            ));
                            request.approve_with_scope_and_note(
                                ApprovalScope::Session,
                                "Approved for session by the Merry permission review UI.",
                                note,
                            )
                        }
                    },
                    Err(error) => {
                        warning = Some(format!(
                            "Could not save workspace permission (approved for this session only): {error}"
                        ));
                        request.approve_with_scope_and_note(
                            ApprovalScope::Session,
                            "Approved for session by the Merry permission review UI.",
                            note,
                        )
                    }
                }
            }
            PermissionOptionAction::Deny => {
                request.deny_with_note("Rejected by the Merry permission review UI.", note)
            }
        };
        match result {
            Ok(())
            | Err(
                PermissionReviewResponseError::Closed
                | PermissionReviewResponseError::AlreadyResolved,
            ) => {}
        }
        Ok(PermissionResolutionOutcome {
            next_view: self.current_permission_review_view(),
            warning,
        })
    }
}
