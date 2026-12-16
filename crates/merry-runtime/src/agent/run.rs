//! Ordered single-consumer event and bridge handoff stream for [`crate::agent::AgentRun`].

use super::{AgentError, AgentTurnResult, bridge_tools::submit_handoff_command};
use crate::{
    AgentRunMessage, HookDecision, HookInvocation, HookInvocationId, ToolExecutionOutcome,
    bridge::{BridgeToolResultCommand, BridgeToolResultPayload},
    hooks::bridge::HookDecisionCommand,
};
use futures_util::StreamExt;
use merry_core::{PendingToolCallBatch, RuntimeEvent, ToolCallBatchId, ToolCallId};
use std::time::Duration;
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;

/// Ordered single-consumer event and bridge handoff stream for an [`crate::agent::AgentRun`].
pub struct AgentEventStream {
    inner: Option<ReceiverStream<AgentRunMessage>>,
    rate_updates: watch::Receiver<Option<RuntimeEvent>>,
    rate_updates_closed: bool,
    loop_token: CancellationToken,
    producer_handle: Option<JoinHandle<Result<Option<AgentTurnResult>, AgentError>>>,
    turn_result: Option<AgentTurnResult>,
    terminal_error: Option<AgentError>,
    bridge_sender: mpsc::Sender<BridgeToolResultCommand>,
    pending_tool_invocations: Option<PendingToolCallBatch>,
    bridge_watch: watch::Receiver<(u64, Option<ToolCallBatchId>)>,
    observed_bridge_epoch: u64,
    hook_sender: mpsc::Sender<HookDecisionCommand>,
    pending_hook_invocation: Option<HookInvocation>,
    hook_watch: watch::Receiver<(u64, Option<HookInvocationId>)>,
    observed_hook_epoch: u64,
    buffered_handoff: Option<AgentRunMessage>,
}

pub(crate) struct AgentEventStreamParts {
    pub(crate) messages: ReceiverStream<AgentRunMessage>,
    pub(crate) rate_updates: watch::Receiver<Option<RuntimeEvent>>,
    pub(crate) loop_token: CancellationToken,
    pub(crate) producer_handle: JoinHandle<Result<Option<AgentTurnResult>, AgentError>>,
    pub(crate) bridge_sender: mpsc::Sender<BridgeToolResultCommand>,
    pub(crate) bridge_watch: watch::Receiver<(u64, Option<ToolCallBatchId>)>,
    pub(crate) hook_sender: mpsc::Sender<HookDecisionCommand>,
    pub(crate) hook_watch: watch::Receiver<(u64, Option<HookInvocationId>)>,
}

impl AgentEventStream {
    pub(crate) fn new(mut parts: AgentEventStreamParts) -> Self {
        let observed_bridge_epoch = parts.bridge_watch.borrow_and_update().0;
        let observed_hook_epoch = parts.hook_watch.borrow_and_update().0;
        Self {
            inner: Some(parts.messages),
            rate_updates: parts.rate_updates,
            rate_updates_closed: false,
            loop_token: parts.loop_token,
            producer_handle: Some(parts.producer_handle),
            turn_result: None,
            terminal_error: None,
            bridge_sender: parts.bridge_sender,
            pending_tool_invocations: None,
            bridge_watch: parts.bridge_watch,
            observed_bridge_epoch,
            hook_sender: parts.hook_sender,
            pending_hook_invocation: None,
            hook_watch: parts.hook_watch,
            observed_hook_epoch,
            buffered_handoff: None,
        }
    }

    fn synchronize_bridge_resolution(&mut self) {
        if self.loop_token.is_cancelled() {
            self.pending_tool_invocations = None;
            self.pending_hook_invocation = None;
            self.buffered_handoff = None;
            return;
        }
        let (bridge_epoch, bridge_slot) = self.bridge_watch.borrow_and_update().clone();
        if bridge_epoch != self.observed_bridge_epoch
            || self
                .pending_tool_invocations
                .as_ref()
                .is_some_and(|pending| bridge_slot.as_ref() != Some(pending.id()))
        {
            self.pending_tool_invocations = None;
            self.observed_bridge_epoch = bridge_epoch;
        }
        let (hook_epoch, hook_slot) = self.hook_watch.borrow_and_update().clone();
        if hook_epoch != self.observed_hook_epoch
            || self
                .pending_hook_invocation
                .as_ref()
                .is_some_and(|pending| hook_slot.as_ref() != Some(pending.id()))
        {
            self.pending_hook_invocation = None;
            self.observed_hook_epoch = hook_epoch;
        }
    }

    /// Returns the next ordered runtime event, host tool batch, or bridged hook invocation.
    pub async fn next_message(&mut self) -> Result<Option<AgentRunMessage>, AgentError> {
        self.synchronize_bridge_resolution();
        if self.pending_tool_invocations.is_some() {
            return Err(AgentError::ToolInvocationsPending);
        }
        if self.pending_hook_invocation.is_some() {
            return Err(AgentError::HookInvocationPending);
        }
        loop {
            let message = if let Some(buffered) = self.buffered_handoff.take() {
                buffered
            } else {
                let Some(message) = self.receive_message().await else {
                    self.join_producer().await?;
                    return Ok(None);
                };
                message
            };
            match &message {
                AgentRunMessage::ToolInvocations { batch } => {
                    let (epoch, slot) = self.bridge_watch.borrow_and_update().clone();
                    if slot.as_ref() != Some(batch.id()) {
                        continue;
                    }
                    self.observed_bridge_epoch = epoch;
                    self.pending_tool_invocations = Some(batch.clone());
                }
                AgentRunMessage::HookInvocation { invocation } => {
                    let (epoch, slot) = self.hook_watch.borrow_and_update().clone();
                    if slot.as_ref() != Some(invocation.id()) {
                        continue;
                    }
                    self.observed_hook_epoch = epoch;
                    self.pending_hook_invocation = Some(invocation.clone());
                }
                AgentRunMessage::Event(_) => {}
            }
            return Ok(Some(message));
        }
    }

    /// Submits outcomes for the active host-bridged tool batch.
    pub async fn submit_bridge_tool_outcomes(
        &mut self,
        batch_id: &ToolCallBatchId,
        outcomes: Vec<(ToolCallId, ToolExecutionOutcome)>,
    ) -> Result<(), AgentError> {
        self.synchronize_bridge_resolution();
        let Some(expected_batch) = self.pending_tool_invocations.as_ref() else {
            return Err(AgentError::NoPendingToolInvocations);
        };
        if expected_batch.id() != batch_id {
            return Err(AgentError::InvalidInput {
                reason: "bridge tool batch id does not match pending batch",
            });
        }
        if outcomes.is_empty() {
            return Err(AgentError::InvalidInput {
                reason: "bridge tool outcome batch must not be empty",
            });
        }
        let (ack_sender, ack_receiver) = oneshot::channel();
        let command = BridgeToolResultCommand {
            payload: BridgeToolResultPayload::Outcomes {
                batch_id: batch_id.clone(),
                outcomes,
            },
            ack_sender,
        };
        let result = submit_handoff_command(
            &self.bridge_sender,
            command,
            ack_receiver,
            &mut self.bridge_watch,
            self.observed_bridge_epoch,
            batch_id,
            AgentError::NoPendingToolInvocations,
        )
        .await;
        match result {
            Ok(Ok(())) => {
                self.pending_tool_invocations = None;
                Ok(())
            }
            Ok(Err(error)) => {
                if !error.is_retryable_bridge_tool_result() {
                    self.pending_tool_invocations = None;
                }
                Err(AgentError::from(error))
            }
            Err(error) => {
                self.synchronize_bridge_resolution();
                self.pending_tool_invocations = None;
                Err(error)
            }
        }
    }

    /// Submits a typed decision for the active host-bridged hook invocation.
    pub async fn submit_hook_decision(
        &mut self,
        invocation_id: &HookInvocationId,
        decision: HookDecision,
    ) -> Result<(), AgentError> {
        self.submit_hook_outcome(invocation_id, Ok(decision)).await
    }

    /// Reports a fail-closed host hook error for the active hook invocation.
    pub async fn fail_hook_invocation(
        &mut self,
        invocation_id: &HookInvocationId,
        message: String,
    ) -> Result<(), AgentError> {
        self.submit_hook_outcome(invocation_id, Err(message)).await
    }

    async fn submit_hook_outcome(
        &mut self,
        invocation_id: &HookInvocationId,
        outcome: Result<HookDecision, String>,
    ) -> Result<(), AgentError> {
        self.synchronize_bridge_resolution();
        let Some(expected) = self.pending_hook_invocation.as_ref() else {
            return Err(AgentError::NoPendingHookInvocation);
        };
        if expected.id() != invocation_id {
            return Err(AgentError::InvalidInput {
                reason: "hook invocation id does not match pending invocation",
            });
        }
        let (ack_sender, ack_receiver) = oneshot::channel();
        let command = HookDecisionCommand {
            invocation_id: invocation_id.clone(),
            outcome,
            ack_sender,
        };
        let result = submit_handoff_command(
            &self.hook_sender,
            command,
            ack_receiver,
            &mut self.hook_watch,
            self.observed_hook_epoch,
            invocation_id,
            AgentError::NoPendingHookInvocation,
        )
        .await;
        match result {
            Ok(Ok(())) => {
                self.pending_hook_invocation = None;
                Ok(())
            }
            Ok(Err(error)) => Err(AgentError::from(error)),
            Err(error) => {
                self.synchronize_bridge_resolution();
                self.pending_hook_invocation = None;
                Err(error)
            }
        }
    }

    /// Requests cooperative cancellation without awaiting producer shutdown.
    pub fn request_cancel(&self) {
        self.loop_token.cancel();
    }

    /// Returns the next runtime event, preserving any unexpected host tool or hook handoff
    /// for recovery via [`Self::next_message`].
    pub async fn next_event(&mut self) -> Result<Option<RuntimeEvent>, AgentError> {
        match self.next_message().await? {
            Some(AgentRunMessage::Event(event)) => Ok(Some(event)),
            Some(message @ AgentRunMessage::ToolInvocations { .. }) => {
                self.pending_tool_invocations = None;
                self.buffered_handoff = Some(message);
                Err(AgentError::ToolInvocationsPending)
            }
            Some(message @ AgentRunMessage::HookInvocation { .. }) => {
                self.pending_hook_invocation = None;
                self.buffered_handoff = Some(message);
                Err(AgentError::HookInvocationPending)
            }
            None => Ok(None),
        }
    }

    /// Drains remaining events until the run closes cleanly, preserving any unexpected host
    /// handoff for recovery via [`Self::next_message`].
    pub async fn wait_until_closed(&mut self) -> Result<(), AgentError> {
        while let Some(message) = self.next_message().await? {
            match message {
                AgentRunMessage::Event(_) => continue,
                message @ AgentRunMessage::ToolInvocations { .. } => {
                    self.pending_tool_invocations = None;
                    self.buffered_handoff = Some(message);
                    return Err(AgentError::ToolInvocationsPending);
                }
                message @ AgentRunMessage::HookInvocation { .. } => {
                    self.pending_hook_invocation = None;
                    self.buffered_handoff = Some(message);
                    return Err(AgentError::HookInvocationPending);
                }
            }
        }
        Ok(())
    }

    /// Cancels the run, draining buffered messages and awaiting producer shutdown.
    pub async fn cancel_and_wait_until_closed(&mut self) -> Result<(), AgentError> {
        self.begin_cancellation();
        self.drain_and_join_producer().await
    }

    /// Drains remaining events and returns the terminal [`AgentTurnResult`] for a bounded turn.
    pub async fn result(&mut self) -> Result<AgentTurnResult, AgentError> {
        while let Some(message) = self.next_message().await? {
            let error = match message {
                AgentRunMessage::Event(_) => continue,
                AgentRunMessage::ToolInvocations { .. } => AgentError::ToolInvocationsPending,
                AgentRunMessage::HookInvocation { .. } => AgentError::HookInvocationPending,
            };
            self.begin_cancellation();
            let _ = self.drain_and_join_producer().await;
            return Err(error);
        }
        if let Some(error) = self.terminal_error.take() {
            return Err(error);
        }
        self.turn_result.take().ok_or(AgentError::RunClosed)
    }

    /// Cancels the run, draining and waiting gracefully up to `grace`, then aborting if stuck.
    pub async fn cancel_and_wait_with_grace(&mut self, grace: Duration) {
        self.begin_cancellation();
        match tokio::time::timeout(grace, self.drain_and_join_producer()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                self.terminal_error = Some(error);
            }
            Err(_) => {
                if let Some(handle) = self.producer_handle.take() {
                    handle.abort();
                    let _ = tokio::time::timeout(Duration::from_millis(200), handle).await;
                }
            }
        }
    }

    /// Cancels the run, drains remaining messages, and returns the terminal [`AgentTurnResult`].
    pub async fn cancel_and_result(&mut self) -> Result<AgentTurnResult, AgentError> {
        self.begin_cancellation();
        while self.receive_message().await.is_some() {}
        self.join_producer().await?;
        self.turn_result.take().ok_or(AgentError::RunClosed)
    }

    fn begin_cancellation(&mut self) {
        self.loop_token.cancel();
        self.pending_tool_invocations = None;
        self.pending_hook_invocation = None;
        self.buffered_handoff = None;
    }

    async fn drain_and_join_producer(&mut self) -> Result<(), AgentError> {
        while self.receive_message().await.is_some() {}
        self.join_producer().await
    }

    async fn join_producer(&mut self) -> Result<(), AgentError> {
        if let Some(error) = self.terminal_error.take() {
            return Err(error);
        }
        let Some(handle) = self.producer_handle.as_mut() else {
            return Ok(());
        };
        let join_result = handle.await;
        self.producer_handle = None;
        match join_result {
            Ok(Ok(turn_result)) => {
                if let Some(result) = turn_result {
                    self.turn_result = Some(result);
                }
                Ok(())
            }
            Ok(Err(error)) => Err(error),
            Err(join_error) => Err(AgentError::ProducerTaskFailed {
                reason: join_error.to_string(),
            }),
        }
    }

    fn handle_rate_change(
        &mut self,
        changed: Result<(), watch::error::RecvError>,
    ) -> Option<AgentRunMessage> {
        match changed {
            Ok(()) => self
                .rate_updates
                .borrow_and_update()
                .clone()
                .map(AgentRunMessage::Event),
            Err(_) => {
                self.rate_updates_closed = true;
                None
            }
        }
    }

    async fn receive_message(&mut self) -> Option<AgentRunMessage> {
        loop {
            if self.inner.is_none() && self.rate_updates_closed {
                return None;
            }
            let rate_open = !self.rate_updates_closed;
            let Some(inner) = self.inner.as_mut() else {
                let changed = self.rate_updates.changed().await;
                if let Some(message) = self.handle_rate_change(changed) {
                    return Some(message);
                }
                continue;
            };
            tokio::select! {
                biased;
                message = inner.next() => match message {
                    Some(message) => return Some(message),
                    None => self.inner = None,
                },
                changed = self.rate_updates.changed(), if rate_open => {
                    if let Some(message) = self.handle_rate_change(changed) {
                        return Some(message);
                    }
                }
            }
        }
    }
}

impl Drop for AgentEventStream {
    fn drop(&mut self) {
        self.loop_token.cancel();
        if let Some(handle) = self.producer_handle.take() {
            handle.abort();
        }
    }
}

#[cfg(test)]
mod tests;
