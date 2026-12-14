//! Run lifecycle, stop feedback, and quit-guard state transitions for [`TuiState`].

use super::{SessionModel, TimelineItem, TuiState, TurnOutcome};
use merry::events::{InteractiveRunState, RuntimeEvent, SessionUsage};
use std::time::Instant;

/// A stop request moves from idle to pending, then completes at a cancellation boundary.
/// A new active run resets the state only when entered from an inactive boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum StopFeedbackState {
    #[default]
    Idle,
    Pending(usize),
    Completed,
}

impl TuiState {
    pub(crate) fn begin_stop_feedback(&mut self) {
        self.set_run_state(InteractiveRunState::Interrupting);
        if self.stop_feedback == StopFeedbackState::Idle {
            self.push_pending_stop_feedback("⊘ Stopping…", "");
        }
    }

    pub(crate) fn repeat_stop_feedback(&mut self) {
        match self.stop_feedback {
            StopFeedbackState::Idle => {
                self.push_pending_stop_feedback("⊘ Stopping…", "waiting for current step")
            }
            StopFeedbackState::Pending(index) => self.replace_or_append_stop_feedback(
                index,
                "⊘ Stopping…",
                "waiting for current step",
            ),
            StopFeedbackState::Completed => {}
        }
    }

    pub(crate) fn complete_stop_feedback(&mut self) -> bool {
        self.finish_reasoning();
        match self.stop_feedback {
            StopFeedbackState::Idle if !self.is_interrupting() => false,
            StopFeedbackState::Idle => {
                self.push_timeline_item(run_stopped_item());
                self.stop_feedback = StopFeedbackState::Completed;
                true
            }
            StopFeedbackState::Pending(index) => {
                if index.saturating_add(1) == self.timeline.len() {
                    self.replace_timeline_item(index, run_stopped_item());
                } else {
                    self.replace_timeline_item(index, stop_requested_item());
                    self.push_timeline_item(run_stopped_item());
                }
                self.stop_feedback = StopFeedbackState::Completed;
                true
            }
            StopFeedbackState::Completed => true,
        }
    }

    fn push_pending_stop_feedback(&mut self, title: &str, detail: &str) {
        let index = self.timeline.len();
        self.push_timeline_item(TimelineItem::Muted {
            title: title.to_owned(),
            detail: detail.to_owned(),
        });
        self.stop_feedback = StopFeedbackState::Pending(index);
    }

    fn replace_or_append_stop_feedback(&mut self, index: usize, title: &str, detail: &str) {
        if index.saturating_add(1) == self.timeline.len() {
            self.replace_timeline_item(
                index,
                TimelineItem::Muted {
                    title: title.to_owned(),
                    detail: detail.to_owned(),
                },
            );
            return;
        }

        self.replace_timeline_item(index, stop_requested_item());
        self.push_pending_stop_feedback(title, detail);
    }

    pub(crate) fn set_run_state(&mut self, state: InteractiveRunState) {
        self.set_run_state_at(state, Instant::now());
    }

    pub(crate) fn project_local_run_start(&mut self) {
        if self.run_state == InteractiveRunState::WaitingForInput {
            self.pending_local_run_start = true;
            self.set_run_state(InteractiveRunState::RunningModel);
        }
    }

    pub(crate) fn confirm_local_run_start(&mut self) {
        self.pending_local_run_start = false;
    }

    pub(crate) fn apply_runtime_run_state(&mut self, state: InteractiveRunState) {
        // The producer's initial or previous Waiting event can race a locally submitted input.
        if state == InteractiveRunState::WaitingForInput && self.pending_local_run_start {
            return;
        }
        if state == InteractiveRunState::WaitingForInput && self.is_interrupting() {
            self.complete_stop_feedback();
        }
        self.pending_local_run_start = false;
        self.set_run_state(state);
    }

    pub(crate) fn set_run_state_at(&mut self, state: InteractiveRunState, now: Instant) {
        let was_active = is_active_run_state(self.run_state);
        let is_active = is_active_run_state(state);
        if is_active && !was_active {
            self.stop_feedback = StopFeedbackState::Idle;
            self.unseen_turn_outcome = None;
            self.active_run_started_at = Some(now);
            if self.is_timeline_detached() {
                self.timeline_review_last_activity = Some(tokio::time::Instant::now());
            }
        } else if !is_active {
            self.finish_reasoning();
            self.active_model_retry = None;
            if was_active && state == InteractiveRunState::WaitingForInput {
                self.unseen_turn_outcome
                    .get_or_insert(TurnOutcome::Completed);
            }
            if was_active && let Some(started_at) = self.active_run_started_at.take() {
                self.last_completed_run_elapsed = Some(now.saturating_duration_since(started_at));
            } else {
                self.active_run_started_at = None;
            }
        }
        self.run_state = state;
    }

    pub(crate) fn record_run_failed(&mut self, code: &str, message: &str) {
        self.unseen_turn_outcome = Some(if code == "model_authentication" {
            TurnOutcome::AuthBlocked(message.to_owned())
        } else {
            TurnOutcome::Failed(message.to_owned())
        });
    }

    pub(crate) fn record_run_cancelled(&mut self) {
        self.unseen_turn_outcome = Some(TurnOutcome::Cancelled);
    }

    pub(crate) fn acknowledge_turn_outcome(&mut self) {
        self.unseen_turn_outcome = None;
    }

    pub(crate) fn unseen_turn_outcome(&self) -> Option<&TurnOutcome> {
        self.unseen_turn_outcome.as_ref()
    }

    pub(crate) const fn current_provider_is_managed_chatgpt(&self) -> bool {
        self.current_provider_is_managed_chatgpt
    }

    pub(crate) fn set_current_provider_is_managed_chatgpt(&mut self, value: bool) {
        self.current_provider_is_managed_chatgpt = value;
    }

    pub(crate) fn set_usage(&mut self, usage: SessionUsage) {
        self.usage = Some(usage);
    }

    pub(crate) fn observe_output_rate(&mut self, event: &RuntimeEvent) {
        self.output_rate.observe(event);
    }

    pub(crate) fn reasoning_effort_label(&self) -> Option<&str> {
        self.reasoning_effort_label.as_deref()
    }

    pub(crate) fn model_label(&self) -> &str {
        &self.model_label
    }

    /// Mirrors the model identity the runtime session applied. The label,
    /// reasoning effort, and context window always change together, so they
    /// share one sync point.
    pub(crate) fn set_model(&mut self, model: SessionModel) {
        self.model_label = model.label;
        self.reasoning_effort_label = model.reasoning_effort_label;
        self.context_window_tokens = model.context_window_tokens;
        self.invalidate_usage_context_if_window_mismatch();
    }

    /// Drops the last request's context-window snapshot when it was taken
    /// against a different effective window than the session now resolves.
    /// Token totals and the last in/out counts stay intact, and the next usage
    /// update restores the ratio. An unresolved session window says nothing
    /// about a model switch, so the runtime-reported snapshot is kept.
    pub(crate) fn invalidate_usage_context_if_window_mismatch(&mut self) {
        let Some(usage) = self.usage.as_mut() else {
            return;
        };
        let Some(context) = usage.context else {
            return;
        };
        if self
            .context_window_tokens
            .is_some_and(|window| context.effective_window_tokens != window)
        {
            usage.context = None;
        }
    }

    pub(crate) fn is_active_run(&self) -> bool {
        is_active_run_state(self.run_state)
    }

    pub(crate) fn can_interrupt_run(&self) -> bool {
        matches!(
            self.run_state,
            InteractiveRunState::RunningModel | InteractiveRunState::RunningTool
        )
    }

    pub(crate) fn is_interrupting(&self) -> bool {
        self.run_state == InteractiveRunState::Interrupting
    }

    pub(crate) fn cancel_input_or_mark_quit(&mut self) -> bool {
        if !self.input.text().is_empty() {
            self.input.replace_text(String::new());
            self.completion_menu = None;
            self.pending_empty_input_quit = true;
            return false;
        }

        if self.pending_empty_input_quit {
            self.pending_empty_input_quit = false;
            return true;
        }

        self.pending_empty_input_quit = true;
        false
    }
}

fn is_active_run_state(state: InteractiveRunState) -> bool {
    matches!(
        state,
        InteractiveRunState::RunningModel
            | InteractiveRunState::RunningTool
            | InteractiveRunState::Interrupting
    )
}

fn stop_requested_item() -> TimelineItem {
    TimelineItem::Muted {
        title: "⊘ Stop requested".to_owned(),
        detail: String::new(),
    }
}

fn run_stopped_item() -> TimelineItem {
    TimelineItem::Muted {
        title: "⊘ Stopped".to_owned(),
        detail: String::new(),
    }
}
