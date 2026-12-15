//! Dual active/wall budget clock backed by [`crate::runtime::ExternalWaitTracker`].

use super::TurnBudget;
use crate::{AgentLoopBlockedReason, runtime::ExternalWaitTracker};
use std::{sync::Arc, time::Duration};
use tokio::{sync::watch, time::Instant};

/// Reason a turn budget clock tripped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BudgetTrip {
    /// Active execution time (excluding tracked external waits) reached `active_timeout`.
    ActiveTimeout {
        timeout_secs: u64,
        elapsed_wall_secs: u64,
    },
    /// Total wall-clock elapsed time reached `max_wall_timeout`.
    WaitTimeout { wall_timeout_secs: u64 },
}

impl BudgetTrip {
    pub(crate) fn into_blocked_reason(self) -> AgentLoopBlockedReason {
        match self {
            Self::ActiveTimeout {
                timeout_secs,
                elapsed_wall_secs,
            } => AgentLoopBlockedReason::ActiveTimeout {
                timeout_secs,
                elapsed_wall_secs,
            },
            Self::WaitTimeout { wall_timeout_secs } => {
                AgentLoopBlockedReason::WaitTimeout { wall_timeout_secs }
            }
        }
    }
}

/// Tracks active execution time (`wall_elapsed - paused_delta`) alongside a hard wall-clock cap.
pub(crate) struct ActiveBudgetClock {
    tracker: Arc<ExternalWaitTracker>,
    wait_rx: watch::Receiver<bool>,
    wait_rx_open: bool,
    started_at: Instant,
    paused_at_start: Duration,
    active_timeout: Option<Duration>,
    wall_timeout: Option<Duration>,
    wall_deadline: Option<Instant>,
}

impl ActiveBudgetClock {
    #[must_use]
    pub(crate) fn new(tracker: Arc<ExternalWaitTracker>, budget: &TurnBudget) -> Self {
        let mut wait_rx = tracker.subscribe();
        let _ = *wait_rx.borrow_and_update();
        let (now, paused_at_start, _) = tracker.paused_snapshot();
        let active_timeout = budget.active_timeout;
        let wall_timeout = budget.effective_wall_timeout();
        let wall_deadline = wall_timeout.and_then(|d| now.checked_add(d));
        Self {
            tracker,
            wait_rx,
            wait_rx_open: true,
            started_at: now,
            paused_at_start,
            active_timeout,
            wall_timeout,
            wall_deadline,
        }
    }

    /// Returns true if either active or wall-clock timeout enforcement is enabled.
    #[must_use]
    pub(crate) fn is_armed(&self) -> bool {
        self.active_timeout.is_some() || self.wall_deadline.is_some()
    }

    /// Waits until either the active budget or hard wall-clock budget is exhausted.
    ///
    /// When both expire at the same instant, `ActiveTimeout` takes precedence over `WaitTimeout`.
    /// If neither timeout is configured, remains pending indefinitely.
    pub(crate) async fn wait_for_trip(&mut self) -> BudgetTrip {
        if !self.is_armed() {
            return std::future::pending().await;
        }

        loop {
            if self.wait_rx_open && self.wait_rx.has_changed().unwrap_or(false) {
                let _ = *self.wait_rx.borrow_and_update();
            }

            let (now, paused_total, is_waiting) = self.tracker.paused_snapshot();
            let wall_elapsed = now.saturating_duration_since(self.started_at);
            let paused_delta = paused_total.saturating_sub(self.paused_at_start);
            let active_elapsed = wall_elapsed.saturating_sub(paused_delta);
            let active_remaining = self
                .active_timeout
                .map(|limit| limit.saturating_sub(active_elapsed));

            if let Some(remaining) = active_remaining
                && remaining.is_zero()
            {
                return BudgetTrip::ActiveTimeout {
                    timeout_secs: self.active_timeout.map_or(0, display_secs),
                    elapsed_wall_secs: wall_elapsed.as_secs(),
                };
            }

            if let Some(wall_deadline) = self.wall_deadline
                && now >= wall_deadline
            {
                return BudgetTrip::WaitTimeout {
                    wall_timeout_secs: self.wall_timeout.map_or(0, display_secs),
                };
            }

            let active_deadline = if is_waiting {
                None
            } else {
                active_remaining.and_then(|remaining| now.checked_add(remaining))
            };
            let next_deadline = match (active_deadline, self.wall_deadline) {
                (Some(a), Some(w)) => Some(a.min(w)),
                (Some(a), None) => Some(a),
                (None, Some(w)) => Some(w),
                (None, None) => None,
            };

            let sleep = sleep_until_opt(next_deadline);
            tokio::pin!(sleep);

            tokio::select! {
                biased;
                changed = self.wait_rx.changed(), if self.wait_rx_open => {
                    match changed {
                        Ok(()) => {
                            let _ = *self.wait_rx.borrow_and_update();
                        }
                        Err(_) => {
                            self.wait_rx_open = false;
                        }
                    }
                }
                () = &mut sleep => {}
            }
        }
    }
}

fn display_secs(duration: Duration) -> u64 {
    if duration.is_zero() {
        0
    } else {
        duration.as_secs().max(1)
    }
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}
