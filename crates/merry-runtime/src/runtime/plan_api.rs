//! Public and internal [`Runtime`] APIs for Plan Mode lifecycle, disk-backed
//! plan document refreshes, and plan review decisions.

use super::{Runtime, RuntimeInner};
use crate::{
    RuntimeError,
    plan::{
        PlanError, PlanSessionState, WorkspaceDocScope, read_workspace_doc_file_blocking,
        unix_time_ms, validate_plan_mode_doc_path,
    },
};
use merry_core::{
    PlanDocument, PlanId, PlanModeState, PlanReviewDecision, PlanSessionSnapshot,
    RuntimeJournalEvent, RuntimeJournalPayload,
};
use std::path::PathBuf;

impl Runtime {
    /// Returns the current Plan Mode and session plan list snapshot.
    pub async fn plan_session_snapshot(&self) -> PlanSessionSnapshot {
        self.inner.session.lock().await.plan_state().snapshot()
    }

    /// Returns all Markdown plan documents authored in this session.
    ///
    /// For workspace-backed plans (`workspace_path: Some(..)`), re-reads the
    /// latest Markdown content safely from disk as the single source of truth,
    /// falling back gracefully to the cached/session-store snapshot if the
    /// workspace file is missing or unreadable.
    pub async fn plan_documents(&self) -> Vec<PlanDocument> {
        let mut docs = self.inner.session.lock().await.plan_state().documents();
        let Some(workspace_root) = self.inner.workspace_root().map(PathBuf::from) else {
            return docs;
        };

        let targets: Vec<(usize, PlanId, String)> = docs
            .iter()
            .enumerate()
            .filter_map(|(idx, doc)| {
                doc.summary
                    .workspace_path
                    .as_deref()
                    .and_then(|raw| validate_plan_mode_doc_path(raw).ok())
                    .map(|rel| (idx, doc.summary.id.clone(), rel))
            })
            .collect();
        if targets.is_empty() {
            return docs;
        }

        let refreshed = tokio::task::spawn_blocking(move || {
            targets
                .into_iter()
                .filter_map(|(idx, plan_id, rel_path)| {
                    read_workspace_doc_file_blocking(
                        &workspace_root,
                        &rel_path,
                        WorkspaceDocScope::PlanMode,
                        false,
                    )
                    .ok()
                    .map(|content| (idx, plan_id, content))
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();

        if refreshed.is_empty() {
            return docs;
        }

        let mut cache_updates = Vec::new();
        for (idx, plan_id, fresh) in refreshed {
            if let Some(doc) = docs.get_mut(idx)
                && doc.content != fresh
            {
                doc.content = fresh.clone();
                cache_updates.push((plan_id, fresh));
            }
        }
        if !cache_updates.is_empty() {
            let mut session = self.inner.session.lock().await;
            for (plan_id, fresh) in cache_updates {
                session
                    .plan_state_mut()
                    .update_cached_content(&plan_id, fresh);
            }
        }
        docs
    }

    /// Safely reads the latest Markdown content of a workspace plan or handoff
    /// document (`.merry/plans/` or `.merry/handoffs/`)
    /// without blocking async workers.
    ///
    /// Rejects symlinks, traversal, non-regular files (including directories and
    /// Unix FIFOs), and oversized (> 256 KiB) or blank files, returning `None`
    /// so callers can fall back cleanly.
    pub async fn read_workspace_handoff_document(&self, relative_path: &str) -> Option<String> {
        let workspace_root = self.inner.workspace_root()?.to_path_buf();
        let rel_path = relative_path.to_owned();
        tokio::task::spawn_blocking(move || {
            read_workspace_doc_file_blocking(
                &workspace_root,
                &rel_path,
                WorkspaceDocScope::PlanOrHandoff,
                true,
            )
            .ok()
        })
        .await
        .ok()
        .flatten()
    }

    /// Returns whether a submitted plan is currently awaiting user review.
    pub async fn awaiting_plan_approval(&self) -> bool {
        self.inner
            .session
            .lock()
            .await
            .plan_state()
            .awaiting_approval_plan_id()
            .is_some()
    }

    /// Non-consuming check for whether Plan Mode paused this turn (awaiting
    /// user review or confirmed session handoff) so trailing calls in the same
    /// batch/wave are skipped without executing side effects.
    pub(crate) async fn has_plan_turn_pause(&self) -> bool {
        self.inner.has_plan_turn_pause().await
    }

    /// Consumes the one-shot handoff stop latch set when a model-initiated
    /// handoff commits so Session A stops cleanly.
    pub(crate) fn take_pending_session_handoff_stop(&self) -> bool {
        self.inner.take_pending_session_handoff_stop()
    }

    /// Consumes any staged model-initiated session handoff payload so the host
    /// can launch Session B regardless of whether approval came from `ask`,
    /// `auto` AI review, or `always_approve`.
    #[must_use]
    pub fn take_pending_session_handoff(&self) -> Option<crate::PendingSessionHandoff> {
        self.inner.take_pending_session_handoff()
    }

    /// Discards any unconsumed staged handoff when the user explicitly resumes
    /// Session A without launching Session B.
    pub(crate) fn clear_pending_session_handoff(&self) {
        self.inner.clear_pending_session_handoff();
    }

    /// Toggles Plan Mode from an explicit user control.
    ///
    /// Returns any durable journal event emitted if the mode changed.
    pub async fn set_plan_mode(
        &self,
        enabled: bool,
        turn_in_flight: bool,
    ) -> Result<Option<RuntimeJournalEvent>, RuntimeError> {
        if enabled {
            self.inner.ensure_merry_git_excludes().await;
        }
        self.apply_optional_plan_event(|state| {
            state
                .set_mode_from_user(enabled, turn_in_flight)
                .map(|mode| RuntimeJournalPayload::PlanModeChanged { mode })
        })
        .await
    }

    /// Activates `Pending` Plan Mode when a user prompt begins, persisting the
    /// state change before returning the observable event when a store is attached.
    pub(crate) async fn activate_pending_plan_mode_for_prompt(
        &self,
    ) -> Result<Option<RuntimeJournalEvent>, RuntimeError> {
        let event = self
            .apply_optional_plan_event(|state| {
                state
                    .activate_on_user_prompt()
                    .map(|mode| RuntimeJournalPayload::PlanModeChanged { mode })
            })
            .await?;
        if event.is_some() {
            self.inner.ensure_merry_git_excludes().await;
        }
        Ok(event)
    }

    /// Finalizes `ExitPending -> Inactive` when an in-flight turn completes,
    /// persisting the state change before returning the observable event when a
    /// store is attached.
    pub(crate) async fn complete_deferred_plan_mode_exit(
        &self,
    ) -> Result<Option<RuntimeJournalEvent>, RuntimeError> {
        self.apply_optional_plan_event(|state| {
            state
                .complete_deferred_exit()
                .map(|mode| RuntimeJournalPayload::PlanModeChanged { mode })
        })
        .await
    }

    /// Records a follow-up user message while Plan Mode is already `Active`
    /// (clearing any pending approval pause and unlocking model-initiated
    /// `exit_plan_mode` finalization), durably persisting before returning any
    /// `PlanSaved` event.
    pub(crate) async fn handle_user_message_in_active_plan_mode(
        &self,
    ) -> Result<Option<RuntimeJournalEvent>, RuntimeError> {
        let now_ms = unix_time_ms();
        let (changed, event) = {
            let mut session = self.inner.session.lock().await;
            let (changed, cleared) = session
                .plan_state_mut()
                .handle_user_message_while_active(now_ms);
            let event =
                cleared.map(|plan| session.record_event(RuntimeJournalPayload::PlanSaved { plan }));
            (changed, event)
        };
        if changed {
            self.persist_resume_safe_snapshot_if_store_attached()
                .await?;
        }
        Ok(event)
    }

    async fn apply_optional_plan_event(
        &self,
        mutate: impl FnOnce(&mut PlanSessionState) -> Option<RuntimeJournalPayload>,
    ) -> Result<Option<RuntimeJournalEvent>, RuntimeError> {
        let event = {
            let mut session = self.inner.session.lock().await;
            mutate(session.plan_state_mut()).map(|payload| session.record_event(payload))
        };
        if event.is_some() {
            self.persist_resume_safe_snapshot_if_store_attached()
                .await?;
        }
        Ok(event)
    }

    /// Approves a submitted plan, exits Plan Mode, and persists the updated state.
    ///
    /// Re-reads workspace-backed plans from disk before recording approval and
    /// refreshes the session-store fallback snapshot without ever overwriting
    /// the workspace file.
    pub async fn approve_plan(
        &self,
        plan_id: PlanId,
        note: Option<String>,
        handoff: bool,
    ) -> Result<(PlanDocument, Vec<RuntimeJournalEvent>), RuntimeError> {
        self.apply_plan_review_transition(
            &plan_id,
            true,
            true,
            PlanModeState::Inactive,
            |plan_state, id, now_ms| plan_state.approve_plan(id, note, handoff, now_ms),
        )
        .await
    }

    /// Requests changes on a submitted plan, keeps Plan Mode active, and persists state.
    pub async fn request_plan_changes(
        &self,
        plan_id: PlanId,
        feedback: String,
    ) -> Result<(PlanDocument, Vec<RuntimeJournalEvent>), RuntimeError> {
        if feedback.trim().is_empty() {
            return Err(PlanError::EmptyFeedback.into());
        }
        self.apply_plan_review_transition(
            &plan_id,
            false,
            false,
            PlanModeState::Active,
            |plan_state, id, now_ms| plan_state.request_changes(id, feedback, now_ms),
        )
        .await
    }

    /// Abandons a submitted plan and exits Plan Mode without starting implementation.
    pub async fn abandon_plan(
        &self,
        plan_id: PlanId,
    ) -> Result<(PlanDocument, Vec<RuntimeJournalEvent>), RuntimeError> {
        self.apply_plan_review_transition(
            &plan_id,
            false,
            false,
            PlanModeState::Inactive,
            |plan_state, id, now_ms| plan_state.abandon_plan(id, now_ms),
        )
        .await
    }

    async fn apply_plan_review_transition<F>(
        &self,
        plan_id: &PlanId,
        refresh_from_disk: bool,
        sync_session_store: bool,
        resulting_mode: PlanModeState,
        transition: F,
    ) -> Result<(PlanDocument, Vec<RuntimeJournalEvent>), RuntimeError>
    where
        F: FnOnce(
            &mut PlanSessionState,
            &PlanId,
            u64,
        ) -> Result<(PlanDocument, PlanReviewDecision), PlanError>,
    {
        let fresh_content = if refresh_from_disk {
            refresh_single_plan_from_disk(&self.inner, plan_id, sync_session_store).await?
        } else {
            // Validate existence and editable status before committing.
            self.inner
                .session
                .lock()
                .await
                .plan_state()
                .ensure_plan_editable(plan_id)?;
            None
        };
        let now_ms = unix_time_ms();
        let (doc, events) = {
            let mut session = self.inner.session.lock().await;
            let _ = session.plan_state().ensure_plan_editable(plan_id)?;
            if let Some(content) = fresh_content {
                session
                    .plan_state_mut()
                    .update_cached_content(plan_id, content);
            }
            let (doc, decision) = transition(session.plan_state_mut(), plan_id, now_ms)?;
            let reviewed = session.record_event(RuntimeJournalPayload::PlanReviewed {
                plan_id: doc.summary.id.clone(),
                decision,
            });
            let mode_changed = session.record_event(RuntimeJournalPayload::PlanModeChanged {
                mode: resulting_mode,
            });
            (doc, vec![reviewed, mode_changed])
        };
        self.persist_resume_safe_snapshot_if_store_attached()
            .await?;
        Ok((doc, events))
    }
}

async fn refresh_single_plan_from_disk(
    inner: &RuntimeInner,
    plan_id: &PlanId,
    sync_session_store: bool,
) -> Result<Option<String>, RuntimeError> {
    let (workspace_path, file_name) = {
        let session = inner.session.lock().await;
        let summary = session.plan_state().ensure_plan_editable(plan_id)?;
        (summary.workspace_path.clone(), summary.file_name.clone())
    };
    let Some(raw_workspace_path) = workspace_path else {
        return Ok(None);
    };
    let rel_path = validate_plan_mode_doc_path(&raw_workspace_path).map_err(|reason| {
        PlanError::WorkspaceFileUnavailable {
            workspace_path: raw_workspace_path.clone(),
            message: format!("invalid plan file path `{raw_workspace_path}`: {reason}"),
        }
    })?;
    let Some(workspace_root) = inner.workspace_root().map(PathBuf::from) else {
        return Err(PlanError::WorkspaceFileUnavailable {
            workspace_path: rel_path,
            message:
                "No workspace root is configured for this runtime; cannot read workspace plan file."
                    .to_owned(),
        }
        .into());
    };

    let rel_for_read = rel_path.clone();
    let read_result = tokio::task::spawn_blocking(move || {
        read_workspace_doc_file_blocking(
            &workspace_root,
            &rel_for_read,
            WorkspaceDocScope::PlanMode,
            true,
        )
    })
    .await
    .map_err(|error| PlanError::WorkspaceFileUnavailable {
        workspace_path: rel_path.clone(),
        message: format!("failed to join workspace plan read task: {error}"),
    })?;
    let fresh_content = read_result.map_err(|error| PlanError::WorkspaceFileUnavailable {
        workspace_path: rel_path.clone(),
        message: error.message(&rel_path),
    })?;

    if sync_session_store && let Some(store) = inner.persistence.store.as_ref() {
        let _ = store
            .write_plan_file(&inner.session_id, &file_name, &fresh_content)
            .await?;
    }

    Ok(Some(fresh_content))
}
