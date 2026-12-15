use crate::unified_agent::support::{
    BarrierTool, FailingInfraTool, GatedTool, ProviderStep, ScriptedProvider,
    StreamingChunkProcessRunner, has_state, model_name, query_tool_spec, run_process_tool,
    session_id, summary_contract, text_event, tool_call, tool_calls_event,
};
use merry_core::{InteractiveRunState, RuntimeEvent};
use merry_llm::GenerationConfig;
use merry_runtime::{
    Agent, AgentConfig, AgentError, AgentLoopBlockedReason, AgentLoopStatus, AgentModelSelection,
    AgentRunMessage, AgentSettingsUpdate, BeforeModelDecision, BridgePolicy,
    FINAL_OUTPUT_TOOL_NAME, HookDecision, HookSubscriptions, InputDelivery, RegisteredTool,
    Runtime, StepContext, StepInput, ToolExecutionOutcome, ToolFailurePolicy, TurnRequest,
};
use serde_json::json;
use std::{num::NonZeroUsize, sync::Arc, time::Duration};
use tokio::{sync::Notify, time::timeout};
use tokio_util::sync::CancellationToken;

fn build_shared_agent(id: &str, steps: Vec<ProviderStep>) -> (Agent, ScriptedProvider) {
    let provider = ScriptedProvider::new(steps);
    let runtime = Runtime::builder(session_id(id))
        .model_provider(Arc::new(provider.clone()), model_name())
        .register_tool(BarrierTool::registered("parallel_lookup", 2))
        .register_tool(run_process_tool())
        .allow_read_only_shell_process_actions(Arc::new(StreamingChunkProcessRunner {
            chunks: vec!["chunk-a\n", "chunk-b\n"],
        }))
        .max_parallel_tool_calls(NonZeroUsize::new(2).expect("non-zero"))
        .build()
        .expect("runtime builds");
    let config = AgentConfig::default().with_final_output_contract(summary_contract());
    (Agent::new(runtime, config), provider)
}

#[tokio::test(flavor = "current_thread")]
async fn three_entrypoints_share_parallel_tools_deltas_states_and_final_output() {
    let make_steps = || {
        vec![
            ProviderStep::Events(vec![Ok(tool_calls_event(vec![
                tool_call("c1", "parallel_lookup", json!({"query": "a"})),
                tool_call("c2", "parallel_lookup", json!({"query": "b"})),
            ]))]),
            ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
                "c3",
                "run_process",
                json!({"command": "rustc --version"}),
            )]))]),
            ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
                "c4",
                FINAL_OUTPUT_TOOL_NAME,
                json!({"summary": "all-good"}),
            )]))]),
        ]
    };

    // 1. start_turn
    let (agent_turn, _) = build_shared_agent("unified-entry-start-turn", make_steps());
    let mut run = agent_turn
        .start_turn(TurnRequest::new(
            StepInput::user_text("run").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .expect("start_turn succeeds");
    let mut observed = Vec::new();
    while let Some(msg) = run.next_message().await.expect("next_message") {
        if let AgentRunMessage::Event(ev) = msg {
            observed.push(ev);
        }
    }
    let result = run.result().await.expect("result");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert_eq!(
        result.final_output_json().expect("json").json(),
        r#"{"summary":"all-good"}"#
    );
    assert!(has_state(&observed, InteractiveRunState::RunningModel));
    assert!(has_state(&observed, InteractiveRunState::RunningTool));
    assert!(
        observed
            .iter()
            .any(|e| matches!(e, RuntimeEvent::ToolCallOutputDelta { delta, .. } if delta.contains("chunk-a"))),
        "start_turn must stream ToolCallOutputDelta"
    );

    // 2. run_turn
    let (agent_direct, _) = build_shared_agent("unified-entry-run-turn", make_steps());
    let direct = agent_direct
        .run_turn(TurnRequest::new(
            StepInput::user_text("run direct").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .await
        .expect("run_turn succeeds");
    assert_eq!(direct.status(), &AgentLoopStatus::Completed);
    assert_eq!(direct.model_turns_run(), 3);
    assert_eq!(
        direct.final_output_json().expect("json").json(),
        r#"{"summary":"all-good"}"#
    );

    // 3. start_session (plus second start_session verifying trajectory stays open!)
    let mut session_steps = make_steps();
    session_steps.push(ProviderStep::Events(vec![Ok(tool_calls_event(vec![
        tool_call(
            "c5",
            FINAL_OUTPUT_TOOL_NAME,
            json!({"summary": "second-session"}),
        ),
    ]))]));
    let (agent_session, _) = build_shared_agent("unified-entry-start-session", session_steps);
    let mut session1 = agent_session
        .start_session(StepContext::new(CancellationToken::new()))
        .expect("first session starts");
    let input1 = session1.input();
    let control1 = session1.control();

    // Wait for initial WaitingForInput
    let first_msg = session1.next_message().await.expect("first msg");
    assert!(matches!(
        first_msg,
        Some(AgentRunMessage::Event(
            RuntimeEvent::InteractiveRunStateChanged {
                state: InteractiveRunState::WaitingForInput
            }
        ))
    ));
    input1.submit("first turn").await.expect("submit");
    let mut session1_events = Vec::new();
    let mut saw_final_output = false;
    while let Some(msg) = session1.next_message().await.expect("session1 msg") {
        if let AgentRunMessage::Event(ev) = msg {
            if matches!(ev, RuntimeEvent::FinalOutputRecorded { .. }) {
                saw_final_output = true;
            }
            let done = saw_final_output
                && matches!(
                    ev,
                    RuntimeEvent::InteractiveRunStateChanged {
                        state: InteractiveRunState::WaitingForInput
                    }
                );
            session1_events.push(ev);
            if done {
                break;
            }
        }
    }
    assert!(has_state(
        &session1_events,
        InteractiveRunState::RunningTool
    ));
    assert!(session1_events.iter().any(
        |e| matches!(e, RuntimeEvent::ToolCallOutputDelta { delta, .. } if delta.contains("chunk-b"))
    ));
    control1.close().await.expect("close session 1");
    while session1.next_message().await.expect("drain").is_some() {}

    // Trajectory must still accept events on a second start_session!
    let snap_after_first = agent_session
        .runtime()
        .trajectory_snapshot()
        .await
        .expect("snapshot 1");
    assert!(
        !snap_after_first.is_closed(),
        "start_session exit must not close runtime trajectory"
    );

    let mut session2 = agent_session
        .start_session(StepContext::new(CancellationToken::new()))
        .expect("second session starts on same Agent");
    let input2 = session2.input();
    let control2 = session2.control();
    let _ = session2.next_message().await.expect("waiting");
    input2.submit("second turn").await.expect("submit 2");
    let mut saw_second_final = false;
    while let Some(msg) = session2.next_message().await.expect("session2 msg") {
        if let AgentRunMessage::Event(ev) = msg {
            if matches!(ev, RuntimeEvent::FinalOutputRecorded { .. }) {
                saw_second_final = true;
            }
            if saw_second_final
                && matches!(
                    ev,
                    RuntimeEvent::InteractiveRunStateChanged {
                        state: InteractiveRunState::WaitingForInput
                    }
                )
            {
                break;
            }
        }
    }
    assert!(saw_second_final);
    control2.close().await.expect("close session 2");
    while session2.next_message().await.expect("drain 2").is_some() {}

    let snap_after_second = agent_session
        .runtime()
        .trajectory_snapshot()
        .await
        .expect("snapshot 2");
    assert!(
        snap_after_second.records().len() > snap_after_first.records().len(),
        "second session must continue recording trajectory events"
    );

    // Idle apply_settings + Agent::close
    agent_session
        .apply_settings(
            AgentSettingsUpdate::default()
                .with_generation_config(GenerationConfig::default())
                .with_primary_model(AgentModelSelection::new(
                    Arc::new(ScriptedProvider::new(vec![])),
                    model_name(),
                    merry_llm::ModelRetryPolicy::disabled(),
                )),
        )
        .await
        .expect("idle apply_settings succeeds");
    agent_session.close().await.expect("agent close succeeds");
}

#[tokio::test(flavor = "current_thread")]
async fn single_instance_mutex_and_exit_after_turn_command_drain() {
    let gated_tool = GatedTool::new();
    let provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "c1",
            "slow_tool",
            json!({"query": "hold"}),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("finished"))]),
    ]);
    let runtime = Runtime::builder(session_id("unified-mutex-and-drain"))
        .model_provider(Arc::new(provider), model_name())
        .register_tool(gated_tool.registered("slow_tool"))
        .build()
        .expect("runtime builds");
    let agent = Agent::new(runtime, AgentConfig::default());

    let mut run = agent
        .start_turn(TurnRequest::new(
            StepInput::user_text("go").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .expect("first turn starts");

    // Concurrent second start must fail with AlreadyRunning via Runtime::acquire_active_step_permit
    let err = agent
        .start_session(StepContext::new(CancellationToken::new()))
        .err()
        .expect("concurrent start must fail");
    assert!(matches!(err, AgentError::AlreadyRunning { .. }));

    // Wait until slow tool enters, then release it and finish
    let entered = gated_tool.entered.notified();
    tokio::pin!(entered);
    entered.as_mut().enable();
    let input = run.input();
    let control = run.control();
    let drain_task = tokio::spawn(async move { run.result().await });
    timeout(Duration::from_secs(2), entered)
        .await
        .expect("tool entered");
    gated_tool.release.notify_one();

    let result = drain_task
        .await
        .expect("join")
        .expect("turn completed cleanly");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);

    // Commands sent after ExitAfterTurn completes must return Err(AgentError::RunClosed)
    let steer_err = input
        .steer("too late")
        .await
        .expect_err("closed run rejects steer");
    assert!(matches!(steer_err, AgentError::RunClosed));
    let extend_err = control
        .extend_budget(5)
        .await
        .expect_err("closed run rejects control");
    assert!(matches!(extend_err, AgentError::RunClosed));
}

#[tokio::test(flavor = "current_thread")]
async fn exit_after_turn_drains_buffered_race_commands_with_run_closed() {
    let step_started = Arc::new(Notify::new());
    let step_release = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![ProviderStep::Gated {
        started: Arc::clone(&step_started),
        release: Arc::clone(&step_release),
        events: vec![Ok(text_event("done quickly"))],
    }]);
    let runtime = Runtime::builder(session_id("unified-exit-race-drain"))
        .model_provider(Arc::new(provider), model_name())
        .build()
        .expect("runtime builds");
    let agent = Agent::new(runtime, AgentConfig::default());

    let mut run = agent
        .start_turn(TurnRequest::new(
            StepInput::user_text("hi").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .expect("start_turn");
    let control = run.control();
    let started_wait = step_started.notified();
    tokio::pin!(started_wait);
    started_wait.as_mut().enable();

    let result_task = tokio::spawn(async move { run.result().await });
    timeout(Duration::from_secs(2), started_wait)
        .await
        .expect("step started");

    // Release provider and concurrently race a control command against ExitAfterTurn exit.
    // The command must NEVER hang silently: either it succeeds before exit or returns RunClosed.
    step_release.notify_one();
    let raced = timeout(Duration::from_secs(2), control.extend_budget(2))
        .await
        .expect("command must resolve without hanging");
    assert!(matches!(raced, Ok(_) | Err(AgentError::RunClosed)));
    let result = result_task.await.expect("join").expect("result");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);

    // Follow-up command is guaranteed Err(RunClosed).
    assert!(matches!(
        control.compact(None, None).await,
        Err(AgentError::RunClosed)
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn cancel_and_wait_with_grace_releases_permit_cleanly() {
    let gated = GatedTool::new();
    let provider = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(tool_calls_event(
        vec![tool_call("c1", "slow_tool", json!({"query": "wait"}))],
    ))])]);
    let runtime = Runtime::builder(session_id("unified-grace-cancel"))
        .model_provider(Arc::new(provider), model_name())
        .register_tool(gated.registered("slow_tool"))
        .build()
        .expect("runtime builds");
    let agent = Agent::new(runtime, AgentConfig::default());

    let mut run = agent
        .start_turn(TurnRequest::new(
            StepInput::user_text("run slow").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .expect("turn starts");
    let entered = gated.entered.notified();
    tokio::pin!(entered);
    entered.as_mut().enable();

    timeout(Duration::from_secs(2), entered)
        .await
        .expect("tool entered");
    run.cancel_and_wait_with_grace(Duration::from_secs(1)).await;

    // Permit must be released immediately so a new turn starts cleanly.
    let next = agent
        .run_turn(TurnRequest::new(
            StepInput::user_text("next").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .await
        .expect("follow-up turn succeeds");
    assert_eq!(next.status(), &AgentLoopStatus::Completed);
}

#[tokio::test(flavor = "current_thread")]
async fn queue_controls_tool_failure_policy_and_host_or_block_bridge_policies() {
    // 1. Session queue controls (pause, snapshot, update, reorder, remove, flush, live update_settings, compact)
    let turn1_started = Arc::new(Notify::new());
    let turn1_release = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![
        ProviderStep::Gated {
            started: Arc::clone(&turn1_started),
            release: Arc::clone(&turn1_release),
            events: vec![Ok(text_event("first-done"))],
        },
        ProviderStep::Events(vec![Ok(text_event("second-done"))]),
    ]);
    let runtime = Runtime::builder(session_id("unified-queue-controls"))
        .model_provider(Arc::new(provider.clone()), model_name())
        .build()
        .expect("runtime builds");
    let agent = Agent::new(runtime, AgentConfig::default());
    let mut session = agent
        .start_session(StepContext::new(CancellationToken::new()))
        .expect("session starts");
    let input = session.input();
    let control = session.control();
    let _ = session.next_message().await.expect("waiting");

    let t1_wait = turn1_started.notified();
    tokio::pin!(t1_wait);
    t1_wait.as_mut().enable();
    input.submit("kickoff").await.expect("kickoff");
    timeout(Duration::from_secs(2), t1_wait)
        .await
        .expect("turn 1 started");

    // While turn 1 is in flight, queue two AfterTurn items, pause, edit, reorder, and remove
    let first = input.queue("alpha").await.expect("queue 1");
    let second = input.queue("beta").await.expect("queue 2");
    assert_eq!(first.delivery(), InputDelivery::AfterTurn);
    input.set_paused(true).await.expect("pause with items");
    input
        .update_by_id(first.id(), "alpha-edited")
        .await
        .expect("update");
    input
        .replace_pending_order(vec![second.id(), first.id()])
        .await
        .expect("reorder");
    let snap = input.snapshot().await.expect("snapshot");
    assert!(snap.paused);
    assert_eq!(snap.items.len(), 2);
    assert_eq!(snap.items[0].text(), "beta");
    assert_eq!(snap.items[1].text(), "alpha-edited");
    input.remove_by_id(second.id()).await.expect("remove");

    // Release turn 1; because queue is paused, session returns to WaitingForInput without dispatching alpha-edited
    turn1_release.notify_one();
    let mut saw_first = false;
    while let Some(msg) = session.next_message().await.expect("msg 1") {
        if let AgentRunMessage::Event(ev) = msg {
            if matches!(ev, RuntimeEvent::AssistantMessage { ref text, .. } if text == "first-done")
            {
                saw_first = true;
            }
            if saw_first
                && matches!(
                    ev,
                    RuntimeEvent::InteractiveRunStateChanged {
                        state: InteractiveRunState::WaitingForInput
                    }
                )
            {
                break;
            }
        }
    }
    assert!(saw_first);

    control
        .update_settings(
            AgentSettingsUpdate::default().with_generation_config(GenerationConfig::default()),
        )
        .await
        .expect("live update_settings");
    let compact_res = control.compact(None, None).await.expect("idle compact");
    assert!(compact_res.is_none());

    input.flush().await.expect("flush");
    let mut saw_assistant = false;
    while let Some(msg) = session.next_message().await.expect("msg") {
        if let AgentRunMessage::Event(ev) = msg {
            if matches!(ev, RuntimeEvent::AssistantMessage { ref text, .. } if text == "second-done")
            {
                saw_assistant = true;
            }
            if saw_assistant
                && matches!(
                    ev,
                    RuntimeEvent::InteractiveRunStateChanged {
                        state: InteractiveRunState::WaitingForInput
                    }
                )
            {
                break;
            }
        }
    }
    assert!(saw_assistant);
    control.cancel().await.expect("cancel session");
    while session.next_message().await.expect("drain").is_some() {}

    // 2. ToolFailurePolicy::AbortOnInfrastructure aborts cleanly and settles pending calls
    let fail_provider = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(
        tool_calls_event(vec![tool_call("f1", "flaky", json!({"query": "x"}))]),
    )])]);
    let fail_runtime = Runtime::builder(session_id("unified-abort-on-infra"))
        .model_provider(Arc::new(fail_provider), model_name())
        .register_tool(RegisteredTool::read_only(
            query_tool_spec("flaky"),
            Arc::new(FailingInfraTool),
        ))
        .build()
        .expect("runtime builds");
    let fail_agent = Agent::new(
        fail_runtime.clone(),
        AgentConfig::default().with_tool_failure_policy(ToolFailurePolicy::AbortOnInfrastructure),
    );
    let err = fail_agent
        .run_turn(TurnRequest::new(
            StepInput::user_text("call flaky").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .await
        .expect_err("AbortOnInfrastructure must return error");
    assert!(matches!(err, AgentError::Runtime { .. }));
    assert!(fail_runtime.pending_tool_calls().await.is_empty());

    // 3. BridgePolicy::BlockOnBridge (auto-enforced by run_turn) vs BridgePolicy::HostDriven (start_turn)
    let bridge_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "bh-1",
            "host_tool",
            json!({"query": "run"}),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("bridge done"))]),
    ]);
    let bridge_runtime = Runtime::builder(session_id("unified-host-driven-bridge"))
        .model_provider(Arc::new(bridge_provider), model_name())
        .allow_bridge_tools()
        .register_tool(RegisteredTool::bridge(query_tool_spec("host_tool")))
        .bridge_hook_subscriptions(HookSubscriptions::none().with_before_model_step(true))
        .build()
        .expect("runtime builds");
    let bridge_agent = Agent::new(
        bridge_runtime,
        AgentConfig::default().with_bridge_policy(BridgePolicy::HostDriven),
    );
    let mut bridge_run = bridge_agent
        .start_turn(TurnRequest::new(
            StepInput::user_text("use host tool").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .expect("start_turn");
    let mut handled_hook = 0;
    let mut handled_batch = 0;
    while let Some(msg) = bridge_run.next_message().await.expect("msg") {
        match msg {
            AgentRunMessage::HookInvocation { invocation } => {
                handled_hook += 1;
                bridge_run
                    .submit_hook_decision(
                        invocation.id(),
                        HookDecision::BeforeModelStep(BeforeModelDecision::Continue {
                            generation_override: None,
                            dynamic_steering_note: None,
                            force_compact: false,
                            ephemeral_blocks: Vec::new(),
                            compaction_user_context: None,
                        }),
                    )
                    .await
                    .expect("submit hook decision");
            }
            AgentRunMessage::ToolInvocations { batch } => {
                handled_batch += 1;
                let outcomes = batch
                    .calls()
                    .iter()
                    .map(|c| {
                        (
                            c.id().clone(),
                            ToolExecutionOutcome::succeeded_text("host-ok"),
                        )
                    })
                    .collect();
                bridge_run
                    .submit_bridge_tool_outcomes(batch.id(), outcomes)
                    .await
                    .expect("submit bridge outcomes");
            }
            AgentRunMessage::Event(_) => {}
            _ => {}
        }
    }
    let bridge_result = bridge_run.result().await.expect("bridge result");
    assert_eq!(bridge_result.status(), &AgentLoopStatus::Completed);
    assert_eq!(handled_hook, 2);
    assert_eq!(handled_batch, 1);

    // run_turn automatically enforces BlockOnBridge when configured with HostDriven
    let block_provider =
        ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(tool_calls_event(
            vec![tool_call("bb-1", "host_tool", json!({"query": "block"}))],
        ))])]);
    let block_runtime = Runtime::builder(session_id("unified-run-turn-block-on-bridge"))
        .model_provider(Arc::new(block_provider), model_name())
        .allow_bridge_tools()
        .register_tool(RegisteredTool::bridge(query_tool_spec("host_tool")))
        .build()
        .expect("runtime builds");
    let block_agent = Agent::new(block_runtime, AgentConfig::default());
    let block_res = block_agent
        .run_turn(TurnRequest::new(
            StepInput::user_text("block bridge").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .await
        .expect("run_turn returns Blocked without deadlock");
    assert!(matches!(
        block_res.status(),
        AgentLoopStatus::Blocked {
            reason: AgentLoopBlockedReason::BridgeToolCallRequested { .. }
        }
    ));
}
