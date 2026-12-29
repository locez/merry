//! In-memory Tips scheduling and eligibility hooks for [`TuiState`].

use super::{TuiState, TurnOutcome};
use crate::tui::tips::{
    LONG_WAIT_THRESHOLD, QUIET_STREAM_THRESHOLD, TIP_CATALOG, TIP_COOLDOWN, TipEligibility,
    resolve_tip_at,
};
use merry::events::AgentRunState;
use std::time::{Duration, Instant};

fn within(t: Option<Instant>, now: Instant, limit: Duration) -> bool {
    t.is_some_and(|x| now.saturating_duration_since(x) < limit)
}

impl TuiState {
    #[cfg(test)]
    pub(crate) fn tips_mut(&mut self) -> &mut crate::tui::tips::TipSessionState {
        &mut self.tips
    }

    pub(crate) fn show_tips(&self) -> bool {
        self.show_tips
    }

    pub(crate) fn apply_show_tips(&mut self, show: bool) {
        self.show_tips = show;
        if show {
            self.ensure_welcome_tip();
        } else {
            self.tips.active_tip = None;
        }
    }

    pub(crate) fn with_show_tips(mut self, show_tips: bool) -> Self {
        self.apply_show_tips(show_tips);
        self
    }

    pub(crate) fn set_show_tips_preference(&mut self, enabled: bool) {
        self.preferences.show_tips = Some(enabled);
        self.sync_active_ui_preferences();
    }

    pub(crate) fn tip_eligibility(&self) -> TipEligibility {
        TipEligibility {
            has_skills: !self.completion_sources.skills().is_empty(),
            has_service_tier: self.active_tier_spec().is_some(),
            has_multiple_providers: self.settings_defaults.provider_aliases.len() > 1,
        }
    }

    pub(crate) fn ensure_welcome_tip(&mut self) {
        if !self.show_tips {
            return;
        }
        let el = self.tip_eligibility();
        let ok = |i| resolve_tip_at(i, &self.keymap, el).is_some();
        let n = (0..TIP_CATALOG.len()).filter(|&i| ok(i)).count();
        let exp = self.timeline.is_empty()
            && self.tips.active_tip.is_none()
            && self.tips.last_auto_shown_at.is_none()
            && n > self.tips.last_eligible_count;
        self.tips.last_eligible_count = n;
        if exp {
            self.tips.deck.clear();
            self.tips.last_shown = None;
        }
        if exp || !self.tips.welcome_tip.is_some_and(ok) {
            self.tips.welcome_tip = self.tips.draw_next(&self.keymap, el, None);
        }
    }

    /// Resolves the active status tip (`active = true`) or the welcome tip (`false`).
    pub(crate) fn tip_resolved(&self, active: bool) -> Option<(String, String)> {
        let slot = if active {
            self.tips.active_tip
        } else {
            self.tips.welcome_tip
        };
        let idx = self.show_tips.then_some(slot?)?;
        resolve_tip_at(idx, &self.keymap, self.tip_eligibility())
    }

    fn tip_budget(&self, now: Instant) -> usize {
        let free = crate::tui::render::status_middle_free_at(self, self.viewport_size.width, now);
        crate::tui::tips::status_tip_body_budget(free)
    }

    /// True when the status bar may render a tip (excludes stream activity so shown wait
    /// tips stay calm while streaming; new wait triggers require quiet streams).
    pub(crate) fn can_render_status_tip(&self) -> bool {
        !self.timeline.is_empty()
            && self.show_tips
            && self.plain_input_text() == Some("")
            && !self.is_shell_mode()
            && !self.is_commenting()
            && !self.is_editing_pending()
            && self.completion_menu().is_none()
            && !self.history_search_active()
            && self.overlay().is_none()
            && self.permission_dock().is_none()
            && !self.plan().is_awaiting_approval()
            && !self.is_quit_armed()
            && self.clipboard_feedback().is_none()
            && self.active_model_retry().is_none()
            && !self.is_interrupting()
            && !self.is_running_user_shell()
    }

    pub(crate) fn on_tip_user_submit(&mut self) {
        self.tips.reset_run(true, false);
    }

    fn show_auto_tip(&mut self, now: Instant) -> bool {
        if self.tips.active_tip.is_some()
            || !self.can_render_status_tip()
            || within(self.tips.last_auto_shown_at, now, TIP_COOLDOWN)
        {
            return false;
        }
        let (b, el) = (self.tip_budget(now), self.tip_eligibility());
        let Some(idx) = self.tips.draw_next(&self.keymap, el, Some(b)) else {
            return false;
        };
        self.tips.active_tip = Some(idx);
        self.tips.last_auto_shown_at = Some(now);
        true
    }

    pub(crate) fn on_tip_active_tick(&mut self, now: Instant) -> bool {
        let active = matches!(
            self.run_state,
            AgentRunState::RunningModel | AgentRunState::RunningTool
        ) || self.is_distilling_handoff();
        let ready = !self.tips.wait_tip_triggered_for_run
            && active
            && self
                .active_started_at()
                .is_some_and(|s| !within(Some(s), now, LONG_WAIT_THRESHOLD))
            && !within(
                self.tips.last_assistant_delta_at,
                now,
                QUIET_STREAM_THRESHOLD,
            );
        let fired = ready && self.show_auto_tip(now);
        self.tips.wait_tip_triggered_for_run |= fired;
        fired
    }

    pub(crate) fn on_tip_turn_settled(&mut self, now: Instant) -> bool {
        let ok = matches!(self.unseen_turn_outcome(), Some(TurnOutcome::Completed))
            && !self.tips.run_negative_outcome;
        self.tips.reset_run(!ok, false);
        ok && self.show_auto_tip(now)
    }

    pub(crate) fn cycle_tip_now(&mut self, now: Instant) -> bool {
        if !self.show_tips {
            return false;
        }
        let (welcome, el) = (self.timeline.is_empty(), self.tip_eligibility());
        let fit = (!welcome).then(|| self.tip_budget(now)).filter(|&b| b > 0);
        let Some(idx) = fit
            .and_then(|b| self.tips.draw_next(&self.keymap, el, Some(b)))
            .or_else(|| self.tips.draw_next(&self.keymap, el, None))
        else {
            return false;
        };
        if welcome {
            self.tips.welcome_tip = Some(idx);
        } else {
            self.tips.active_tip = Some(idx);
            self.tips.last_auto_shown_at = Some(now);
        }
        true
    }
}
