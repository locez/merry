//! UniFFI adapter for a long-lived interactive run handle.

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
    AgentError, FileSessionStore, InteractiveControl, InteractiveInput, InterruptReason,
    QueuedInputId,
    binding::{ExclusiveState, OwnedInteractiveRun, OwnedInteractiveStream, StateLease, wire},
};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Long-lived interactive run bridging output stream, input queue, and control handles.
#[derive(uniffi::Object)]
pub struct MerryInteractiveRun {
    stream_state: Arc<ExclusiveState<OwnedInteractiveStream>>,
    input: InteractiveInput,
    control: InteractiveControl,
    session_store_path: Option<String>,
    cancellation: CancellationToken,
}

impl MerryInteractiveRun {
    pub(crate) fn new(run: OwnedInteractiveRun, session_store_path: Option<String>) -> Self {
        let (stream, input, control) = run.split();
        Self {
            stream_state: Arc::new(ExclusiveState::new("interactive stream", stream)),
            input,
            control,
            session_store_path,
            cancellation: CancellationToken::new(),
        }
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl MerryInteractiveRun {
    /// Returns the next runtime event, host-tool batch, or subscribed hook invocation.
    pub async fn next_message(&self) -> Result<Option<AgentRunMessage>, MerryFfiError> {
        let mut lease =
            StateLease::try_take(Arc::clone(&self.stream_state)).map_err(error::run_state_error)?;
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

    /// Submits the complete ordered result set for the active interactive tool batch.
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
        let mut lease =
            StateLease::try_take(Arc::clone(&self.stream_state)).map_err(error::run_state_error)?;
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

    /// Submits a typed JSON `HookDecision` for the active interactive hook invocation.
    pub async fn submit_hook_decision(
        &self,
        invocation_id: String,
        decision_json: String,
    ) -> Result<(), MerryFfiError> {
        let invocation_id =
            wire::parse_hook_invocation_id(&invocation_id).map_err(error::protocol_error)?;
        let decision = wire::parse_hook_decision(&decision_json).map_err(error::protocol_error)?;
        let mut lease =
            StateLease::try_take(Arc::clone(&self.stream_state)).map_err(error::run_state_error)?;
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

    /// Reports a fail-closed host hook error for the active interactive hook invocation.
    pub async fn fail_hook_invocation(
        &self,
        invocation_id: String,
        message: String,
    ) -> Result<(), MerryFfiError> {
        let invocation_id =
            wire::parse_hook_invocation_id(&invocation_id).map_err(error::protocol_error)?;
        let mut lease =
            StateLease::try_take(Arc::clone(&self.stream_state)).map_err(error::run_state_error)?;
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

    /// Enqueues one user message into the interactive input queue.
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

    /// Clears all pending queued input items.
    pub async fn flush(&self) -> Result<(), MerryFfiError> {
        self.input
            .flush()
            .await
            .map_err(|err| error::from_agent_error(AgentError::from(err)))
    }

    /// Returns a snapshot of the pending input queue and pause state.
    pub async fn snapshot(&self) -> Result<InteractiveInputSnapshotInfo, MerryFfiError> {
        let snapshot = self
            .input
            .snapshot()
            .await
            .map_err(|err| error::from_agent_error(AgentError::from(err)))?;
        Ok(InteractiveInputSnapshotInfo::from(&snapshot))
    }

    /// Interrupts the currently active turn without closing the interactive run.
    pub async fn interrupt(&self) -> Result<(), MerryFfiError> {
        self.control
            .interrupt(InterruptReason::User)
            .await
            .map_err(|err| error::from_agent_error(AgentError::from(err)))
    }

    /// Saves the interactive session to `path` (or the configured store path).
    pub async fn save_session(&self, path: Option<String>) -> Result<(), MerryFfiError> {
        let resolved_path = path
            .or_else(|| self.session_store_path.clone())
            .ok_or_else(|| {
                error::config_error(
                    "save_session requires a path or a previously configured session store",
                )
            })?;
        self.control
            .save_session_to(FileSessionStore::new(resolved_path))
            .await
            .map_err(|err| error::from_agent_error(AgentError::from(err)))
    }

    /// Applies a tri-state JSON `InteractiveSettingsUpdate`.
    pub async fn update_settings(&self, settings_json: String) -> Result<(), MerryFfiError> {
        let update = wire::parse_interactive_settings_update(&settings_json)
            .map_err(error::from_provider_build_error)?;
        self.control
            .update_settings(update)
            .await
            .map_err(|err| error::from_agent_error(AgentError::from(err)))
    }

    /// Compacts context inside the interactive run.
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
            .compact_context_with_policy(focus, policy)
            .await
            .map_err(|err| error::from_agent_error(AgentError::from(err)))?;
        Ok(outcome.as_ref().map(CompactionOutcomeInfo::from))
    }

    /// Requests cooperative cancellation synchronously without blocking.
    pub fn request_cancel(&self) {
        self.cancellation.cancel();
    }

    /// Closes the interactive run, draining buffered events and releasing the session permit.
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
