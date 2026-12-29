//! Shared single-consumer owned agent run controller for foreign-language bindings.
//!
//! Centralizes exclusive stream leasing, cooperative cancellation, concurrent
//! shutdown, input queue forwarding, and session-save validation so Python
//! (`merry-py`) and UniFFI (`merry-uniffi`) stay thin FFI adapters.

use super::{
    ExclusiveState, MerryErrorInfo, OwnedAgentEventStream, OwnedAgentRun, OwnedAgentRunMessage,
    StateLease, ToolCallBatchId, ToolInvocationResult, ToolInvocationSubmission, diagnostics,
};
use crate::{
    AgentControl, AgentError, AgentInput, AgentInputItem, AgentInputSnapshot, AgentSettingsUpdate,
    CitationCompactionPolicy, CompactionOutcome, EphemeralTurnContext, FileSessionStore,
    HookDecision, HookInvocationId, InputDelivery, InterruptReason, QueuedInputId, RunResult,
    SessionStore, TaskInput,
};
use std::{future::Future, pin::Pin, sync::Arc};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

/// Typed error surfaced by [`BindingAgentRun`].
#[derive(Debug, Error)]
pub enum BindingRunError {
    /// Underlying agent or runtime failure.
    #[error(transparent)]
    Agent(#[from] AgentError),
    /// Exclusive stream lease or state invariant violation.
    #[error("{0}")]
    RunState(String),
    /// Stream operation was cancelled before completing.
    #[error("operation was cancelled")]
    Cancelled,
    /// Invalid binding configuration input (such as missing or blank paths).
    #[error("{0}")]
    Config(String),
}

impl BindingRunError {
    /// Converts this error into the canonical provider-neutral [`MerryErrorInfo`].
    #[must_use]
    pub fn into_error_info(self) -> MerryErrorInfo {
        match self {
            Self::Agent(error) => diagnostics::classify_agent_error(&error),
            Self::RunState(message) => diagnostics::run_state_error_info(&message),
            Self::Cancelled => diagnostics::cancelled_operation_error_info(),
            Self::Config(message) => diagnostics::config_error_info(&message),
        }
    }
}

/// Shared single-consumer run handle bridging stream, input queue, control,
/// and cooperative cancellation across foreign-language bindings.
#[derive(Clone)]
pub struct BindingAgentRun {
    stream_state: Arc<ExclusiveState<OwnedAgentEventStream>>,
    input: AgentInput,
    control: AgentControl,
    session_store: Option<Arc<dyn SessionStore>>,
    cancellation: CancellationToken,
}

impl BindingAgentRun {
    /// Splits an [`OwnedAgentRun`] into a shared binding run handle.
    #[must_use]
    pub fn new(run: OwnedAgentRun, session_store: Option<Arc<dyn SessionStore>>) -> Self {
        let (stream, input, control) = run.split();
        Self {
            stream_state: Arc::new(ExclusiveState::new("agent run", stream)),
            input,
            control,
            session_store,
            cancellation: CancellationToken::new(),
        }
    }

    /// Requests cooperative cancellation synchronously without blocking.
    pub fn request_cancel(&self) {
        self.cancellation.cancel();
    }

    /// Returns the next runtime event, host-tool batch, or bridged hook invocation.
    pub async fn next_message(&self) -> Result<Option<OwnedAgentRunMessage>, BindingRunError> {
        self.with_cancellable_stream(|stream| Box::pin(stream.next_message()))
            .await
            .map(Option::flatten)
    }

    /// Submits the complete ordered result set for the active tool invocation batch.
    pub async fn submit_tool_results(
        &self,
        batch_id: ToolCallBatchId,
        results: Vec<ToolInvocationResult>,
    ) -> Result<ToolInvocationSubmission, BindingRunError> {
        self.with_cancellable_stream(move |stream| {
            Box::pin(async move {
                stream
                    .submit_tool_invocation_results(&batch_id, results)
                    .await
            })
        })
        .await?
        .ok_or(BindingRunError::Cancelled)
    }

    /// Submits a typed [`HookDecision`] for the active hook invocation.
    pub async fn submit_hook_decision(
        &self,
        invocation_id: HookInvocationId,
        decision: HookDecision,
    ) -> Result<(), BindingRunError> {
        self.with_cancellable_stream(move |stream| {
            Box::pin(async move { stream.submit_hook_decision(&invocation_id, decision).await })
        })
        .await?
        .ok_or(BindingRunError::Cancelled)
    }

    /// Reports a fail-closed host hook error for the active hook invocation.
    pub async fn fail_hook_invocation(
        &self,
        invocation_id: HookInvocationId,
        message: String,
    ) -> Result<(), BindingRunError> {
        self.with_cancellable_stream(move |stream| {
            Box::pin(async move { stream.fail_hook_invocation(&invocation_id, message).await })
        })
        .await?
        .ok_or(BindingRunError::Cancelled)
    }

    /// Returns the durable terminal [`RunResult`] for a bounded run.
    pub async fn result(&self) -> Result<RunResult, BindingRunError> {
        let mut lease = self.take_for_result().await?;
        let outcome = {
            let stream = lease.value_mut().map_err(BindingRunError::RunState)?;
            tokio::select! {
                biased;
                _ = self.cancellation.cancelled() => stream.cancel().await,
                result = stream.result() => result,
            }
        };
        lease.restore().map_err(BindingRunError::RunState)?;
        outcome.map_err(BindingRunError::Agent)
    }

    /// Cancels a bounded run and waits for its durable terminal [`RunResult`].
    pub async fn cancel(&self) -> Result<RunResult, BindingRunError> {
        self.cancellation.cancel();
        let mut lease = StateLease::wait_take(Arc::clone(&self.stream_state))
            .await
            .map_err(BindingRunError::RunState)?;
        let result = lease
            .value_mut()
            .map_err(BindingRunError::RunState)?
            .cancel()
            .await
            .map_err(BindingRunError::Agent)?;
        lease.restore().map_err(BindingRunError::RunState)?;
        Ok(result)
    }

    async fn send_input(
        &self,
        input: TaskInput,
        ephemeral_context: Option<EphemeralTurnContext>,
        delivery: InputDelivery,
    ) -> Result<AgentInputItem, BindingRunError> {
        let message = input
            .into_user_message()
            .map_err(|err| BindingRunError::Agent(AgentError::from(err)))?;
        self.input
            .submit_message(message, ephemeral_context, delivery)
            .await
            .map_err(|err| BindingRunError::Agent(AgentError::from(err)))
    }

    /// Enqueues one user message into the run's input queue.
    pub async fn submit_input(
        &self,
        input: impl Into<TaskInput>,
        ephemeral_context: Option<EphemeralTurnContext>,
    ) -> Result<AgentInputItem, BindingRunError> {
        self.send_input(input.into(), ephemeral_context, InputDelivery::AfterTurn)
            .await
    }

    /// Submits a steering message injected at the next safe step boundary.
    pub async fn steer_input(
        &self,
        input: impl Into<TaskInput>,
    ) -> Result<AgentInputItem, BindingRunError> {
        self.send_input(input.into(), None, InputDelivery::NextBoundary)
            .await
    }

    /// Queues a follow-up message to run after the active turn completes.
    pub async fn queue_input(
        &self,
        input: impl Into<TaskInput>,
    ) -> Result<AgentInputItem, BindingRunError> {
        self.send_input(input.into(), None, InputDelivery::AfterTurn)
            .await
    }

    /// Updates a queued input item in place before it is dispatched.
    pub async fn update_input(&self, input_id: u64, text: &str) -> Result<(), BindingRunError> {
        self.input
            .update_by_id(QueuedInputId::from_u64(input_id), text)
            .await
            .map_err(|err| BindingRunError::Agent(AgentError::from(err)))
    }

    /// Removes a queued input item before it is dispatched.
    pub async fn remove_input(&self, input_id: u64) -> Result<(), BindingRunError> {
        self.input
            .remove_by_id(QueuedInputId::from_u64(input_id))
            .await
            .map_err(|err| BindingRunError::Agent(AgentError::from(err)))
    }

    /// Pauses or resumes automatic draining of queued inputs.
    pub async fn set_paused(&self, paused: bool) -> Result<(), BindingRunError> {
        self.input
            .set_paused(paused)
            .await
            .map_err(|err| BindingRunError::Agent(AgentError::from(err)))
    }

    /// Clears pause state and dispatches pending queued input items when idle.
    pub async fn flush(&self) -> Result<(), BindingRunError> {
        self.input
            .flush()
            .await
            .map_err(|err| BindingRunError::Agent(AgentError::from(err)))
    }

    /// Returns a snapshot of the pending input queue and pause state.
    pub async fn input_snapshot(&self) -> Result<AgentInputSnapshot, BindingRunError> {
        self.input
            .snapshot()
            .await
            .map_err(|err| BindingRunError::Agent(AgentError::from(err)))
    }

    /// Interrupts the currently active turn without closing a session run.
    pub async fn interrupt(&self) -> Result<(), BindingRunError> {
        self.control
            .interrupt(InterruptReason::UserCancel, None)
            .await
            .map_err(|err| BindingRunError::Agent(AgentError::from(err)))
    }

    /// Saves the session to a file-backed store at `path` (or the configured session store).
    pub async fn save_session(&self, path: Option<String>) -> Result<(), BindingRunError> {
        if path.as_deref().is_some_and(|p| p.trim().is_empty()) {
            return Err(BindingRunError::Config(
                "session store path must not be blank".to_owned(),
            ));
        }
        let store = path.map(|p| Arc::new(FileSessionStore::new(p)) as Arc<dyn SessionStore>);
        self.save_session_to(store).await
    }

    /// Saves the session to `store` (or the configured session store).
    pub async fn save_session_to(
        &self,
        store: Option<Arc<dyn SessionStore>>,
    ) -> Result<(), BindingRunError> {
        let Some(resolved) = store.or_else(|| self.session_store.clone()) else {
            return Err(BindingRunError::Config(
                "save_session requires a store or a previously configured session store".to_owned(),
            ));
        };
        self.control
            .save_session_to(resolved)
            .await
            .map_err(|err| BindingRunError::Agent(AgentError::from(err)))
    }

    /// Applies a live settings update to the running session.
    pub async fn update_settings(
        &self,
        update: AgentSettingsUpdate,
    ) -> Result<(), BindingRunError> {
        self.control
            .update_settings(update)
            .await
            .map_err(|err| BindingRunError::Agent(AgentError::from(err)))
    }

    /// Compacts context inside the run at an idle boundary.
    pub async fn compact(
        &self,
        focus: Option<String>,
        policy: Option<CitationCompactionPolicy>,
    ) -> Result<Option<CompactionOutcome>, BindingRunError> {
        self.control
            .compact(focus, policy)
            .await
            .map_err(|err| BindingRunError::Agent(AgentError::from(err)))
    }

    /// Closes the run, draining buffered events and releasing the session permit.
    pub async fn close(&self) -> Result<(), BindingRunError> {
        self.cancellation.cancel();
        let mut lease = StateLease::wait_take(Arc::clone(&self.stream_state))
            .await
            .map_err(BindingRunError::RunState)?;
        let stream = lease.value_mut().map_err(BindingRunError::RunState)?;
        // Run `control.close()` and `cancel_and_wait_until_closed()` concurrently:
        // an idle session wakes on `AgentCommand::Close`, while a busy or
        // backpressured producer unblocks via cancellation + draining.
        let (_, _) = tokio::join!(
            async {
                let _ = self.control.close().await;
            },
            async {
                let _ = stream.cancel_and_wait_until_closed().await;
            }
        );
        lease.restore().map_err(BindingRunError::RunState)?;
        Ok(())
    }

    fn try_take_unless_cancelled(
        &self,
    ) -> Result<Option<StateLease<OwnedAgentEventStream>>, BindingRunError> {
        if self.cancellation.is_cancelled() {
            return Ok(None);
        }
        match StateLease::try_take(Arc::clone(&self.stream_state)) {
            Ok(lease) => Ok(Some(lease)),
            Err(_) if self.cancellation.is_cancelled() => Ok(None),
            Err(message) => Err(BindingRunError::RunState(message)),
        }
    }

    async fn take_for_result(&self) -> Result<StateLease<OwnedAgentEventStream>, BindingRunError> {
        if self.cancellation.is_cancelled() {
            return StateLease::wait_take(Arc::clone(&self.stream_state))
                .await
                .map_err(BindingRunError::RunState);
        }
        match StateLease::try_take(Arc::clone(&self.stream_state)) {
            Ok(lease) => Ok(lease),
            Err(_) if self.cancellation.is_cancelled() => {
                StateLease::wait_take(Arc::clone(&self.stream_state))
                    .await
                    .map_err(BindingRunError::RunState)
            }
            Err(message) => Err(BindingRunError::RunState(message)),
        }
    }

    async fn with_cancellable_stream<T, F>(&self, op: F) -> Result<Option<T>, BindingRunError>
    where
        F: for<'a> FnOnce(
            &'a mut OwnedAgentEventStream,
        )
            -> Pin<Box<dyn Future<Output = Result<T, AgentError>> + Send + 'a>>,
    {
        let Some(mut lease) = self.try_take_unless_cancelled()? else {
            return Ok(None);
        };
        let outcome = {
            let stream = lease.value_mut().map_err(BindingRunError::RunState)?;
            let selected = {
                let fut = op(stream);
                tokio::select! {
                    biased;
                    _ = self.cancellation.cancelled() => None,
                    result = fut => Some(result),
                }
            };
            match selected {
                None => {
                    stream.request_cancel();
                    Ok(None)
                }
                Some(result) => result.map(Some).map_err(BindingRunError::Agent),
            }
        };
        lease.restore().map_err(BindingRunError::RunState)?;
        outcome
    }
}
