//! Turn request, budget, result, error, and interrupt contracts for [`crate::Agent`].

use super::{AgentLoopConfigError, AgentLoopStatus};
use crate::{FinalOutput, PlanError, RuntimeError, StepContext, StepInput};
use merry_core::{RuntimeJournalEvent, SessionId, SessionUsage};
use std::{fmt, time::Duration};
use thiserror::Error;

/// Default minimum wall-clock timeout applied when only `active_timeout` is set.
const MIN_DEFAULT_WALL_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Why an agent turn or active phase was interrupted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptReason {
    /// Explicit cancellation requested by the user or caller.
    UserCancel,
    /// Parent agent or coordinator redirected the run with new instructions.
    ParentRedirect,
    /// Turn exceeded its active or wall-clock timeout budget.
    Timeout,
    /// Turn exceeded its total token budget.
    TokenBudget,
    /// Host surface interrupted the active phase.
    HostInterrupt,
}

impl InterruptReason {
    /// Stable snake_case label for diagnostics, logs, and wire serialization.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UserCancel => "user_cancel",
            Self::ParentRedirect => "parent_redirect",
            Self::Timeout => "timeout",
            Self::TokenBudget => "token_budget",
            Self::HostInterrupt => "host_interrupt",
        }
    }
}

impl fmt::Display for InterruptReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Execution budgets controlling model turns, token consumption, and dual clocks.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TurnBudget {
    /// Maximum model turns permitted before blocking (can be extended up to ceiling).
    pub max_model_turns: Option<usize>,
    /// Hard upper bound for `extend_budget`; never exceeded by dynamic extensions.
    pub max_turns_ceiling: Option<usize>,
    /// Maximum total tokens allowed for this turn before tripping `TokenBudgetExceeded`.
    pub max_total_tokens: Option<u64>,
    /// Active execution timeout (paused during external waits tracked by `ExternalWaitTracker`).
    pub active_timeout: Option<Duration>,
    /// Hard wall-clock timeout across both active execution and external waits.
    pub max_wall_timeout: Option<Duration>,
}

impl TurnBudget {
    /// Sets the initial model-turn limit.
    #[must_use]
    pub const fn with_max_model_turns(mut self, max_model_turns: usize) -> Self {
        self.max_model_turns = Some(max_model_turns);
        self
    }

    /// Sets the hard ceiling for dynamic budget extensions.
    #[must_use]
    pub const fn with_max_turns_ceiling(mut self, ceiling: usize) -> Self {
        self.max_turns_ceiling = Some(ceiling);
        self
    }

    /// Sets the total token budget for this turn.
    #[must_use]
    pub const fn with_max_total_tokens(mut self, max_total_tokens: u64) -> Self {
        self.max_total_tokens = Some(max_total_tokens);
        self
    }

    /// Sets the active-time timeout (excludes tracked external waits).
    #[must_use]
    pub const fn with_active_timeout(mut self, timeout: Duration) -> Self {
        self.active_timeout = Some(timeout);
        self
    }

    /// Sets the hard wall-clock timeout across active execution and waits.
    #[must_use]
    pub const fn with_max_wall_timeout(mut self, timeout: Duration) -> Self {
        self.max_wall_timeout = Some(timeout);
        self
    }

    /// Resolves the effective wall-clock timeout: explicit `max_wall_timeout`, or
    /// `max(4 * active_timeout, 30m)` when only `active_timeout` is configured.
    #[must_use]
    pub fn effective_wall_timeout(&self) -> Option<Duration> {
        if let Some(wall) = self.max_wall_timeout {
            return Some(wall);
        }
        self.active_timeout
            .map(|active| active.saturating_mul(4).max(MIN_DEFAULT_WALL_TIMEOUT))
    }

    /// Returns the effective initial model-turn cap respecting any configured ceiling.
    #[must_use]
    pub(crate) fn effective_max_model_turns(&self) -> Option<usize> {
        match (self.max_model_turns, self.max_turns_ceiling) {
            (Some(turns), Some(ceiling)) => Some(turns.min(ceiling)),
            (Some(turns), None) => Some(turns),
            (None, Some(ceiling)) => Some(ceiling),
            (None, None) => None,
        }
    }
}

/// Request payload for starting a bounded single-turn run via [`crate::Agent`].
#[derive(Debug, Clone)]
pub struct TurnRequest {
    /// Initial user or control input for the turn.
    pub input: StepInput,
    /// Per-turn execution context (cancellation token, generation config, structured contract).
    pub context: StepContext,
    /// Optional per-turn budget override (falls back to `AgentConfig::default_budget`).
    pub budget: Option<TurnBudget>,
}

impl TurnRequest {
    /// Creates a turn request with default budget inheritance.
    #[must_use]
    pub fn new(input: StepInput, context: StepContext) -> Self {
        Self {
            input,
            context,
            budget: None,
        }
    }

    /// Attaches an explicit per-turn [`TurnBudget`].
    #[must_use]
    pub fn with_budget(mut self, budget: TurnBudget) -> Self {
        self.budget = Some(budget);
        self
    }
}

/// Terminal result of a bounded agent turn (`start_turn` / `run_turn`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentTurnResult {
    status: AgentLoopStatus,
    events: Vec<RuntimeJournalEvent>,
    model_turns_run: usize,
    final_output: Option<String>,
    final_output_json: Option<FinalOutput>,
    session_usage: Option<SessionUsage>,
}

impl AgentTurnResult {
    pub(crate) fn new(
        status: AgentLoopStatus,
        events: Vec<RuntimeJournalEvent>,
        model_turns_run: usize,
        final_output: Option<String>,
        final_output_json: Option<FinalOutput>,
        session_usage: Option<SessionUsage>,
    ) -> Self {
        Self {
            status,
            events,
            model_turns_run,
            final_output,
            final_output_json,
            session_usage,
        }
    }

    /// Final turn status.
    #[must_use]
    pub fn status(&self) -> &AgentLoopStatus {
        &self.status
    }

    /// Retained non-transient journal events in emission order.
    #[must_use]
    pub fn events(&self) -> &[RuntimeJournalEvent] {
        &self.events
    }

    /// Number of model steps started during this turn.
    #[must_use]
    pub const fn model_turns_run(&self) -> usize {
        self.model_turns_run
    }

    /// Final assistant text output when present.
    #[must_use]
    pub fn final_output(&self) -> Option<&str> {
        self.final_output.as_deref()
    }

    /// Recorded structured final output when a [`FinalOutputContract`] succeeded.
    #[must_use]
    pub fn final_output_json(&self) -> Option<&FinalOutput> {
        self.final_output_json.as_ref()
    }

    /// Latest session usage snapshot when the turn concluded.
    #[must_use]
    pub fn session_usage(&self) -> Option<&SessionUsage> {
        self.session_usage.as_ref()
    }

    /// Consumes the turn result and returns retained journal events.
    #[must_use]
    pub fn into_events(self) -> Vec<RuntimeJournalEvent> {
        self.events
    }
}

/// Typed errors returned by [`crate::Agent`], [`crate::agent::AgentRun`], and its handles.
#[derive(Debug, Error)]
pub enum AgentError {
    /// The agent run has already closed and cannot accept further commands or requests.
    #[error("agent run is closed")]
    RunClosed,
    /// Another run or active runtime operation already owns this session's permit.
    #[error("agent already has an active run for session {session_id}")]
    AlreadyRunning { session_id: SessionId },
    /// The background actor task terminated abnormally.
    #[error("agent run producer task failed: {reason}")]
    ProducerTaskFailed { reason: String },
    /// Caller attempted to advance the stream while a bridge tool batch is unresolved.
    #[error("agent run has unresolved host tool invocations")]
    ToolInvocationsPending,
    /// Caller attempted to resolve a bridge tool batch when none is pending.
    #[error("agent run has no pending host tool invocations")]
    NoPendingToolInvocations,
    /// Caller attempted to advance the stream while a bridge hook invocation is unresolved.
    #[error("agent run has an unresolved host hook invocation")]
    HookInvocationPending,
    /// Caller attempted to resolve a bridge hook invocation when none is pending.
    #[error("agent run has no pending host hook invocation")]
    NoPendingHookInvocation,
    /// Caller submitted invalid input text or payload.
    #[error("invalid agent input: {reason}")]
    InvalidInput { reason: &'static str },
    /// Referenced queued input id does not exist.
    #[error("queued agent input is unknown")]
    UnknownInput,
    /// Referenced queued input was already accepted into a model step.
    #[error("queued agent input is already accepted")]
    AlreadyAccepted,
    /// Referenced queued input was already removed.
    #[error("queued agent input is already removed")]
    AlreadyRemoved,
    /// Pending input reorder payload is invalid.
    #[error("invalid pending input order: {reason}")]
    InvalidPendingOrder { reason: &'static str },
    /// Pending input reorder payload no longer matches current queue state.
    #[error("stale pending input order: {reason}")]
    StalePendingOrder { reason: &'static str },
    /// Requested control operation requires an idle run boundary.
    #[error("operation requires an idle agent boundary")]
    RequiresIdle,
    /// Requested control operation requires an active turn in progress.
    #[error("operation requires an active turn in progress")]
    RequiresActiveTurn,
    /// Agent configuration error.
    #[error("agent configuration error: {source}")]
    Config {
        #[from]
        source: AgentLoopConfigError,
    },
    /// Plan control operation failed.
    #[error("plan control failed: {source}")]
    Plan {
        #[from]
        source: PlanError,
    },
    /// Underlying runtime error.
    #[error("runtime error: {source}")]
    Runtime {
        #[from]
        source: RuntimeError,
    },
}

impl AgentError {
    pub(crate) fn from_permit_error(error: RuntimeError) -> Self {
        match error {
            RuntimeError::StepAlreadyActive { session_id } => Self::AlreadyRunning { session_id },
            other => Self::Runtime { source: other },
        }
    }
}
