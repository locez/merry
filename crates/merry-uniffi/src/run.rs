//! UniFFI adapter for a unified single-consumer owned agent run
//! (supporting both single-turn `stream` and long-lived `start_session`).

use crate::{
    config::EphemeralTurnContextRecord,
    error::{self, MerryFfiError},
    protocol::{
        AgentRunMessage, CompactionOutcomeInfo, InteractiveInputItemInfo,
        InteractiveInputSnapshotInfo, ToolInvocationResultItem, ToolSubmissionStatus,
        message_from_merry,
    },
};
use merry::{
    AgentControl, AgentError, AgentInput, FileSessionStore, InterruptReason, QueuedInputId,
    binding::{ExclusiveState, OwnedAgentEventStream, OwnedAgentRun, StateLease, wire},
};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Unified single-consumer owned agent run handle bridging output stream,
/// input queue, and live control handles.
#[derive(uniffi::Object)]
pub struct MerryAgentRun {
    stream_state: Arc<ExclusiveState<OwnedAgentEventStream>>,
    input: AgentInput,
    control: AgentControl,
    session_store_path: Option<String>,
    cancellation: CancellationToken,
}

impl MerryAgentRun {
    pub(crate) fn new(run: OwnedAgentRun, session_store_path: Option<String>) -> Self {
        let (stream, input, control) = run.split();
        Self {
            stream_state: Arc::new(ExclusiveState::new("agent run", stream)),
            input,
            control,
            session_store_path,
            cancellation: CancellationToken::new(),
        }
    }
}

fn try_take_unless_cancelled(
    state: Arc<ExclusiveState<OwnedAgentEventStream>>,
    cancellation: &CancellationToken,
) -> Result<Option<StateLease<OwnedAgentEventStream>>, MerryFfiError> {
    if cancellation.is_cancelled() {
        return Ok(None);
    }
    match StateLease::try_take(state) {
        Ok(lease) => Ok(Some(lease)),
        Err(_) if cancellation.is_cancelled() => Ok(None),
        Err(message) => Err(error::run_state_error(message)),
    }
}

async fn take_for_result(
    state: Arc<ExclusiveState<OwnedAgentEventStream>>,
    cancellation: &CancellationToken,
) -> Result<StateLease<OwnedAgentEventStream>, MerryFfiError> {
    if cancellation.is_cancelled() {
        return StateLease::wait_take(state)
            .await
            .map_err(error::run_state_error);
    }
    match StateLease::try_take(Arc::clone(&state)) {
        Ok(lease) => Ok(lease),
        Err(_) if cancellation.is_cancelled() => StateLease::wait_take(state)
            .await
            .map_err(error::run_state_error),
        Err(message) => Err(error::run_state_error(message)),
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl MerryAgentRun {
    /// Returns the next runtime event, host-tool batch, or subscribed hook invocation.
    pub async fn next_message(&self) -> Result<Option<AgentRunMessage>, MerryFfiError> {
        let Some(mut lease) =
            try_take_unless_cancelled(Arc::clone(&self.stream_state), &self.cancellation)?
        else {
            return Ok(None);
        };
        let cancellation = self.cancellation.clone();
        let outcome = {
            let stream = lease.value_mut().map_err(error::run_state_error)?;
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    stream.request_cancel();
                    Ok(None)
                }
                message = stream.next_message() => {
                    message.map_err(error::from_agent_error)
                }
            }
        };
        lease.restore().map_err(error::run_state_error)?;
        let message = outcome?;
        message.as_ref().map(message_from_merry).transpose()
    }

    /// Submits the complete ordered result set for the active tool invocation batch.
    pub async fn submit_tool_results(
        &self,
        batch_id: String,
        results: Vec<ToolInvocationResultItem>,
    ) -> Result<ToolSubmissionStatus, MerryFfiError> {
        let batch_id = wire::parse_batch_id(&batch_id).map_err(error::protocol_error)?;
        let results = results
            .into_iter()
            .map(ToolInvocationResultItem::into_merry)
            .collect::<Result<Vec<_>, _>>()?;
        let Some(mut lease) =
            try_take_unless_cancelled(Arc::clone(&self.stream_state), &self.cancellation)?
        else {
            return Err(error::cancelled_operation());
        };
        let cancellation = self.cancellation.clone();
        let outcome = {
            let stream = lease.value_mut().map_err(error::run_state_error)?;
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    stream.request_cancel();
                    Ok(None)
                }
                submission = stream.submit_tool_invocation_results(&batch_id, results) => {
                    submission.map(Some).map_err(error::from_agent_error)
                }
            }
        };
        lease.restore().map_err(error::run_state_error)?;
        let Some(submission) = outcome? else {
            return Err(error::cancelled_operation());
        };
        ToolSubmissionStatus::try_from(submission)
    }

    /// Submits a typed JSON `HookDecision` for the active hook invocation.
    pub async fn submit_hook_decision(
        &self,
        invocation_id: String,
        decision_json: String,
    ) -> Result<(), MerryFfiError> {
        let invocation_id =
            wire::parse_hook_invocation_id(&invocation_id).map_err(error::protocol_error)?;
        let decision = wire::parse_hook_decision(&decision_json).map_err(error::protocol_error)?;
        let Some(mut lease) =
            try_take_unless_cancelled(Arc::clone(&self.stream_state), &self.cancellation)?
        else {
            return Err(error::cancelled_operation());
        };
        let cancellation = self.cancellation.clone();
        let outcome = {
            let stream = lease.value_mut().map_err(error::run_state_error)?;
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    stream.request_cancel();
                    Ok(false)
                }
                submitted = stream.submit_hook_decision(&invocation_id, decision) => {
                    submitted.map(|()| true).map_err(error::from_agent_error)
                }
            }
        };
        lease.restore().map_err(error::run_state_error)?;
        if !outcome? {
            return Err(error::cancelled_operation());
        }
        Ok(())
    }

    /// Reports a fail-closed host hook error for the active hook invocation.
    pub async fn fail_hook_invocation(
        &self,
        invocation_id: String,
        message: String,
    ) -> Result<(), MerryFfiError> {
        let invocation_id =
            wire::parse_hook_invocation_id(&invocation_id).map_err(error::protocol_error)?;
        let Some(mut lease) =
            try_take_unless_cancelled(Arc::clone(&self.stream_state), &self.cancellation)?
        else {
            return Err(error::cancelled_operation());
        };
        let cancellation = self.cancellation.clone();
        let outcome = {
            let stream = lease.value_mut().map_err(error::run_state_error)?;
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    stream.request_cancel();
                    Ok(false)
                }
                failed = stream.fail_hook_invocation(&invocation_id, message) => {
                    failed.map(|()| true).map_err(error::from_agent_error)
                }
            }
        };
        lease.restore().map_err(error::run_state_error)?;
        if !outcome? {
            return Err(error::cancelled_operation());
        }
        Ok(())
    }

    /// Returns the durable terminal `RunResult` encoded as provider-neutral wire JSON.
    pub async fn result(&self) -> Result<String, MerryFfiError> {
        let mut lease = take_for_result(Arc::clone(&self.stream_state), &self.cancellation).await?;
        let cancellation = self.cancellation.clone();
        let outcome = {
            let stream = lease.value_mut().map_err(error::run_state_error)?;
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => stream.cancel().await,
                result = stream.result() => result,
            }
        };
        lease.restore().map_err(error::run_state_error)?;
        let result = outcome.map_err(error::from_agent_error)?;
        wire::run_result_to_json(&result).map_err(|err| error::serialization_error(&err))
    }

    /// Requests cooperative cancellation synchronously without blocking.
    ///
    /// Intended for Swift's `withTaskCancellationHandler` `onCancel` closure;
    /// follow with [`Self::cancel`], [`Self::result`], or [`Self::close`].
    pub fn request_cancel(&self) {
        self.cancellation.cancel();
    }

    /// Cancels a bounded run and waits for its durable terminal `RunResult` wire JSON.
    pub async fn cancel(&self) -> Result<String, MerryFfiError> {
        self.cancellation.cancel();
        let mut lease = StateLease::wait_take(Arc::clone(&self.stream_state))
            .await
            .map_err(error::run_state_error)?;
        let result = lease
            .value_mut()
            .map_err(error::run_state_error)?
            .cancel()
            .await
            .map_err(error::from_agent_error)?;
        lease.restore().map_err(error::run_state_error)?;
        wire::run_result_to_json(&result).map_err(|err| error::serialization_error(&err))
    }

    /// Enqueues one user message into the run's input queue.
    pub async fn submit_input(
        &self,
        text: String,
        ephemeral_context: Option<EphemeralTurnContextRecord>,
    ) -> Result<InteractiveInputItemInfo, MerryFfiError> {
        let ephemeral_context = ephemeral_context
            .map(EphemeralTurnContextRecord::into_merry)
            .transpose()?;
        let item = match ephemeral_context {
            Some(context) => {
                self.input
                    .submit_with_ephemeral_context(&text, context)
                    .await
            }
            None => self.input.submit(&text).await,
        }
        .map_err(|err| error::from_agent_error(AgentError::from(err)))?;
        Ok(InteractiveInputItemInfo::from(&item))
    }

    /// Submits a steering message injected at the next safe step boundary.
    pub async fn steer_input(
        &self,
        text: String,
    ) -> Result<InteractiveInputItemInfo, MerryFfiError> {
        let item = self
            .input
            .steer(&text)
            .await
            .map_err(|err| error::from_agent_error(AgentError::from(err)))?;
        Ok(InteractiveInputItemInfo::from(&item))
    }

    /// Queues a follow-up message to run after the active turn completes.
    pub async fn queue_input(
        &self,
        text: String,
    ) -> Result<InteractiveInputItemInfo, MerryFfiError> {
        let item = self
            .input
            .queue(&text)
            .await
            .map_err(|err| error::from_agent_error(AgentError::from(err)))?;
        Ok(InteractiveInputItemInfo::from(&item))
    }

    /// Updates a queued input item in place before it is dispatched.
    pub async fn update_input(&self, input_id: u64, text: String) -> Result<(), MerryFfiError> {
        self.input
            .update_by_id(QueuedInputId::from_u64(input_id), &text)
            .await
            .map_err(|err| error::from_agent_error(AgentError::from(err)))
    }

    /// Removes a queued input item before it is dispatched.
    pub async fn remove_input(&self, input_id: u64) -> Result<(), MerryFfiError> {
        self.input
            .remove_by_id(QueuedInputId::from_u64(input_id))
            .await
            .map_err(|err| error::from_agent_error(AgentError::from(err)))
    }

    /// Pauses or resumes automatic draining of queued inputs.
    pub async fn set_paused(&self, paused: bool) -> Result<(), MerryFfiError> {
        self.input
            .set_paused(paused)
            .await
            .map_err(|err| error::from_agent_error(AgentError::from(err)))
    }

    /// Clears pause state and dispatches pending queued input items when idle.
    pub async fn flush(&self) -> Result<(), MerryFfiError> {
        self.input
            .flush()
            .await
            .map_err(|err| error::from_agent_error(AgentError::from(err)))
    }

    /// Returns a snapshot of the pending input queue and pause state.
    pub async fn input_snapshot(&self) -> Result<InteractiveInputSnapshotInfo, MerryFfiError> {
        let snapshot = self
            .input
            .snapshot()
            .await
            .map_err(|err| error::from_agent_error(AgentError::from(err)))?;
        Ok(InteractiveInputSnapshotInfo::from(&snapshot))
    }

    /// Interrupts the currently active turn without closing a session run.
    pub async fn interrupt(&self) -> Result<(), MerryFfiError> {
        self.control
            .interrupt(InterruptReason::UserCancel, None)
            .await
            .map_err(|err| error::from_agent_error(AgentError::from(err)))
    }

    /// Saves the session to `path` (or the configured store path).
    pub async fn save_session(&self, path: Option<String>) -> Result<(), MerryFfiError> {
        let resolved_path = path
            .or_else(|| self.session_store_path.clone())
            .ok_or_else(|| {
                error::config_error(
                    "save_session requires a path or a previously configured session store",
                )
            })?;
        if resolved_path.trim().is_empty() {
            return Err(error::config_error("session store path must not be blank"));
        }
        self.control
            .save_session_to(FileSessionStore::new(resolved_path))
            .await
            .map_err(|err| error::from_agent_error(AgentError::from(err)))
    }

    /// Applies a tri-state JSON settings update.
    pub async fn update_settings(&self, settings_json: String) -> Result<(), MerryFfiError> {
        let update = wire::parse_interactive_settings_update(&settings_json)
            .map_err(error::from_provider_build_error)?;
        self.control
            .update_settings(update)
            .await
            .map_err(|err| error::from_agent_error(AgentError::from(err)))
    }

    /// Compacts context inside the run at an idle boundary.
    pub async fn compact(
        &self,
        focus: Option<String>,
        policy_json: Option<String>,
    ) -> Result<Option<CompactionOutcomeInfo>, MerryFfiError> {
        let policy = policy_json
            .as_deref()
            .map(wire::parse_compaction_policy)
            .transpose()
            .map_err(error::config_error)?;
        let outcome = self
            .control
            .compact(focus, policy)
            .await
            .map_err(|err| error::from_agent_error(AgentError::from(err)))?;
        Ok(outcome.as_ref().map(CompactionOutcomeInfo::from))
    }

    /// Closes the run, draining buffered events and releasing the session permit.
    pub async fn close(&self) -> Result<(), MerryFfiError> {
        self.cancellation.cancel();
        let mut lease = StateLease::wait_take(Arc::clone(&self.stream_state))
            .await
            .map_err(error::run_state_error)?;
        let stream = lease.value_mut().map_err(error::run_state_error)?;
        let (_, _) = tokio::join!(
            async {
                let _ = self.control.close().await;
            },
            async {
                let _ = stream.cancel_and_wait_until_closed().await;
            }
        );
        lease.restore().map_err(error::run_state_error)?;
        Ok(())
    }
}
