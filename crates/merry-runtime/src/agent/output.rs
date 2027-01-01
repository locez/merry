//! Event projection, output emission, and pending-call settlement for [`super::actor::AgentActor`].

use super::{
    AgentError, AgentTurnResult, InputDelivery, InterruptReason,
    actor::AgentActor,
    queue::{AcceptedAgentInput, step_input_from_accepted},
};
use crate::{AgentLoopStatus, AgentRunMessage, FinalOutput, StepInput};
use merry_core::{AgentRunState, QueuedInputView, RuntimeEvent, RuntimeJournalEvent, ToolCallId};
use std::collections::BTreeSet;
use tokio::sync::broadcast;

pub(crate) enum PendingSettlementKind<'a> {
    UserInterrupted,
    Abandoned(&'a str),
    ExecutionFailure(&'a str),
}

impl PendingSettlementKind<'static> {
    pub(crate) fn for_interrupt(reason: InterruptReason) -> Self {
        match reason {
            InterruptReason::Timeout => {
                Self::Abandoned("agent turn timed out before tool call resolved")
            }
            InterruptReason::TokenBudget => {
                Self::Abandoned("agent turn exceeded token budget before tool call resolved")
            }
            InterruptReason::UserCancel
            | InterruptReason::ParentRedirect
            | InterruptReason::HostInterrupt => Self::UserInterrupted,
        }
    }
}

impl AgentActor {
    /// Durably settles every pending tool call in the runtime session, even if the output stream closed.
    pub(crate) async fn settle_all_pending_tool_calls(
        &mut self,
        kind: PendingSettlementKind<'_>,
    ) -> Result<(), AgentError> {
        self.settle_pending_tool_calls(kind, None).await
    }

    /// Durably settles pending tool calls (optionally filtered to `only_call_ids`), even if the output stream closed.
    pub(crate) async fn settle_pending_tool_calls(
        &mut self,
        kind: PendingSettlementKind<'_>,
        only_call_ids: Option<&BTreeSet<ToolCallId>>,
    ) -> Result<(), AgentError> {
        let pending = self.runtime.pending_tool_calls().await;
        let mut output_open = true;
        for call in pending
            .into_iter()
            .filter(|c| only_call_ids.is_none_or(|ids| ids.contains(c.id())))
        {
            let events = match kind {
                PendingSettlementKind::UserInterrupted => {
                    self.runtime
                        .submit_tool_interrupt_failure_with_active_permit(
                            call.id(),
                            &self.loop_permit,
                        )
                        .await?
                }
                PendingSettlementKind::Abandoned(reason) => {
                    self.runtime
                        .submit_tool_abandoned_failure_with_active_permit(
                            call.id(),
                            reason,
                            &self.loop_permit,
                        )
                        .await?
                }
                PendingSettlementKind::ExecutionFailure(message) => {
                    self.runtime
                        .submit_tool_execution_failure_with_active_permit(
                            call.id(),
                            message,
                            &self.loop_permit,
                        )
                        .await?
                }
            };
            if output_open {
                output_open = self.send_journal_events_best_effort(events).await;
            } else if !self.is_session_mode {
                self.retained_events
                    .extend(events.into_iter().filter(|e| !e.payload.is_transient()));
            }
        }
        Ok(())
    }

    pub(crate) async fn accept_pending_queue_all(
        &mut self,
    ) -> Result<Option<StepInput>, AgentError> {
        let accepted = self.queue.accept_all_pending();
        self.emit_accepted_inputs(accepted).await
    }

    pub(crate) async fn accept_pending_delivery(
        &mut self,
        delivery: InputDelivery,
    ) -> Result<Option<StepInput>, AgentError> {
        if !self.queue.has_delivery(delivery) {
            return Ok(None);
        }
        let accepted = self.queue.accept_by_delivery(delivery);
        self.emit_accepted_inputs(accepted).await
    }

    async fn emit_accepted_inputs(
        &mut self,
        accepted: Vec<AcceptedAgentInput>,
    ) -> Result<Option<StepInput>, AgentError> {
        if accepted.is_empty() {
            return Ok(None);
        }
        let inputs: Vec<QueuedInputView> = accepted.iter().map(|i| i.view().clone()).collect();
        self.runtime.record_queued_input_accepted(&inputs);
        self.send_event(RuntimeEvent::QueuedInputAccepted { inputs })
            .await?;
        self.send_queue_changed().await?;
        Ok(step_input_from_accepted(&accepted))
    }

    pub(crate) async fn finish_turn(
        &mut self,
        status: AgentLoopStatus,
        final_output: Option<String>,
        final_output_json: Option<FinalOutput>,
    ) -> AgentTurnResult {
        self.turn_ephemeral.clear();
        match self.runtime.complete_deferred_plan_mode_exit().await {
            Ok(Some(event)) => {
                self.send_journal_events_best_effort(vec![event]).await;
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "could not durably persist deferred plan mode exit; suppressing unpersisted event"
                );
            }
        }
        let session_usage = self.runtime.usage().await;
        AgentTurnResult::new(
            status,
            std::mem::take(&mut self.retained_events),
            self.model_turns_run,
            final_output,
            final_output_json,
            session_usage,
        )
    }

    pub(crate) async fn send_journal_events(
        &mut self,
        events: Vec<RuntimeJournalEvent>,
    ) -> Result<(), AgentError> {
        self.loop_guard.observe_journal_events(&events);
        for event in events {
            self.project_and_send_event(event).await?;
        }
        Ok(())
    }

    pub(crate) async fn send_journal_events_best_effort(
        &mut self,
        events: Vec<RuntimeJournalEvent>,
    ) -> bool {
        self.loop_guard.observe_journal_events(&events);
        let mut output_open = true;
        for event in events {
            if !self.is_session_mode && !event.payload.is_transient() {
                self.retained_events.push(event.clone());
            }
            if output_open {
                match self.projector.project(event, &self.runtime).await {
                    Ok(Some(projected)) => {
                        if self.send_event(projected).await.is_err() {
                            output_open = false;
                        }
                    }
                    Ok(None) => {}
                    Err(_) => output_open = false,
                }
            }
        }
        output_open
    }

    pub(crate) async fn project_and_send_event(
        &mut self,
        event: RuntimeJournalEvent,
    ) -> Result<(), AgentError> {
        if !self.is_session_mode && !event.payload.is_transient() {
            self.retained_events.push(event.clone());
        }
        if let Some(projected) = self.projector.project(event, &self.runtime).await? {
            self.send_event(projected).await?;
        }
        Ok(())
    }

    pub(crate) async fn forward_subagent_event(
        &mut self,
        event: Result<RuntimeJournalEvent, broadcast::error::RecvError>,
    ) -> Result<bool, AgentError> {
        match event {
            Ok(event) => {
                self.project_and_send_event(event).await?;
                Ok(true)
            }
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                tracing::warn!(
                    session_id = self.runtime.session_id().as_str(),
                    skipped,
                    "subagent lifecycle event receiver lagged; some live events were dropped"
                );
                Ok(true)
            }
            Err(broadcast::error::RecvError::Closed) => Ok(false),
        }
    }

    pub(crate) async fn forward_subagent_usage_event(
        &mut self,
        event: RuntimeJournalEvent,
    ) -> Result<(), AgentError> {
        // Latest-value overwrite telemetry: never enter `retained_events`.
        if let Some(projected) = self.projector.project(event, &self.runtime).await? {
            self.send_event(projected).await?;
        }
        Ok(())
    }

    pub(crate) async fn send_queue_changed(&self) -> Result<(), AgentError> {
        self.send_event(RuntimeEvent::QueuedInputsChanged {
            inputs: self.queue.snapshot(),
        })
        .await
    }

    pub(crate) async fn send_state(&self, state: AgentRunState) -> Result<(), AgentError> {
        self.send_event(RuntimeEvent::AgentRunStateChanged { state })
            .await
    }

    pub(crate) async fn send_event(&self, event: RuntimeEvent) -> Result<(), AgentError> {
        if matches!(&event, RuntimeEvent::ModelOutputRateUpdated { .. }) {
            if self.rate_sender.is_closed() {
                return Err(AgentError::RunClosed);
            }
            self.rate_sender.send_replace(Some(event));
            return Ok(());
        }
        self.message_sender
            .send(AgentRunMessage::Event(event))
            .await
            .map_err(|_| AgentError::RunClosed)
    }

    pub(crate) async fn send_waiting_if_open(&self) -> Result<(), AgentError> {
        if !self.loop_token.is_cancelled()
            && !self.close_requested
            && (self.handoff_parked
                || self.subagent_auto_wake_paused
                || !self.runtime.has_subagent_completion_notifications().await)
        {
            self.send_state(AgentRunState::WaitingForInput).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::PendingSettlementKind;
    use crate::{
        AgentConfig, RegisteredTool, Runtime, StepContext, StepInput,
        agent::{
            actor::{AgentActor, AgentActorInput},
            hooks::ActiveHandoffs,
        },
    };
    use futures_util::{StreamExt, stream};
    use merry_core::{
        ProviderName, RuntimeJournalPayload, SessionId, ToolInputSchema, ToolName, ToolSpec,
    };
    use merry_llm::{
        FinishReason, GenerationConfig, ModelCapabilities, ModelError, ModelEvent,
        ModelEventStream, ModelName, ModelOutput, ModelProvider, ModelProviderFuture, ModelRequest,
        ModelResponse, ModelStreamContext, ModelToolCall, ModelToolCallId, ToolArguments,
    };
    use schemars::Schema;
    use serde_json::json;
    use std::sync::{Arc, OnceLock};
    use tokio::sync::{mpsc, watch};
    use tokio_util::sync::CancellationToken;

    struct TwoPendingCallsProvider;

    impl ModelProvider for TwoPendingCallsProvider {
        fn name(&self) -> &ProviderName {
            static NAME: OnceLock<ProviderName> = OnceLock::new();
            NAME.get_or_init(|| ProviderName::new("test-closed-settle").expect("provider"))
        }

        fn capabilities(&self) -> &ModelCapabilities {
            static CAPS: OnceLock<ModelCapabilities> = OnceLock::new();
            CAPS.get_or_init(|| {
                ModelCapabilities::new(true, true, false, true, None, None).expect("caps")
            })
        }

        fn stream_model<'a>(
            &'a self,
            _request: ModelRequest,
            _context: ModelStreamContext,
        ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
            Box::pin(async move {
                let c1 = ModelToolCall::new(
                    ModelToolCallId::new("closed-1").expect("id"),
                    ToolName::new("alpha").expect("name"),
                    ToolArguments::try_from(json!({"query": "1"})).expect("args"),
                );
                let c2 = ModelToolCall::new(
                    ModelToolCallId::new("closed-2").expect("id"),
                    ToolName::new("beta").expect("name"),
                    ToolArguments::try_from(json!({"query": "2"})).expect("args"),
                );
                let ev = Ok(ModelEvent::Completed {
                    response: ModelResponse::new(
                        vec![ModelOutput::tool_call(c1), ModelOutput::tool_call(c2)],
                        FinishReason::ToolCalls,
                        None,
                    ),
                });
                Ok(Box::pin(stream::iter(vec![ev])) as ModelEventStream)
            })
        }
    }

    fn bridge_tool(name: &str) -> RegisteredTool {
        let schema = Schema::try_from(json!({
            "type": "object",
            "properties": { "query": { "type": "string" } },
            "required": ["query"]
        }))
        .expect("schema");
        RegisteredTool::bridge(
            ToolSpec::new(
                ToolName::new(name).expect("name"),
                "test bridge tool",
                ToolInputSchema::new(schema).expect("input schema"),
            )
            .expect("spec"),
        )
    }

    /// [B3] Dropping the consumer stream before settlement must still durably settle ALL pending calls.
    #[tokio::test]
    async fn settle_all_pending_tool_calls_completes_every_call_when_output_channel_is_closed() {
        let runtime = Runtime::builder(SessionId::new("b3-closed-channel-settlement").expect("id"))
            .model_provider(
                Arc::new(TwoPendingCallsProvider),
                ModelName::new("fake/model").expect("model"),
            )
            .register_tool(bridge_tool("alpha"))
            .register_tool(bridge_tool("beta"))
            .allow_bridge_tools()
            .build()
            .expect("runtime builds");

        let mut stream = runtime
            .step(
                StepInput::user_text("two pending calls").expect("input"),
                StepContext::new(CancellationToken::new()),
            )
            .expect("step starts");
        while stream.next().await.is_some() {}
        assert_eq!(runtime.pending_tool_calls().await.len(), 2);

        let (message_sender, message_receiver) = mpsc::channel(4);
        drop(message_receiver);
        let (rate_sender, _rate_receiver) = watch::channel(None);
        let (_cmd_tx, command_receiver) = mpsc::channel(4);
        let (_br_tx, bridge_receiver) = mpsc::channel(4);
        let (_hk_tx, hook_receiver) = mpsc::channel(4);
        let permit = runtime.acquire_active_step_permit().expect("permit");
        let mut actor = AgentActor::new(AgentActorInput {
            runtime: runtime.clone(),
            config: AgentConfig::default(),
            resolved_final_output: None,
            generation_config: GenerationConfig::default(),
            loop_token: CancellationToken::new(),
            loop_permit: permit,
            is_session_mode: false,
            command_receiver,
            subagent_event_receiver: runtime.subscribe_subagent_events(),
            subagent_usage_receiver: runtime.subscribe_subagent_usage(),
            subagent_completion_notify: runtime.subagent_completion_notify(),
            message_sender,
            rate_sender,
            bridge_receiver,
            hook_receiver,
            active_handoffs: ActiveHandoffs::new(),
        });

        actor
            .settle_all_pending_tool_calls(PendingSettlementKind::Abandoned(
                "consumer stream closed before settlement",
            ))
            .await
            .expect("closed output stream must not abort settlement");

        assert!(
            runtime.pending_tool_calls().await.is_empty(),
            "ALL pending calls must be durably settled even after output receiver dropped"
        );
        let resolved_count = actor
            .retained_events
            .iter()
            .filter(|e| matches!(e.payload, RuntimeJournalPayload::ToolCallResolved { .. }))
            .count();
        assert_eq!(resolved_count, 2);
    }
}
