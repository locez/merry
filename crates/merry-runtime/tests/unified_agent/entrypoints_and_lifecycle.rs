use crate::unified_agent::support::{
    BarrierTool, GatedTool, ProviderStep, ScriptedProvider, StreamingChunkProcessRunner,
    StuckBeforeModelHook, await_notified, close_session, has_state, model_name, run_process_tool,
    run_text_turn, session_id, simple_agent, start_session_waiting, summary_contract, text_event,
    text_event_with_usage, tool_call, tool_calls_event, turn_req,
};
use merry_core::{AgentRunState, RuntimeEvent};
use merry_llm::{GenerationConfig, ModelEvent, ModelOutputProgress, ModelRetryPolicy};
use merry_runtime::{
    Agent, AgentConfig, AgentError, AgentLoopStatus, AgentModelSelection, AgentRunMessage,
    AgentSettingsUpdate, FINAL_OUTPUT_TOOL_NAME, Runtime, StepContext,
};
use serde_json::json;
use std::{
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{sync::Notify, time::timeout};
use tokio_util::sync::CancellationToken;

fn build_shared_agent(id: &str, steps: Vec<ProviderStep>) -> Agent {
    let provider = ScriptedProvider::new(steps);
    let runtime = Runtime::builder(session_id(id))
        .model_provider(Arc::new(provider), model_name())
        .register_tool(BarrierTool::registered("parallel_lookup", 2))
        .register_tool(run_process_tool())
        .allow_read_only_shell_process_actions(Arc::new(StreamingChunkProcessRunner {
            chunks: vec!["chunk-a\n", "chunk-b\n"],
        }))
        .max_parallel_tool_calls(NonZeroUsize::new(2).expect("non-zero"))
        .build()
        .expect("runtime builds");
    Agent::new(
        runtime,
        AgentConfig::default().with_final_output_contract(summary_contract()),
    )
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
    let agent_turn = build_shared_agent("unified-entry-start-turn", make_steps());
    let mut run = agent_turn
        .start_turn(turn_req("run"))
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
    assert!(has_state(&observed, AgentRunState::RunningModel));
    assert!(has_state(&observed, AgentRunState::RunningTool));
    assert!(observed.iter().any(
        |e| matches!(e, RuntimeEvent::ToolCallOutputDelta { delta, .. } if delta.contains("chunk-a"))
    ));

    // 2. run_turn
    let agent_direct = build_shared_agent("unified-entry-run-turn", make_steps());
    let direct = run_text_turn(&agent_direct, "run direct")
        .await
        .expect("run_turn succeeds");
    assert_eq!(direct.status(), &AgentLoopStatus::Completed);
    assert_eq!(direct.model_turns_run(), 3);
    assert_eq!(
        direct.final_output_json().expect("json").json(),
        r#"{"summary":"all-good"}"#
    );

    // 3. start_session (plus second start_session verifying trajectory stays open)
    let mut session_steps = make_steps();
    session_steps.push(ProviderStep::Events(vec![Ok(tool_calls_event(vec![
        tool_call(
            "c5",
            FINAL_OUTPUT_TOOL_NAME,
            json!({"summary": "second-session"}),
        ),
    ]))]));
    let agent_session = build_shared_agent("unified-entry-start-session", session_steps);
    let (mut s1, input1, control1) = start_session_waiting(&agent_session).await;
    input1.submit("first turn").await.expect("submit");
    let mut s1_events = Vec::new();
    let mut saw_final = false;
    while let Some(msg) = s1.next_message().await.expect("session1 msg") {
        if let AgentRunMessage::Event(ev) = msg {
            if matches!(ev, RuntimeEvent::FinalOutputRecorded { .. }) {
                saw_final = true;
            }
            let done = saw_final
                && matches!(
                    ev,
                    RuntimeEvent::AgentRunStateChanged {
                        state: AgentRunState::WaitingForInput
                    }
                );
            s1_events.push(ev);
            if done {
                break;
            }
        }
    }
    assert!(has_state(&s1_events, AgentRunState::RunningTool));
    assert!(s1_events.iter().any(
        |e| matches!(e, RuntimeEvent::ToolCallOutputDelta { delta, .. } if delta.contains("chunk-b"))
    ));
    close_session(&mut s1, &control1).await;

    let snap1 = agent_session
        .runtime()
        .trajectory_snapshot()
        .await
        .expect("snapshot 1");
    assert!(!snap1.is_closed());

    let (mut s2, input2, control2) = start_session_waiting(&agent_session).await;
    input2.submit("second turn").await.expect("submit 2");
    let mut saw_second_final = false;
    while let Some(msg) = s2.next_message().await.expect("session2 msg") {
        if let AgentRunMessage::Event(ev) = msg {
            if matches!(ev, RuntimeEvent::FinalOutputRecorded { .. }) {
                saw_second_final = true;
            }
            if saw_second_final
                && matches!(
                    ev,
                    RuntimeEvent::AgentRunStateChanged {
                        state: AgentRunState::WaitingForInput
                    }
                )
            {
                break;
            }
        }
    }
    assert!(saw_second_final);
    close_session(&mut s2, &control2).await;

    let snap2 = agent_session
        .runtime()
        .trajectory_snapshot()
        .await
        .expect("snapshot 2");
    assert!(snap2.records().len() > snap1.records().len());

    agent_session
        .apply_settings(
            AgentSettingsUpdate::default()
                .with_generation_config(GenerationConfig::default())
                .with_primary_model(AgentModelSelection::new(
                    Arc::new(ScriptedProvider::new(vec![])),
                    model_name(),
                    ModelRetryPolicy::disabled(),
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

    let mut run = agent.start_turn(turn_req("go")).expect("first turn starts");
    let err = agent
        .start_session(StepContext::new(CancellationToken::new()))
        .err()
        .expect("concurrent start must fail");
    assert!(matches!(err, AgentError::AlreadyRunning { .. }));

    let input = run.input();
    let control = run.control();
    let drain_task = tokio::spawn(async move { run.result().await });
    await_notified(&gated_tool.entered, "tool entered").await;
    gated_tool.release.notify_one();

    let result = drain_task.await.expect("join").expect("turn completed");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert!(matches!(
        input.steer("too late").await,
        Err(AgentError::RunClosed)
    ));
    assert!(matches!(
        control.extend_budget(5).await,
        Err(AgentError::RunClosed)
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn exit_after_turn_drains_buffered_race_commands_with_run_closed() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let agent = simple_agent(
        "unified-exit-race-drain",
        ScriptedProvider::gated_first(Arc::clone(&started), Arc::clone(&release), "done", &[]),
    );

    let mut run = agent.start_turn(turn_req("hi")).expect("start_turn");
    let control = run.control();
    let result_task = tokio::spawn(async move { run.result().await });
    await_notified(&started, "step started").await;

    release.notify_one();
    let raced = timeout(Duration::from_secs(2), control.extend_budget(2))
        .await
        .expect("command must resolve without hanging");
    assert!(matches!(raced, Ok(_) | Err(AgentError::RunClosed)));
    let result = result_task.await.expect("join").expect("result");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);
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

    let mut run = agent.start_turn(turn_req("run slow")).expect("turn starts");
    await_notified(&gated.entered, "tool entered").await;
    run.cancel_and_wait_with_grace(Duration::from_secs(1)).await;

    let next = run_text_turn(&agent, "next")
        .await
        .expect("follow-up turn succeeds");
    assert_eq!(next.status(), &AgentLoopStatus::Completed);
}

#[tokio::test(flavor = "current_thread")]
async fn cancel_and_wait_with_grace_aborts_stuck_producer_and_releases_permit() {
    let entered = Arc::new(Notify::new());
    let dropped = Arc::new(AtomicBool::new(false));
    let provider = ScriptedProvider::text_steps(&["recovered after abort"]);
    let runtime = Runtime::builder(session_id("grace-abort-stuck-hook"))
        .model_provider(Arc::new(provider), model_name())
        .hooks(Arc::new(StuckBeforeModelHook::once(
            Arc::clone(&entered),
            Arc::clone(&dropped),
        )))
        .build()
        .expect("runtime builds");
    let agent = Agent::new(runtime, AgentConfig::default());

    let mut run = agent
        .start_turn(turn_req("hang in hook"))
        .expect("turn starts");
    await_notified(&entered, "uncooperative hook entered").await;
    assert!(!dropped.load(Ordering::Acquire));

    timeout(
        Duration::from_secs(2),
        run.cancel_and_wait_with_grace(Duration::from_millis(50)),
    )
    .await
    .expect("cancel_and_wait_with_grace completes promptly");
    assert!(dropped.load(Ordering::Acquire));

    let follow_up = run_text_turn(&agent, "next")
        .await
        .expect("follow-up turn succeeds after abort");
    assert_eq!(follow_up.status(), &AgentLoopStatus::Completed);
    assert_eq!(follow_up.final_output(), Some("recovered after abort"));
}

#[tokio::test(flavor = "current_thread")]
async fn stream_termination_is_monotonic_with_rate_updates() {
    let provider = ScriptedProvider::new(vec![ProviderStep::Events(vec![
        Ok(ModelEvent::Started),
        Ok(ModelEvent::OutputProgress {
            progress: Some(
                ModelOutputProgress::new(1_600, Duration::from_secs(8))
                    .with_reasoning_observed(true),
            ),
        }),
        Ok(ModelEvent::OutputTextDelta {
            delta: "streaming chunk ".to_owned(),
        }),
        Ok(text_event_with_usage("streaming chunk done", 100, 50)),
    ])]);
    let agent = simple_agent("monotonic-stream", provider);

    let mut run = agent.start_turn(turn_req("stream")).expect("start_turn");
    let mut saw_rate_update = false;
    while let Some(msg) = run.next_message().await.expect("msg") {
        if matches!(
            msg,
            AgentRunMessage::Event(RuntimeEvent::ModelOutputRateUpdated { .. })
        ) {
            saw_rate_update = true;
        }
    }
    assert!(saw_rate_update);
    for _ in 0..5 {
        assert!(run.next_message().await.expect("after-none").is_none());
    }
    assert_eq!(
        run.result().await.expect("result").status(),
        &AgentLoopStatus::Completed
    );
}
