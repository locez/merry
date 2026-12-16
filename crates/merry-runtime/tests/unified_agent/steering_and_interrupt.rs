use crate::unified_agent::{
    subagent_support::{child_factory, runtime_with_subagents},
    support::{
        EchoTool, GatedTool, ProviderStep, ScriptedProvider, await_notified, close_session,
        extract_user_texts, model_name, read_tool_json, session_id, start_session_waiting,
        summary_contract, text_event, tool_call, tool_calls_event, turn_req,
    },
};
use merry_core::{AgentRunState, RuntimeEvent, ToolCallResultStatus};
use merry_runtime::{
    Agent, AgentConfig, AgentError, AgentLoopBlockedReason, AgentLoopStatus, AgentRunMessage,
    FINAL_OUTPUT_TOOL_NAME, InterruptReason, Runtime, SubagentConfig, SubagentManager, TurnBudget,
    UserMessageInput, WaitSubagentsToolOutput, child_agent_config, subagent_registered_tools,
};
use serde_json::json;
use std::{
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{sync::Notify, time::timeout};

#[tokio::test(flavor = "current_thread")]
async fn steer_waits_for_normal_tool_wave_atomicity_then_injects_next_step() {
    let gated = GatedTool::new();
    let provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "c1",
            "normal_tool",
            json!({"query": "work"}),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("steered answer"))]),
    ]);
    let runtime = Runtime::builder(session_id("unified-steer-normal-tool"))
        .model_provider(Arc::new(provider.clone()), model_name())
        .register_tool(gated.registered("normal_tool"))
        .build()
        .expect("runtime builds");
    let agent = Agent::new(runtime, AgentConfig::default());

    let mut run = agent
        .start_turn(turn_req("initial task"))
        .expect("turn starts");
    let input = run.input();
    let run_task = tokio::spawn(async move { run.result().await });
    await_notified(&gated.entered, "tool entered").await;

    input
        .steer("focus on edge cases")
        .await
        .expect("steer queued");
    gated.release.notify_one();

    let result = run_task.await.expect("join").expect("result");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert_eq!(result.final_output(), Some("steered answer"));
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        extract_user_texts(&requests[1])
            .iter()
            .any(|m| m.contains("focus on edge cases"))
    );
    assert!(!requests[1].batch_continuations().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn steer_yields_wait_subagents_cooperatively_without_cancelling_child() {
    let child_started = Arc::new(Notify::new());
    let child_release = Arc::new(Notify::new());
    let (cs, cr) = (Arc::clone(&child_started), Arc::clone(&child_release));
    let provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "c1",
            "spawn_subagents",
            json!({"tasks": [{"task": "slow background research"}]}),
        )]))]),
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "c2",
            "wait_subagents",
            json!({"mode": "all", "timeout_secs": 300}),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("pivoted after steer"))]),
    ]);
    let (runtime, _mgr) = runtime_with_subagents(
        "unified-steer-wait-subagents",
        provider.clone(),
        SubagentConfig::default(),
        child_factory(move |input| {
            let p =
                ScriptedProvider::gated_first(Arc::clone(&cs), Arc::clone(&cr), "child done", &[]);
            Runtime::builder(input.session_id)
                .model_provider(Arc::new(p), model_name())
                .build()
                .map(|rt| Agent::new(rt, child_agent_config()))
        }),
    );
    let agent = Agent::new(runtime.clone(), AgentConfig::default());
    let (mut stream, input, control) = start_session_waiting(&agent).await;
    input.submit("delegate and wait").await.expect("submit");

    let wait_started = Arc::new(Notify::new());
    let wait_started_clone = Arc::clone(&wait_started);
    let run_task = tokio::spawn(async move {
        let (mut saw_wait_tool, mut saw_pivot_text) = (false, false);
        while let Some(msg) = stream.next_message().await? {
            match &msg {
                AgentRunMessage::Event(RuntimeEvent::ToolCallStarted { call, .. })
                    if call.name().as_str() == "wait_subagents" =>
                {
                    saw_wait_tool = true;
                    wait_started_clone.notify_one();
                }
                AgentRunMessage::Event(RuntimeEvent::AssistantMessage { text, .. })
                    if text.contains("pivoted after steer") =>
                {
                    saw_pivot_text = true;
                }
                AgentRunMessage::Event(RuntimeEvent::AgentRunStateChanged {
                    state: AgentRunState::WaitingForInput,
                }) if saw_pivot_text => break,
                _ => {}
            }
        }
        Ok::<_, AgentError>((saw_wait_tool, saw_pivot_text, stream))
    });

    await_notified(&child_started, "child started").await;
    await_notified(&wait_started, "wait_subagents started").await;
    input
        .steer("stop waiting and answer now")
        .await
        .expect("steer accepted");

    let (saw_wait_tool, saw_pivot_text, mut stream) = timeout(Duration::from_secs(2), run_task)
        .await
        .expect("wait_subagents yields immediately")
        .expect("join")
        .expect("session yielded");
    assert!(saw_wait_tool && saw_pivot_text);

    let parsed: WaitSubagentsToolOutput = read_tool_json(&runtime, "c2").await;
    assert!(parsed.yielded_for_steer);
    assert!(!parsed.pending_agent_ids.is_empty());
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert!(
        extract_user_texts(&requests[2])
            .iter()
            .any(|t| t.contains("stop waiting and answer now"))
    );

    child_release.notify_one();
    close_session(&mut stream, &control).await;
}

#[tokio::test(flavor = "current_thread")]
async fn concurrent_wait_subagents_all_yield_and_acknowledge_completed_children() {
    let (fast_started, fast_release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (slow_started, slow_release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let spawn_idx = AtomicUsize::new(0);
    let (fs, fr, ss, sr) = (
        Arc::clone(&fast_started),
        Arc::clone(&fast_release),
        Arc::clone(&slow_started),
        Arc::clone(&slow_release),
    );
    let factory = child_factory(move |input| {
        let step = if spawn_idx.fetch_add(1, Ordering::AcqRel) == 0 {
            ProviderStep::Gated {
                started: Arc::clone(&fs),
                release: Arc::clone(&fr),
                events: vec![Ok(text_event("fast child finished"))],
            }
        } else {
            ProviderStep::Gated {
                started: Arc::clone(&ss),
                release: Arc::clone(&sr),
                events: vec![Ok(text_event("slow child finished"))],
            }
        };
        Runtime::builder(input.session_id)
            .model_provider(Arc::new(ScriptedProvider::new(vec![step])), model_name())
            .build()
            .map(|rt| Agent::new(rt, child_agent_config()))
    });
    let sid = session_id("concurrent-wait-yield");
    let manager = SubagentManager::new(sid.clone(), SubagentConfig::default(), factory);
    let provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "sp-1",
            "spawn_subagents",
            json!({
                "tasks": [
                    {"task": "fast child", "write_scope": []},
                    {"task": "slow child", "write_scope": []}
                ]
            }),
        )]))]),
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![
            tool_call(
                "w-1",
                "wait_subagents",
                json!({"mode": "all", "timeout_secs": 300}),
            ),
            tool_call(
                "w-2",
                "wait_subagents",
                json!({"mode": "all", "timeout_secs": 300}),
            ),
        ]))]),
        ProviderStep::Events(vec![Ok(text_event(
            "steered cleanly without dup notification",
        ))]),
    ]);
    let mut builder = Runtime::builder(sid)
        .model_provider(Arc::new(provider.clone()), model_name())
        .subagent_manager(manager.clone())
        .max_parallel_tool_calls(NonZeroUsize::new(2).expect("2"));
    for tool in subagent_registered_tools(manager).expect("subagent tools") {
        builder = builder.register_tool(tool);
    }
    let runtime = builder.build().expect("runtime builds");
    let agent = Agent::new(runtime.clone(), AgentConfig::default());
    let (mut stream, input, control) = start_session_waiting(&agent).await;
    input
        .submit("spawn two and wait in parallel")
        .await
        .expect("submit");

    let wait_batch_started = Arc::new(Notify::new());
    let fast_completed = Arc::new(Notify::new());
    let (wbs, fc) = (Arc::clone(&wait_batch_started), Arc::clone(&fast_completed));
    let run_task = tokio::spawn(async move {
        let mut wait_starts = 0usize;
        let mut saw_steered_reply = false;
        while let Some(msg) = stream.next_message().await? {
            match &msg {
                AgentRunMessage::Event(RuntimeEvent::ToolCallBatchStarted { batch, .. }) => {
                    wait_starts += batch
                        .calls()
                        .iter()
                        .filter(|c| c.name().as_str() == "wait_subagents")
                        .count();
                    if wait_starts >= 2 {
                        wbs.notify_one();
                    }
                }
                AgentRunMessage::Event(RuntimeEvent::ToolCallStarted { call, .. })
                    if call.name().as_str() == "wait_subagents" =>
                {
                    wait_starts += 1;
                    if wait_starts >= 2 {
                        wbs.notify_one();
                    }
                }
                AgentRunMessage::Event(RuntimeEvent::SubagentCompleted { .. }) => {
                    fc.notify_one();
                }
                AgentRunMessage::Event(RuntimeEvent::AssistantMessage { text, .. })
                    if text.contains("steered cleanly without dup notification") =>
                {
                    saw_steered_reply = true;
                }
                AgentRunMessage::Event(RuntimeEvent::AgentRunStateChanged {
                    state: AgentRunState::WaitingForInput,
                }) if saw_steered_reply => break,
                _ => {}
            }
        }
        Ok::<_, AgentError>((saw_steered_reply, stream))
    });

    await_notified(&fast_started, "fast child started").await;
    await_notified(&slow_started, "slow child started").await;
    await_notified(&wait_batch_started, "both wait_subagents started").await;

    fast_release.notify_one();
    await_notified(&fast_completed, "fast child completed").await;
    input.steer("pivot right now").await.expect("steer");

    let (saw_steered_reply, mut stream) = timeout(Duration::from_secs(2), run_task)
        .await
        .expect("both wait_subagents yield")
        .expect("join")
        .expect("session yielded");
    assert!(saw_steered_reply);

    for call_id in ["w-1", "w-2"] {
        let parsed: WaitSubagentsToolOutput = read_tool_json(&runtime, call_id).await;
        assert!(parsed.yielded_for_steer, "{call_id} must yield for steer");
    }
    let reqs = provider.requests();
    assert_eq!(reqs.len(), 3);
    let step3_users = extract_user_texts(&reqs[2]);
    assert!(step3_users.iter().any(|t| t.contains("pivot right now")));
    assert!(
        !step3_users
            .iter()
            .any(|t| t.contains("<subagent-notification>"))
    );

    slow_release.notify_one();
    close_session(&mut stream, &control).await;
}

#[tokio::test(flavor = "current_thread")]
async fn atomic_interrupt_redirect_and_halt_contracts() {
    // Part A: Interrupt with redirect=Some(msg) cancels slow tool cleanly and continues same AgentRun.
    let gated = GatedTool::new();
    let provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "c1",
            "slow_tool",
            json!({"query": "old"}),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("redirected result"))]),
    ]);
    let runtime = Runtime::builder(session_id("unified-interrupt-redirect"))
        .model_provider(Arc::new(provider.clone()), model_name())
        .register_tool(gated.registered("slow_tool"))
        .build()
        .expect("runtime builds");
    let agent = Agent::new(runtime.clone(), AgentConfig::default());

    let mut run = agent.start_turn(turn_req("old task")).expect("start_turn");
    let control = run.control();
    let run_task = tokio::spawn(async move {
        let mut saw_closed = false;
        while let Some(msg) = run.next_message().await? {
            if matches!(msg, AgentRunMessage::Event(RuntimeEvent::Closed)) {
                saw_closed = true;
            }
        }
        Ok::<_, AgentError>((saw_closed, run.result().await?))
    });
    await_notified(&gated.entered, "tool entered").await;
    control
        .interrupt(
            InterruptReason::ParentRedirect,
            Some(UserMessageInput::text_only("new redirected task").expect("msg")),
        )
        .await
        .expect("interrupt redirect accepted");

    let (saw_closed, result) = timeout(Duration::from_secs(2), run_task)
        .await
        .expect("redirected run completes")
        .expect("join")
        .expect("result");
    assert!(!saw_closed);
    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert_eq!(result.final_output(), Some("redirected result"));
    assert!(runtime.pending_tool_calls().await.is_empty());
    assert!(
        extract_user_texts(&provider.requests()[1])
            .iter()
            .any(|t| t.contains("new redirected task"))
    );

    // Part B: Interrupt with redirect=None in ExitAfterTurn returns Blocked(Interrupted).
    let gated2 = GatedTool::new();
    let provider2 = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(tool_calls_event(
        vec![tool_call("c2", "slow_tool", json!({"query": "halt"}))],
    ))])]);
    let runtime2 = Runtime::builder(session_id("unified-interrupt-halt"))
        .model_provider(Arc::new(provider2), model_name())
        .register_tool(gated2.registered("slow_tool"))
        .build()
        .expect("runtime builds");
    let agent2 = Agent::new(runtime2.clone(), AgentConfig::default());

    let mut run2 = agent2.start_turn(turn_req("work")).expect("start_turn 2");
    let control2 = run2.control();
    let run2_task = tokio::spawn(async move { run2.result().await });
    await_notified(&gated2.entered, "tool 2 entered").await;
    control2
        .interrupt(InterruptReason::UserCancel, None)
        .await
        .expect("interrupt halt accepted");

    let result2 = timeout(Duration::from_secs(2), run2_task)
        .await
        .expect("halt completes")
        .expect("join")
        .expect("result 2");
    assert_eq!(
        result2.status(),
        &AgentLoopStatus::Blocked {
            reason: AgentLoopBlockedReason::Interrupted {
                reason: InterruptReason::UserCancel,
            },
        }
    );
    assert!(runtime2.pending_tool_calls().await.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn steer_rejects_premature_final_output_and_after_turn_and_extend_budget_rules() {
    let step1_started = Arc::new(Notify::new());
    let step1_release = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![
        ProviderStep::Gated {
            started: Arc::clone(&step1_started),
            release: Arc::clone(&step1_release),
            events: vec![Ok(tool_calls_event(vec![tool_call(
                "fo-1",
                FINAL_OUTPUT_TOOL_NAME,
                json!({"summary": "premature"}),
            )]))],
        },
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "fo-2",
            FINAL_OUTPUT_TOOL_NAME,
            json!({"summary": "incorporated-steer"}),
        )]))]),
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "fo-3",
            FINAL_OUTPUT_TOOL_NAME,
            json!({"summary": "after-turn-completed"}),
        )]))]),
    ]);
    let runtime = Runtime::builder(session_id("unified-steer-final-output"))
        .model_provider(Arc::new(provider.clone()), model_name())
        .build()
        .expect("runtime builds");
    let config = AgentConfig::default()
        .with_final_output_contract(summary_contract())
        .with_budget(
            TurnBudget::default()
                .with_max_model_turns(2)
                .with_max_turns_ceiling(3),
        );
    let agent = Agent::new(runtime, config);

    let mut run = agent
        .start_turn(turn_req("draft summary"))
        .expect("start_turn");
    let (input, control) = (run.input(), run.control());
    let run_task = tokio::spawn(async move { run.result().await });
    await_notified(&step1_started, "step 1 started").await;

    input.steer("include metric X").await.expect("steer");
    input
        .queue("now polish for after-turn")
        .await
        .expect("after-turn queue");
    assert_eq!(
        control.extend_budget(10).await.expect("extend_budget"),
        3,
        "extend_budget clamps to max_turns_ceiling"
    );
    step1_release.notify_one();

    let result = timeout(Duration::from_secs(2), run_task)
        .await
        .expect("turn finishes")
        .expect("join")
        .expect("result");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert_eq!(result.model_turns_run(), 3);
    assert_eq!(
        result.final_output_json().expect("json").json(),
        r#"{"summary":"after-turn-completed"}"#
    );
    let reqs = provider.requests();
    assert_eq!(reqs.len(), 3);
    assert!(
        extract_user_texts(&reqs[1])
            .iter()
            .any(|t| t.contains("include metric X"))
    );
    assert!(
        extract_user_texts(&reqs[2])
            .iter()
            .any(|t| t.contains("now polish for after-turn"))
    );

    // AfterTurn is NEVER consumed when turn finishes Blocked.
    let gated = GatedTool::new();
    let provider_blocked = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(
        tool_calls_event(vec![tool_call("b1", "slow_tool", json!({"query": "x"}))]),
    )])]);
    let runtime_blocked =
        Runtime::builder(session_id("unified-after-turn-not-consumed-on-blocked"))
            .model_provider(Arc::new(provider_blocked.clone()), model_name())
            .register_tool(gated.registered("slow_tool"))
            .build()
            .expect("runtime builds");
    let agent_blocked = Agent::new(runtime_blocked, AgentConfig::default());
    let mut run_blocked = agent_blocked
        .start_turn(turn_req("start"))
        .expect("start_turn");
    let (input_b, control_b) = (run_blocked.input(), run_blocked.control());
    let blocked_task = tokio::spawn(async move { run_blocked.result().await });
    await_notified(&gated.entered, "entered").await;
    input_b
        .queue("must not run after interrupt")
        .await
        .expect("queue");
    control_b
        .interrupt(InterruptReason::HostInterrupt, None)
        .await
        .expect("interrupt");
    let blocked_result = blocked_task.await.expect("join").expect("result");
    assert_eq!(
        blocked_result.status(),
        &AgentLoopStatus::Blocked {
            reason: AgentLoopBlockedReason::Interrupted {
                reason: InterruptReason::HostInterrupt,
            },
        }
    );
    assert_eq!(provider_blocked.requests().len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn interrupt_during_tool_execution_allows_next_turn_runtime_tools() {
    let gated = GatedTool::new();
    let provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "t1-slow",
            "slow_tool",
            json!({"query": "first"}),
        )]))]),
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "t2-echo",
            "fast_echo",
            json!({"query": "second"}),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("turn 2 tool succeeded"))]),
    ]);
    let runtime = Runtime::builder(session_id("interrupt-next-tool"))
        .model_provider(Arc::new(provider), model_name())
        .register_tool(gated.registered("slow_tool"))
        .register_tool(EchoTool::registered("fast_echo"))
        .build()
        .expect("runtime builds");
    let agent = Agent::new(runtime.clone(), AgentConfig::default());
    let (mut stream, input, control) = start_session_waiting(&agent).await;

    input.submit("start slow turn").await.expect("submit 1");
    let turn1_done = Arc::new(Notify::new());
    let turn2_done = Arc::new(Notify::new());
    let (t1d, t2d) = (Arc::clone(&turn1_done), Arc::clone(&turn2_done));
    let driver = tokio::spawn(async move {
        let (mut saw_t2_tool, mut saw_t2_text) = (false, false);
        let mut waiting_count = 0usize;
        while let Some(msg) = stream.next_message().await? {
            match msg {
                AgentRunMessage::Event(RuntimeEvent::ToolCallFinished { result, .. })
                    if result.call_id().as_str() == "t2-echo"
                        && result.status() == ToolCallResultStatus::Succeeded =>
                {
                    saw_t2_tool = true;
                }
                AgentRunMessage::Event(RuntimeEvent::AssistantMessage { text, .. })
                    if text.contains("turn 2 tool succeeded") =>
                {
                    saw_t2_text = true;
                }
                AgentRunMessage::Event(RuntimeEvent::AgentRunStateChanged {
                    state: AgentRunState::WaitingForInput,
                }) => {
                    waiting_count += 1;
                    if waiting_count == 1 {
                        t1d.notify_one();
                    } else if saw_t2_text {
                        t2d.notify_one();
                        break;
                    }
                }
                _ => {}
            }
        }
        Ok::<_, AgentError>((saw_t2_tool, saw_t2_text, stream))
    });

    await_notified(&gated.entered, "slow tool entered").await;
    control
        .interrupt(InterruptReason::UserCancel, None)
        .await
        .expect("interrupt succeeds");
    await_notified(&turn1_done, "turn 1 settled").await;
    assert!(runtime.pending_tool_calls().await.is_empty());

    input.submit("run normal tool").await.expect("submit 2");
    await_notified(&turn2_done, "turn 2 settled").await;
    control.close().await.expect("close");
    let (saw_t2_tool, saw_t2_text, mut stream) = driver.await.expect("join").expect("stream ok");
    stream.wait_until_closed().await.expect("closed cleanly");
    assert!(saw_t2_tool && saw_t2_text);
}
