//! Owned, provider-neutral contracts for foreign-language bindings.
//!
//! This module contains no PyO3 types. It adapts the Rust facade's
//! lifetime-bearing host handoff into an owned protocol while keeping the
//! pending batch lease, ordering checks, artifact ownership, and terminal
//! lifecycle in the facade/runtime layers.

pub mod config;
pub mod diagnostics;
mod lease;
pub mod wire;

pub use lease::{ExclusiveState, StateLease};

pub use crate::agent::{
    ToolInvocation, ToolInvocationContent, ToolInvocationContentError, ToolInvocationResult,
    ToolInvocationSubmission,
};
use crate::{
    AgentError, HookDecision, HookInvocation, HookInvocationId, RunResult, RuntimeEvent,
    agent::{AgentRun, order_tool_invocation_results},
};
use merry_core::PendingToolCall;
pub use merry_core::{
    ErrorInfo, MerryErrorDomain, MerryErrorInfo, MerryRetryability, ToolCallBatchId, ToolCallId,
    ToolInputSchema, ToolSpec,
};
use merry_runtime::{
    AgentControl, AgentEventStream as RuntimeAgentEventStream, AgentInput, AgentInputItem,
    AgentInputSnapshot, AgentRun as RuntimeAgentRun, AgentRunMessage as RuntimeAgentRunMessage,
    AgentSettingsUpdate, CitationCompactionPolicy, CompactionOutcome, EphemeralTurnContext,
    FileSessionStore, InterruptReason as RuntimeInterruptReason, QueuedInputId,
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

/// Owned single-consumer run handle intended for foreign-language bindings.
pub struct OwnedAgentRun {
    inner: AgentRun,
    pending_batch: Option<OwnedToolInvocationBatch>,
    pending_hook: Option<HookInvocation>,
    terminal_result: Option<RunResult>,
}

impl OwnedAgentRun {
    pub(crate) fn new(inner: AgentRun) -> Self {
        Self {
            inner,
            pending_batch: None,
            pending_hook: None,
            terminal_result: None,
        }
    }

    /// Returns the next event, host-tool invocation batch, or subscribed hook invocation.
    pub async fn next_message(&mut self) -> Result<Option<OwnedAgentRunMessage>, AgentError> {
        if self.pending_batch.is_some() {
            return Err(AgentError::ToolInvocationBatchPending);
        }
        if self.pending_hook.is_some() {
            return Err(AgentError::HookInvocationPending);
        }

        let message = self.inner.next_owned_message().await?;
        match &message {
            Some(OwnedAgentRunMessage::ToolInvocations { batch }) => {
                self.pending_batch = Some(batch.clone());
            }
            Some(OwnedAgentRunMessage::HookInvocation { invocation }) => {
                self.pending_hook = Some((**invocation).clone());
            }
            Some(OwnedAgentRunMessage::Event(_)) | None => {}
        }
        Ok(message)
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
        let invocations = batch.invocations.clone();
        let result = self
            .inner
            .submit_tool_invocation_results(batch_id, &invocations, results)
            .await;
        match &result {
            Ok(_)
            | Err(AgentError::Run {
                source:
                    merry_runtime::AgentError::NoPendingToolInvocations
                    | merry_runtime::AgentError::RunClosed,
            }) => {
                self.pending_batch = None;
            }
            Err(_) => {}
        }
        result
    }

    /// Submits a typed decision for the active bridged hook invocation.
    pub async fn submit_hook_decision(
        &mut self,
        invocation_id: &HookInvocationId,
        decision: HookDecision,
    ) -> Result<(), AgentError> {
        if self.pending_hook.is_none() {
            return Err(AgentError::HookInvocationNotPending);
        }
        let result = self
            .inner
            .submit_hook_decision(invocation_id, decision)
            .await;
        match &result {
            Ok(())
            | Err(AgentError::Run {
                source:
                    merry_runtime::AgentError::NoPendingHookInvocation
                    | merry_runtime::AgentError::RunClosed,
            }) => {
                self.pending_hook = None;
            }
            Err(_) => {}
        }
        result
    }

    /// Reports a fail-closed host hook error for the active bridged hook invocation.
    pub async fn fail_hook_invocation(
        &mut self,
        invocation_id: &HookInvocationId,
        message: String,
    ) -> Result<(), AgentError> {
        if self.pending_hook.is_none() {
            return Err(AgentError::HookInvocationNotPending);
        }
        let result = self
            .inner
            .fail_hook_invocation(invocation_id, message)
            .await;
        match &result {
            Ok(())
            | Err(AgentError::Run {
                source:
                    merry_runtime::AgentError::NoPendingHookInvocation
                    | merry_runtime::AgentError::RunClosed,
            }) => {
                self.pending_hook = None;
            }
            Err(_) => {}
        }
        result
    }

    /// Returns the terminal result after the run reaches EOF.
    pub async fn result(&mut self) -> Result<RunResult, AgentError> {
        if let Some(result) = self.terminal_result.as_ref() {
            return Ok(result.clone());
        }
        let result = self.inner.result().await?;
        self.terminal_result = Some(result.clone());
        Ok(result)
    }

    /// Cancels the run and waits for its durable terminal result.
    pub async fn cancel(&mut self) -> Result<RunResult, AgentError> {
        if let Some(result) = self.terminal_result.as_ref() {
            return Ok(result.clone());
        }
        self.pending_batch = None;
        self.pending_hook = None;
        let result = self.inner.cancel().await?;
        self.terminal_result = Some(result.clone());
        Ok(result)
    }
}

impl From<AgentRun> for OwnedAgentRun {
    fn from(run: AgentRun) -> Self {
        run.into_owned()
    }
}

// TODO(0.2-slice-5): delete once merry-py and merry-uniffi cut over to unified AgentRun in Slice 5.
/// Temporary binding-only interrupt reason shim delegating to [`merry_runtime::InterruptReason`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegacyInterruptReason {
    /// User-initiated interrupt mapped to `InterruptReason::UserCancel`.
    User,
}

// TODO(0.2-slice-5): delete once merry-py and merry-uniffi cut over to unified AgentRun in Slice 5.
/// Temporary binding-only input handle adapter delegating to [`AgentInput`].
#[derive(Clone)]
pub struct InteractiveInput {
    inner: AgentInput,
}

impl InteractiveInput {
    pub async fn submit(&self, text: &str) -> Result<AgentInputItem, merry_runtime::AgentError> {
        self.inner.submit(text).await
    }

    pub async fn submit_with_ephemeral_context(
        &self,
        text: &str,
        ephemeral_context: EphemeralTurnContext,
    ) -> Result<AgentInputItem, merry_runtime::AgentError> {
        self.inner
            .submit_with_ephemeral_context(text, ephemeral_context)
            .await
    }

    pub async fn update_by_id(
        &self,
        id: QueuedInputId,
        text: &str,
    ) -> Result<(), merry_runtime::AgentError> {
        self.inner.update_by_id(id, text).await
    }

    pub async fn remove_by_id(&self, id: QueuedInputId) -> Result<(), merry_runtime::AgentError> {
        self.inner.remove_by_id(id).await
    }

    pub async fn set_paused(&self, paused: bool) -> Result<(), merry_runtime::AgentError> {
        self.inner.set_paused(paused).await
    }

    pub async fn flush(&self) -> Result<(), merry_runtime::AgentError> {
        self.inner.flush().await
    }

    pub async fn snapshot(&self) -> Result<AgentInputSnapshot, merry_runtime::AgentError> {
        self.inner.snapshot().await
    }
}

// TODO(0.2-slice-5): delete once merry-py and merry-uniffi cut over to unified AgentRun in Slice 5.
/// Temporary binding-only control handle adapter delegating to [`AgentControl`].
#[derive(Clone)]
pub struct InteractiveControl {
    inner: AgentControl,
}

impl InteractiveControl {
    pub async fn interrupt(
        &self,
        reason: LegacyInterruptReason,
    ) -> Result<(), merry_runtime::AgentError> {
        let mapped = match reason {
            LegacyInterruptReason::User => RuntimeInterruptReason::UserCancel,
        };
        self.inner.interrupt(mapped, None).await
    }

    pub async fn save_session_to(
        &self,
        store: FileSessionStore,
    ) -> Result<(), merry_runtime::AgentError> {
        self.inner.save_session_to(store).await
    }

    pub async fn update_settings(
        &self,
        update: AgentSettingsUpdate,
    ) -> Result<(), merry_runtime::AgentError> {
        self.inner.update_settings(update).await
    }

    pub async fn compact_context_with_policy(
        &self,
        focus: Option<String>,
        policy: Option<CitationCompactionPolicy>,
    ) -> Result<Option<CompactionOutcome>, merry_runtime::AgentError> {
        self.inner.compact(focus, policy).await
    }

    pub async fn close(&self) -> Result<(), merry_runtime::AgentError> {
        self.inner.close().await
    }
}

// TODO(0.2-slice-5): delete once merry-py and merry-uniffi cut over to unified AgentRun in Slice 5.
/// Owned single-consumer interactive output stream delegating to unified [`RuntimeAgentEventStream`].
pub struct OwnedInteractiveStream {
    inner: RuntimeAgentEventStream,
    pending_batch: Option<OwnedToolInvocationBatch>,
    pending_hook: Option<HookInvocation>,
}

impl OwnedInteractiveStream {
    fn new(inner: RuntimeAgentEventStream) -> Self {
        Self {
            inner,
            pending_batch: None,
            pending_hook: None,
        }
    }

    /// Returns the next runtime event, host tool invocation batch, or subscribed hook invocation.
    pub async fn next_message(&mut self) -> Result<Option<OwnedAgentRunMessage>, AgentError> {
        let message = self.inner.next_message().await.map_err(AgentError::from)?;
        let owned = convert_runtime_message(message)?;
        update_pending_slots(&owned, &mut self.pending_batch, &mut self.pending_hook);
        Ok(owned)
    }

    /// Submits the complete result set for the active interactive tool batch.
    pub async fn submit_tool_invocation_results(
        &mut self,
        batch_id: &ToolCallBatchId,
        results: Vec<ToolInvocationResult>,
    ) -> Result<ToolInvocationSubmission, AgentError> {
        submit_stream_tool_results(&mut self.inner, &mut self.pending_batch, batch_id, results)
            .await
    }

    /// Submits a typed decision for the active interactive bridged hook invocation.
    pub async fn submit_hook_decision(
        &mut self,
        invocation_id: &HookInvocationId,
        decision: HookDecision,
    ) -> Result<(), AgentError> {
        submit_stream_hook_decision(
            &mut self.inner,
            &mut self.pending_hook,
            invocation_id,
            decision,
        )
        .await
    }

    /// Reports a fail-closed host hook error for the active interactive bridged hook invocation.
    pub async fn fail_hook_invocation(
        &mut self,
        invocation_id: &HookInvocationId,
        message: String,
    ) -> Result<(), AgentError> {
        fail_stream_hook_invocation(
            &mut self.inner,
            &mut self.pending_hook,
            invocation_id,
            message,
        )
        .await
    }

    /// Requests cancellation of the interactive producer without awaiting shutdown.
    pub fn request_cancel(&self) {
        self.inner.request_cancel();
    }

    /// Cancels the interactive producer, drains buffered messages, and waits for durable shutdown.
    pub async fn cancel_and_wait_until_closed(&mut self) -> Result<(), AgentError> {
        self.pending_batch = None;
        self.pending_hook = None;
        self.inner
            .cancel_and_wait_until_closed()
            .await
            .map_err(AgentError::from)
    }
}

// TODO(0.2-slice-5): delete once merry-py and merry-uniffi cut over to unified AgentRun in Slice 5.
/// Owned interactive run handle delegating directly to unified [`RuntimeAgentRun`].
pub struct OwnedInteractiveRun {
    stream: OwnedInteractiveStream,
    input: InteractiveInput,
    control: InteractiveControl,
}

impl OwnedInteractiveRun {
    pub(crate) fn from_runtime_run(run: RuntimeAgentRun) -> Self {
        let (stream, input, control) = run.split();
        Self {
            stream: OwnedInteractiveStream::new(stream),
            input: InteractiveInput { inner: input },
            control: InteractiveControl { inner: control },
        }
    }

    /// Splits this interactive run into its owned output stream, input queue handle, and control handle.
    #[must_use]
    pub fn split(self) -> (OwnedInteractiveStream, InteractiveInput, InteractiveControl) {
        (self.stream, self.input, self.control)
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
    pending_hook: &mut Option<HookInvocation>,
) {
    match message {
        Some(OwnedAgentRunMessage::ToolInvocations { batch }) => {
            *pending_batch = Some(batch.clone());
            *pending_hook = None;
        }
        Some(OwnedAgentRunMessage::HookInvocation { invocation }) => {
            *pending_hook = Some((**invocation).clone());
            *pending_batch = None;
        }
        Some(OwnedAgentRunMessage::Event(_)) | None => {
            *pending_batch = None;
            *pending_hook = None;
        }
    }
}

async fn submit_stream_tool_results(
    stream: &mut RuntimeAgentEventStream,
    pending_batch: &mut Option<OwnedToolInvocationBatch>,
    batch_id: &ToolCallBatchId,
    results: Vec<ToolInvocationResult>,
) -> Result<ToolInvocationSubmission, AgentError> {
    let Some(batch) = pending_batch.as_ref() else {
        return Err(AgentError::ToolInvocationBatchNotPending);
    };
    let ordered_results = order_tool_invocation_results(&batch.invocations, results)?;
    let result = stream
        .submit_bridge_tool_outcomes(batch_id, ordered_results)
        .await;
    match result {
        Ok(()) => {
            *pending_batch = None;
            Ok(ToolInvocationSubmission::Accepted)
        }
        Err(merry_runtime::AgentError::Runtime {
            source: merry_runtime::RuntimeError::BridgeToolResultRejected { .. },
        }) => {
            *pending_batch = None;
            Ok(ToolInvocationSubmission::RejectedAndRecorded)
        }
        Err(
            err @ (merry_runtime::AgentError::NoPendingToolInvocations
            | merry_runtime::AgentError::RunClosed),
        ) => {
            *pending_batch = None;
            Err(AgentError::from(err))
        }
        Err(err) => Err(AgentError::from(err)),
    }
}

async fn submit_stream_hook_decision(
    stream: &mut RuntimeAgentEventStream,
    pending_hook: &mut Option<HookInvocation>,
    invocation_id: &HookInvocationId,
    decision: HookDecision,
) -> Result<(), AgentError> {
    if pending_hook.is_none() {
        return Err(AgentError::HookInvocationNotPending);
    }
    let result = stream.submit_hook_decision(invocation_id, decision).await;
    match result {
        Ok(()) => {
            *pending_hook = None;
            Ok(())
        }
        Err(
            err @ (merry_runtime::AgentError::NoPendingHookInvocation
            | merry_runtime::AgentError::RunClosed),
        ) => {
            *pending_hook = None;
            Err(AgentError::from(err))
        }
        Err(err) => Err(AgentError::from(err)),
    }
}

async fn fail_stream_hook_invocation(
    stream: &mut RuntimeAgentEventStream,
    pending_hook: &mut Option<HookInvocation>,
    invocation_id: &HookInvocationId,
    message: String,
) -> Result<(), AgentError> {
    if pending_hook.is_none() {
        return Err(AgentError::HookInvocationNotPending);
    }
    let result = stream.fail_hook_invocation(invocation_id, message).await;
    match result {
        Ok(()) => {
            *pending_hook = None;
            Ok(())
        }
        Err(
            err @ (merry_runtime::AgentError::NoPendingHookInvocation
            | merry_runtime::AgentError::RunClosed),
        ) => {
            *pending_hook = None;
            Err(AgentError::from(err))
        }
        Err(err) => Err(AgentError::from(err)),
    }
}
