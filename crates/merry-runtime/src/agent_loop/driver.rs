//! Synchronous and streaming entry points for the runtime agent loop.

use super::hook_step::{
    AfterStepHookAction, BeforeStepHookAction, DriverPreHookOutcome, StepHookContext,
    handle_driver_post_tool_outcome, run_after_model_step_hook, run_before_model_step_hook,
    run_driver_pre_tool_hooks, run_hook_force_compaction,
};
use super::producer::{
    AgentLoopStreamProducer, AgentLoopStreamProducerInput, run_agent_loop_stream_producer,
};
use super::{
    AgentLoopBlockedReason, AgentLoopConfig, AgentLoopError, AgentLoopResult, AgentLoopStatus,
    AgentRun, FinalOutputStepDecision, NativeFinalOutputDecision, PendingLoopToolCall, StepOutcome,
    TurnEphemeralState, blocked_reason_code, build_step_context, can_retry_structured_output,
    classify_step_events, collect_step_events, continuation_step_input,
    evaluate_and_record_final_output_call, evaluate_native_final_output_step,
    final_assistant_output_from_step, finish_agent_loop_result, max_model_turns_blocked_result,
    maybe_retry_final_output_tool_not_called, preempt_next_input_with_subagent_notification,
    structured_output_failure_result, take_subagent_notification, take_subagent_notification_input,
    tool_execution_cancelled_diagnostic, tool_resolution_diagnostic_code,
    tool_resolution_is_policy_denied, tool_resolution_status, trace_loop_error, trace_loop_finish,
};
use crate::{
    Runtime, RuntimeError, StepContext, StepInput, ToolExecutionContext,
    hooks::wave::{HookWaveContext, run_post_runtime_tool_hooks},
};
use std::sync::{Arc, atomic::AtomicU64};
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;

impl Runtime {
    /// Runs a bounded runtime-owned agent loop.
    ///
    /// The loop starts with one [`Runtime::step`]. If the step completes, fails,
    /// or is cancelled, the corresponding status is returned with all observed
    /// events. If the step records pending tool calls and more step budget
    /// remains, the loop executes registered runtime tools, appends their
    /// events, and starts a continuation step without adding a new user
    /// message.
    ///
    /// A batch preserves model order around exclusive tools. Adjacent tools
    /// explicitly registered as parallel-safe may execute concurrently up to
    /// the runtime limit; all other tools execute serially. The loop does not
    /// introduce provider conversation state. It owns the runtime active-step
    /// permit for the full step -> tool execution -> continuation sequence.
    /// While the loop is running, cloned runtime handles reject concurrent
    /// direct mutation APIs with [`RuntimeError::StepAlreadyActive`].
    /// Cancellation and generation controls are reused from `context` for
    /// every step and tool execution.
    pub async fn run_agent_loop(
        &self,
        input: StepInput,
        context: StepContext,
        config: AgentLoopConfig,
    ) -> Result<AgentLoopResult, AgentLoopError> {
        let (loop_token, generation_config, context_contract, _, _) = context.into_parts();
        let config = config
            .merge_context_final_output_contract(context_contract)
            .map_err(|source| {
                AgentLoopError::new(Vec::new(), RuntimeError::AgentLoopConfig { source })
            })?;
        let resolved_final_output = self
            .resolve_final_output_contract(config.final_output_contract())
            .map_err(|source| AgentLoopError::new(Vec::new(), source))?;
        let loop_permit = self
            .acquire_active_step_permit()
            .map_err(|source| AgentLoopError::new(Vec::new(), source))?;
        let mut next_input = Some(input);
        let mut deferred_user_input = None;
        let mut turn_ephemeral = TurnEphemeralState::default();
        let mut events = Vec::new();
        let mut subagent_event_receiver = self.subscribe_subagent_events();
        let mut model_turns_run = 0;
        let mut structured_output_retries: usize = 0;

        tracing::info!(
            event = "runtime.loop.start",
            session_id = self.session_id().as_str(),
            max_model_turns = config.max_model_turns(),
            "runtime loop start"
        );

        loop {
            preempt_next_input_with_subagent_notification(
                self,
                &mut next_input,
                &mut deferred_user_input,
            )
            .await;
            let mut input = next_input
                .take()
                .expect("agent loop always installs the next step input before continuing");
            turn_ephemeral.prepare_step_input(&mut input);
            let step_index = model_turns_run + 1;
            let before_ctx = StepHookContext {
                runtime: self,
                model_turn: step_index,
                max_model_turns: config.max_model_turns(),
                loop_token: &loop_token,
                loop_permit: &loop_permit,
            };
            let (step_generation_config, compaction_user_context, force_compact) =
                match run_before_model_step_hook(
                    &before_ctx,
                    &mut input,
                    generation_config.clone(),
                    None,
                )
                .await
                {
                    Ok(BeforeStepHookAction::Proceed {
                        generation_config,
                        compaction_user_context,
                        force_compact,
                    }) => (generation_config, compaction_user_context, force_compact),
                    Ok(BeforeStepHookAction::Finish {
                        status,
                        final_output,
                    }) => {
                        if matches!(status, AgentLoopStatus::StoppedByHook { .. }) {
                            trace_loop_finish(
                                self.session_id().as_str(),
                                "stopped_by_hook",
                                model_turns_run,
                                Some("before_model_step"),
                            );
                        }
                        return Ok(finish_agent_loop_result(
                            self,
                            status,
                            events,
                            model_turns_run,
                            final_output,
                        )
                        .await);
                    }
                    Err(source) => {
                        trace_loop_error(self.session_id().as_str(), model_turns_run, &source);
                        return Err(AgentLoopError::new(events, source));
                    }
                };
            if force_compact
                && let Err(source) = run_hook_force_compaction(
                    &before_ctx,
                    compaction_user_context.clone(),
                    &mut events,
                    None,
                )
                .await
            {
                trace_loop_error(self.session_id().as_str(), model_turns_run, &source);
                return Err(AgentLoopError::new(events, source));
            }
            tracing::info!(
                event = "runtime.step.start",
                session_id = self.session_id().as_str(),
                step_index,
                "runtime loop step start"
            );
            let step_context = build_step_context(
                loop_token.clone(),
                step_generation_config,
                resolved_final_output.as_ref(),
                compaction_user_context,
            );
            let stream =
                match self.step_with_active_permit(input, step_context, loop_permit.clone()) {
                    Ok(stream) => stream,
                    Err(source) => {
                        trace_loop_error(self.session_id().as_str(), model_turns_run, &source);
                        return Err(AgentLoopError::new(events, source));
                    }
                };
            model_turns_run += 1;

            let mut step_events = collect_step_events(stream).await;
            let step_final_output = final_assistant_output_from_step(&step_events);
            let outcome = classify_step_events(&step_events, resolved_final_output.as_ref());
            events.append(&mut step_events);
            drain_subagent_events(&mut subagent_event_receiver, &mut events);

            let after_ctx = StepHookContext {
                runtime: self,
                model_turn: model_turns_run,
                max_model_turns: config.max_model_turns(),
                loop_token: &loop_token,
                loop_permit: &loop_permit,
            };
            match run_after_model_step_hook(&after_ctx, &outcome, &step_final_output, None).await {
                Ok(AfterStepHookAction::Accept) => {}
                Ok(AfterStepHookAction::ContinueWithInput {
                    settled_events,
                    input,
                }) => {
                    events.extend(settled_events);
                    next_input = Some(input);
                    continue;
                }
                Ok(AfterStepHookAction::Finish {
                    settled_events,
                    status,
                    final_output,
                }) => {
                    events.extend(settled_events);
                    return Ok(finish_agent_loop_result(
                        self,
                        status,
                        events,
                        model_turns_run,
                        final_output,
                    )
                    .await);
                }
                Err(source) => {
                    trace_loop_error(self.session_id().as_str(), model_turns_run, &source);
                    return Err(AgentLoopError::new(events, source));
                }
            }

            match outcome {
                StepOutcome::Completed => {
                    loop {
                        if let Some(notification_input) =
                            take_subagent_notification_input(self).await
                        {
                            if model_turns_run >= config.max_model_turns() {
                                trace_loop_finish(
                                    self.session_id().as_str(),
                                    "blocked",
                                    model_turns_run,
                                    Some("max_model_turns_reached"),
                                );
                                return Ok(max_model_turns_blocked_result(
                                    self,
                                    &config,
                                    events,
                                    model_turns_run,
                                )
                                .await);
                            }
                            next_input = Some(notification_input);
                            break;
                        }
                        if let Some(deferred_user_input) = deferred_user_input.take() {
                            next_input = Some(deferred_user_input);
                            break;
                        }
                        if !self.has_active_subagents().await {
                            break;
                        }
                        let Some(notify) = self.subagent_completion_notify() else {
                            break;
                        };
                        let notified = notify.notified();
                        tokio::pin!(notified);
                        notified.as_mut().enable();
                        if self.has_subagent_completion_notifications().await
                            || !self.has_active_subagents().await
                        {
                            continue;
                        }
                        tokio::select! {
                            biased;
                            () = loop_token.cancelled() => {
                                let diagnostic = crate::agent_loop::agent_loop_cancelled_diagnostic();
                                trace_loop_finish(
                                    self.session_id().as_str(),
                                    "cancelled",
                                    model_turns_run,
                                    Some(diagnostic.code()),
                                );
                                return Ok(finish_agent_loop_result(
                                    self,
                                    AgentLoopStatus::Cancelled { diagnostic },
                                    events,
                                    model_turns_run,
                                    None,
                                )
                                .await);
                            }
                            subagent_event = subagent_event_receiver.recv() => {
                                if let Ok(event) = subagent_event {
                                    events.push(event);
                                }
                            }
                            () = notified.as_mut() => {}
                        }
                    }
                    drain_subagent_events(&mut subagent_event_receiver, &mut events);
                    if next_input.is_some() {
                        continue;
                    }
                    match evaluate_native_final_output_step(
                        self,
                        resolved_final_output.as_ref(),
                        step_final_output.as_deref(),
                        &config,
                        &mut structured_output_retries,
                        model_turns_run,
                    )
                    .await
                    {
                        Ok(NativeFinalOutputDecision::NotApplicable) => {}
                        Ok(NativeFinalOutputDecision::Recorded {
                            final_output,
                            events: mut final_events,
                        }) => {
                            events.append(&mut final_events);
                            trace_loop_finish(
                                self.session_id().as_str(),
                                "completed",
                                model_turns_run,
                                None,
                            );
                            self.schedule_memory_maintenance();
                            let session_usage = self.usage().await;
                            return Ok(AgentLoopResult::new_with_final_output_json(
                                AgentLoopStatus::Completed,
                                events,
                                model_turns_run,
                                None,
                                Some(final_output),
                                session_usage,
                            ));
                        }
                        Ok(NativeFinalOutputDecision::Retry { retry_input }) => {
                            next_input = Some(retry_input);
                            continue;
                        }
                        Ok(NativeFinalOutputDecision::Exhausted { error_message }) => {
                            trace_loop_finish(
                                self.session_id().as_str(),
                                "failed",
                                model_turns_run,
                                Some("structured_output_invalid"),
                            );
                            return Ok(structured_output_failure_result(
                                self,
                                events,
                                model_turns_run,
                                error_message,
                            )
                            .await);
                        }
                        Err(source) => {
                            trace_loop_error(self.session_id().as_str(), model_turns_run, &source);
                            return Err(AgentLoopError::new(events, source));
                        }
                    }
                    trace_loop_finish(
                        self.session_id().as_str(),
                        "completed",
                        model_turns_run,
                        None,
                    );
                    self.schedule_memory_maintenance();
                    return Ok(finish_agent_loop_result(
                        self,
                        AgentLoopStatus::Completed,
                        events,
                        model_turns_run,
                        step_final_output,
                    )
                    .await);
                }
                StepOutcome::Failed(diagnostic) => {
                    trace_loop_finish(
                        self.session_id().as_str(),
                        "failed",
                        model_turns_run,
                        Some(diagnostic.code()),
                    );
                    return Ok(finish_agent_loop_result(
                        self,
                        AgentLoopStatus::Failed { diagnostic },
                        events,
                        model_turns_run,
                        None,
                    )
                    .await);
                }
                StepOutcome::Cancelled(diagnostic) => {
                    trace_loop_finish(
                        self.session_id().as_str(),
                        "cancelled",
                        model_turns_run,
                        Some(diagnostic.code()),
                    );
                    return Ok(finish_agent_loop_result(
                        self,
                        AgentLoopStatus::Cancelled { diagnostic },
                        events,
                        model_turns_run,
                        None,
                    )
                    .await);
                }
                StepOutcome::Blocked(reason) => {
                    if matches!(reason, AgentLoopBlockedReason::FinalOutputToolNotCalled) {
                        match maybe_retry_final_output_tool_not_called(
                            &config,
                            &mut structured_output_retries,
                            model_turns_run,
                        ) {
                            Ok(Some(retry_input)) => {
                                next_input = Some(retry_input);
                                continue;
                            }
                            Ok(None) => {}
                            Err(source) => {
                                trace_loop_error(
                                    self.session_id().as_str(),
                                    model_turns_run,
                                    &source,
                                );
                                return Err(AgentLoopError::new(events, source));
                            }
                        }
                    }
                    trace_loop_finish(
                        self.session_id().as_str(),
                        "blocked",
                        model_turns_run,
                        Some(blocked_reason_code(&reason)),
                    );
                    return Ok(finish_agent_loop_result(
                        self,
                        AgentLoopStatus::Blocked { reason },
                        events,
                        model_turns_run,
                        None,
                    )
                    .await);
                }
                StepOutcome::Pending(PendingLoopToolCall::Bridge(call)) => {
                    trace_loop_finish(
                        self.session_id().as_str(),
                        "blocked",
                        model_turns_run,
                        Some("bridge_tool_call_requested"),
                    );
                    return Ok(finish_agent_loop_result(
                        self,
                        AgentLoopStatus::Blocked {
                            reason: AgentLoopBlockedReason::BridgeToolCallRequested {
                                call_id: call.id().clone(),
                                tool_name: call.name().clone(),
                            },
                        },
                        events,
                        model_turns_run,
                        None,
                    )
                    .await);
                }
                StepOutcome::ToolResultRecorded => {
                    if model_turns_run >= config.max_model_turns() {
                        trace_loop_finish(
                            self.session_id().as_str(),
                            "blocked",
                            model_turns_run,
                            Some("max_model_turns_reached"),
                        );
                        return Ok(max_model_turns_blocked_result(
                            self,
                            &config,
                            events,
                            model_turns_run,
                        )
                        .await);
                    }

                    next_input = Some(continuation_step_input());
                }
                StepOutcome::Pending(PendingLoopToolCall::FinalOutput(call)) => {
                    if let Some((notification_input, notification_text)) =
                        take_subagent_notification(self).await
                    {
                        let mut failure_events = match self
                            .submit_tool_execution_failure_with_active_permit(
                                call.id(),
                                &notification_text,
                                &loop_permit,
                            )
                            .await
                        {
                            Ok(events) => events,
                            Err(source) => {
                                trace_loop_error(
                                    self.session_id().as_str(),
                                    model_turns_run,
                                    &source,
                                );
                                return Err(AgentLoopError::new(events, source));
                            }
                        };
                        events.append(&mut failure_events);
                        if model_turns_run >= config.max_model_turns() {
                            trace_loop_finish(
                                self.session_id().as_str(),
                                "blocked",
                                model_turns_run,
                                Some("max_model_turns_reached"),
                            );
                            return Ok(max_model_turns_blocked_result(
                                self,
                                &config,
                                events,
                                model_turns_run,
                            )
                            .await);
                        }
                        next_input = Some(notification_input);
                        continue;
                    }
                    match evaluate_and_record_final_output_call(
                        self,
                        config.final_output_contract(),
                        call,
                        &loop_permit,
                    )
                    .await
                    {
                        Ok(FinalOutputStepDecision::ValidationFailed {
                            events: mut failure_events,
                            error_message,
                        }) => {
                            events.append(&mut failure_events);
                            structured_output_retries = structured_output_retries.saturating_add(1);
                            if can_retry_structured_output(
                                &config,
                                structured_output_retries,
                                model_turns_run,
                            ) {
                                next_input = Some(continuation_step_input());
                                continue;
                            }
                            return Ok(structured_output_failure_result(
                                self,
                                events,
                                model_turns_run,
                                error_message,
                            )
                            .await);
                        }
                        Ok(FinalOutputStepDecision::Recorded {
                            final_output,
                            events: mut final_events,
                        }) => {
                            events.append(&mut final_events);
                            trace_loop_finish(
                                self.session_id().as_str(),
                                "completed",
                                model_turns_run,
                                None,
                            );
                            let session_usage = self.usage().await;
                            return Ok(AgentLoopResult::new_with_final_output_json(
                                AgentLoopStatus::Completed,
                                events,
                                model_turns_run,
                                None,
                                Some(final_output),
                                session_usage,
                            ));
                        }
                        Err(source) => {
                            trace_loop_error(self.session_id().as_str(), model_turns_run, &source);
                            return Err(AgentLoopError::new(events, source));
                        }
                    }
                }
                StepOutcome::PendingBatch(calls) => {
                    if model_turns_run >= config.max_model_turns() {
                        return Ok(max_model_turns_blocked_result(
                            self,
                            &config,
                            events,
                            model_turns_run,
                        )
                        .await);
                    }

                    if let Some(call) = calls.iter().find_map(|call| match call {
                        PendingLoopToolCall::Bridge(call) => Some(call),
                        PendingLoopToolCall::Runtime(_) | PendingLoopToolCall::FinalOutput(_) => {
                            None
                        }
                    }) {
                        return Ok(finish_agent_loop_result(
                            self,
                            AgentLoopStatus::Blocked {
                                reason: AgentLoopBlockedReason::BridgeToolCallRequested {
                                    call_id: call.id().clone(),
                                    tool_name: call.name().clone(),
                                },
                            },
                            events,
                            model_turns_run,
                            None,
                        )
                        .await);
                    }

                    let runtime_calls = calls
                        .into_iter()
                        .map(|call| match call {
                            PendingLoopToolCall::Runtime(call) => call,
                            PendingLoopToolCall::FinalOutput(_) => {
                                unreachable!(
                                    "mixed final-output batches are rejected by provider step"
                                )
                            }
                            PendingLoopToolCall::Bridge(_) => {
                                unreachable!("bridge batches return before runtime execution")
                            }
                        })
                        .collect();
                    let wave = HookWaveContext {
                        runtime: self,
                        model_turn: model_turns_run,
                        token: &loop_token,
                        loop_permit: &loop_permit,
                    };
                    let allowed_calls =
                        match run_driver_pre_tool_hooks(&wave, runtime_calls, &mut events).await {
                            DriverPreHookOutcome::Proceed(calls) => calls,
                            DriverPreHookOutcome::Finish(res) => return *res,
                        };

                    if !allowed_calls.is_empty() {
                        let execution = self
                            .execute_tool_call_batch_with_active_permit(
                                allowed_calls.clone(),
                                ToolExecutionContext::new(loop_token.clone()),
                                &loop_permit,
                            )
                            .await;
                        let (mut execution_events, error) = execution.into_parts();
                        let post_outcome = run_post_runtime_tool_hooks(
                            &wave,
                            &allowed_calls,
                            &execution_events,
                            None,
                        )
                        .await;
                        events.append(&mut execution_events);

                        if let Some(early) =
                            handle_driver_post_tool_outcome(&wave, post_outcome, &mut events).await
                        {
                            return early;
                        }

                        if let Some(error) = error {
                            if let RuntimeError::ToolExecutionCancelled { call_id, .. } = error {
                                return Ok(finish_agent_loop_result(
                                    self,
                                    AgentLoopStatus::Cancelled {
                                        diagnostic: tool_execution_cancelled_diagnostic(&call_id),
                                    },
                                    events,
                                    model_turns_run,
                                    None,
                                )
                                .await);
                            }
                            trace_loop_error(self.session_id().as_str(), model_turns_run, &error);
                            return Err(AgentLoopError::new(events, error));
                        }
                    }

                    next_input = Some(continuation_step_input());
                }
                StepOutcome::Pending(PendingLoopToolCall::Runtime(call)) => {
                    if model_turns_run >= config.max_model_turns() {
                        trace_loop_finish(
                            self.session_id().as_str(),
                            "blocked",
                            model_turns_run,
                            Some("max_model_turns_reached"),
                        );
                        return Ok(max_model_turns_blocked_result(
                            self,
                            &config,
                            events,
                            model_turns_run,
                        )
                        .await);
                    }

                    let wave = HookWaveContext {
                        runtime: self,
                        model_turn: model_turns_run,
                        token: &loop_token,
                        loop_permit: &loop_permit,
                    };
                    let allowed_calls =
                        match run_driver_pre_tool_hooks(&wave, vec![call], &mut events).await {
                            DriverPreHookOutcome::Proceed(calls) => calls,
                            DriverPreHookOutcome::Finish(res) => return *res,
                        };

                    if let Some(allowed_call) = allowed_calls.into_iter().next() {
                        tracing::info!(
                            event = "runtime.tool.pending",
                            session_id = self.session_id().as_str(),
                            step_index = model_turns_run,
                            tool_call_id = allowed_call.id().as_str(),
                            tool_name = allowed_call.name().as_str(),
                            "runtime loop saw pending tool"
                        );
                        tracing::info!(
                            event = "runtime.tool.execute.start",
                            session_id = self.session_id().as_str(),
                            step_index = model_turns_run,
                            tool_call_id = allowed_call.id().as_str(),
                            tool_name = allowed_call.name().as_str(),
                            "runtime loop tool execution start"
                        );
                        match self
                            .execute_tool_call_with_active_permit(
                                allowed_call.id(),
                                ToolExecutionContext::new(loop_token.clone()),
                                &loop_permit,
                            )
                            .await
                        {
                            Ok(execution_events) => {
                                let post_outcome = run_post_runtime_tool_hooks(
                                    &wave,
                                    std::slice::from_ref(&allowed_call),
                                    &execution_events,
                                    None,
                                )
                                .await;
                                if !tool_resolution_is_policy_denied(&execution_events) {
                                    tracing::info!(
                                        event = "runtime.tool.execute.finish",
                                        session_id = self.session_id().as_str(),
                                        step_index = model_turns_run,
                                        tool_call_id = allowed_call.id().as_str(),
                                        tool_name = allowed_call.name().as_str(),
                                        status = tool_resolution_status(&execution_events),
                                        diagnostic_code =
                                            tool_resolution_diagnostic_code(&execution_events)
                                                .unwrap_or(""),
                                        "runtime loop tool execution finish"
                                    );
                                }
                                events.extend(execution_events);
                                if let Some(early) = handle_driver_post_tool_outcome(
                                    &wave,
                                    post_outcome,
                                    &mut events,
                                )
                                .await
                                {
                                    return early;
                                }
                            }
                            Err(RuntimeError::ToolExecutionCancelled { call_id, .. }) => {
                                trace_loop_finish(
                                    self.session_id().as_str(),
                                    "cancelled",
                                    model_turns_run,
                                    Some("tool_execution_cancelled"),
                                );
                                return Ok(finish_agent_loop_result(
                                    self,
                                    AgentLoopStatus::Cancelled {
                                        diagnostic: tool_execution_cancelled_diagnostic(&call_id),
                                    },
                                    events,
                                    model_turns_run,
                                    None,
                                )
                                .await);
                            }
                            Err(source) => {
                                trace_loop_error(
                                    self.session_id().as_str(),
                                    model_turns_run,
                                    &source,
                                );
                                return Err(AgentLoopError::new(events, source));
                            }
                        }
                    }

                    next_input = Some(continuation_step_input());
                }
            }
        }
    }

    /// Starts a bounded runtime-owned agent loop and returns live events.
    ///
    /// This has the same loop semantics as [`Runtime::run_agent_loop`], but it
    /// returns an [`AgentRun`] handle that yields each observed
    /// [`merry_core::RuntimeJournalEvent`] as soon as the underlying step or tool execution
    /// produces it. Dropping the handle cancels the loop token and aborts the
    /// loop producer as a final cleanup guard.
    pub fn run_agent_loop_stream(
        &self,
        input: StepInput,
        context: StepContext,
        config: AgentLoopConfig,
    ) -> Result<AgentRun, RuntimeError> {
        let (parent_token, generation_config, context_contract, _, _) = context.into_parts();
        let config = config
            .merge_context_final_output_contract(context_contract)
            .map_err(|source| RuntimeError::AgentLoopConfig { source })?;
        let resolved_final_output =
            self.resolve_final_output_contract(config.final_output_contract())?;
        let loop_permit = self.acquire_active_step_permit()?;
        let loop_token = parent_token.child_token();
        let producer_token = loop_token.clone();
        let (sender, receiver) = mpsc::channel(16);
        let (result_sender, result_receiver) = oneshot::channel();
        let (bridge_sender, bridge_receiver) = mpsc::channel(1);
        let bridge_resolution_epoch = Arc::new(AtomicU64::new(0));
        let producer_bridge_resolution_epoch = Arc::clone(&bridge_resolution_epoch);
        let (hook_sender, hook_receiver) = mpsc::channel(1);
        let hook_resolution_epoch = Arc::new(AtomicU64::new(0));
        let producer_hook_resolution_epoch = Arc::clone(&hook_resolution_epoch);
        let runtime = self.clone();
        let session_id = self.session_id().clone();
        let producer_handle = tokio::spawn(async move {
            let result = run_agent_loop_stream_producer(AgentLoopStreamProducer::new(
                AgentLoopStreamProducerInput {
                    runtime,
                    input,
                    loop_token: producer_token,
                    generation_config,
                    config,
                    resolved_final_output,
                    loop_permit,
                    sender,
                    bridge_receiver,
                    bridge_resolution_epoch: producer_bridge_resolution_epoch,
                    hook_receiver,
                    hook_resolution_epoch: producer_hook_resolution_epoch,
                },
            ))
            .await;
            let _ = result_sender.send(result);
        });

        Ok(AgentRun::new(
            session_id,
            ReceiverStream::new(receiver),
            loop_token,
            producer_handle,
            result_receiver,
            bridge_sender,
            bridge_resolution_epoch,
            hook_sender,
            hook_resolution_epoch,
        ))
    }
}

fn drain_subagent_events(
    receiver: &mut tokio::sync::broadcast::Receiver<merry_core::RuntimeJournalEvent>,
    events: &mut Vec<merry_core::RuntimeJournalEvent>,
) {
    loop {
        match receiver.try_recv() {
            Ok(event) => events.push(event),
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
            Err(
                tokio::sync::broadcast::error::TryRecvError::Empty
                | tokio::sync::broadcast::error::TryRecvError::Closed,
            ) => return,
        }
    }
}
