//! Multi-plan Markdown UI state and fullscreen Plan Review Modal with native
//! `Alt+C` mouse-selection inline commenting.

mod banner;
mod footer;
mod render;
#[cfg(test)]
mod tests;

pub(crate) use banner::{desired_plan_banner_height, render_plan_approval_banner};
pub(crate) use render::{
    can_review_plan, handle_mouse_scroll, plan_view_pointer, plan_view_timeline_rect,
    prepare_viewport, render_plan_view,
};

use super::{
    handoff_launch::HandoffLaunchMode, modal_frame::fresh_markdown_preview_child_state,
    state::TuiState,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::events::{
    PlanDocument, PlanDocumentStatus, PlanId, PlanModeState, PlanReviewDecision,
    PlanSessionSnapshot,
};

/// Session-scoped UI projection of Merry's runtime-owned Plan Mode and plans.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PlanUiState {
    mode: PlanModeState,
    plans: Vec<PlanDocument>,
    active_plan_id: Option<PlanId>,
    awaiting_approval_plan_id: Option<PlanId>,
}

impl PlanUiState {
    pub(crate) fn mode(&self) -> PlanModeState {
        self.mode
    }

    pub(crate) fn is_plan_mode_on(&self) -> bool {
        matches!(self.mode, PlanModeState::Pending | PlanModeState::Active)
    }

    pub(crate) fn plans(&self) -> &[PlanDocument] {
        &self.plans
    }

    pub(crate) fn has_plans(&self) -> bool {
        !self.plans.is_empty()
    }

    pub(crate) fn is_awaiting_approval(&self) -> bool {
        self.awaiting_approval_plan_id.is_some()
    }

    pub(crate) fn plan_by_id(&self, plan_id: &PlanId) -> Option<&PlanDocument> {
        self.plans.iter().find(|doc| &doc.summary.id == plan_id)
    }

    pub(crate) fn preferred_plan_id(&self) -> Option<PlanId> {
        self.awaiting_approval_plan_id
            .clone()
            .or_else(|| self.active_plan_id.clone())
            .or_else(|| self.plans.last().map(|doc| doc.summary.id.clone()))
    }

    pub(crate) fn hydrate(&mut self, snapshot: PlanSessionSnapshot, plans: Vec<PlanDocument>) {
        self.mode = snapshot.mode;
        self.active_plan_id = snapshot.active_plan_id;
        self.awaiting_approval_plan_id = snapshot.awaiting_approval_plan_id;
        self.plans = plans;
    }

    pub(crate) fn set_mode(&mut self, mode: PlanModeState) {
        self.mode = mode;
        if mode == PlanModeState::Inactive {
            self.active_plan_id = None;
            self.awaiting_approval_plan_id = None;
        }
    }

    pub(crate) fn upsert_plan(&mut self, plan: PlanDocument) {
        self.active_plan_id = Some(plan.summary.id.clone());
        if plan.summary.status == PlanDocumentStatus::AwaitingApproval {
            self.awaiting_approval_plan_id = Some(plan.summary.id.clone());
        } else if self.awaiting_approval_plan_id.as_ref() == Some(&plan.summary.id) {
            self.awaiting_approval_plan_id = None;
        }
        if let Some(existing) = self
            .plans
            .iter_mut()
            .find(|doc| doc.summary.id == plan.summary.id)
        {
            *existing = plan;
        } else {
            self.plans.push(plan);
        }
    }

    pub(crate) fn mark_approval_requested(&mut self, plan: PlanDocument) {
        let id = plan.summary.id.clone();
        self.upsert_plan(plan);
        self.awaiting_approval_plan_id = Some(id);
    }

    pub(crate) fn apply_review(&mut self, plan_id: &PlanId, decision: &PlanReviewDecision) {
        if let Some(doc) = self.plans.iter_mut().find(|d| &d.summary.id == plan_id) {
            doc.summary.status = match decision {
                PlanReviewDecision::Approved { .. } => PlanDocumentStatus::Approved,
                PlanReviewDecision::ChangesRequested { .. } => PlanDocumentStatus::Draft,
                PlanReviewDecision::Abandoned => PlanDocumentStatus::Abandoned,
            };
        }
        if self.awaiting_approval_plan_id.as_ref() == Some(plan_id) {
            self.awaiting_approval_plan_id = None;
        }
        if matches!(
            decision,
            PlanReviewDecision::Approved { .. } | PlanReviewDecision::Abandoned
        ) {
            self.active_plan_id = None;
            self.mode = PlanModeState::Inactive;
        }
    }

    pub(crate) fn status_summary(&self) -> String {
        let mode_label = match self.mode {
            PlanModeState::Inactive => "inactive",
            PlanModeState::Pending => "pending",
            PlanModeState::Active => "active (planning)",
            PlanModeState::ExitPending => "exiting after turn",
        };
        if self.plans.is_empty() {
            mode_label.to_owned()
        } else if self.is_awaiting_approval() {
            format!(
                "{mode_label} · {} plans (awaiting review)",
                self.plans.len()
            )
        } else {
            format!("{mode_label} · {} plans", self.plans.len())
        }
    }
}

/// Action returned by [`PlanViewOverlay::handle_key`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlanViewAction {
    Consumed,
    Close,
    StepPlan(isize),
    CopyText(String),
    Approve {
        plan_id: PlanId,
        note: Option<String>,
        handoff: bool,
        launch_mode: HandoffLaunchMode,
    },
    RequestChanges {
        plan_id: PlanId,
        feedback: String,
    },
    Abandon(PlanId),
}

/// Pointer target inside [`PlanViewOverlay`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlanViewPointer {
    Close,
    SelectPlan(PlanId),
    ApproveHandoff,
    Approve,
    RequestChanges,
    Abandon,
    ToggleComment,
    CopyPlan,
    Composer,
    TimelineCopy(String),
    TimelineCopyTooLarge,
    TimelineSelect(super::text_interaction::TextSelection),
}

/// Explicit keyboard focus inside [`PlanViewOverlay`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlanViewFocus {
    /// Action bar & document reading focus (default on open / plan switch).
    Actions,
    /// Revision feedback / inline comment composer focus.
    Feedback,
}

/// Review actions selectable in the PlanView action bar when a plan is reviewable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlanReviewAction {
    ApproveHandoff,
    ApproveInPlace,
    Revise,
    Abandon,
}

impl PlanReviewAction {
    pub(crate) const fn next(self) -> Self {
        match self {
            Self::ApproveHandoff => Self::ApproveInPlace,
            Self::ApproveInPlace => Self::Revise,
            Self::Revise => Self::Abandon,
            Self::Abandon => Self::ApproveHandoff,
        }
    }

    pub(crate) const fn prev(self) -> Self {
        match self {
            Self::ApproveHandoff => Self::Abandon,
            Self::ApproveInPlace => Self::ApproveHandoff,
            Self::Revise => Self::ApproveInPlace,
            Self::Abandon => Self::Revise,
        }
    }
}

/// Fullscreen rounded Plan Review & History overlay.
///
/// Embeds a child [`TuiState`] rendered via `render_timeline_pane` so plan
/// Markdown natively supports syntax-highlighted code blocks, wrapping,
/// mouse-drag text selection, and Merry's `Alt+C` inline commenting workflow
/// (`[1]`/`[2]` highlight badges + click-to-edit + `format_comments`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlanViewOverlay {
    selected_plan_id: PlanId,
    child_state: Box<TuiState>,
    focus: PlanViewFocus,
    selected_action: PlanReviewAction,
    handoff_mode: HandoffLaunchMode,
    hint: Option<String>,
    rail_scroll: usize,
}

impl PlanViewOverlay {
    pub(crate) fn new(plan: &PlanDocument, parent: &TuiState) -> Self {
        let mut child_state = fresh_markdown_preview_child_state(parent, &plan.content);
        // Enable inline comment mode by default when reviewing a plan so users
        // can immediately drag-select any text in the plan to attach a comment.
        if !child_state.is_commenting() {
            child_state.toggle_comment_mode();
        }
        Self {
            selected_plan_id: plan.summary.id.clone(),
            child_state: Box::new(child_state),
            focus: PlanViewFocus::Actions,
            selected_action: PlanReviewAction::ApproveHandoff,
            handoff_mode: HandoffLaunchMode::Orchestrate,
            hint: None,
            rail_scroll: 0,
        }
    }

    pub(crate) fn selected_plan_id(&self) -> &PlanId {
        &self.selected_plan_id
    }

    pub(crate) fn focus(&self) -> PlanViewFocus {
        self.focus
    }

    pub(crate) fn selected_action(&self) -> PlanReviewAction {
        self.selected_action
    }

    pub(crate) const fn handoff_mode(&self) -> HandoffLaunchMode {
        self.handoff_mode
    }

    pub(crate) fn focus_feedback(&mut self) {
        self.focus = PlanViewFocus::Feedback;
        self.hint = None;
    }

    pub(crate) fn child_state(&self) -> &TuiState {
        &self.child_state
    }

    pub(crate) fn child_state_mut(&mut self) -> &mut TuiState {
        &mut self.child_state
    }

    pub(crate) fn hint(&self) -> Option<&str> {
        self.hint.as_deref()
    }

    fn set_hint(&mut self, hint: impl Into<String>) {
        self.hint = Some(hint.into());
    }

    pub(crate) fn effective_rail_scroll(
        &self,
        selected_index: usize,
        total_plans: usize,
        visible_rows: usize,
    ) -> usize {
        let visible = visible_rows.max(1);
        let max_scroll = total_plans.saturating_sub(visible);
        let base = self.rail_scroll.min(max_scroll);
        if selected_index < base {
            selected_index
        } else if selected_index >= base.saturating_add(visible) {
            selected_index
                .saturating_add(1)
                .saturating_sub(visible)
                .min(max_scroll)
        } else {
            base
        }
    }

    pub(crate) fn sync_rail_scroll(
        &mut self,
        selected_index: usize,
        total_plans: usize,
        visible_rows: usize,
    ) {
        self.rail_scroll = self.effective_rail_scroll(selected_index, total_plans, visible_rows);
    }

    pub(crate) fn select_plan(&mut self, plan: &PlanDocument, parent: &TuiState) {
        let was_commenting = self.child_state.is_commenting();
        self.selected_plan_id = plan.summary.id.clone();
        let mut fresh = fresh_markdown_preview_child_state(parent, &plan.content);
        if was_commenting && !fresh.is_commenting() {
            fresh.toggle_comment_mode();
        }
        *self.child_state = fresh;
        self.focus = PlanViewFocus::Actions;
        self.selected_action = PlanReviewAction::ApproveHandoff;
        self.hint = None;
    }

    pub(crate) fn refresh_plan(&mut self, plan: &PlanDocument, parent: &TuiState) {
        if self.selected_plan_id == plan.summary.id {
            self.select_plan(plan, parent);
        }
    }

    pub(crate) fn scroll_up(&mut self, lines: usize) {
        self.child_state.scroll_timeline_up_by(lines.max(1));
    }

    pub(crate) fn scroll_down(&mut self, lines: usize) {
        self.child_state.scroll_timeline_down_by(lines.max(1));
    }

    pub(crate) fn insert_paste(&mut self, text: &str) {
        if self.focus == PlanViewFocus::Feedback {
            self.hint = None;
            self.child_state.insert_input_paste(text);
        }
    }

    pub(crate) fn toggle_comment_mode(&mut self) {
        self.hint = None;
        self.child_state.toggle_comment_mode();
    }

    /// Collects all pinned inline comments + any composer text as a single
    /// formatted feedback / approval note without clearing state if empty.
    pub(crate) fn take_combined_feedback(&mut self) -> Option<String> {
        if self.child_state.pending_comment_quote().is_some()
            && !self
                .child_state
                .plain_input_text()
                .unwrap_or_default()
                .trim()
                .is_empty()
        {
            self.child_state.pin_pending_comment();
        }
        if let Some(submission) = self.child_state.take_comment_submission() {
            return Some(submission.text);
        }
        let plain = self
            .child_state
            .plain_input_text()
            .unwrap_or_default()
            .trim()
            .to_owned();
        if plain.is_empty() {
            None
        } else {
            self.child_state.clear_input();
            Some(plain)
        }
    }

    fn has_draft_feedback(&self) -> bool {
        self.child_state.comment_count() > 0
            || !self
                .child_state
                .plain_input_text()
                .unwrap_or_default()
                .trim()
                .is_empty()
    }

    fn approve_action(&mut self, handoff: bool) -> PlanViewAction {
        PlanViewAction::Approve {
            plan_id: self.selected_plan_id.clone(),
            note: self.take_combined_feedback(),
            handoff,
            launch_mode: self.handoff_mode,
        }
    }

    pub(crate) fn handle_key(
        &mut self,
        key: KeyEvent,
        can_review: bool,
        plan_content: Option<&str>,
    ) -> PlanViewAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let super_key = key.modifiers.contains(KeyModifiers::SUPER);

        // Alt+C toggles inline comment capture mode anywhere inside PlanView.
        if matches!(key.code, KeyCode::Char('c' | 'C')) && alt && !ctrl && !super_key {
            self.toggle_comment_mode();
            return PlanViewAction::Consumed;
        }

        // Ctrl+A approves in-place immediately even if the user typed a note or comments.
        if matches!(key.code, KeyCode::Char('a' | 'A')) && ctrl && !alt && !super_key && can_review
        {
            return self.approve_action(false);
        }

        // Ctrl+R requests changes immediately with comments / composer text.
        if matches!(key.code, KeyCode::Char('r' | 'R')) && ctrl && !alt && !super_key && can_review
        {
            return self.try_request_changes();
        }

        match self.focus {
            PlanViewFocus::Actions => self.handle_actions_key(key, can_review, plan_content),
            PlanViewFocus::Feedback => self.handle_feedback_key(key, can_review),
        }
    }

    fn handle_actions_key(
        &mut self,
        key: KeyEvent,
        can_review: bool,
        plan_content: Option<&str>,
    ) -> PlanViewAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let super_key = key.modifiers.contains(KeyModifiers::SUPER);
        let unmodified = !ctrl && !alt && !super_key;

        match key.code {
            KeyCode::Esc => {
                if self.child_state.clear_text_selection()
                    || self.child_state.clear_input_selection()
                {
                    PlanViewAction::Consumed
                } else {
                    PlanViewAction::Close
                }
            }
            KeyCode::Char('c' | 'C') if ctrl && !alt && !super_key => PlanViewAction::Close,
            KeyCode::Left if unmodified && !shift => {
                if can_review {
                    self.selected_action = self.selected_action.prev();
                }
                PlanViewAction::Consumed
            }
            KeyCode::BackTab if unmodified => {
                if can_review {
                    self.selected_action = self.selected_action.prev();
                }
                PlanViewAction::Consumed
            }
            KeyCode::Right | KeyCode::Tab if unmodified && !shift => {
                if can_review {
                    self.selected_action = self.selected_action.next();
                }
                PlanViewAction::Consumed
            }
            KeyCode::Char('[') if unmodified => PlanViewAction::StepPlan(-1),
            KeyCode::Char(']') if unmodified => PlanViewAction::StepPlan(1),
            KeyCode::Up if unmodified && !shift => {
                self.scroll_up(2);
                PlanViewAction::Consumed
            }
            KeyCode::Down if unmodified && !shift => {
                self.scroll_down(2);
                PlanViewAction::Consumed
            }
            KeyCode::Char('k') if unmodified => {
                self.scroll_up(2);
                PlanViewAction::Consumed
            }
            KeyCode::Char('j') if unmodified => {
                self.scroll_down(2);
                PlanViewAction::Consumed
            }
            KeyCode::PageUp => {
                self.scroll_up(10);
                PlanViewAction::Consumed
            }
            KeyCode::PageDown => {
                self.scroll_down(10);
                PlanViewAction::Consumed
            }
            KeyCode::Enter if unmodified && !shift => {
                if !can_review {
                    return PlanViewAction::Consumed;
                }
                match self.selected_action {
                    PlanReviewAction::ApproveHandoff => self.approve_action(true),
                    PlanReviewAction::ApproveInPlace => self.approve_action(false),
                    PlanReviewAction::Revise => {
                        if self.has_draft_feedback() {
                            self.try_request_changes()
                        } else {
                            self.focus_feedback();
                            PlanViewAction::Consumed
                        }
                    }
                    PlanReviewAction::Abandon => {
                        PlanViewAction::Abandon(self.selected_plan_id.clone())
                    }
                }
            }
            KeyCode::Char('m') if unmodified && can_review => {
                self.handoff_mode = self.handoff_mode.toggle();
                PlanViewAction::Consumed
            }
            KeyCode::Char('h') if unmodified && can_review => self.approve_action(true),
            KeyCode::Char('a') if unmodified && can_review => self.approve_action(false),
            KeyCode::Char('r') if unmodified && can_review => {
                self.focus_feedback();
                PlanViewAction::Consumed
            }
            KeyCode::Char('q') if unmodified && can_review => {
                PlanViewAction::Abandon(self.selected_plan_id.clone())
            }
            KeyCode::Char('y') if unmodified => plan_content
                .map(|text| PlanViewAction::CopyText(text.to_owned()))
                .unwrap_or(PlanViewAction::Consumed),
            _ => PlanViewAction::Consumed,
        }
    }

    fn handle_feedback_key(&mut self, key: KeyEvent, can_review: bool) -> PlanViewAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let super_key = key.modifiers.contains(KeyModifiers::SUPER);
        let input_empty = self
            .child_state
            .plain_input_text()
            .is_none_or(|t| t.is_empty());
        let has_pending_quote = self.child_state.pending_comment_quote().is_some();

        match key.code {
            KeyCode::Esc => {
                if self.child_state.clear_text_selection()
                    || self.child_state.clear_input_selection()
                {
                    PlanViewAction::Consumed
                } else {
                    if has_pending_quote {
                        self.child_state.escape_comment_mode();
                    }
                    self.focus = PlanViewFocus::Actions;
                    self.hint = None;
                    PlanViewAction::Consumed
                }
            }
            KeyCode::Char('c' | 'C') if (ctrl || super_key) && !alt => {
                if let Some(selected) = self.child_state.selected_input_text() {
                    PlanViewAction::CopyText(selected)
                } else if super_key {
                    PlanViewAction::Consumed
                } else if !input_empty {
                    self.child_state.clear_input();
                    PlanViewAction::Consumed
                } else {
                    if has_pending_quote {
                        self.child_state.escape_comment_mode();
                    }
                    self.focus = PlanViewFocus::Actions;
                    self.hint = None;
                    PlanViewAction::Consumed
                }
            }
            KeyCode::Char('x' | 'X') if (ctrl || super_key) && !alt => {
                if let Some(cut) = self.child_state.cut_input_selection() {
                    PlanViewAction::CopyText(cut)
                } else {
                    PlanViewAction::Consumed
                }
            }
            KeyCode::Enter if shift || alt => {
                self.child_state.insert_input_newline();
                PlanViewAction::Consumed
            }
            KeyCode::Enter => {
                if has_pending_quote {
                    if self.child_state.pin_pending_comment() {
                        self.hint = None;
                        self.focus = PlanViewFocus::Actions;
                    }
                    PlanViewAction::Consumed
                } else if can_review {
                    self.try_request_changes()
                } else {
                    PlanViewAction::Consumed
                }
            }
            KeyCode::Backspace if key.modifiers.is_empty() && input_empty => {
                if self.child_state.restore_last_comment() {
                    self.hint = None;
                }
                PlanViewAction::Consumed
            }
            KeyCode::PageUp => {
                self.scroll_up(10);
                PlanViewAction::Consumed
            }
            KeyCode::PageDown => {
                self.scroll_down(10);
                PlanViewAction::Consumed
            }
            _ => {
                self.hint = None;
                self.child_state.handle_input_key(key);
                PlanViewAction::Consumed
            }
        }
    }

    pub(crate) fn try_request_changes(&mut self) -> PlanViewAction {
        if let Some(feedback) = self.take_combined_feedback() {
            PlanViewAction::RequestChanges {
                plan_id: self.selected_plan_id.clone(),
                feedback,
            }
        } else {
            self.focus = PlanViewFocus::Feedback;
            self.set_hint(
                "Type revision feedback below and press Enter (or drag-select text to comment).",
            );
            PlanViewAction::Consumed
        }
    }
}

pub(crate) fn plan_status_glyph(status: PlanDocumentStatus) -> &'static str {
    match status {
        PlanDocumentStatus::Draft => "✎",
        PlanDocumentStatus::AwaitingApproval => "●",
        PlanDocumentStatus::Approved => "✓",
        PlanDocumentStatus::Abandoned => "⊘",
    }
}

pub(crate) fn plan_status_label(status: PlanDocumentStatus) -> &'static str {
    match status {
        PlanDocumentStatus::Draft => "DRAFT",
        PlanDocumentStatus::AwaitingApproval => "REVIEW",
        PlanDocumentStatus::Approved => "APPROVED",
        PlanDocumentStatus::Abandoned => "ABANDONED",
    }
}
