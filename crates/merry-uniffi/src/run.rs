//! UniFFI adapter for a single-consumer owned agent run and tool/hook handoff.

use crate::{
    error::{self, MerryFfiError},
    protocol::{
        AgentRunMessage, ToolInvocationResultItem, ToolSubmissionStatus, message_from_merry,
    },
    run_state::{ExclusiveState, StateLease},
};
use merry::binding::{OwnedAgentRun, wire};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Single-consumer owned agent run handle.
#[derive(uniffi::Object)]
pub struct MerryAgentRun {
    state: Arc<ExclusiveState<OwnedAgentRun>>,
    cancellation: CancellationToken,
}

impl MerryAgentRun {
    pub(crate) fn new(run: OwnedAgentRun) -> Self {
        Self {
            state: Arc::new(ExclusiveState::new("agent run", run)),
            cancellation: CancellationToken::new(),
        }
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl MerryAgentRun {
    /// Returns the next runtime event, host-tool batch, or subscribed hook invocation.
    pub async fn next_message(&self) -> Result<Option<AgentRunMessage>, MerryFfiError> {
        let mut lease =
            StateLease::try_take(Arc::clone(&self.state)).map_err(error::run_state_error)?;
        let cancellation = self.cancellation.clone();
        let outcome = {
            let run = lease.value_mut().map_err(error::run_state_error)?;
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    run.cancel().await.map_err(error::from_agent_error)?;
                    Ok(None)
                }
                message = run.next() => {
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
        let mut lease =
            StateLease::try_take(Arc::clone(&self.state)).map_err(error::run_state_error)?;
        let cancellation = self.cancellation.clone();
        let outcome = {
            let run = lease.value_mut().map_err(error::run_state_error)?;
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    run.cancel().await.map_err(error::from_agent_error)?;
                    Ok(None)
                }
                submission = run.submit_tool_invocation_results(&batch_id, results) => {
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
        let mut lease =
            StateLease::try_take(Arc::clone(&self.state)).map_err(error::run_state_error)?;
        let cancellation = self.cancellation.clone();
        let outcome = {
            let run = lease.value_mut().map_err(error::run_state_error)?;
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    run.cancel().await.map_err(error::from_agent_error)?;
                    Ok(false)
                }
                submitted = run.submit_hook_decision(&invocation_id, decision) => {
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
        let mut lease =
            StateLease::try_take(Arc::clone(&self.state)).map_err(error::run_state_error)?;
        let cancellation = self.cancellation.clone();
        let outcome = {
            let run = lease.value_mut().map_err(error::run_state_error)?;
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    run.cancel().await.map_err(error::from_agent_error)?;
                    Ok(false)
                }
                failed = run.fail_hook_invocation(&invocation_id, message) => {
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
        let mut lease =
            StateLease::try_take(Arc::clone(&self.state)).map_err(error::run_state_error)?;
        let cancellation = self.cancellation.clone();
        let outcome = {
            let run = lease.value_mut().map_err(error::run_state_error)?;
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => run.cancel().await,
                result = run.result() => result,
            }
        };
        lease.restore().map_err(error::run_state_error)?;
        let result = outcome.map_err(error::from_agent_error)?;
        wire::run_result_to_json(&result).map_err(|err| error::serialization_error(&err))
    }

    /// Requests cooperative cancellation synchronously without blocking.
    ///
    /// Intended for Swift's `withTaskCancellationHandler` `onCancel` closure;
    /// follow with [`Self::cancel`] or [`Self::result`] to obtain the durable result.
    pub fn request_cancel(&self) {
        self.cancellation.cancel();
    }

    /// Cancels the run and waits for its durable terminal `RunResult` wire JSON.
    pub async fn cancel(&self) -> Result<String, MerryFfiError> {
        self.cancellation.cancel();
        let mut lease = StateLease::wait_take(Arc::clone(&self.state))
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
}
