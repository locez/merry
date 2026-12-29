//! In-memory Tips scheduling, eligibility, and context hooks for [`TuiState`].

use super::{TuiState, TurnOutcome};
use crate::tui::tips::{
    TipScheduleInput,
    catalog::{ResolvedTip, TipContext, TipEligibility, format_tips_reference, resolve_tip_index},
};
use merry::events::AgentRunState;
use std::time::Instant;

impl TuiState {
    pub(crate) fn show_tips(&self) -> bool {
        self.show_tips
    }

    pub(crate) fn with_show_tips(mut self, show_tips: bool) -> Self {
        self.show_tips = show_tips;
        if show_tips {
            self.ensure_welcome_tip();
        } else {
            self.tips.clear_active();
        }
        self
    }

    pub(crate) fn set_show_tips_preference(&mut self, enabled: bool) {
        self.preferences.show_tips = Some(enabled);
        self.sync_active_ui_preferences();
    }

    #[cfg(test)]
    pub(crate) fn with_tip_seed(mut self, seed: u64) -> Self {
        self.tips = crate::tui::tips::TipSessionState::new_seeded(seed);
        if self.show_tips {
            self.ensure_welcome_tip();
        }
        self
    }

    pub(crate) fn tip_eligibility(&self) -> TipEligibility {
        TipEligibility {
            has_skills: !self.completion_sources.skills().is_empty(),
            has_service_tier: self.active_tier_spec().is_some(),
            has_multiple_providers: self.settings_defaults.provider_aliases.len() > 1,
        }
    }

    pub(crate) fn tip_context(&self) -> TipContext {
        let high_context = self.usage.as_ref().is_some_and(|usage| {
            let window = usage
                .context
                .map(|c| c.effective_window_tokens)
                .or(self.context_window_tokens)
                .unwrap_or(0);
            window > 0 && u128::from(usage.last.input_tokens()) * 100 >= u128::from(window) * 65
        });
        let has_finished_command = !self.finished_command_locations().is_empty();
        let has_long_reply = self
            .latest_assistant_response()
            .is_some_and(|reply| reply.lines().count() > 40 || reply.len() > 1_800);
        TipContext {
            high_context,
            has_finished_command,
            has_long_reply,
        }
    }

    pub(crate) fn ensure_welcome_tip(&mut self) {
        if !self.show_tips {
            return;
        }
        let eligibility = self.tip_eligibility();
        let has_timeline = !self.timeline.is_empty();
        self.tips
            .ensure_welcome_tip(&self.keymap, eligibility, has_timeline);
    }

    pub(crate) fn welcome_tip_resolved(&self) -> Option<ResolvedTip> {
        if !self.show_tips {
            return None;
        }
        let index = self.tips.welcome_tip_index()?;
        resolve_tip_index(index, &self.keymap, self.tip_eligibility())
    }

    pub(crate) fn active_status_tip_resolved(&self) -> Option<ResolvedTip> {
        if !self.show_tips {
            return None;
        }
        let index = self.tips.active_tip_index()?;
        resolve_tip_index(index, &self.keymap, self.tip_eligibility())
    }

    pub(crate) fn tips_reference_body(&self) -> String {
        format_tips_reference(&self.keymap, self.tip_eligibility(), self.show_tips)
    }

    /// Records the latest rendered status-bar width so tip scheduling stays visibility-aware.
    pub(crate) fn record_status_bar_width(&self, width: u16) {
        self.last_status_bar_width.set(width);
    }

    fn status_tip_body_budget_at(&self, now: Instant) -> Option<usize> {
        let width = self.last_status_bar_width.get()?;
        let middle_free = crate::tui::render::status_middle_free_at(self, width, now);
        Some(crate::tui::tips::render::status_tip_body_budget(
            middle_free,
        ))
    }

    /// Returns `true` when any higher-priority interaction or surface suppresses status-bar tips.
    ///
    /// Stream activity (`is_stream_recently_active`) is intentionally excluded here so an
    /// already-displayed wait tip remains calm and readable once tokens begin streaming;
    /// new wait-tip triggers are still gated on quiet streams in `on_active_tick`.
    pub(crate) fn is_tip_render_suppressed(&self) -> bool {
        !self.show_tips
            || self.plain_input_text() != Some("")
            || self.is_shell_mode()
            || self.is_commenting()
            || self.is_editing_pending()
            || self.completion_menu().is_some()
            || self.history_search_active()
            || self.overlay().is_some()
            || self.permission_dock().is_some()
            || self.plan().is_awaiting_approval()
            || self.is_quit_armed()
            || self.clipboard_feedback().is_some()
            || self.active_model_retry().is_some()
            || self.is_interrupting()
            || self.is_running_user_shell()
    }

    /// Returns `true` when the bottom status bar is eligible to render an active tip.
    pub(crate) fn can_render_status_tip(&self) -> bool {
        !self.timeline.is_empty() && !self.is_tip_render_suppressed()
    }

    pub(crate) fn on_tip_user_submit(&mut self) {
        self.on_tip_user_submit_at(Instant::now());
    }

    pub(crate) fn on_tip_user_submit_at(&mut self, now: Instant) {
        self.tips.on_user_submit(now);
    }

    pub(crate) fn on_tip_assistant_delta(&mut self) {
        self.on_tip_assistant_delta_at(Instant::now());
    }

    pub(crate) fn on_tip_assistant_delta_at(&mut self, now: Instant) {
        self.tips.on_assistant_delta(now);
    }

    pub(crate) fn on_tip_active_tick(&mut self) -> bool {
        self.on_tip_active_tick_at(Instant::now())
    }

    pub(crate) fn on_tip_active_tick_at(&mut self, now: Instant) -> bool {
        let wait_elapsed = if matches!(
            self.run_state,
            AgentRunState::RunningModel | AgentRunState::RunningTool
        ) || self.is_distilling_handoff()
        {
            self.active_started_at()
                .map(|started| now.saturating_duration_since(started))
        } else {
            None
        };
        let show_tips = self.show_tips;
        let has_timeline = !self.timeline.is_empty();
        let suppressed = self.is_tip_render_suppressed();
        let max_body_width = self.status_tip_body_budget_at(now);
        let eligibility = self.tip_eligibility();
        let context = self.tip_context();
        let input = TipScheduleInput {
            now,
            show_tips,
            has_timeline,
            suppressed,
            max_body_width,
            keymap: &self.keymap,
            eligibility,
            context,
        };
        self.tips.on_active_tick(input, wait_elapsed)
    }

    pub(crate) fn on_tip_turn_settled_at(&mut self, now: Instant) -> bool {
        let completed_ok = matches!(self.unseen_turn_outcome(), Some(TurnOutcome::Completed));
        let show_tips = self.show_tips;
        let has_timeline = !self.timeline.is_empty();
        let suppressed = self.is_tip_render_suppressed();
        let max_body_width = self.status_tip_body_budget_at(now);
        let eligibility = self.tip_eligibility();
        let context = self.tip_context();
        let input = TipScheduleInput {
            now,
            show_tips,
            has_timeline,
            suppressed,
            max_body_width,
            keymap: &self.keymap,
            eligibility,
            context,
        };
        self.tips.on_turn_settled(input, completed_ok)
    }

    pub(crate) fn cycle_tip_now(&mut self) -> bool {
        self.cycle_tip_now_at(Instant::now())
    }

    pub(crate) fn cycle_tip_now_at(&mut self, now: Instant) -> bool {
        if !self.show_tips {
            return false;
        }
        let on_welcome = self.timeline.is_empty();
        let eligibility = self.tip_eligibility();
        let context = self.tip_context();
        if !on_welcome
            && let Some(budget) = self.status_tip_body_budget_at(now).filter(|&b| b > 0)
            && self
                .tips
                .cycle_now(now, false, &self.keymap, eligibility, context, Some(budget))
                .is_some()
        {
            return true;
        }
        self.tips
            .cycle_now(now, on_welcome, &self.keymap, eligibility, context, None)
            .is_some()
    }
}
