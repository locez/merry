//! Tree-shared deadlock-free concurrency slot pool and per-child slot lease controller.
//!
//! Coordinates `max_threads` execution slots across an entire fractal subagent tree
//! (`depth = 0 -> 1 -> 2 -> ...`) using a single FIFO [`tokio::sync::Semaphore`]:
//! - Root (`depth == 0`) holds zero execution slots.
//! - Every active subagent (`Queued` or `Running`) reserves 1 unit from the tree-wide
//!   active safety valve ([`TREE_ACTIVE_SAFETY_VALVE`]).
//! - When a batch has `0 < batch_max_concurrency < tasks.len()`, permits are ALWAYS
//!   acquired in strict lock order: **batch semaphore first, tree semaphore second**.
//! - A batch permit is held for the child's entire `run_epoch` and NEVER yielded while
//!   waiting on descendants (no cross-batch cycle is possible because descendants form
//!   new child batches).
//! - Only the tree permit is yielded while a parent subagent waits on children
//!   (`wait_subagents` / `wait_for_active_subagents`), guarded by `yield_count: usize`
//!   so concurrent `wait_subagents` calls never double-release.
//! - Dynamic `update_policy` shrink records uncollected deficit in `shrink_debt`, which
//!   is ONLY paid via `permit.forget()` on permanent slot release (never on temporary
//!   wait yield), and dynamic expand offsets `shrink_debt` first and awaits a drop-safe
//!   `StartupSettled` barrier for `min(net_add, waiting_on_sem)` promoted children.

use crate::runtime::{ExternalWaitGuard, ExternalWaitTracker};
use std::sync::{
    Arc, Mutex as StdMutex, PoisonError,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

/// Tree-shared monotonic settlement counter sender bumped whenever any descendant
/// reaches a terminal state, cancels, or rolls back a wake claim.
pub type TreeSettleSender = tokio::sync::watch::Sender<u64>;

/// Tree-wide safety valve capping simultaneously active (`Queued` + `Running`)
/// subagents across all depths of one root session tree.
pub(crate) const TREE_ACTIVE_SAFETY_VALVE: usize = 64;

#[derive(Debug)]
struct PoolResizeState {
    configured_max_threads: usize,
    shrink_debt: usize,
    /// Queued startup tasks currently waiting to acquire their initial tree permit.
    waiting_on_sem: usize,
    /// Queued startup tasks not yet settled (`WaitingForPermit` + `AcquiredSettling`).
    pending_startup: usize,
    /// Monotonic count of startup-waiter tasks that finished startup settlement
    /// (`Queued -> Running` + `factory`, or cancelled/failed before running).
    startup_settled_seq: u64,
}

#[derive(Debug)]
struct TreeSlotPoolInner {
    semaphore: Arc<Semaphore>,
    state: StdMutex<PoolResizeState>,
    settled_notify: Notify,
    active_agents: AtomicUsize,
}

/// Distinguishes initial startup waiters (tracked by `TreeWaiterGuard` for
/// `resize` expand barriers) from non-startup permit acquisitions (`HotWake`,
/// `ColdWake`, and yielded parent slot reacquire).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TreeAcquireKind {
    StartupWaiter,
    NonStartup,
}

/// Temporarily lent parent tree execution permit.
///
/// Unlike [`TreeSlotPermit`], dropping [`LentTreeSlotPermit`] ALWAYS performs a
/// temporary yield (`yield_temporarily()`), never deducting `shrink_debt`. It
/// converts into a permanent child [`TreeSlotPermit`] only once a child is
/// actually committed to run.
#[derive(Debug)]
pub(crate) struct LentTreeSlotPermit {
    permit: Option<TreeSlotPermit>,
}

impl LentTreeSlotPermit {
    pub(crate) fn into_child_permit(mut self) -> TreeSlotPermit {
        self.permit
            .take()
            .expect("LentTreeSlotPermit holds permit until consumed or dropped")
    }
}

impl Drop for LentTreeSlotPermit {
    fn drop(&mut self) {
        if let Some(permit) = self.permit.take() {
            permit.yield_temporarily();
        }
    }
}

/// Tree execution permit held across pre-commit wake preparation (`HotWake`/`ColdWake`).
#[derive(Debug)]
pub(crate) enum ClaimedWakePermit {
    Lent(LentTreeSlotPermit),
    Fresh(TreeSlotPermit),
}

impl ClaimedWakePermit {
    pub(crate) fn into_slot_controller(self, pool: Arc<TreeSlotPool>) -> Arc<ChildSlotController> {
        let permit = match self {
            Self::Lent(lent) => lent.into_child_permit(),
            Self::Fresh(permit) => permit,
        };
        ChildSlotController::new(pool, None, permit)
    }

    pub(crate) fn into_unused_lent(self) -> Option<LentTreeSlotPermit> {
        match self {
            Self::Lent(lent) => Some(lent),
            Self::Fresh(permit) => {
                drop(permit);
                None
            }
        }
    }
}

/// Tree-shared concurrency coordinator for all subagent layers under one root session.
#[derive(Debug)]
pub struct TreeSlotPool {
    inner: TreeSlotPoolInner,
}

impl TreeSlotPool {
    /// Creates a fresh tree-shared slot pool with `max_threads` execution permits.
    #[must_use]
    pub fn new(max_threads: usize) -> Self {
        Self {
            inner: TreeSlotPoolInner {
                semaphore: Arc::new(Semaphore::new(max_threads)),
                state: StdMutex::new(PoolResizeState {
                    configured_max_threads: max_threads,
                    shrink_debt: 0,
                    waiting_on_sem: 0,
                    pending_startup: 0,
                    startup_settled_seq: 0,
                }),
                settled_notify: Notify::new(),
                active_agents: AtomicUsize::new(0),
            },
        }
    }

    /// Attempts to reserve 1 slot in the tree-wide active safety valve (`< 64`).
    pub(crate) fn try_reserve_active(self: &Arc<Self>) -> Option<TreeActiveGuard> {
        let mut current = self.inner.active_agents.load(Ordering::Acquire);
        loop {
            if current >= TREE_ACTIVE_SAFETY_VALVE {
                return None;
            }
            match self.inner.active_agents.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(TreeActiveGuard {
                        pool: Arc::clone(self),
                    });
                }
                Err(actual) => current = actual,
            }
        }
    }

    /// Reserves 1 unit in the tree-wide active counter without applying the spawn
    /// safety valve (used when waking an existing persisted/terminal child).
    pub(crate) fn reserve_active_for_wake(self: &Arc<Self>) -> TreeActiveGuard {
        self.inner.active_agents.fetch_add(1, Ordering::AcqRel);
        TreeActiveGuard {
            pool: Arc::clone(self),
        }
    }

    /// Current active (`Queued` + `Running`) subagent count across the entire tree.
    #[cfg(test)]
    pub(crate) fn active_agent_count(&self) -> usize {
        self.inner.active_agents.load(Ordering::Acquire)
    }

    /// Current uncollected shrink debt (for testing invariants).
    #[cfg(test)]
    pub(crate) fn shrink_debt_for_test(&self) -> usize {
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .shrink_debt
    }

    /// Atomically attempts to acquire one tree execution permit without bypassing
    /// already-queued FIFO startup waiters.
    pub(crate) fn try_acquire_tree(self: &Arc<Self>) -> Option<TreeSlotPermit> {
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.waiting_on_sem > 0
            && self.inner.semaphore.available_permits() <= state.waiting_on_sem
        {
            return None;
        }
        Arc::clone(&self.inner.semaphore)
            .try_acquire_owned()
            .ok()
            .map(|permit| TreeSlotPermit {
                pool: Arc::clone(self),
                permit: Some(permit),
            })
    }

    /// Synchronously registers a queued startup waiter BEFORE spawning its task so
    /// immediate `update_policy` expansion on a `current_thread` runtime sees it.
    pub(crate) fn register_startup_waiter(self: &Arc<Self>) -> TreeWaiterGuard {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.waiting_on_sem = state.waiting_on_sem.saturating_add(1);
        state.pending_startup = state.pending_startup.saturating_add(1);
        TreeWaiterGuard {
            pool: Arc::clone(self),
            waiting_on_sem: true,
            settled: false,
        }
    }

    /// Cancellably acquires one tree execution permit from the shared FIFO semaphore.
    ///
    /// Holds an [`ExternalWaitGuard`] while waiting when `wait_tracker` is supplied so
    /// slot contention never burns a child's `active_timeout` budget.
    pub(crate) async fn acquire_tree_cancellable(
        self: &Arc<Self>,
        token: &CancellationToken,
        session_token: Option<&CancellationToken>,
        wait_tracker: Option<&Arc<ExternalWaitTracker>>,
        kind: TreeAcquireKind,
    ) -> Option<TreeSlotPermit> {
        if token.is_cancelled() || session_token.is_some_and(CancellationToken::is_cancelled) {
            return None;
        }
        let _wait_guard = wait_tracker.map(ExternalWaitGuard::enter);
        let acquire = Arc::clone(&self.inner.semaphore).acquire_owned();
        tokio::pin!(acquire);
        let permit = match session_token {
            Some(session_token) => tokio::select! {
                biased;
                () = token.cancelled() => return None,
                () = session_token.cancelled() => return None,
                res = &mut acquire => res.ok()?,
            },
            None => tokio::select! {
                biased;
                () = token.cancelled() => return None,
                res = &mut acquire => res.ok()?,
            },
        };
        if kind == TreeAcquireKind::NonStartup {
            // If a non-startup waiter sat ahead of queued startup waiters in the
            // shared FIFO semaphore and consumed a permit added by `resize()`,
            // advance the expand progress counter so `resize()` cannot deadlock.
            let notify = {
                let mut state = self
                    .inner
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if state.waiting_on_sem > 0 {
                    state.startup_settled_seq = state.startup_settled_seq.saturating_add(1);
                    true
                } else {
                    false
                }
            };
            if notify {
                self.inner.settled_notify.notify_waiters();
            }
        }
        Some(TreeSlotPermit {
            pool: Arc::clone(self),
            permit: Some(permit),
        })
    }

    /// Dynamically resizes `max_threads` without killing running subagents.
    ///
    /// - Shrink (`new < old`): reclaims idle permits immediately via `try_acquire() + forget()`,
    ///   recording any remaining deficit in `shrink_debt` to be paid only on permanent release.
    /// - Expand (`new > old`): offsets `shrink_debt` first; for `net_add > 0`, calls
    ///   `add_permits(net_add)` and awaits the drop-safe `StartupSettled` barrier for
    ///   `min(net_add, waiting_on_sem)` promoted tasks to complete `Queued -> Running` + `factory`.
    pub(crate) async fn resize(&self, new_max_threads: usize) {
        let wait_goal = {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let old = state.configured_max_threads;
            if new_max_threads == old {
                None
            } else if new_max_threads < old {
                state.configured_max_threads = new_max_threads;
                let mut deficit = old - new_max_threads;
                while deficit > 0 {
                    if let Ok(permit) = self.inner.semaphore.try_acquire() {
                        permit.forget();
                        deficit -= 1;
                    } else {
                        break;
                    }
                }
                state.shrink_debt = state.shrink_debt.saturating_add(deficit);
                None
            } else {
                state.configured_max_threads = new_max_threads;
                let diff = new_max_threads - old;
                let offset = state.shrink_debt.min(diff);
                state.shrink_debt -= offset;
                let net_add = diff - offset;
                if net_add > 0 {
                    let target = net_add.min(state.waiting_on_sem);
                    let goal_seq = state.startup_settled_seq.saturating_add(target as u64);
                    self.inner.semaphore.add_permits(net_add);
                    (target > 0).then_some(goal_seq)
                } else {
                    None
                }
            }
        };

        let Some(goal_seq) = wait_goal else {
            return;
        };

        loop {
            let notified = self.inner.settled_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let done = {
                let state = self
                    .inner
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                state.startup_settled_seq >= goal_seq || state.pending_startup == 0
            };
            if done {
                return;
            }
            notified.as_mut().await;
        }
    }

    fn release_permanent_permit(&self, permit: OwnedSemaphorePermit) {
        let consume_for_shrink = {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if state.shrink_debt > 0 {
                state.shrink_debt -= 1;
                true
            } else {
                false
            }
        };
        if consume_for_shrink {
            permit.forget();
        } else {
            drop(permit);
        }
    }

    /// Reclaims any idle semaphore permits against outstanding `shrink_debt`
    /// when a child permanently exits while its tree permit was yielded.
    fn reclaim_shrink_debt_if_idle(&self) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while state.shrink_debt > 0 {
            if let Ok(permit) = self.inner.semaphore.try_acquire() {
                permit.forget();
                state.shrink_debt -= 1;
            } else {
                break;
            }
        }
    }
}

/// RAII guard for one active (`Queued` or `Running`) subagent under [`TREE_ACTIVE_SAFETY_VALVE`].
#[derive(Debug)]
pub(crate) struct TreeActiveGuard {
    pool: Arc<TreeSlotPool>,
}

impl Drop for TreeActiveGuard {
    fn drop(&mut self) {
        self.pool.inner.active_agents.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Owned tree execution permit distinguishing temporary wait yields from permanent release.
///
/// Dropping [`TreeSlotPermit`] performs a **permanent release** (deducting `shrink_debt` via
/// `permit.forget()` when present). Calling [`Self::yield_temporarily`] returns the permit to
/// the semaphore without deducting `shrink_debt`.
#[derive(Debug)]
pub(crate) struct TreeSlotPermit {
    pool: Arc<TreeSlotPool>,
    permit: Option<OwnedSemaphorePermit>,
}

impl TreeSlotPermit {
    /// Returns this permit to the shared semaphore for a temporary parent wait yield
    /// without ever deducting `shrink_debt`.
    pub(crate) fn yield_temporarily(mut self) {
        if let Some(permit) = self.permit.take() {
            drop(permit);
        }
    }
}

impl Drop for TreeSlotPermit {
    fn drop(&mut self) {
        if let Some(permit) = self.permit.take() {
            self.pool.release_permanent_permit(permit);
        }
    }
}

/// Drop-safe barrier guard for a queued child waiting to complete `Queued -> Running` + `factory`.
#[derive(Debug)]
pub(crate) struct TreeWaiterGuard {
    pool: Arc<TreeSlotPool>,
    waiting_on_sem: bool,
    settled: bool,
}

impl TreeWaiterGuard {
    /// Marks that this waiter acquired its tree permit and is now constructing its child.
    pub(crate) fn mark_acquired(&mut self) {
        if self.waiting_on_sem {
            self.waiting_on_sem = false;
            let mut state = self
                .pool
                .inner
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.waiting_on_sem = state.waiting_on_sem.saturating_sub(1);
        }
    }

    /// Explicitly marks startup settlement complete (idempotent with `Drop`).
    pub(crate) fn finish(mut self) {
        self.settle_once();
    }

    fn settle_once(&mut self) {
        if self.settled {
            return;
        }
        self.settled = true;
        let mut state = self
            .pool
            .inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.waiting_on_sem {
            self.waiting_on_sem = false;
            state.waiting_on_sem = state.waiting_on_sem.saturating_sub(1);
        }
        state.pending_startup = state.pending_startup.saturating_sub(1);
        state.startup_settled_seq = state.startup_settled_seq.saturating_add(1);
        drop(state);
        self.pool.inner.settled_notify.notify_waiters();
    }
}

impl Drop for TreeWaiterGuard {
    fn drop(&mut self) {
        self.settle_once();
    }
}

#[derive(Debug)]
struct SlotLeaseState {
    batch_permit: Option<OwnedSemaphorePermit>,
    tree_permit: Option<TreeSlotPermit>,
    yield_count: usize,
    released: bool,
}

/// Per-child execution slot controller attached to a child `Runtime` for one `run_epoch`.
///
/// Holds the child's optional batch permit for the entire epoch (never yielded while
/// waiting on children) and manages nested async tree-permit yields via `yield_count`.
#[derive(Debug)]
pub(crate) struct ChildSlotController {
    pool: Arc<TreeSlotPool>,
    state: StdMutex<SlotLeaseState>,
    reacquire_lock: tokio::sync::Mutex<()>,
}

impl ChildSlotController {
    /// Creates a live slot controller owning an initial `(batch, tree)` permit pair.
    pub(crate) fn new(
        pool: Arc<TreeSlotPool>,
        batch_permit: Option<OwnedSemaphorePermit>,
        tree_permit: TreeSlotPermit,
    ) -> Arc<Self> {
        Arc::new(Self {
            pool,
            state: StdMutex::new(SlotLeaseState {
                batch_permit,
                tree_permit: Some(tree_permit),
                yield_count: 0,
                released: false,
            }),
            reacquire_lock: tokio::sync::Mutex::new(()),
        })
    }

    /// Yields this child's tree permit on the `0 -> 1` transition of `yield_count`.
    /// Concurrent nested yields increment `yield_count` without double-releasing.
    pub(crate) fn begin_yield(self: &Arc<Self>) -> TreeSlotYieldGuard {
        let to_yield = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.yield_count = state.yield_count.saturating_add(1);
            if state.yield_count == 1 && !state.released {
                state.tree_permit.take()
            } else {
                None
            }
        };
        if let Some(permit) = to_yield {
            permit.yield_temporarily();
        }
        TreeSlotYieldGuard {
            controller: Arc::clone(self),
            completed: false,
        }
    }

    /// Takes this child's tree permit on `0 -> 1` to lend directly to the first child
    /// task in a synchronous `spawn(..., wait != none)` batch (preventing sibling theft
    /// or spurious `limit_behavior = fail` rejection at `max_threads = 1`).
    pub(crate) fn begin_yield_or_lend(
        self: &Arc<Self>,
    ) -> (TreeSlotYieldGuard, Option<LentTreeSlotPermit>) {
        let lent = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.yield_count = state.yield_count.saturating_add(1);
            if state.yield_count == 1 && !state.released {
                state.tree_permit.take().map(|permit| LentTreeSlotPermit {
                    permit: Some(permit),
                })
            } else {
                None
            }
        };
        (
            TreeSlotYieldGuard {
                controller: Arc::clone(self),
                completed: false,
            },
            lent,
        )
    }

    /// Permanently releases both the batch permit and any held tree permit at the end
    /// of this child's `run_epoch`, applying `shrink_debt` deduction cleanly.
    pub(crate) fn release_permanently(&self) {
        let (batch_permit, tree_permit, exited_while_yielded) = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.released {
                return;
            }
            state.released = true;
            let batch_permit = state.batch_permit.take();
            let tree_permit = state.tree_permit.take();
            let exited_while_yielded = tree_permit.is_none();
            (batch_permit, tree_permit, exited_while_yielded)
        };
        drop(batch_permit);
        drop(tree_permit);
        if exited_while_yielded {
            self.pool.reclaim_shrink_debt_if_idle();
        }
    }

    #[cfg(test)]
    pub(crate) fn yield_count_for_test(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .yield_count
    }

    #[cfg(test)]
    pub(crate) fn holds_tree_permit_for_test(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .tree_permit
            .is_some()
    }
}

impl Drop for ChildSlotController {
    fn drop(&mut self) {
        self.release_permanently();
    }
}

/// Explicit async guard for one active wait-yield scope on [`ChildSlotController`].
///
/// Dropping without calling [`Self::finish_and_reacquire`] decrements `yield_count`
/// without reacquiring (used on cancellation, error, or turn termination).
pub(crate) struct TreeSlotYieldGuard {
    controller: Arc<ChildSlotController>,
    completed: bool,
}

impl TreeSlotYieldGuard {
    /// Restores an unused lent permit directly into the parent controller on `1 -> 0`
    /// (for example when 0 tasks were admitted in a `spawn(..., wait != none)` call).
    pub(crate) fn restore_lent_permit(mut self, lent: LentTreeSlotPermit) {
        self.completed = true;
        let permit = lent.into_child_permit();
        let leftover = {
            let mut state = self
                .controller
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.yield_count = state.yield_count.saturating_sub(1);
            if !state.released && state.yield_count == 0 && state.tree_permit.is_none() {
                state.tree_permit = Some(permit);
                None
            } else {
                Some((permit, state.released))
            }
        };
        if let Some((permit, released)) = leftover {
            if released {
                drop(permit);
            } else {
                permit.yield_temporarily();
            }
        }
    }

    /// Completes this wait scope without reacquiring a tree permit (terminal/cancel exit).
    pub(crate) fn finish_without_reacquire(mut self) {
        self.completed = true;
        let mut state = self
            .controller
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.yield_count = state.yield_count.saturating_sub(1);
    }

    /// Completes this wait scope and, on the `1 -> 0` transition, cancellably reacquires
    /// a tree execution permit while holding [`ExternalWaitGuard`].
    ///
    /// Returns `true` if the child now holds (or doesn't yet need) its tree permit and
    /// may resume execution, or `false` if cancelled while waiting for a tree permit.
    pub(crate) async fn finish_and_reacquire(
        mut self,
        cancel_token: &CancellationToken,
        wait_tracker: Option<&Arc<ExternalWaitTracker>>,
    ) -> bool {
        self.completed = true;
        let needs_reacquire = {
            let mut state = self
                .controller
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.yield_count = state.yield_count.saturating_sub(1);
            !state.released && state.yield_count == 0 && state.tree_permit.is_none()
        };
        if !needs_reacquire {
            return !cancel_token.is_cancelled();
        }

        let _reacquire_guard = self.controller.reacquire_lock.lock().await;
        let still_needed = {
            let state = self
                .controller
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            !state.released && state.yield_count == 0 && state.tree_permit.is_none()
        };
        if !still_needed {
            return !cancel_token.is_cancelled();
        }
        let Some(permit) = self
            .controller
            .pool
            .acquire_tree_cancellable(
                cancel_token,
                None,
                wait_tracker,
                TreeAcquireKind::NonStartup,
            )
            .await
        else {
            return false;
        };
        let leftover = {
            let mut state = self
                .controller
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !state.released && state.yield_count == 0 && state.tree_permit.is_none() {
                state.tree_permit = Some(permit);
                None
            } else {
                Some((permit, state.released))
            }
        };
        if let Some((permit, released)) = leftover {
            if released {
                drop(permit);
                return false;
            }
            permit.yield_temporarily();
            return !cancel_token.is_cancelled();
        }
        true
    }
}

impl Drop for TreeSlotYieldGuard {
    fn drop(&mut self) {
        if !self.completed {
            self.completed = true;
            let mut state = self
                .controller
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.yield_count = state.yield_count.saturating_sub(1);
        }
    }
}
