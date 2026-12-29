//! Pure in-memory Tips catalog, cadence scheduler, and welcome/status-bar renderers.
//!
//! Zero disk persistence and zero idle timers: automatic tips piggyback on
//! existing active-run ticks and turn-settlement boundaries.

pub(crate) mod catalog;
pub(crate) mod render;

#[cfg(test)]
mod tests;

use crate::tui::keymap::Keymap;
use catalog::{TIP_CATALOG, TipContext, TipEligibility, resolve_tip_index};
use std::{
    collections::BTreeSet,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Minimum cooldown between two automatic in-session tips (5 minutes).
pub(crate) const TIP_COOLDOWN: Duration = Duration::from_secs(300);

/// Continuous active wait before a long-wait tip becomes eligible.
pub(crate) const LONG_WAIT_THRESHOLD: Duration = Duration::from_secs(6);

/// Quiet interval since the latest `AssistantMessageDelta` before a wait tip may show.
pub(crate) const QUIET_STREAM_THRESHOLD: Duration = Duration::from_secs(3);

/// Completed turns between post-turn idle tip triggers (subject to [`TIP_COOLDOWN`]).
pub(crate) const POST_TURN_INTERVAL: u32 = 1;

/// Minimum display dwell once an in-session tip appears (prevents flash-and-vanish).
pub(crate) const MIN_DWELL: Duration = Duration::from_secs(15);

/// Snapshot of TUI conditions needed to evaluate tip scheduling transitions.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TipScheduleInput<'a> {
    pub(crate) now: Instant,
    pub(crate) show_tips: bool,
    pub(crate) has_timeline: bool,
    pub(crate) suppressed: bool,
    pub(crate) max_body_width: Option<usize>,
    pub(crate) keymap: &'a Keymap,
    pub(crate) eligibility: TipEligibility,
    pub(crate) context: TipContext,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveStatusTip {
    tip_index: usize,
    shown_at: Instant,
    clear_on_dwell_expired: bool,
}

/// Pure in-memory non-repeating tip deck and cadence state for one TUI session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TipSessionState {
    rng_state: u64,
    deck: Vec<usize>,
    cycle_seen: BTreeSet<usize>,
    last_shown_index: Option<usize>,
    welcome_tip: Option<usize>,
    welcome_cycled_by_user: bool,
    active_tip: Option<ActiveStatusTip>,
    last_auto_shown_at: Option<Instant>,
    completed_turns_since_tip: u32,
    last_assistant_delta_at: Option<Instant>,
    wait_tip_triggered_for_run: bool,
    run_negative_outcome: bool,
}

impl TipSessionState {
    /// Creates a new session tip scheduler seeded from lightweight wall-clock entropy.
    pub(crate) fn from_entropy() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let lo = nanos as u64;
        let hi = (nanos >> 64) as u64;
        let stack_addr = (&lo as *const u64 as usize) as u64;
        let seed = lo ^ hi.rotate_left(17) ^ stack_addr.rotate_left(31) ^ 0x9E37_79B9_7F4A_7C15;
        Self::new_seeded(seed)
    }

    /// Creates a deterministic session tip scheduler for tests.
    pub(crate) fn new_seeded(seed: u64) -> Self {
        let rng_state = if seed == 0 {
            0xA076_1D64_78BD_642F
        } else {
            seed
        };
        Self {
            rng_state,
            deck: Vec::new(),
            cycle_seen: BTreeSet::new(),
            last_shown_index: None,
            welcome_tip: None,
            welcome_cycled_by_user: false,
            active_tip: None,
            last_auto_shown_at: None,
            completed_turns_since_tip: 0,
            last_assistant_delta_at: None,
            wait_tip_triggered_for_run: false,
            run_negative_outcome: false,
        }
    }

    pub(crate) fn welcome_tip_index(&self) -> Option<usize> {
        self.welcome_tip
    }

    pub(crate) fn active_tip_index(&self) -> Option<usize> {
        self.active_tip.as_ref().map(|tip| tip.tip_index)
    }

    /// Ensures the Welcome screen has an eligible tip ready and reconciles the active deck
    /// when startup hydration or mid-session preference changes expand eligibility/keymap.
    pub(crate) fn ensure_welcome_tip(
        &mut self,
        keymap: &Keymap,
        eligibility: TipEligibility,
        has_timeline: bool,
    ) {
        let freshly_expanded = self.reconcile_deck(keymap, eligibility);
        let untouched_welcome = !has_timeline
            && !self.welcome_cycled_by_user
            && self.active_tip.is_none()
            && self.last_auto_shown_at.is_none();
        if untouched_welcome && freshly_expanded {
            // Startup hydration just unlocked runtime-gated tips (skills, tier, providers):
            // reset the untouched initial deck so Welcome and cycle 1 include them cleanly.
            self.deck.clear();
            self.cycle_seen.clear();
            self.last_shown_index = None;
            self.welcome_tip =
                self.draw_next_eligible(keymap, eligibility, TipContext::default(), None);
            return;
        }
        if self
            .welcome_tip
            .is_some_and(|idx| resolve_tip_index(idx, keymap, eligibility).is_some())
        {
            return;
        }
        self.welcome_tip =
            self.draw_next_eligible(keymap, eligibility, TipContext::default(), None);
    }

    /// Clears the active in-session status tip immediately (for example on `/tips off`).
    pub(crate) fn clear_active(&mut self) {
        self.active_tip = None;
    }

    /// Marks the active run as failed or cancelled so turn settlement never counts it as completed,
    /// even if user activity clears `unseen_turn_outcome` before `WaitingForInput` arrives.
    pub(crate) fn on_negative_outcome(&mut self) {
        self.run_negative_outcome = true;
        self.active_tip = None;
    }

    /// Resets per-run flags when a new active run begins (including queued follow-up turns).
    pub(crate) fn on_run_started(&mut self) {
        self.run_negative_outcome = false;
        self.wait_tip_triggered_for_run = false;
    }

    /// Clears an active wait tip and per-run wait guard when handoff distillation is cancelled.
    pub(crate) fn on_handoff_cancelled(&mut self) {
        self.active_tip = None;
        self.wait_tip_triggered_for_run = false;
        self.last_assistant_delta_at = None;
    }

    /// Resets per-run wait state on user submission and clears the active tip once [`MIN_DWELL`] passes.
    pub(crate) fn on_user_submit(&mut self, now: Instant) {
        self.wait_tip_triggered_for_run = false;
        self.run_negative_outcome = false;
        self.last_assistant_delta_at = None;
        if let Some(active) = self.active_tip.as_mut() {
            if now.saturating_duration_since(active.shown_at) >= MIN_DWELL {
                self.active_tip = None;
            } else {
                active.clear_on_dwell_expired = true;
            }
        }
    }

    /// Records a non-empty `AssistantMessageDelta` timestamp for fast-stream suppression.
    pub(crate) fn on_assistant_delta(&mut self, now: Instant) {
        self.last_assistant_delta_at = Some(now);
    }

    /// Returns `true` when an assistant delta arrived within [`QUIET_STREAM_THRESHOLD`].
    pub(crate) fn is_stream_recently_active(&self, now: Instant) -> bool {
        self.last_assistant_delta_at
            .is_some_and(|at| now.saturating_duration_since(at) < QUIET_STREAM_THRESHOLD)
    }

    /// Advances delayed dwell cleanup and checks the `>= 6s` long-wait trigger on active ticks.
    ///
    /// Returns `true` when visible tip state changed and warrants a redraw.
    pub(crate) fn on_active_tick(
        &mut self,
        input: TipScheduleInput<'_>,
        wait_elapsed: Option<Duration>,
    ) -> bool {
        let mut changed = false;
        if let Some(active) = &self.active_tip
            && active.clear_on_dwell_expired
            && input.now.saturating_duration_since(active.shown_at) >= MIN_DWELL
        {
            self.active_tip = None;
            changed = true;
        }
        if !input.show_tips
            || !input.has_timeline
            || input.suppressed
            || self.active_tip.is_some()
            || self.wait_tip_triggered_for_run
            || self.is_stream_recently_active(input.now)
        {
            return changed;
        }
        let Some(elapsed) = wait_elapsed else {
            return changed;
        };
        if elapsed < LONG_WAIT_THRESHOLD || !self.cooldown_elapsed(input.now) {
            return changed;
        }
        if let Some(index) = self.draw_next_eligible(
            input.keymap,
            input.eligibility,
            input.context,
            input.max_body_width,
        ) {
            self.active_tip = Some(ActiveStatusTip {
                tip_index: index,
                shown_at: input.now,
                clear_on_dwell_expired: false,
            });
            self.last_auto_shown_at = Some(input.now);
            self.wait_tip_triggered_for_run = true;
            self.completed_turns_since_tip = 0;
            changed = true;
        }
        changed
    }

    /// Handles `active -> WaitingForInput` turn completion, firing every [`POST_TURN_INTERVAL`]
    /// successful turns when [`TIP_COOLDOWN`] has elapsed.
    pub(crate) fn on_turn_settled(
        &mut self,
        input: TipScheduleInput<'_>,
        completed_ok: bool,
    ) -> bool {
        self.wait_tip_triggered_for_run = false;
        self.last_assistant_delta_at = None;
        let completed_ok = completed_ok && !self.run_negative_outcome;
        self.run_negative_outcome = false;
        if !completed_ok {
            return self.active_tip.take().is_some();
        }
        if let Some(active) = &self.active_tip {
            if active.clear_on_dwell_expired
                && input.now.saturating_duration_since(active.shown_at) >= MIN_DWELL
            {
                self.active_tip = None;
            } else {
                // Keep a wait tip shown during this turn calm through the idle beat.
                self.completed_turns_since_tip = 0;
                return false;
            }
        }
        self.completed_turns_since_tip = self.completed_turns_since_tip.saturating_add(1);
        if !input.show_tips
            || !input.has_timeline
            || input.suppressed
            || self.completed_turns_since_tip < POST_TURN_INTERVAL
            || !self.cooldown_elapsed(input.now)
        {
            return false;
        }
        let Some(index) = self.draw_next_eligible(
            input.keymap,
            input.eligibility,
            input.context,
            input.max_body_width,
        ) else {
            return false;
        };
        self.active_tip = Some(ActiveStatusTip {
            tip_index: index,
            shown_at: input.now,
            clear_on_dwell_expired: false,
        });
        self.last_auto_shown_at = Some(input.now);
        self.completed_turns_since_tip = 0;
        true
    }

    /// Immediately advances to the next eligible tip (for `/tips next` or status-bar click).
    pub(crate) fn cycle_now(
        &mut self,
        now: Instant,
        on_welcome: bool,
        keymap: &Keymap,
        eligibility: TipEligibility,
        context: TipContext,
        max_body_width: Option<usize>,
    ) -> Option<usize> {
        let next = self.draw_next_eligible(keymap, eligibility, context, max_body_width)?;
        if on_welcome {
            self.welcome_tip = Some(next);
            self.welcome_cycled_by_user = true;
        } else {
            self.active_tip = Some(ActiveStatusTip {
                tip_index: next,
                shown_at: now,
                clear_on_dwell_expired: false,
            });
            self.last_auto_shown_at = Some(now);
            self.completed_turns_since_tip = 0;
        }
        Some(next)
    }

    fn cooldown_elapsed(&self, now: Instant) -> bool {
        self.last_auto_shown_at
            .is_none_or(|last| now.saturating_duration_since(last) >= TIP_COOLDOWN)
    }

    fn draw_next_eligible(
        &mut self,
        keymap: &Keymap,
        eligibility: TipEligibility,
        context: TipContext,
        max_body_width: Option<usize>,
    ) -> Option<usize> {
        if max_body_width == Some(0)
            || !(0..TIP_CATALOG.len())
                .any(|idx| tip_fits_budget(idx, keymap, eligibility, max_body_width))
        {
            return None;
        }

        let _ = self.reconcile_deck(keymap, eligibility);

        if !self
            .deck
            .iter()
            .any(|&idx| tip_fits_budget(idx, keymap, eligibility, max_body_width))
        {
            self.refill_deck(keymap, eligibility);
        }

        // Prefer a context-boosted fitting tip remaining in the current deck without breaking
        // the non-repeating cycle or reshuffle-boundary anti-repeat invariants.
        let picked = if let Some(pos) = self.deck.iter().rposition(|&idx| {
            Some(idx) != self.last_shown_index
                && TIP_CATALOG[idx].matches_context(context)
                && tip_fits_budget(idx, keymap, eligibility, max_body_width)
        }) {
            self.deck.remove(pos)
        } else if let Some(pos) = self.deck.iter().rposition(|&idx| {
            Some(idx) != self.last_shown_index
                && tip_fits_budget(idx, keymap, eligibility, max_body_width)
        }) {
            self.deck.remove(pos)
        } else {
            let pos = self
                .deck
                .iter()
                .rposition(|&idx| tip_fits_budget(idx, keymap, eligibility, max_body_width))?;
            self.deck.remove(pos)
        };
        self.cycle_seen.insert(picked);
        self.last_shown_index = Some(picked);
        Some(picked)
    }

    /// Prunes newly-ineligible entries and inserts newly-eligible unseen entries into
    /// an already-started deck at random positions. Returns `true` if any entries were added.
    fn reconcile_deck(&mut self, keymap: &Keymap, eligibility: TipEligibility) -> bool {
        self.deck
            .retain(|&idx| resolve_tip_index(idx, keymap, eligibility).is_some());
        if self.deck.is_empty() && self.cycle_seen.is_empty() {
            return false;
        }
        let mut added = false;
        for idx in 0..TIP_CATALOG.len() {
            if resolve_tip_index(idx, keymap, eligibility).is_some()
                && !self.cycle_seen.contains(&idx)
                && !self.deck.contains(&idx)
            {
                let pos = (self.next_random_u64() as usize) % (self.deck.len() + 1);
                self.deck.insert(pos, idx);
                added = true;
            }
        }
        added
    }

    fn refill_deck(&mut self, keymap: &Keymap, eligibility: TipEligibility) {
        self.cycle_seen.clear();
        let mut eligible: Vec<usize> = (0..TIP_CATALOG.len())
            .filter(|&idx| resolve_tip_index(idx, keymap, eligibility).is_some())
            .collect();
        if eligible.len() > 1 {
            // Fisher-Yates shuffle over `eligible`.
            for i in (1..eligible.len()).rev() {
                let j = (self.next_random_u64() as usize) % (i + 1);
                eligible.swap(i, j);
            }
            // `draw_next_eligible` pops from the back, so ensure the first popped
            // item does not repeat `last_shown_index` across reshuffle boundaries.
            if let Some(last) = self.last_shown_index
                && eligible.last().copied() == Some(last)
            {
                let len = eligible.len();
                eligible.swap(0, len - 1);
            }
        }
        self.deck = eligible;
    }

    fn next_random_u64(&mut self) -> u64 {
        // xorshift64* — compact, deterministic, zero-dependency PRNG.
        let mut x = self.rng_state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng_state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

fn tip_fits_budget(
    index: usize,
    keymap: &Keymap,
    eligibility: TipEligibility,
    max_body_width: Option<usize>,
) -> bool {
    let Some(resolved) = resolve_tip_index(index, keymap, eligibility) else {
        return false;
    };
    max_body_width.is_none_or(|budget| {
        resolved.full.display_width <= budget || resolved.short.display_width <= budget
    })
}
