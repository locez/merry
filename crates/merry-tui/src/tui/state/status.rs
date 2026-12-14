//! Status text, active phase labels, and elapsed-time formatting for [`TuiState`].

use super::{TuiState, tier_display_label};
use crate::tui::{state::TimelineItem, status::format_session_usage_full};
use merry::events::InteractiveRunState;
use std::{
    borrow::Cow,
    time::{Duration, Instant},
};

/// Active model retry or 429 quota-recovery wait state rendered in the TUI status bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActiveModelRetryState {
    pub(crate) attempt: usize,
    pub(crate) next_attempt: usize,
    pub(crate) max_attempts: usize,
    pub(crate) error_kind: String,
    pub(crate) scheduled_at: Instant,
    pub(crate) delay: Duration,
    pub(crate) attempting: bool,
}

impl ActiveModelRetryState {
    pub(crate) fn is_quota_wait(&self) -> bool {
        self.max_attempts == 0
    }
}

impl TuiState {
    #[cfg(test)]
    pub(crate) fn status_text(&self) -> String {
        self.status_parts().join("  ")
    }

    pub(crate) fn command_status_body(&self) -> String {
        let [workspace, model, usage] = self.status_parts();
        let plan = self.plan.status_summary();
        let run = match self.run_state {
            InteractiveRunState::WaitingForInput => "ready",
            InteractiveRunState::RunningModel => "running model",
            InteractiveRunState::RunningTool => "running tool",
            InteractiveRunState::Interrupting => "interrupting",
            InteractiveRunState::Closed => "closed",
        };
        let tier_line = self
            .active_tier_spec()
            .zip(self.active_tier())
            .map(|(spec, tier)| format!("\n{}: {tier}", tier_display_label(spec)))
            .unwrap_or_default();
        format!(
            "Run: {run}\nModel: {model}{tier_line}\nUsage: {usage}\nPlan: {plan}\nWorkspace: {workspace}"
        )
    }

    pub(crate) fn status_parts(&self) -> [String; 3] {
        let rate = self.output_rate.measured_label();
        let usage = format_session_usage_full(
            self.usage.as_ref(),
            self.context_window_tokens,
            rate.as_deref(),
        );
        let model = self.model_status_label();
        [self.workspace_root.display().to_string(), model, usage]
    }

    pub(crate) fn interaction_status_text(&self) -> String {
        self.interaction_status_text_at(Instant::now())
    }

    pub(crate) fn interaction_status_text_at(&self, now: Instant) -> String {
        if let Some(status) = self.history_search_status() {
            return status;
        }
        match self.run_state {
            InteractiveRunState::WaitingForInput => self
                .comment_status_text()
                .unwrap_or_else(|| self.ready_status_text()),
            InteractiveRunState::RunningModel
            | InteractiveRunState::RunningTool
            | InteractiveRunState::Interrupting => {
                let label = self.active_phase_status_label_at(now);
                self.active_status_text(&label, now)
            }
            InteractiveRunState::Closed => "Closed".to_owned(),
        }
    }

    pub(crate) fn set_model_retry_scheduled(
        &mut self,
        attempt: usize,
        next_attempt: usize,
        max_attempts: usize,
        delay_ms: u64,
        error_kind: String,
    ) {
        self.active_model_retry = Some(ActiveModelRetryState {
            attempt,
            next_attempt,
            max_attempts,
            error_kind,
            scheduled_at: Instant::now(),
            delay: Duration::from_millis(delay_ms),
            attempting: false,
        });
    }

    pub(crate) fn set_model_retry_attempt_started(&mut self, attempt: usize, max_attempts: usize) {
        if attempt <= 1 && max_attempts > 0 {
            self.active_model_retry = None;
            return;
        }
        if let Some(retry) = self.active_model_retry.as_mut() {
            retry.attempt = attempt;
            retry.max_attempts = max_attempts;
            retry.attempting = true;
        }
    }

    pub(crate) fn clear_model_retry(&mut self) {
        self.active_model_retry = None;
    }

    pub(crate) fn active_model_retry(&self) -> Option<&ActiveModelRetryState> {
        self.active_model_retry.as_ref()
    }

    /// Context-aware human label for the current active phase, including live
    /// retry or 429 quota-recovery countdown when scheduled.
    pub(crate) fn active_phase_status_label_at(&self, now: Instant) -> Cow<'static, str> {
        if self.run_state == InteractiveRunState::RunningModel
            && let Some(retry) = &self.active_model_retry
        {
            if retry.attempting {
                return if retry.is_quota_wait() {
                    Cow::Owned(format!("Resuming after quota wait (#{})…", retry.attempt))
                } else {
                    Cow::Owned(format!(
                        "Retrying ({}/{})…",
                        retry.attempt, retry.max_attempts
                    ))
                };
            }
            let remaining = retry
                .delay
                .saturating_sub(now.saturating_duration_since(retry.scheduled_at));
            let countdown = format_retry_countdown(remaining);
            return if retry.is_quota_wait() {
                let heading = if retry.error_kind == "quota_exceeded" {
                    "Quota limit"
                } else {
                    "Rate limited"
                };
                Cow::Owned(format!(
                    "{heading} · retrying in {countdown} (Esc to cancel)"
                ))
            } else {
                let reason = retry_reason_label(&retry.error_kind);
                Cow::Owned(format!(
                    "Retrying ({}/{} · {reason}) in {countdown}",
                    retry.next_attempt, retry.max_attempts
                ))
            };
        }
        Cow::Borrowed(self.active_phase_label())
    }

    /// Context-aware human label for the current active phase (replaces robotic
    /// "Running model" with natural stage cues).
    pub(crate) fn active_phase_label(&self) -> &'static str {
        match self.run_state {
            InteractiveRunState::RunningModel => match self.timeline.last() {
                Some(TimelineItem::Thinking { elapsed: None, .. }) => "Thinking…",
                Some(TimelineItem::Assistant { .. }) => "Responding…",
                _ => "Working…",
            },
            InteractiveRunState::RunningTool => "Working…",
            InteractiveRunState::Interrupting => "Stopping…",
            InteractiveRunState::WaitingForInput => "Ready",
            InteractiveRunState::Closed => "Closed",
        }
    }

    pub(crate) fn active_run_elapsed_label(&self, now: Instant) -> Option<String> {
        if !self.is_active_run() {
            return None;
        }
        let elapsed = self
            .active_run_started_at
            .map(|started_at| now.saturating_duration_since(started_at))
            .unwrap_or_default();
        Some(format_elapsed(elapsed))
    }

    fn ready_status_text(&self) -> String {
        self.last_completed_run_elapsed
            .map(|elapsed| format!("Ready · last {}", format_elapsed(elapsed)))
            .unwrap_or_else(|| "Ready".to_owned())
    }

    fn active_status_text(&self, label: &str, now: Instant) -> String {
        let elapsed = self
            .active_run_started_at
            .map(|started_at| now.saturating_duration_since(started_at))
            .unwrap_or_default();
        format!("{label} · {}", format_elapsed(elapsed))
    }

    pub(super) fn model_status_label(&self) -> String {
        self.reasoning_effort_label
            .as_deref()
            .filter(|label| !label.is_empty())
            .map(|label| format!("{} {}", self.model_label, label))
            .unwrap_or_else(|| self.model_label.clone())
    }
}

pub(crate) fn format_retry_countdown(remaining: Duration) -> String {
    let total_seconds = if remaining.subsec_nanos() > 0 {
        remaining.as_secs().saturating_add(1)
    } else {
        remaining.as_secs()
    };
    let hours = total_seconds / 3600;
    let minutes = (total_seconds % 3600) / 60;
    let seconds = total_seconds % 60;
    if hours > 0 {
        format!("{hours}h {minutes:02}m {seconds:02}s")
    } else if minutes > 0 {
        format!("{minutes}m {seconds:02}s")
    } else {
        format!("{seconds}s")
    }
}

fn retry_reason_label(error_kind: &str) -> &str {
    match error_kind {
        "rate_limited" => "rate limit",
        "quota_exceeded" => "quota limit",
        "unavailable" => "transient error",
        "invalid_tool_call" => "tool format",
        other => other,
    }
}

fn format_elapsed(elapsed: Duration) -> String {
    let total_seconds = elapsed.as_secs();
    let seconds = total_seconds % 60;
    let total_minutes = total_seconds / 60;
    if total_minutes == 0 {
        return format!("{seconds}s");
    }

    let minutes = total_minutes % 60;
    let hours = total_minutes / 60;
    if hours == 0 {
        format!("{total_minutes}m {seconds:02}s")
    } else {
        format!("{hours}h {minutes:02}m {seconds:02}s")
    }
}
