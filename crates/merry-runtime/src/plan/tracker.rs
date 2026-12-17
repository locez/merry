//! Pure Plan Mode state machine, multi-plan registry, and dynamic reminders.

use super::path::{
    plan_file_name_from_workspace_path, resolve_plan_title, validate_plan_file_name,
};
use merry_core::{
    PlanDocument, PlanDocumentStatus, PlanDocumentSummary, PlanId, PlanModeState,
    PlanReviewDecision, PlanSessionSnapshot,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use thiserror::Error;

pub(crate) const MAX_PLAN_CONTENT_BYTES: usize = 256 * 1024;
const MAX_PLANS_PER_SESSION: usize = 64;

/// Typed errors returned by Plan Mode state transitions and document authoring.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PlanError {
    /// Plan title is blank, too long, or contains control characters.
    #[error("plan title is invalid: {reason}")]
    InvalidTitle { reason: &'static str },
    /// Plan Markdown body exceeds the bounded size limit.
    #[error("plan content exceeds maximum size of {maximum} bytes (got {actual})")]
    ContentTooLarge { actual: usize, maximum: usize },
    /// Plan feedback is blank when requesting revisions.
    #[error("plan revision feedback must not be blank")]
    EmptyFeedback,
    /// Referenced plan id does not exist in this session.
    #[error("unknown plan id: {plan_id}")]
    UnknownPlan { plan_id: PlanId },
    /// Attempted to overwrite a plan that is already approved or abandoned.
    #[error("plan {plan_id} is {status:?} and cannot be edited; create a new plan instead")]
    PlanNotEditable {
        plan_id: PlanId,
        status: PlanDocumentStatus,
    },
    /// Session reached the bounded maximum number of stored plans.
    #[error("session already has the maximum of {maximum} plans")]
    TooManyPlans { maximum: usize },
    /// Sanitized plan file name failed safety validation.
    #[error("plan file name {file_name:?} is invalid")]
    InvalidFileName { file_name: String },
    /// Attempted to approve a workspace plan file that has not been submitted for review.
    #[error("plan file `{workspace_path}` has not been presented for user review yet")]
    PlanNotSubmitted { workspace_path: String },
    /// Workspace-backed plan file could not be safely read from disk.
    #[error("{message}")]
    WorkspaceFileUnavailable {
        workspace_path: String,
        message: String,
    },
}

/// Durable Plan Mode state persisted in `journal.jsonl`.
///
/// For workspace-backed plans, `<workspace_root>/<workspace_path>` is the
/// single source of truth on disk; `<session_dir>/plans/<file_name>` retains
/// historical fallback snapshots for archived or cross-machine replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PersistedPlanModeState {
    pub(crate) mode: PlanModeState,
    #[serde(default)]
    pub(crate) was_previously_active: bool,
    #[serde(default)]
    pub(crate) reminder_count: u32,
    #[serde(default)]
    pub(crate) pending_exit_reminder: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) active_plan_id: Option<PlanId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) awaiting_approval_plan_id: Option<PlanId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) last_written_plan_path: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) received_followup_user_turn_while_active: bool,
    #[serde(default = "default_next_plan_sequence")]
    pub(crate) next_plan_sequence: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) plans: Vec<PlanDocumentSummary>,
}

const fn is_false(value: &bool) -> bool {
    !*value
}

const fn default_next_plan_sequence() -> u32 {
    1
}

impl Default for PersistedPlanModeState {
    fn default() -> Self {
        Self {
            mode: PlanModeState::Inactive,
            was_previously_active: false,
            reminder_count: 0,
            pending_exit_reminder: false,
            active_plan_id: None,
            awaiting_approval_plan_id: None,
            last_written_plan_path: None,
            received_followup_user_turn_while_active: false,
            next_plan_sequence: 1,
            plans: Vec::new(),
        }
    }
}

impl PersistedPlanModeState {
    /// Returns whether this state carries any non-default Plan Mode data.
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.mode == PlanModeState::Inactive
            && !self.was_previously_active
            && self.reminder_count == 0
            && !self.pending_exit_reminder
            && self.active_plan_id.is_none()
            && self.awaiting_approval_plan_id.is_none()
            && self.last_written_plan_path.is_none()
            && !self.received_followup_user_turn_while_active
            && self.plans.is_empty()
    }
}

/// Runtime-owned Plan Mode state machine and multi-plan document store for one session.
#[derive(Debug, Clone, Default)]
pub(crate) struct PlanSessionState {
    persisted: PersistedPlanModeState,
    contents: BTreeMap<PlanId, String>,
}

impl PlanSessionState {
    /// Reconstructs Plan Mode state from persisted journal data and fallback plan bodies.
    ///
    /// Transient states (`Pending`, `ExitPending`) collapse cleanly on restart:
    /// `Pending -> Inactive`, `ExitPending -> Inactive` with a one-shot exit reminder.
    #[must_use]
    pub(crate) fn from_persisted(
        mut persisted: PersistedPlanModeState,
        contents: BTreeMap<PlanId, String>,
    ) -> Self {
        match persisted.mode {
            PlanModeState::Pending => {
                persisted.mode = PlanModeState::Inactive;
            }
            PlanModeState::ExitPending => {
                persisted.mode = PlanModeState::Inactive;
                persisted.pending_exit_reminder = true;
            }
            PlanModeState::Inactive | PlanModeState::Active => {}
        }
        if persisted.next_plan_sequence == 0 {
            persisted.next_plan_sequence =
                u32::try_from(persisted.plans.len()).unwrap_or(u32::MAX - 1) + 1;
        }
        Self {
            persisted,
            contents,
        }
    }

    /// Populates in-memory plan bodies loaded from `<session_dir>/plans/`.
    pub(crate) fn set_contents(&mut self, contents: BTreeMap<PlanId, String>) {
        self.contents = contents;
    }

    /// Updates cached Markdown content for an existing plan after a fresh disk read.
    pub(crate) fn update_cached_content(&mut self, plan_id: &PlanId, content: String) {
        if self.persisted.plans.iter().any(|plan| &plan.id == plan_id) {
            self.contents.insert(plan_id.clone(), content);
        }
    }

    /// Records the most recent workspace-relative `.merry/plans/**/*.md` file
    /// written via `apply_patch` in this session.
    pub(crate) fn record_workspace_plan_written(&mut self, workspace_path: String) {
        self.persisted.last_written_plan_path = Some(workspace_path);
    }

    /// Clears `last_written_plan_path` when a patch deletes or empties that file.
    pub(crate) fn clear_workspace_plan_written_if_matching(&mut self, workspace_path: &str) {
        if self.persisted.last_written_plan_path.as_deref() == Some(workspace_path) {
            self.persisted.last_written_plan_path = None;
        }
    }

    /// Resolves the session-scoped default plan file path when `exit_plan_mode`
    /// omits `file_path` (never scans global `.merry/plans/`).
    #[must_use]
    pub(crate) fn resolve_default_submission_path(&self) -> Option<&str> {
        if let Some(path) = self.persisted.last_written_plan_path.as_deref() {
            return Some(path);
        }
        self.persisted
            .active_plan_id
            .as_ref()
            .and_then(|active_id| {
                self.persisted
                    .plans
                    .iter()
                    .find(|plan| &plan.id == active_id)
            })
            .and_then(|summary| summary.workspace_path.as_deref())
    }

    /// Returns the serializable persistence snapshot for `journal.jsonl`.
    #[must_use]
    pub(crate) fn persisted(&self) -> Option<PersistedPlanModeState> {
        (!self.persisted.is_empty()).then(|| self.persisted.clone())
    }

    /// Returns the current Plan Mode state.
    #[must_use]
    pub(crate) const fn mode(&self) -> PlanModeState {
        self.persisted.mode
    }

    /// Returns whether Plan Mode's edit gate is currently active.
    #[must_use]
    pub(crate) const fn is_active(&self) -> bool {
        self.persisted.mode.is_active()
    }

    /// Returns the plan id currently parked for user review, if any.
    #[must_use]
    pub(crate) fn awaiting_approval_plan_id(&self) -> Option<&PlanId> {
        self.persisted.awaiting_approval_plan_id.as_ref()
    }

    /// Returns the active plan id being drafted or reviewed, if any.
    #[must_use]
    pub(crate) fn active_plan_id(&self) -> Option<&PlanId> {
        self.persisted.active_plan_id.as_ref()
    }

    /// Returns whether the model has received a follow-up user turn since
    /// entering Plan Mode, allowing autonomous `abandon`.
    #[must_use]
    pub(crate) const fn can_model_abandon_plan(&self) -> bool {
        matches!(self.persisted.mode, PlanModeState::Active)
            && self.persisted.received_followup_user_turn_while_active
    }

    /// Returns whether the model has both presented a plan in this cycle and
    /// received a follow-up user turn since presenting it, allowing autonomous
    /// `approve` or `approve_and_handoff`.
    #[must_use]
    pub(crate) const fn can_model_approve_plan(&self) -> bool {
        self.can_model_abandon_plan() && self.persisted.active_plan_id.is_some()
    }

    /// Returns whether `workspace_path` matches an editable plan already
    /// submitted in this session.
    #[must_use]
    pub(crate) fn has_submitted_editable_plan_at(&self, workspace_path: &str) -> bool {
        self.editable_plan_index_for_workspace_path(workspace_path)
            .is_some()
    }

    /// Returns a compact session snapshot for API/TUI projection.
    #[must_use]
    pub(crate) fn snapshot(&self) -> PlanSessionSnapshot {
        PlanSessionSnapshot {
            mode: self.persisted.mode,
            active_plan_id: self.persisted.active_plan_id.clone(),
            awaiting_approval_plan_id: self.persisted.awaiting_approval_plan_id.clone(),
            plans: self.persisted.plans.clone(),
        }
    }

    /// Returns all persisted plan summaries in chronological order.
    #[must_use]
    pub(crate) fn summaries(&self) -> &[PlanDocumentSummary] {
        &self.persisted.plans
    }

    /// Looks up one plan summary by id.
    #[must_use]
    pub(crate) fn plan_summary(&self, plan_id: &PlanId) -> Option<&PlanDocumentSummary> {
        self.persisted.plans.iter().find(|plan| &plan.id == plan_id)
    }

    /// Validates that `plan_id` exists and is still editable (`Draft` or `AwaitingApproval`).
    pub(crate) fn ensure_plan_editable(
        &self,
        plan_id: &PlanId,
    ) -> Result<&PlanDocumentSummary, PlanError> {
        let summary = self
            .plan_summary(plan_id)
            .ok_or_else(|| PlanError::UnknownPlan {
                plan_id: plan_id.clone(),
            })?;
        if !matches!(
            summary.status,
            PlanDocumentStatus::Draft | PlanDocumentStatus::AwaitingApproval
        ) {
            return Err(PlanError::PlanNotEditable {
                plan_id: plan_id.clone(),
                status: summary.status,
            });
        }
        Ok(summary)
    }

    /// Looks up the cached Markdown body for one plan id.
    #[must_use]
    pub(crate) fn plan_content(&self, plan_id: &PlanId) -> Option<&str> {
        self.contents.get(plan_id).map(String::as_str)
    }

    /// Returns all plan documents with their cached Markdown bodies.
    #[must_use]
    pub(crate) fn documents(&self) -> Vec<PlanDocument> {
        self.persisted
            .plans
            .iter()
            .map(|summary| PlanDocument {
                summary: summary.clone(),
                content: self.contents.get(&summary.id).cloned().unwrap_or_default(),
            })
            .collect()
    }

    /// User-initiated toggle of Plan Mode. Returns `Some(new_mode)` when the state changed.
    pub(crate) fn set_mode_from_user(
        &mut self,
        enabled: bool,
        turn_in_flight: bool,
    ) -> Option<PlanModeState> {
        let next = if enabled {
            match self.persisted.mode {
                PlanModeState::Inactive => {
                    self.persisted.pending_exit_reminder = false;
                    if turn_in_flight {
                        self.persisted.was_previously_active = true;
                        self.persisted.reminder_count = 0;
                        PlanModeState::Active
                    } else {
                        PlanModeState::Pending
                    }
                }
                PlanModeState::ExitPending => {
                    self.persisted.pending_exit_reminder = false;
                    PlanModeState::Active
                }
                PlanModeState::Pending | PlanModeState::Active => return None,
            }
        } else {
            self.persisted.awaiting_approval_plan_id = None;
            match self.persisted.mode {
                PlanModeState::Pending => PlanModeState::Inactive,
                PlanModeState::Active => {
                    if turn_in_flight {
                        PlanModeState::ExitPending
                    } else {
                        self.persisted.pending_exit_reminder = true;
                        PlanModeState::Inactive
                    }
                }
                PlanModeState::Inactive | PlanModeState::ExitPending => return None,
            }
        };
        self.persisted.mode = next;
        self.persisted.received_followup_user_turn_while_active = false;
        Some(next)
    }

    fn enter_active_mode(&mut self) -> PlanModeState {
        self.persisted.mode = PlanModeState::Active;
        self.persisted.was_previously_active = true;
        self.persisted.reminder_count = 0;
        self.persisted.pending_exit_reminder = false;
        self.persisted.received_followup_user_turn_while_active = false;
        PlanModeState::Active
    }

    /// Activates Plan Mode when the first user prompt arrives in `Pending` state.
    pub(crate) fn activate_on_user_prompt(&mut self) -> Option<PlanModeState> {
        (self.persisted.mode == PlanModeState::Pending).then(|| self.enter_active_mode())
    }

    /// Completes a deferred `ExitPending -> Inactive` transition when the turn settles.
    pub(crate) fn complete_deferred_exit(&mut self) -> Option<PlanModeState> {
        if self.persisted.mode != PlanModeState::ExitPending {
            return None;
        }
        self.persisted.mode = PlanModeState::Inactive;
        self.persisted.pending_exit_reminder = true;
        Some(PlanModeState::Inactive)
    }

    /// Agent-initiated entry via `enter_plan_mode`. Returns `Some(Active)` if state changed.
    pub(crate) fn activate_from_tool(&mut self) -> Option<PlanModeState> {
        (self.persisted.mode != PlanModeState::Active).then(|| self.enter_active_mode())
    }

    /// Resets reminder alternation after compaction so the model receives the full reminder.
    pub(crate) fn reset_after_compaction(&mut self) {
        if self.persisted.mode == PlanModeState::Active {
            self.persisted.reminder_count = 0;
        }
    }

    /// Advances reminder tracking once a model turn consumes the dynamic reminder.
    pub(crate) fn record_prompt_delivered(&mut self) {
        if self.persisted.mode == PlanModeState::Active {
            self.persisted.reminder_count = self.persisted.reminder_count.saturating_add(1);
        } else if self.persisted.mode == PlanModeState::Inactive
            && self.persisted.pending_exit_reminder
        {
            self.persisted.pending_exit_reminder = false;
        }
    }

    fn editable_plan_index_for_workspace_path(&self, workspace_path: &str) -> Option<usize> {
        self.persisted.plans.iter().position(|plan| {
            plan.workspace_path.as_deref() == Some(workspace_path)
                && matches!(
                    plan.status,
                    PlanDocumentStatus::Draft | PlanDocumentStatus::AwaitingApproval
                )
        })
    }

    fn has_file_name(&self, file_name: &str) -> bool {
        self.persisted
            .plans
            .iter()
            .any(|plan| plan.file_name == file_name)
    }

    /// Validates session capacity and resolves the unique `<session_dir>/plans/`
    /// fallback file name for `workspace_path`.
    ///
    /// Reuses an existing editable plan's `file_name` when revising in place,
    /// and disambiguates with `{seq:03}-` when a new plan's basename collides
    /// with an existing plan in the same session.
    pub(crate) fn resolve_fallback_file_name(
        &self,
        workspace_path: &str,
    ) -> Result<String, PlanError> {
        if let Some(index) = self.editable_plan_index_for_workspace_path(workspace_path) {
            return Ok(self.persisted.plans[index].file_name.clone());
        }
        if self.persisted.plans.len() >= MAX_PLANS_PER_SESSION {
            return Err(PlanError::TooManyPlans {
                maximum: MAX_PLANS_PER_SESSION,
            });
        }
        let raw_file_name =
            plan_file_name_from_workspace_path(workspace_path).ok_or_else(|| {
                PlanError::InvalidFileName {
                    file_name: workspace_path.to_owned(),
                }
            })?;
        validate_plan_file_name(raw_file_name)?;
        if !self.has_file_name(raw_file_name) {
            return Ok(raw_file_name.to_owned());
        }
        for offset in 0..=MAX_PLANS_PER_SESSION as u32 {
            let seq = self.persisted.next_plan_sequence.wrapping_add(offset);
            let candidate = format!("{seq:03}-{raw_file_name}");
            if !self.has_file_name(&candidate) {
                validate_plan_file_name(&candidate)?;
                return Ok(candidate);
            }
        }
        Err(PlanError::TooManyPlans {
            maximum: MAX_PLANS_PER_SESSION,
        })
    }

    fn validate_workspace_plan_input(
        workspace_path: &str,
        explicit_title: Option<&str>,
        content: &str,
    ) -> Result<String, PlanError> {
        if content.len() > MAX_PLAN_CONTENT_BYTES {
            return Err(PlanError::ContentTooLarge {
                actual: content.len(),
                maximum: MAX_PLAN_CONTENT_BYTES,
            });
        }
        let raw_file_name =
            plan_file_name_from_workspace_path(workspace_path).ok_or_else(|| {
                PlanError::InvalidFileName {
                    file_name: workspace_path.to_owned(),
                }
            })?;
        validate_plan_file_name(raw_file_name)?;
        resolve_plan_title(explicit_title, content, raw_file_name)
    }

    fn insert_new_workspace_plan(
        &mut self,
        workspace_path: String,
        title: String,
        content: String,
        status: PlanDocumentStatus,
        now_ms: u64,
    ) -> Result<PlanDocumentSummary, PlanError> {
        let file_name = self.resolve_fallback_file_name(&workspace_path)?;
        let seq = self.persisted.next_plan_sequence;
        self.persisted.next_plan_sequence = seq.saturating_add(1);
        let plan_id = PlanId::new(&format!("plan-{seq}")).expect("generated plan id is valid");
        let summary = PlanDocumentSummary {
            id: plan_id.clone(),
            title,
            file_name,
            workspace_path: Some(workspace_path.clone()),
            status,
            revision: 1,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        };
        self.persisted.plans.push(summary.clone());
        self.persisted.active_plan_id = Some(plan_id.clone());
        self.persisted.last_written_plan_path = Some(workspace_path);
        self.contents.insert(plan_id, content);
        Ok(summary)
    }

    fn reset_inactive_plan_state(&mut self) {
        self.persisted.mode = PlanModeState::Inactive;
        self.persisted.reminder_count = 0;
        self.persisted.pending_exit_reminder = false;
        self.persisted.awaiting_approval_plan_id = None;
        self.persisted.active_plan_id = None;
        self.persisted.last_written_plan_path = None;
        self.persisted.received_followup_user_turn_while_active = false;
    }

    /// Upserts a workspace-backed plan from freshly read disk content and marks
    /// it `AwaitingApproval`.
    pub(crate) fn submit_workspace_plan_for_approval(
        &mut self,
        workspace_path: String,
        explicit_title: Option<&str>,
        content: String,
        now_ms: u64,
    ) -> Result<PlanDocument, PlanError> {
        let title = Self::validate_workspace_plan_input(&workspace_path, explicit_title, &content)?;

        if let Some(index) = self.editable_plan_index_for_workspace_path(&workspace_path) {
            let summary = &mut self.persisted.plans[index];
            summary.title = title;
            summary.workspace_path = Some(workspace_path.clone());
            summary.status = PlanDocumentStatus::AwaitingApproval;
            summary.revision = summary.revision.saturating_add(1);
            summary.updated_at_ms = now_ms;
            let plan_id = summary.id.clone();
            let summary_clone = summary.clone();
            self.persisted.active_plan_id = Some(plan_id.clone());
            self.persisted.awaiting_approval_plan_id = Some(plan_id.clone());
            self.persisted.last_written_plan_path = Some(workspace_path);
            self.persisted.received_followup_user_turn_while_active = false;
            self.contents.insert(plan_id, content.clone());
            return Ok(PlanDocument {
                summary: summary_clone,
                content,
            });
        }

        let summary = self.insert_new_workspace_plan(
            workspace_path,
            title,
            content.clone(),
            PlanDocumentStatus::AwaitingApproval,
            now_ms,
        )?;
        self.persisted.awaiting_approval_plan_id = Some(summary.id.clone());
        self.persisted.received_followup_user_turn_while_active = false;
        Ok(PlanDocument { summary, content })
    }

    /// Records a follow-up user message while Plan Mode is already `Active`,
    /// unlocking model-initiated exit/approval and clearing any pending
    /// approval pause so subsequent tool waves are not stalled.
    pub(crate) fn handle_user_message_while_active(
        &mut self,
        now_ms: u64,
    ) -> (bool, Option<PlanDocument>) {
        if self.persisted.mode != PlanModeState::Active {
            return (false, None);
        }
        let flag_changed = !self.persisted.received_followup_user_turn_while_active;
        self.persisted.received_followup_user_turn_while_active = true;
        let cleared = self.clear_awaiting_approval_for_user_message(now_ms);
        (flag_changed || cleared.is_some(), cleared)
    }

    /// Clears a pending approval pause when the user sends a normal chat message,
    /// returning the plan to `Draft` so subsequent tool waves are not stalled.
    pub(crate) fn clear_awaiting_approval_for_user_message(
        &mut self,
        now_ms: u64,
    ) -> Option<PlanDocument> {
        let plan_id = self.persisted.awaiting_approval_plan_id.take()?;
        let summary = self
            .persisted
            .plans
            .iter_mut()
            .find(|plan| plan.id == plan_id)?;
        summary.status = PlanDocumentStatus::Draft;
        summary.updated_at_ms = now_ms;
        let summary_clone = summary.clone();
        self.persisted.active_plan_id = Some(plan_id.clone());
        let content = self.contents.get(&plan_id).cloned().unwrap_or_default();
        Some(PlanDocument {
            summary: summary_clone,
            content,
        })
    }

    /// Upserts (without redundant revision bump when unchanged) and approves a
    /// workspace-backed plan from `exit_plan_mode`, exiting Plan Mode.
    ///
    /// Returns `(approved_doc, decision, saved_doc)` where `saved_doc` is the
    /// pre-approval snapshot (still `Draft` or `AwaitingApproval`) when the
    /// plan was newly inserted or its title/content changed, so callers emit
    /// `PlanSaved` before `PlanReviewed` with accurate pre-approval status.
    pub(crate) fn approve_workspace_plan_from_tool(
        &mut self,
        workspace_path: String,
        explicit_title: Option<&str>,
        content: String,
        note: Option<String>,
        handoff: bool,
        now_ms: u64,
    ) -> Result<(PlanDocument, PlanReviewDecision, Option<PlanDocument>), PlanError> {
        let title = Self::validate_workspace_plan_input(&workspace_path, explicit_title, &content)?;

        let (plan_id, saved_doc) =
            if let Some(index) = self.editable_plan_index_for_workspace_path(&workspace_path) {
                let summary = &mut self.persisted.plans[index];
                let plan_id = summary.id.clone();
                let content_changed =
                    self.contents.get(&plan_id).map(String::as_str) != Some(content.as_str());
                let title_changed = summary.title != title;
                summary.title = title;
                summary.workspace_path = Some(workspace_path);
                let saved_doc = if content_changed || title_changed {
                    summary.revision = summary.revision.saturating_add(1);
                    summary.updated_at_ms = now_ms;
                    if content_changed {
                        self.contents.insert(plan_id.clone(), content.clone());
                    }
                    Some(PlanDocument {
                        summary: summary.clone(),
                        content,
                    })
                } else {
                    None
                };
                (plan_id, saved_doc)
            } else if handoff {
                let summary = self.insert_new_workspace_plan(
                    workspace_path,
                    title,
                    content.clone(),
                    PlanDocumentStatus::Draft,
                    now_ms,
                )?;
                let plan_id = summary.id.clone();
                let saved_doc = Some(PlanDocument { summary, content });
                (plan_id, saved_doc)
            } else {
                return Err(PlanError::PlanNotSubmitted { workspace_path });
            };

        let (doc, decision) = self.approve_plan(&plan_id, note, handoff, now_ms)?;
        Ok((doc, decision, saved_doc))
    }

    /// Abandons the active plan (if any) and exits Plan Mode from `exit_plan_mode`.
    pub(crate) fn abandon_from_tool(
        &mut self,
        now_ms: u64,
    ) -> Option<(PlanDocument, PlanReviewDecision)> {
        if let Some(active_id) = self.persisted.active_plan_id.clone()
            && let Ok(result) = self.abandon_plan(&active_id, now_ms)
        {
            return Some(result);
        }
        self.reset_inactive_plan_state();
        None
    }

    fn finish_plan(
        &mut self,
        plan_id: &PlanId,
        status: PlanDocumentStatus,
        now_ms: u64,
    ) -> Result<PlanDocument, PlanError> {
        let _ = self.ensure_plan_editable(plan_id)?;
        let summary = self
            .persisted
            .plans
            .iter_mut()
            .find(|plan| &plan.id == plan_id)
            .ok_or_else(|| PlanError::UnknownPlan {
                plan_id: plan_id.clone(),
            })?;
        summary.status = status;
        summary.updated_at_ms = now_ms;
        let summary_clone = summary.clone();
        self.reset_inactive_plan_state();
        let content = self.contents.get(plan_id).cloned().unwrap_or_default();
        Ok(PlanDocument {
            summary: summary_clone,
            content,
        })
    }

    /// Approves a plan, exits Plan Mode, and clears `active_plan_id` and
    /// `last_written_plan_path` so the next planning cycle starts fresh.
    pub(crate) fn approve_plan(
        &mut self,
        plan_id: &PlanId,
        note: Option<String>,
        handoff: bool,
        now_ms: u64,
    ) -> Result<(PlanDocument, PlanReviewDecision), PlanError> {
        let doc = self.finish_plan(plan_id, PlanDocumentStatus::Approved, now_ms)?;
        let note = note.and_then(|value| {
            let trimmed = value.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        });
        Ok((doc, PlanReviewDecision::Approved { note, handoff }))
    }

    /// Returns a plan to `Draft`, keeps Plan Mode active, and clears the awaiting gate.
    pub(crate) fn request_changes(
        &mut self,
        plan_id: &PlanId,
        feedback: String,
        now_ms: u64,
    ) -> Result<(PlanDocument, PlanReviewDecision), PlanError> {
        let feedback = feedback.trim().to_owned();
        if feedback.is_empty() {
            return Err(PlanError::EmptyFeedback);
        }
        let _ = self.ensure_plan_editable(plan_id)?;
        let summary = self
            .persisted
            .plans
            .iter_mut()
            .find(|plan| &plan.id == plan_id)
            .ok_or_else(|| PlanError::UnknownPlan {
                plan_id: plan_id.clone(),
            })?;
        summary.status = PlanDocumentStatus::Draft;
        summary.updated_at_ms = now_ms;
        let summary_clone = summary.clone();
        self.enter_active_mode();
        self.persisted.active_plan_id = Some(plan_id.clone());
        self.persisted.awaiting_approval_plan_id = None;
        self.persisted.received_followup_user_turn_while_active = true;
        let content = self.contents.get(plan_id).cloned().unwrap_or_default();
        Ok((
            PlanDocument {
                summary: summary_clone,
                content,
            },
            PlanReviewDecision::ChangesRequested { feedback },
        ))
    }

    /// Abandons a plan and exits Plan Mode without starting implementation.
    pub(crate) fn abandon_plan(
        &mut self,
        plan_id: &PlanId,
        now_ms: u64,
    ) -> Result<(PlanDocument, PlanReviewDecision), PlanError> {
        let doc = self.finish_plan(plan_id, PlanDocumentStatus::Abandoned, now_ms)?;
        Ok((doc, PlanReviewDecision::Abandoned))
    }

    /// Renders a compact dynamic reminder for provider requests.
    ///
    /// Returns `None` during normal inactive operation so non-plan turns incur
    /// zero extra tokens and preserve prompt/KV cache stability.
    #[must_use]
    pub(crate) fn dynamic_prompt_reminder(&self, workspace_writable: bool) -> Option<String> {
        match self.persisted.mode {
            PlanModeState::Active => {
                let readonly_hint = if workspace_writable {
                    ""
                } else {
                    "\nNote: this workspace is currently read-only (untrusted). The user must trust the workspace before saving files under `.merry/plans/`; until then, explore read-only and present your plan directly in chat."
                };
                let followup_hint = if self.can_model_approve_plan() {
                    "\nIf the user has clearly approved the plan in text, finalize without editing the plan: default to `exit_plan_mode` with `action: \"approve\"` (implement in place) for small/focused edits, verification/smoke tasks, or when context is still light; use `action: \"approve_and_handoff\"` only when the user asked to hand off/orchestrate or when heavy planning context precedes substantial multi-file work (`handoff_mode: \"orchestrate\"` default for multi-file coding, `\"direct\"` for a focused/lightweight handoff); if they asked to drop planning, call `exit_plan_mode` with `action: \"abandon\"`; if they asked a question, answer directly."
                } else if self.can_model_abandon_plan() {
                    "\nIf the user asked to drop or skip planning, call `exit_plan_mode` with `action: \"abandon\"`."
                } else {
                    ""
                };
                let full = self.persisted.reminder_count.is_multiple_of(2);
                if !full {
                    return Some(format!(
                        "<plan_mode>\nPlan Mode is still active. `apply_patch` is restricted to `.merry/plans/**/*.md`; update your plan with `apply_patch` and call `exit_plan_mode` when ready for user review.{followup_hint}{readonly_hint}\n</plan_mode>"
                    ));
                }
                let plan_status = match self.persisted.active_plan_id.as_ref().and_then(|id| {
                    self.persisted.plans.iter().find(|plan| &plan.id == id)
                }) {
                    Some(summary) => {
                        let path = summary
                            .workspace_path
                            .as_deref()
                            .unwrap_or(&summary.file_name);
                        format!(
                            "Active draft: `{}` (\"{}\", path `{}`, r{}). Inspect with `read_file` and revise in place with `apply_patch`.",
                            summary.id, summary.title, path, summary.revision
                        )
                    }
                    None => match self.persisted.last_written_plan_path.as_deref() {
                        Some(path) => format!(
                            "Draft file written in this session: `{path}`. Revise with `apply_patch` or submit with `exit_plan_mode`."
                        ),
                        None => "No plan file written in this session yet. Write your Markdown plan to `.merry/plans/<YYYYMMDD-HHMMSS>-<slug>.md` with `apply_patch`.".to_owned(),
                    },
                };
                Some(format!(
                    "<plan_mode>\nPlan Mode is active. `apply_patch` is allowed only for workspace-relative Markdown docs under `.merry/plans/<YYYYMMDD-HHMMSS>-<slug>.md`; source, test, config, and instruction edits are blocked until the user approves your plan. Normal sandbox and permission rules apply to `run_process` — do not mutate workspace source files via shell during planning.\n\
                     {plan_status}\n\
                     Explore with `read_file` and `run_process`, then draft a concise, self-contained Markdown plan with `apply_patch` covering: Plan File (its exact `.merry/plans/...` path), Context, Recommended Approach (naming existing functions/utilities to reuse with paths), Handoff Artifacts & Key Files (exact workspace-relative paths of any docs, scripts, or target files — never vague references), and Verification. Finish your planning turn by calling `exit_plan_mode` (optionally passing `file_path`) or asking clarifying questions.{followup_hint}{readonly_hint}\n\
                     </plan_mode>"
                ))
            }
            PlanModeState::Inactive if self.persisted.pending_exit_reminder => Some(
                "<plan_mode_exit>\nYou have exited Plan Mode. Workspace file edits are now enabled.\n</plan_mode_exit>"
                    .to_owned(),
            ),
            PlanModeState::Inactive | PlanModeState::Pending | PlanModeState::ExitPending => None,
        }
    }
}

#[cfg(test)]
#[path = "tracker_tests.rs"]
mod tests;
