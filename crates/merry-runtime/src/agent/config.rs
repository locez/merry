//! Configuration, status, blocked-reason, and message contracts for [`crate::Agent`].

use crate::{FinalOutputContract, HookInvocation};
use merry_core::{ErrorInfo, PendingToolCallBatch, RuntimeEvent, ToolCallId, ToolName};
use std::num::NonZeroUsize;
use thiserror::Error;

/// Generic SDK/runtime default for one top-level agent turn.
pub const DEFAULT_AGENT_LOOP_MAX_MODEL_TURNS: usize = 128;
pub(crate) const DEFAULT_DOOM_LOOP_NUDGE_THRESHOLD: u32 = 3;
pub(crate) const DEFAULT_DOOM_LOOP_ABORT_THRESHOLD: u32 = 5;
pub(crate) const DEFAULT_MAX_LENGTH_CONTINUATIONS: u32 = 2;

/// Stable runtime-assigned identifier for one pending queued agent input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct QueuedInputId(u64);

impl QueuedInputId {
    /// Constructs an id from its raw integer representation.
    #[must_use]
    pub const fn from_u64(value: u64) -> Self {
        Self(value)
    }

    /// Returns the raw integer representation of this id.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

/// Retry policy for application-level structured final-output decoding.
///
/// A retry is another model continuation in the same runtime session. The
/// failed final-output call is recorded as a failed tool result before the
/// continuation is started, so the model receives an actionable failure and
/// the session remains resume-safe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StructuredOutputRetryPolicy {
    max_retries: usize,
}

impl StructuredOutputRetryPolicy {
    /// Creates a policy with the supplied number of retries after the first
    /// structured-output attempt.
    #[must_use]
    pub const fn new(max_retries: usize) -> Self {
        Self { max_retries }
    }

    /// Returns a policy that does not retry a failed structured output.
    #[must_use]
    pub const fn disabled() -> Self {
        Self::new(0)
    }

    /// Returns the maximum number of retries after the first attempt.
    #[must_use]
    pub const fn max_retries(self) -> usize {
        self.max_retries
    }
}

impl Default for StructuredOutputRetryPolicy {
    fn default() -> Self {
        Self::disabled()
    }
}

/// Model-turn budget and structured-output policy for a bounded agent turn.
///
/// `max_model_turns` bounds the number of model turns started by one turn.
/// Context compaction may happen within the turn, but it does not reset this
/// control-flow and cost budget.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentLoopConfig {
    max_model_turns: NonZeroUsize,
    final_output_contract: Option<FinalOutputContract>,
    structured_output_retry_policy: StructuredOutputRetryPolicy,
    doom_loop_nudge_threshold: Option<u32>,
    doom_loop_abort_threshold: Option<u32>,
    max_length_continuations: u32,
}

impl AgentLoopConfig {
    /// Creates loop configuration with a non-zero model-turn budget.
    pub fn new(max_model_turns: usize) -> Result<Self, AgentLoopConfigError> {
        let Some(max_model_turns) = NonZeroUsize::new(max_model_turns) else {
            return Err(AgentLoopConfigError::MaxModelTurnsMustBeNonZero);
        };

        Ok(Self {
            max_model_turns,
            final_output_contract: None,
            structured_output_retry_policy: StructuredOutputRetryPolicy::default(),
            doom_loop_nudge_threshold: Some(DEFAULT_DOOM_LOOP_NUDGE_THRESHOLD),
            doom_loop_abort_threshold: Some(DEFAULT_DOOM_LOOP_ABORT_THRESHOLD),
            max_length_continuations: DEFAULT_MAX_LENGTH_CONTINUATIONS,
        })
    }

    /// Maximum number of model turns this turn may start.
    #[must_use]
    pub fn max_model_turns(&self) -> usize {
        self.max_model_turns.get()
    }

    /// Adds a runtime-owned structured final-output contract.
    #[must_use]
    pub fn with_final_output_contract(mut self, contract: FinalOutputContract) -> Self {
        self.final_output_contract = Some(contract);
        self
    }

    /// Borrows the configured structured final-output contract.
    #[must_use]
    pub fn final_output_contract(&self) -> Option<&FinalOutputContract> {
        self.final_output_contract.as_ref()
    }

    /// Sets retries for an application-level structured-output decoder.
    #[must_use]
    pub fn with_structured_output_retry_policy(
        mut self,
        policy: StructuredOutputRetryPolicy,
    ) -> Self {
        self.structured_output_retry_policy = policy;
        self
    }

    /// Returns the structured-output retry policy.
    #[must_use]
    pub fn structured_output_retry_policy(&self) -> StructuredOutputRetryPolicy {
        self.structured_output_retry_policy
    }

    /// Sets the consecutive tool-failure threshold for injecting a loop-control nudge (`None` disables).
    #[must_use]
    pub const fn with_doom_loop_nudge_threshold(mut self, threshold: Option<u32>) -> Self {
        self.doom_loop_nudge_threshold = threshold;
        self
    }

    /// Returns the consecutive tool-failure threshold for injecting a loop-control nudge.
    #[must_use]
    pub const fn doom_loop_nudge_threshold(&self) -> Option<u32> {
        self.doom_loop_nudge_threshold
    }

    /// Sets the consecutive tool-failure threshold for aborting the loop (`None` disables).
    #[must_use]
    pub const fn with_doom_loop_abort_threshold(mut self, threshold: Option<u32>) -> Self {
        self.doom_loop_abort_threshold = threshold;
        self
    }

    /// Returns the consecutive tool-failure threshold for aborting the loop.
    #[must_use]
    pub const fn doom_loop_abort_threshold(&self) -> Option<u32> {
        self.doom_loop_abort_threshold
    }

    /// Sets the maximum bounded continuations after `FinishReason::Length` (`0` disables).
    #[must_use]
    pub const fn with_max_length_continuations(mut self, max: u32) -> Self {
        self.max_length_continuations = max;
        self
    }

    /// Returns the maximum bounded continuations after `FinishReason::Length`.
    #[must_use]
    pub const fn max_length_continuations(&self) -> u32 {
        self.max_length_continuations
    }
}

impl Default for AgentLoopConfig {
    fn default() -> Self {
        Self::new(DEFAULT_AGENT_LOOP_MAX_MODEL_TURNS)
            .expect("default agent loop model-turn budget is non-zero")
    }
}

/// Invalid agent loop configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum AgentLoopConfigError {
    /// A turn without a model-turn budget would either do no useful work or
    /// hide a caller configuration mistake.
    #[error("agent loop max_model_turns must be greater than zero")]
    MaxModelTurnsMustBeNonZero,
    /// A single turn received its final-output contract from both public input
    /// paths. Silent precedence would make structured-output behavior depend
    /// on which entry point constructed the turn.
    #[error("agent loop final-output contract was configured more than once")]
    FinalOutputContractConfiguredTwice,
    /// Explicit native response-format structured output cannot be combined with
    /// regular registered tools.
    #[error(
        "structured output mode {mode:?} cannot be combined with registered tools; use Tool or Auto mode"
    )]
    NativeStructuredOutputWithTools { mode: crate::StructuredOutputMode },
}

/// Terminal or blocked status for an agent turn.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentLoopStatus {
    /// The provider returned a final completed step.
    Completed,
    /// The runtime emitted a failed event.
    Failed { diagnostic: ErrorInfo },
    /// The runtime emitted a cancelled event, or turn execution was
    /// cancelled before producing a durable result.
    Cancelled { diagnostic: ErrorInfo },
    /// The turn stopped because policy or execution budgets prevented continuation.
    Blocked { reason: AgentLoopBlockedReason },
    /// A lifecycle hook intentionally stopped the turn cleanly.
    StoppedByHook {
        /// Hook point that requested stopping the turn.
        hook_point: crate::HookPoint,
        /// Actionable human-readable reason returned by the hook.
        reason: String,
    },
}

/// Reasons a turn can stop without final model completion.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentLoopBlockedReason {
    /// The configured model-turn budget has been reached.
    MaxModelTurnsReached { max_model_turns: usize },
    /// A step emitted both completion and pending tool-call state.
    StepCompletedWithPendingToolCall { pending_count: usize },
    /// A step stream ended without a completion, failure, cancellation, or
    /// pending tool-call event.
    StepEndedWithoutTerminalEvent,
    /// The turn required the final-output tool but the model completed with text.
    FinalOutputToolNotCalled,
    /// A pending tool call must be executed by an external bridge runner.
    BridgeToolCallRequested {
        /// Bridge tool call id.
        call_id: ToolCallId,
        /// Bridge tool name.
        tool_name: ToolName,
    },
    /// Active execution time (excluding tracked external waits) exceeded the turn timeout.
    ActiveTimeout {
        /// Configured active timeout in seconds.
        timeout_secs: u64,
        /// Total wall-clock elapsed seconds including paused waits.
        elapsed_wall_secs: u64,
    },
    /// Total wall-clock duration (including external waits) exceeded the hard limit.
    WaitTimeout {
        /// Configured wall-clock timeout in seconds.
        wall_timeout_secs: u64,
    },
    /// Cumulative token usage for the turn exceeded the configured token budget.
    TokenBudgetExceeded {
        /// Tokens consumed by the turn when tripped.
        used_tokens: u64,
        /// Configured maximum token budget.
        max_total_tokens: u64,
    },
    /// Turn was interrupted cleanly without an automatic redirect.
    Interrupted {
        /// Reason the turn was interrupted.
        reason: super::InterruptReason,
    },
    /// Model provider reported quota exhaustion (`model_quota_exceeded`).
    ///
    /// Session transcript remains intact and recoverable after switching models
    /// or waiting for quota to replenish.
    QuotaExceeded {
        /// Underlying provider diagnostic preserving the `model_quota_exceeded` code.
        diagnostic: ErrorInfo,
    },
}

/// Message emitted by an [`super::AgentRun`] stream.
// Keep the public event inline to avoid an allocation for every streamed event.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum AgentRunMessage {
    /// Public SDK/UI event.
    Event(RuntimeEvent),
    /// Ordered host-owned tool calls from one runtime execution wave.
    ToolInvocations {
        /// Runtime-owned batch ID and host-owned calls in provider/model order.
        batch: PendingToolCallBatch,
    },
    /// Subscribed host-bridged lifecycle hook awaiting a typed decision.
    HookInvocation {
        /// Pending hook invocation payload and identifier.
        invocation: HookInvocation,
    },
}

impl AgentRunMessage {
    /// Borrows the runtime event when this message carries an event.
    #[must_use]
    pub fn as_event(&self) -> Option<&RuntimeEvent> {
        match self {
            Self::Event(event) => Some(event),
            Self::ToolInvocations { .. } | Self::HookInvocation { .. } => None,
        }
    }

    /// Borrows the runtime-owned tool batch when this message carries a host
    /// invocation handoff.
    #[must_use]
    pub fn as_tool_invocations(&self) -> Option<&PendingToolCallBatch> {
        match self {
            Self::ToolInvocations { batch } => Some(batch),
            Self::Event(_) | Self::HookInvocation { .. } => None,
        }
    }

    /// Borrows the hook invocation when this message carries a bridged hook request.
    #[must_use]
    pub fn as_hook_invocation(&self) -> Option<&HookInvocation> {
        match self {
            Self::HookInvocation { invocation } => Some(invocation),
            Self::Event(_) | Self::ToolInvocations { .. } => None,
        }
    }
}
