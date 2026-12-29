//! UniFFI adapter for a unified single-consumer owned agent run
//! (supporting both single-turn `stream` and long-lived `start_session`).

use crate::{
    config::EphemeralTurnContextRecord,
    error::{self, MerryFfiError},
    media::{self, MediaAttachmentRecord},
    protocol::{
        AgentRunMessage, CompactionOutcomeInfo, InteractiveInputItemInfo,
        InteractiveInputSnapshotInfo, ToolInvocationResultItem, ToolSubmissionStatus,
        message_from_merry,
    },
};
use merry::SessionStore;
use merry::binding::{BindingAgentRun, OwnedAgentRun, wire};
use std::sync::Arc;

/// Unified single-consumer owned agent run handle bridging output stream,
/// input queue, and live control handles.
#[derive(uniffi::Object)]
pub struct MerryAgentRun {
    inner: BindingAgentRun,
}

impl MerryAgentRun {
    pub(crate) fn new(run: OwnedAgentRun, session_store: Option<Arc<dyn SessionStore>>) -> Self {
        Self {
            inner: BindingAgentRun::new(run, session_store),
        }
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl MerryAgentRun {
    /// Returns the next runtime event, host-tool batch, or subscribed hook invocation.
    pub async fn next_message(&self) -> Result<Option<AgentRunMessage>, MerryFfiError> {
        let message = self
            .inner
            .next_message()
            .await
            .map_err(error::from_binding_run_error)?;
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
        let submission = self
            .inner
            .submit_tool_results(batch_id, results)
            .await
            .map_err(error::from_binding_run_error)?;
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
        self.inner
            .submit_hook_decision(invocation_id, decision)
            .await
            .map_err(error::from_binding_run_error)
    }

    /// Reports a fail-closed host hook error for the active hook invocation.
    pub async fn fail_hook_invocation(
        &self,
        invocation_id: String,
        message: String,
    ) -> Result<(), MerryFfiError> {
        let invocation_id =
            wire::parse_hook_invocation_id(&invocation_id).map_err(error::protocol_error)?;
        self.inner
            .fail_hook_invocation(invocation_id, message)
            .await
            .map_err(error::from_binding_run_error)
    }

    /// Returns the durable terminal `RunResult` encoded as provider-neutral wire JSON.
    pub async fn result(&self) -> Result<String, MerryFfiError> {
        let result = self
            .inner
            .result()
            .await
            .map_err(error::from_binding_run_error)?;
        wire::run_result_to_json(&result).map_err(|err| error::serialization_error(&err))
    }

    /// Requests cooperative cancellation synchronously without blocking.
    ///
    /// Intended for Swift's `withTaskCancellationHandler` `onCancel` closure;
    /// follow with [`Self::cancel`], [`Self::result`], or [`Self::close`].
    pub fn request_cancel(&self) {
        self.inner.request_cancel();
    }

    /// Cancels a bounded run and waits for its durable terminal `RunResult` wire JSON.
    pub async fn cancel(&self) -> Result<String, MerryFfiError> {
        let result = self
            .inner
            .cancel()
            .await
            .map_err(error::from_binding_run_error)?;
        wire::run_result_to_json(&result).map_err(|err| error::serialization_error(&err))
    }

    /// Enqueues one user message into the run's input queue.
    pub async fn submit_input(
        &self,
        text: String,
        attachments: Vec<MediaAttachmentRecord>,
        ephemeral_context: Option<EphemeralTurnContextRecord>,
    ) -> Result<InteractiveInputItemInfo, MerryFfiError> {
        let input = media::attachments_to_task_input(text, attachments)?;
        let ephemeral_context = ephemeral_context
            .map(EphemeralTurnContextRecord::into_merry)
            .transpose()?;
        let item = self
            .inner
            .submit_input(input, ephemeral_context)
            .await
            .map_err(error::from_binding_run_error)?;
        Ok(InteractiveInputItemInfo::from(&item))
    }

    /// Submits a steering message injected at the next safe step boundary.
    pub async fn steer_input(
        &self,
        text: String,
        attachments: Vec<MediaAttachmentRecord>,
    ) -> Result<InteractiveInputItemInfo, MerryFfiError> {
        let input = media::attachments_to_task_input(text, attachments)?;
        let item = self
            .inner
            .steer_input(input)
            .await
            .map_err(error::from_binding_run_error)?;
        Ok(InteractiveInputItemInfo::from(&item))
    }

    /// Queues a follow-up message to run after the active turn completes.
    pub async fn queue_input(
        &self,
        text: String,
        attachments: Vec<MediaAttachmentRecord>,
    ) -> Result<InteractiveInputItemInfo, MerryFfiError> {
        let input = media::attachments_to_task_input(text, attachments)?;
        let item = self
            .inner
            .queue_input(input)
            .await
            .map_err(error::from_binding_run_error)?;
        Ok(InteractiveInputItemInfo::from(&item))
    }

    /// Updates a queued input item in place before it is dispatched.
    pub async fn update_input(&self, input_id: u64, text: String) -> Result<(), MerryFfiError> {
        self.inner
            .update_input(input_id, &text)
            .await
            .map_err(error::from_binding_run_error)
    }

    /// Removes a queued input item before it is dispatched.
    pub async fn remove_input(&self, input_id: u64) -> Result<(), MerryFfiError> {
        self.inner
            .remove_input(input_id)
            .await
            .map_err(error::from_binding_run_error)
    }

    /// Pauses or resumes automatic draining of queued inputs.
    pub async fn set_paused(&self, paused: bool) -> Result<(), MerryFfiError> {
        self.inner
            .set_paused(paused)
            .await
            .map_err(error::from_binding_run_error)
    }

    /// Clears pause state and dispatches pending queued input items when idle.
    pub async fn flush(&self) -> Result<(), MerryFfiError> {
        self.inner
            .flush()
            .await
            .map_err(error::from_binding_run_error)
    }

    /// Returns a snapshot of the pending input queue and pause state.
    pub async fn input_snapshot(&self) -> Result<InteractiveInputSnapshotInfo, MerryFfiError> {
        let snapshot = self
            .inner
            .input_snapshot()
            .await
            .map_err(error::from_binding_run_error)?;
        Ok(InteractiveInputSnapshotInfo::from(&snapshot))
    }

    /// Interrupts the currently active turn without closing a session run.
    pub async fn interrupt(&self) -> Result<(), MerryFfiError> {
        self.inner
            .interrupt()
            .await
            .map_err(error::from_binding_run_error)
    }

    /// Saves the session to `path` (or the configured store path).
    pub async fn save_session(&self, path: Option<String>) -> Result<(), MerryFfiError> {
        self.inner
            .save_session(path)
            .await
            .map_err(error::from_binding_run_error)
    }

    /// Applies a tri-state JSON settings update.
    pub async fn update_settings(&self, settings_json: String) -> Result<(), MerryFfiError> {
        let update = wire::parse_interactive_settings_update(&settings_json)
            .map_err(error::from_provider_build_error)?;
        self.inner
            .update_settings(update)
            .await
            .map_err(error::from_binding_run_error)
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
            .inner
            .compact(focus, policy)
            .await
            .map_err(error::from_binding_run_error)?;
        Ok(outcome.as_ref().map(CompactionOutcomeInfo::from))
    }

    /// Closes the run, draining buffered events and releasing the session permit.
    pub async fn close(&self) -> Result<(), MerryFfiError> {
        self.inner
            .close()
            .await
            .map_err(error::from_binding_run_error)
    }
}
