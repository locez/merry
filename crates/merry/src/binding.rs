//! Owned, provider-neutral contracts for foreign-language bindings.
//!
//! This module contains no PyO3 or UniFFI types. It adapts the Rust facade's
//! unified runtime runs into an owned protocol while keeping pending batch
//! tracking, ordering checks, artifact ownership, and terminal lifecycle in
//! the facade/runtime layers.

pub mod config;
pub mod diagnostics;
mod lease;
mod run;
pub mod wire;

pub use lease::{ExclusiveState, StateLease};
pub use run::{BindingAgentRun, BindingRunError};

pub use crate::agent::{
    ToolInvocation, ToolInvocationContent, ToolInvocationContentError, ToolInvocationResult,
    ToolInvocationSubmission,
};
use crate::{
    AgentError, HookDecision, HookInvocation, HookInvocationId, RunResult, RuntimeEvent,
    agent::order_tool_invocation_results,
};
use merry_core::PendingToolCall;
pub use merry_core::{
    ErrorInfo, MerryErrorDomain, MerryErrorInfo, MerryRetryability, ToolCallBatchId, ToolCallId,
    ToolInputSchema, ToolSpec,
};
use merry_runtime::{
    AgentControl, AgentEventStream as RuntimeAgentEventStream, AgentInput,
    AgentRun as RuntimeAgentRun, AgentRunMessage as RuntimeAgentRunMessage, AgentTurnResult,
    Runtime,
};

/// An owned message returned by a foreign-language agent run.
#[non_exhaustive]
#[derive(Debug, PartialEq, Eq)]
pub enum OwnedAgentRunMessage {
    /// A durable runtime event.
    Event(Box<RuntimeEvent>),
    /// An ordered host-owned tool invocation batch.
    ToolInvocations {
        /// The batch must be submitted or cancelled before the run advances.
        batch: OwnedToolInvocationBatch,
    },
    /// A subscribed host-bridged lifecycle hook awaiting a decision.
    HookInvocation {
        /// The hook invocation must be resolved or failed before the run advances.
        invocation: Box<HookInvocation>,
    },
}

impl OwnedAgentRunMessage {
    /// Borrows the runtime event when this is an event message.
    #[must_use]
    pub fn as_event(&self) -> Option<&RuntimeEvent> {
        match self {
            Self::Event(event) => Some(event.as_ref()),
            Self::ToolInvocations { .. } | Self::HookInvocation { .. } => None,
        }
    }

    /// Borrows the tool invocation batch when this is a handoff message.
    #[must_use]
    pub fn as_tool_invocations(&self) -> Option<&OwnedToolInvocationBatch> {
        match self {
            Self::Event(_) | Self::HookInvocation { .. } => None,
            Self::ToolInvocations { batch } => Some(batch),
        }
    }

    /// Borrows the hook invocation when this is a bridged hook message.
    #[must_use]
    pub fn as_hook_invocation(&self) -> Option<&HookInvocation> {
        match self {
            Self::HookInvocation { invocation } => Some(invocation.as_ref()),
            Self::Event(_) | Self::ToolInvocations { .. } => None,
        }
    }
}

/// An owned ordered batch of host-executed tool invocations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedToolInvocationBatch {
    batch_id: ToolCallBatchId,
    invocations: Vec<ToolInvocation>,
}

impl OwnedToolInvocationBatch {
    pub(crate) fn new(batch_id: ToolCallBatchId, calls: Vec<PendingToolCall>) -> Option<Self> {
        if calls.is_empty() {
            return None;
        }
        Some(Self {
            batch_id,
            invocations: calls.into_iter().map(ToolInvocation::new).collect(),
        })
    }

    /// Returns the runtime-owned batch identifier.
    #[must_use]
    pub fn id(&self) -> &ToolCallBatchId {
        &self.batch_id
    }

    /// Returns invocations in model order.
    #[must_use]
    pub fn invocations(&self) -> &[ToolInvocation] {
        &self.invocations
    }

    /// Returns the number of invocations in this batch.
    #[must_use]
    pub fn len(&self) -> usize {
        self.invocations.len()
    }

    /// Returns whether this batch contains no invocations.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.invocations.is_empty()
    }
}

/// Owned single-consumer event and bridge handoff stream for foreign-language bindings.
pub struct OwnedAgentEventStream {
    runtime: Runtime,
    inner: RuntimeAgentEventStream,
    pending_batch: Option<OwnedToolInvocationBatch>,
    has_pending_hook: bool,
    ended: bool,
    pending_turn_result: Option<AgentTurnResult>,
    terminal_result: Option<RunResult>,
}

impl OwnedAgentEventStream {
    fn new(runtime: Runtime, inner: RuntimeAgentEventStream) -> Self {
        Self {
            runtime,
            inner,
            pending_batch: None,
            has_pending_hook: false,
            ended: false,
            pending_turn_result: None,
            terminal_result: None,
        }
    }

    /// Returns the next runtime event, host tool invocation batch, or subscribed hook invocation.
    pub async fn next_message(&mut self) -> Result<Option<OwnedAgentRunMessage>, AgentError> {
        if self.ended {
            return Ok(None);
        }
        let message = match self.inner.next_message().await {
            Ok(message) => message,
            Err(error) => {
                if !matches!(
                    error,
                    merry_runtime::AgentError::ToolInvocationsPending
                        | merry_runtime::AgentError::HookInvocationPending
                ) {
                    self.ended = true;
                    self.pending_batch = None;
                    self.has_pending_hook = false;
                }
                return Err(map_stream_error(error));
            }
        };
        if message.is_none() {
            self.ended = true;
            self.pending_batch = None;
            self.has_pending_hook = false;
            let _ = self.resolve_terminal_result().await?;
            return Ok(None);
        }
        let owned = convert_runtime_message(message)?;
        update_pending_slots(&owned, &mut self.pending_batch, &mut self.has_pending_hook);
        Ok(owned)
    }

    /// Alias for [`Self::next_message`].
    pub async fn next(&mut self) -> Result<Option<OwnedAgentRunMessage>, AgentError> {
        self.next_message().await
    }

    /// Submits the complete result set for the active batch.
    pub async fn submit_tool_invocation_results(
        &mut self,
        batch_id: &ToolCallBatchId,
        results: Vec<ToolInvocationResult>,
    ) -> Result<ToolInvocationSubmission, AgentError> {
        let Some(batch) = self.pending_batch.as_ref() else {
            return Err(AgentError::ToolInvocationBatchNotPending);
        };
        let ordered_results = order_tool_invocation_results(&batch.invocations, results)?;
        let result = self
            .inner
            .submit_bridge_tool_outcomes(batch_id, ordered_results)
            .await;
        match result {
            Ok(()) => {
                self.pending_batch = None;
                Ok(ToolInvocationSubmission::Accepted)
            }
            Err(merry_runtime::AgentError::Runtime {
                source: merry_runtime::RuntimeError::BridgeToolResultRejected { .. },
            }) => {
                self.pending_batch = None;
                Ok(ToolInvocationSubmission::RejectedAndRecorded)
            }
            Err(
                err @ (merry_runtime::AgentError::NoPendingToolInvocations
                | merry_runtime::AgentError::RunClosed),
            ) => {
                self.pending_batch = None;
                Err(AgentError::from(err))
            }
            Err(err) => Err(AgentError::from(err)),
        }
    }

    /// Submits a typed decision for the active bridged hook invocation.
    pub async fn submit_hook_decision(
        &mut self,
        invocation_id: &HookInvocationId,
        decision: HookDecision,
    ) -> Result<(), AgentError> {
        if !self.has_pending_hook {
            return Err(AgentError::HookInvocationNotPending);
        }
        let result = self
            .inner
            .submit_hook_decision(invocation_id, decision)
            .await;
        match result {
            Ok(()) => {
                self.has_pending_hook = false;
                Ok(())
            }
            Err(
                err @ (merry_runtime::AgentError::NoPendingHookInvocation
                | merry_runtime::AgentError::RunClosed),
            ) => {
                self.has_pending_hook = false;
                Err(AgentError::from(err))
            }
            Err(err) => Err(AgentError::from(err)),
        }
    }

    /// Reports a fail-closed host hook error for the active bridged hook invocation.
    pub async fn fail_hook_invocation(
        &mut self,
        invocation_id: &HookInvocationId,
        message: String,
    ) -> Result<(), AgentError> {
        if !self.has_pending_hook {
            return Err(AgentError::HookInvocationNotPending);
        }
        let result = self
            .inner
            .fail_hook_invocation(invocation_id, message)
            .await;
        match result {
            Ok(()) => {
                self.has_pending_hook = false;
                Ok(())
            }
            Err(
                err @ (merry_runtime::AgentError::NoPendingHookInvocation
                | merry_runtime::AgentError::RunClosed),
            ) => {
                self.has_pending_hook = false;
                Err(AgentError::from(err))
            }
            Err(err) => Err(AgentError::from(err)),
        }
    }

    /// Returns the terminal result after a bounded run reaches EOF.
    pub async fn result(&mut self) -> Result<RunResult, AgentError> {
        if let Some(result) = self.terminal_result.as_ref() {
            return Ok(result.clone());
        }
        if !self.ended {
            return Err(AgentError::AgentRunNotFinished);
        }
        self.resolve_terminal_result()
            .await?
            .ok_or_else(|| AgentError::from(merry_runtime::AgentError::RunClosed))
    }

    /// Cancels a bounded run and waits for its durable terminal result.
    pub async fn cancel(&mut self) -> Result<RunResult, AgentError> {
        if let Some(result) = self.terminal_result.as_ref() {
            return Ok(result.clone());
        }
        self.pending_batch = None;
        self.has_pending_hook = false;
        self.ended = true;
        if self.pending_turn_result.is_none() {
            let turn_result = self
                .inner
                .cancel_and_result()
                .await
                .map_err(AgentError::from)?;
            self.pending_turn_result = Some(turn_result);
        }
        self.project_pending_turn_result()
            .await?
            .ok_or_else(|| AgentError::from(merry_runtime::AgentError::RunClosed))
    }

    /// Requests cooperative cancellation of the producer without awaiting shutdown.
    pub fn request_cancel(&self) {
        self.inner.request_cancel();
    }

    /// Cancels the producer, drains buffered messages, and waits for durable shutdown.
    pub async fn cancel_and_wait_until_closed(&mut self) -> Result<(), AgentError> {
        self.pending_batch = None;
        self.has_pending_hook = false;
        self.ended = true;
        self.inner
            .cancel_and_wait_until_closed()
            .await
            .map_err(AgentError::from)
    }

    async fn resolve_terminal_result(&mut self) -> Result<Option<RunResult>, AgentError> {
        if let Some(result) = self.terminal_result.as_ref() {
            return Ok(Some(result.clone()));
        }
        if self.pending_turn_result.is_none() {
            match self.inner.result().await {
                Ok(turn_result) => self.pending_turn_result = Some(turn_result),
                Err(merry_runtime::AgentError::RunClosed) => return Ok(None),
                Err(error) => return Err(AgentError::from(error)),
            }
        }
        self.project_pending_turn_result().await
    }

    async fn project_pending_turn_result(&mut self) -> Result<Option<RunResult>, AgentError> {
        if let Some(result) = self.terminal_result.as_ref() {
            return Ok(Some(result.clone()));
        }
        let Some(turn_result) = self.pending_turn_result.as_ref() else {
            return Ok(None);
        };
        let result = RunResult::from_runtime(&self.runtime, turn_result).await?;
        self.pending_turn_result = None;
        self.terminal_result = Some(result.clone());
        Ok(Some(result))
    }
}

/// Unified owned run handle intended for foreign-language bindings.
///
/// Serves both single-turn (`ExitAfterTurn`) and long-lived session
/// (`WaitForInput`) runs. Callers can consume messages directly or [`Self::split`]
/// into an [`OwnedAgentEventStream`], [`AgentInput`], and [`AgentControl`] for
/// concurrent streaming, steering/queueing, and live control.
pub struct OwnedAgentRun {
    stream: OwnedAgentEventStream,
    input: AgentInput,
    control: AgentControl,
}

impl OwnedAgentRun {
    pub(crate) fn from_runtime_run(runtime: Runtime, run: RuntimeAgentRun) -> Self {
        let (stream, input, control) = run.split();
        Self {
            stream: OwnedAgentEventStream::new(runtime, stream),
            input,
            control,
        }
    }

    /// Splits this run into its owned output stream, input handle, and control handle.
    #[must_use]
    pub fn split(self) -> (OwnedAgentEventStream, AgentInput, AgentControl) {
        (self.stream, self.input, self.control)
    }

    /// Returns the next event, host-tool invocation batch, or subscribed hook invocation.
    pub async fn next_message(&mut self) -> Result<Option<OwnedAgentRunMessage>, AgentError> {
        self.stream.next_message().await
    }

    /// Alias for [`Self::next_message`].
    pub async fn next(&mut self) -> Result<Option<OwnedAgentRunMessage>, AgentError> {
        self.stream.next().await
    }

    /// Submits the complete result set for the active batch.
    pub async fn submit_tool_invocation_results(
        &mut self,
        batch_id: &ToolCallBatchId,
        results: Vec<ToolInvocationResult>,
    ) -> Result<ToolInvocationSubmission, AgentError> {
        self.stream
            .submit_tool_invocation_results(batch_id, results)
            .await
    }

    /// Submits a typed decision for the active bridged hook invocation.
    pub async fn submit_hook_decision(
        &mut self,
        invocation_id: &HookInvocationId,
        decision: HookDecision,
    ) -> Result<(), AgentError> {
        self.stream
            .submit_hook_decision(invocation_id, decision)
            .await
    }

    /// Reports a fail-closed host hook error for the active bridged hook invocation.
    pub async fn fail_hook_invocation(
        &mut self,
        invocation_id: &HookInvocationId,
        message: String,
    ) -> Result<(), AgentError> {
        self.stream
            .fail_hook_invocation(invocation_id, message)
            .await
    }

    /// Returns the terminal result after a bounded run reaches EOF.
    pub async fn result(&mut self) -> Result<RunResult, AgentError> {
        self.stream.result().await
    }

    /// Cancels a bounded run and waits for its durable terminal result.
    pub async fn cancel(&mut self) -> Result<RunResult, AgentError> {
        self.stream.cancel().await
    }

    /// Requests cooperative cancellation of the producer without awaiting shutdown.
    pub fn request_cancel(&self) {
        self.stream.request_cancel();
    }

    /// Cancels the producer, drains buffered messages, and waits for durable shutdown.
    pub async fn cancel_and_wait_until_closed(&mut self) -> Result<(), AgentError> {
        self.stream.cancel_and_wait_until_closed().await
    }
}

fn map_stream_error(error: merry_runtime::AgentError) -> AgentError {
    match error {
        merry_runtime::AgentError::ToolInvocationsPending => AgentError::ToolInvocationBatchPending,
        merry_runtime::AgentError::HookInvocationPending => AgentError::HookInvocationPending,
        other => AgentError::from(other),
    }
}

fn convert_runtime_message(
    message: Option<RuntimeAgentRunMessage>,
) -> Result<Option<OwnedAgentRunMessage>, AgentError> {
    match message {
        Some(RuntimeAgentRunMessage::Event(event)) => {
            Ok(Some(OwnedAgentRunMessage::Event(Box::new(event))))
        }
        Some(RuntimeAgentRunMessage::ToolInvocations { batch }) => {
            let Some(batch) =
                OwnedToolInvocationBatch::new(batch.id().clone(), batch.calls().to_vec())
            else {
                return Err(AgentError::AgentRunProtocol {
                    message: "runtime emitted an empty tool invocation batch",
                });
            };
            Ok(Some(OwnedAgentRunMessage::ToolInvocations { batch }))
        }
        Some(RuntimeAgentRunMessage::HookInvocation { invocation }) => {
            Ok(Some(OwnedAgentRunMessage::HookInvocation {
                invocation: Box::new(invocation),
            }))
        }
        None => Ok(None),
        _ => Err(AgentError::AgentRunProtocol {
            message: "runtime emitted an unsupported agent run message",
        }),
    }
}

fn update_pending_slots(
    message: &Option<OwnedAgentRunMessage>,
    pending_batch: &mut Option<OwnedToolInvocationBatch>,
    has_pending_hook: &mut bool,
) {
    match message {
        Some(OwnedAgentRunMessage::ToolInvocations { batch }) => {
            *pending_batch = Some(batch.clone());
            *has_pending_hook = false;
        }
        Some(OwnedAgentRunMessage::HookInvocation { .. }) => {
            *has_pending_hook = true;
            *pending_batch = None;
        }
        Some(OwnedAgentRunMessage::Event(_)) | None => {
            *pending_batch = None;
            *has_pending_hook = false;
        }
    }
}
