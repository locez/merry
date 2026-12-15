use merry_llm::ModelRetryEvent;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::watch, time::Instant};

#[derive(Debug, Default)]
struct WaitTrackerState {
    active_waits: usize,
    pause_started_at: Option<Instant>,
    accumulated_paused: Duration,
}

/// Tracks active external waits (permission review, provider retry backoff,
/// subagent waiting) so active-time budgets pause precisely without leaking on cancel/panic.
#[derive(Debug)]
pub(crate) struct ExternalWaitTracker {
    state: Mutex<WaitTrackerState>,
    waiting_tx: watch::Sender<bool>,
}

impl ExternalWaitTracker {
    #[must_use]
    pub(crate) fn new() -> Self {
        let (waiting_tx, _rx) = watch::channel(false);
        Self {
            state: Mutex::new(WaitTrackerState::default()),
            waiting_tx,
        }
    }

    /// Subscribes to external-wait state transitions (`true` means paused in external wait).
    #[must_use]
    pub(crate) fn subscribe(&self) -> watch::Receiver<bool> {
        self.waiting_tx.subscribe()
    }

    /// Samples `Instant::now()` under the lock and returns `(now, total_paused_duration, is_waiting)`.
    #[must_use]
    pub(crate) fn paused_snapshot(&self) -> (Instant, Duration, bool) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        let in_flight = state.pause_started_at.map_or(Duration::ZERO, |started| {
            now.saturating_duration_since(started)
        });
        (
            now,
            state.accumulated_paused.saturating_add(in_flight),
            state.active_waits > 0,
        )
    }

    fn increment(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.active_waits == 0 {
            state.pause_started_at = Some(Instant::now());
            let _ = self.waiting_tx.send(true);
        }
        state.active_waits = state.active_waits.saturating_add(1);
    }

    fn decrement(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        debug_assert!(
            state.active_waits > 0,
            "ExternalWaitTracker active_waits underflow"
        );
        state.active_waits = state.active_waits.saturating_sub(1);
        if state.active_waits == 0 {
            if let Some(started) = state.pause_started_at.take() {
                let elapsed = Instant::now().saturating_duration_since(started);
                state.accumulated_paused = state.accumulated_paused.saturating_add(elapsed);
            }
            let _ = self.waiting_tx.send(false);
        }
    }
}

impl Default for ExternalWaitTracker {
    fn default() -> Self {
        Self::new()
    }
}

/// RAII guard marking an active external wait on [`ExternalWaitTracker`].
#[derive(Debug)]
pub(crate) struct ExternalWaitGuard {
    tracker: Arc<ExternalWaitTracker>,
}

impl ExternalWaitGuard {
    #[must_use]
    pub(crate) fn enter(tracker: &Arc<ExternalWaitTracker>) -> Self {
        tracker.increment();
        Self {
            tracker: Arc::clone(tracker),
        }
    }
}

impl Drop for ExternalWaitGuard {
    fn drop(&mut self) {
        self.tracker.decrement();
    }
}

/// Synchronizes a retry-backoff wait guard against provider retry lifecycle events.
///
/// Only the scheduled backoff delay pauses active time; `AttemptStarted` releases
/// the guard immediately so HTTP TTFB counts against the active budget.
pub(crate) fn sync_retry_wait_guard(
    tracker: &Arc<ExternalWaitTracker>,
    guard: &mut Option<ExternalWaitGuard>,
    event: &ModelRetryEvent,
) {
    match event {
        ModelRetryEvent::RetryScheduled { .. } => {
            if guard.is_none() {
                *guard = Some(ExternalWaitGuard::enter(tracker));
            }
        }
        ModelRetryEvent::AttemptStarted { .. } | ModelRetryEvent::RetryExhausted { .. } => {
            *guard = None;
        }
    }
}
