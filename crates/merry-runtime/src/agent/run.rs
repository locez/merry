//! Ordered single-consumer event and bridge handoff stream for [`crate::agent::AgentRun`].

use super::{AgentError, AgentTurnResult};
use crate::{
    AgentRunMessage, HookDecision, HookInvocation, HookInvocationId, RuntimeError,
    ToolExecutionOutcome,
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

struct HandoffSlot<Cmd, Pending, Id> {
    sender: mpsc::Sender<Cmd>,
    pending: Option<Pending>,
    watch: watch::Receiver<(u64, Option<Id>)>,
    observed_epoch: u64,
}

impl<Cmd, Pending, Id: PartialEq + Clone> HandoffSlot<Cmd, Pending, Id> {
    fn new(sender: mpsc::Sender<Cmd>, mut watch: watch::Receiver<(u64, Option<Id>)>) -> Self {
        let observed_epoch = watch.borrow_and_update().0;
        Self {
            sender,
            pending: None,
            watch,
            observed_epoch,
        }
    }

    fn clear(&mut self) {
        self.pending = None;
    }

    fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    fn sync(&mut self, id_of: fn(&Pending) -> &Id) {
        let (epoch, slot) = self.watch.borrow_and_update().clone();
        if epoch != self.observed_epoch
            || self
                .pending
                .as_ref()
                .is_some_and(|pending| slot.as_ref() != Some(id_of(pending)))
        {
            self.pending = None;
            self.observed_epoch = epoch;
        }
    }

    fn try_latch(&mut self, pending: Pending, id_of: fn(&Pending) -> &Id) -> bool {
        let (epoch, slot) = self.watch.borrow_and_update().clone();
        if slot.as_ref() != Some(id_of(&pending)) {
            return false;
        }
        self.observed_epoch = epoch;
        self.pending = Some(pending);
        true
    }

    async fn submit_inner(
        &mut self,
        expected_id: &Id,
        id_of: fn(&Pending) -> &Id,
        no_pending_error: AgentError,
        mismatch_reason: &'static str,
        build_command: impl FnOnce(oneshot::Sender<Result<(), RuntimeError>>) -> Cmd,
        keep_pending_on_err: impl FnOnce(&RuntimeError) -> bool,
    ) -> Result<(), AgentError> {
        let Some(expected) = self.pending.as_ref() else {
            return Err(no_pending_error);
        };
        if id_of(expected) != expected_id {
            return Err(AgentError::InvalidInput {
                reason: mismatch_reason,
            });
        }
        let (ack_sender, ack_receiver) = oneshot::channel();
        let command = build_command(ack_sender);
        match submit_handoff_command(
            &self.sender,
            command,
            ack_receiver,
            &mut self.watch,
            self.observed_epoch,
            expected_id,
            no_pending_error,
        )
        .await
        {
            Ok(Ok(())) => {
                self.pending = None;
                Ok(())
            }
            Ok(Err(error)) => {
                if !keep_pending_on_err(&error) {
                    self.pending = None;
                }
                Err(AgentError::from(error))
            }
            Err(error) => {
                self.sync(id_of);
                self.pending = None;
                Err(error)
            }
        }
    }
}

/// Ordered single-consumer event and bridge handoff stream for an [`crate::agent::AgentRun`].
pub struct AgentEventStream {
    inner: Option<ReceiverStream<AgentRunMessage>>,
    rate_updates: watch::Receiver<Option<RuntimeEvent>>,
    rate_updates_closed: bool,
    loop_token: CancellationToken,
    producer_handle: Option<JoinHandle<Result<Option<AgentTurnResult>, AgentError>>>,
    turn_result: Option<AgentTurnResult>,
    terminal_error: Option<AgentError>,
    bridge: HandoffSlot<BridgeToolResultCommand, PendingToolCallBatch, ToolCallBatchId>,
    hook: HandoffSlot<HookDecisionCommand, HookInvocation, HookInvocationId>,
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
    pub(crate) fn new(parts: AgentEventStreamParts) -> Self {
        Self {
            inner: Some(parts.messages),
            rate_updates: parts.rate_updates,
            rate_updates_closed: false,
            loop_token: parts.loop_token,
            producer_handle: Some(parts.producer_handle),
            turn_result: None,
            terminal_error: None,
            bridge: HandoffSlot::new(parts.bridge_sender, parts.bridge_watch),
            hook: HandoffSlot::new(parts.hook_sender, parts.hook_watch),
            buffered_handoff: None,
        }
    }

    fn synchronize_bridge_resolution(&mut self) {
        if self.loop_token.is_cancelled() {
            self.bridge.clear();
            self.hook.clear();
            self.buffered_handoff = None;
            return;
        }
        self.bridge.sync(PendingToolCallBatch::id);
        self.hook.sync(HookInvocation::id);
    }

    /// Returns the next ordered runtime event, host tool batch, or bridged hook invocation.
    pub async fn next_message(&mut self) -> Result<Option<AgentRunMessage>, AgentError> {
        self.synchronize_bridge_resolution();
        if self.bridge.is_pending() {
            return Err(AgentError::ToolInvocationsPending);
        }
        if self.hook.is_pending() {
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
                AgentRunMessage::ToolInvocations { batch }
                    if !self
                        .bridge
                        .try_latch(batch.clone(), PendingToolCallBatch::id) =>
                {
                    continue;
                }
                AgentRunMessage::HookInvocation { invocation }
                    if !self.hook.try_latch(invocation.clone(), HookInvocation::id) =>
                {
                    continue;
                }
                _ => {}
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
        if self
            .bridge
            .pending
            .as_ref()
            .is_some_and(|b| b.id() == batch_id)
            && outcomes.is_empty()
        {
            return Err(AgentError::InvalidInput {
                reason: "bridge tool outcome batch must not be empty",
            });
        }
        self.bridge
            .submit_inner(
                batch_id,
                PendingToolCallBatch::id,
                AgentError::NoPendingToolInvocations,
                "bridge tool batch id does not match pending batch",
                |ack_sender| BridgeToolResultCommand {
                    payload: BridgeToolResultPayload::Outcomes {
                        batch_id: batch_id.clone(),
                        outcomes,
                    },
                    ack_sender,
                },
                RuntimeError::is_retryable_bridge_tool_result,
            )
            .await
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
        self.hook
            .submit_inner(
                invocation_id,
                HookInvocation::id,
                AgentError::NoPendingHookInvocation,
                "hook invocation id does not match pending invocation",
                |ack_sender| HookDecisionCommand {
                    invocation_id: invocation_id.clone(),
                    outcome,
                    ack_sender,
                },
                |_| true,
            )
            .await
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
                self.bridge.clear();
                self.buffered_handoff = Some(message);
                Err(AgentError::ToolInvocationsPending)
            }
            Some(message @ AgentRunMessage::HookInvocation { .. }) => {
                self.hook.clear();
                self.buffered_handoff = Some(message);
                Err(AgentError::HookInvocationPending)
            }
            None => Ok(None),
        }
    }

    /// Drains remaining events until the run closes cleanly, preserving any unexpected host
    /// handoff for recovery via [`Self::next_message`].
    pub async fn wait_until_closed(&mut self) -> Result<(), AgentError> {
        while self.next_event().await?.is_some() {}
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
        self.cancel_and_wait_until_closed().await?;
        self.turn_result.take().ok_or(AgentError::RunClosed)
    }

    fn begin_cancellation(&mut self) {
        self.loop_token.cancel();
        self.bridge.clear();
        self.hook.clear();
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

/// Sends a bridge tool or hook handoff command while watching for concurrent invalidation so
/// host callers never deadlock on interrupt/cancel/timeout and never drop a concurrent `Ok(())`.
async fn submit_handoff_command<C, Id: PartialEq>(
    sender: &mpsc::Sender<C>,
    command: C,
    mut ack_receiver: oneshot::Receiver<Result<(), RuntimeError>>,
    watch_rx: &mut watch::Receiver<(u64, Option<Id>)>,
    expected_epoch: u64,
    expected_id: &Id,
    no_pending_error: AgentError,
) -> Result<Result<(), RuntimeError>, AgentError> {
    let stale = |(epoch, slot): &(u64, Option<Id>)| {
        *epoch != expected_epoch || slot.as_ref() != Some(expected_id)
    };
    let sent = tokio::select! {
        biased;
        watch_res = watch_rx.wait_for(stale) => {
            return Err(match watch_res {
                Ok(_) => no_pending_error,
                Err(_) => AgentError::RunClosed,
            });
        }
        res = sender.send(command) => res,
    };
    if sent.is_err() {
        return Err(AgentError::RunClosed);
    }
    let acked = tokio::select! {
        biased;
        res = &mut ack_receiver => res,
        watch_res = watch_rx.wait_for(stale) => {
            if let Ok(result) = ack_receiver.try_recv() {
                Ok(result)
            } else {
                return Err(match watch_res {
                    Ok(_) => no_pending_error,
                    Err(_) => AgentError::RunClosed,
                });
            }
        }
    };
    match acked {
        Ok(Err(
            RuntimeError::HookInvocationIdMismatch { .. }
            | RuntimeError::BridgeToolResultBatchIdMismatch { .. },
        )) if stale(&watch_rx.borrow()) => Err(no_pending_error),
        Ok(result) => Ok(result),
        Err(_) if stale(&watch_rx.borrow()) => Err(no_pending_error),
        Err(_) => Err(AgentError::RunClosed),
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
