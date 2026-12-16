use crate::unified_agent::support::{
    GatedTool, ProviderStep, ScriptedProvider, extract_user_texts, model_name, session_id,
    summary_contract, text_event, tool_call, tool_calls_event,
};
use merry_core::{InteractiveRunState, RuntimeEvent, ToolOutput};
use merry_runtime::{
    Agent, AgentConfig, AgentLoopBlockedReason, AgentLoopStatus, AgentRunMessage,
    ChildAgentFactory, ChildAgentInput, FINAL_OUTPUT_TOOL_NAME, Runtime, StepContext, StepInput,
    SubagentConfig, SubagentManager, TurnBudget, TurnRequest, UserMessageInput,
    WaitSubagentsToolOutput, agent::InterruptReason, child_agent_config, subagent_registered_tools,
};
use serde_json::json;
use std::{sync::Arc, time::Duration};
use tokio::{sync::Notify, time::timeout};
use tokio_util::sync::CancellationToken;

struct SlowChildFactory {
    child_started: Arc<Notify>,
    child_release: Arc<Notify>,
}

impl ChildAgentFactory for SlowChildFactory {
    fn build_child(&self, input: ChildAgentInput) -> Result<Agent, merry_runtime::RuntimeError> {
        let provider = ScriptedProvider::new(vec![ProviderStep::Gated {
            started: Arc::clone(&self.child_started),
            release: Arc::clone(&self.child_release),
            events: vec![Ok(text_event("child done"))],
        }]);
        Runtime::builder(input.session_id)
            .model_provider(Arc::new(provider), model_name())
            .build()
            .map(|rt| Agent::new(rt, child_agent_config()))
    }
}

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
        .start_turn(TurnRequest::new(
            StepInput::user_text("initial task").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .expect("turn starts");
    let input = run.input();
    let entered = gated.entered.notified();
    tokio::pin!(entered);
    entered.as_mut().enable();

    let run_task = tokio::spawn(async move { run.result().await });
    timeout(Duration::from_secs(2), entered)
        .await
        .expect("tool entered");

    // Send steer while normal tool is running: tool must NOT be cancelled.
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
    let user_msgs = extract_user_texts(&requests[1]);
    assert!(
        user_msgs.iter().any(|m| m.contains("focus on edge cases")),
        "next model step must include steer message: {user_msgs:?}"
    );
    assert!(
        !requests[1].batch_continuations().is_empty(),
        "normal tool must finish atomically and pass its result into step 2"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn steer_yields_wait_subagents_cooperatively_without_cancelling_child() {
    let child_started = Arc::new(Notify::new());
    let child_release = Arc::new(Notify::new());
    let manager = SubagentManager::new(
        session_id("unified-steer-wait-subagents"),
        SubagentConfig::default(),
        Arc::new(SlowChildFactory {
            child_started: Arc::clone(&child_started),
            child_release: Arc::clone(&child_release),
        }),
    );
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
    let mut builder = Runtime::builder(session_id("unified-steer-wait-subagents"))
        .model_provider(Arc::new(provider.clone()), model_name())
        .subagent_manager(manager.clone());
    for tool in subagent_registered_tools(manager.clone()).expect("subagent tools") {
        builder = builder.register_tool(tool);
    }
    let runtime = builder.build().expect("runtime builds");
    let agent = Agent::new(runtime.clone(), AgentConfig::default());

    let (mut stream, input, control) = agent
        .start_session(StepContext::new(CancellationToken::new()))
        .expect("session starts")
        .split();
    input.submit("delegate and wait").await.expect("submit");
    let child_started_wait = child_started.notified();
    tokio::pin!(child_started_wait);
    child_started_wait.as_mut().enable();

    let wait_started = Arc::new(Notify::new());
    let wait_started_clone = Arc::clone(&wait_started);
    let run_task = tokio::spawn(async move {
        let mut saw_wait_tool = false;
        let mut saw_pivot_text = false;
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
                AgentRunMessage::Event(RuntimeEvent::InteractiveRunStateChanged {
                    state: InteractiveRunState::WaitingForInput,
                }) if saw_pivot_text => {
                    break;
                }
                _ => {}
            }
        }
        Ok::<_, merry_runtime::AgentError>((saw_wait_tool, saw_pivot_text, stream))
    });

    timeout(Duration::from_secs(2), child_started_wait)
        .await
        .expect("child started");
    let wait_ready = wait_started.notified();
    tokio::pin!(wait_ready);
    wait_ready.as_mut().enable();
    timeout(Duration::from_secs(2), wait_ready)
        .await
        .expect("wait_subagents started");

    // Steer while wait_subagents is parked; must yield immediately without cancelling child!
    input
        .steer("stop waiting and answer now")
        .await
        .expect("steer accepted");

    let (saw_wait_tool, saw_pivot_text, mut stream) = timeout(Duration::from_secs(2), run_task)
        .await
        .expect("wait_subagents must yield immediately on steer")
        .expect("join")
        .expect("session yielded");
    assert!(saw_wait_tool);
    assert!(saw_pivot_text);

    // Verify wait_subagents tool result serialized yielded_for_steer = true and child stayed running!
    let wait_output_raw = runtime
        .read_tool_output(&merry_core::ToolCallId::new("c2").expect("id"))
        .await
        .expect("read tool output")
        .expect("wait_subagents output recorded");
    let raw_json = match wait_output_raw {
        ToolOutput::Json { json } | ToolOutput::Text { text: json } => json,
    };
    let parsed: WaitSubagentsToolOutput =
        serde_json::from_str(&raw_json).expect("valid WaitSubagentsToolOutput");
    assert!(parsed.yielded_for_steer, "must set yielded_for_steer=true");
    assert!(!parsed.pending_agent_ids.is_empty(), "child stays pending");

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert!(
        extract_user_texts(&requests[2])
            .iter()
            .any(|t| t.contains("stop waiting and answer now"))
    );

    // Cleanly release background child and close session
    child_release.notify_one();
    control.close().await.expect("close session");
    let _ = stream.wait_until_closed().await;
}

#[tokio::test(flavor = "current_thread")]
async fn atomic_interrupt_redirect_and_halt_contracts() {
    // Part A: Interrupt with redirect=Some(msg) cancels slow tool cleanly and continues same AgentRun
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

    let mut run = agent
        .start_turn(TurnRequest::new(
            StepInput::user_text("old task").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .expect("start_turn");
    let control = run.control();
    let entered = gated.entered.notified();
    tokio::pin!(entered);
    entered.as_mut().enable();

    let run_task = tokio::spawn(async move {
        let mut saw_closed = false;
        while let Some(msg) = run.next_message().await? {
            if matches!(msg, AgentRunMessage::Event(RuntimeEvent::Closed)) {
                saw_closed = true;
            }
        }
        let result = run.result().await?;
        Ok::<_, merry_runtime::AgentError>((saw_closed, result))
    });

    timeout(Duration::from_secs(2), entered)
        .await
        .expect("tool entered");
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
    assert!(!saw_closed, "redirect must not emit terminal Closed");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert_eq!(result.final_output(), Some("redirected result"));
    assert!(runtime.pending_tool_calls().await.is_empty());
    assert!(
        extract_user_texts(&provider.requests()[1])
            .iter()
            .any(|t| t.contains("new redirected task"))
    );

    // Part B: Interrupt with redirect=None in ExitAfterTurn returns Blocked(Interrupted) & clean pending calls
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

    let mut run2 = agent2
        .start_turn(TurnRequest::new(
            StepInput::user_text("work").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .expect("start_turn 2");
    let control2 = run2.control();
    let entered2 = gated2.entered.notified();
    tokio::pin!(entered2);
    entered2.as_mut().enable();

    let run2_task = tokio::spawn(async move { run2.result().await });
    timeout(Duration::from_secs(2), entered2)
        .await
        .expect("tool 2 entered");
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
    assert!(
        runtime2.pending_tool_calls().await.is_empty(),
        "pending_tool_calls must be empty after interrupt"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn steer_rejects_premature_final_output_and_after_turn_and_extend_budget_rules() {
    // 1. Premature merry_final_output rejected when NextBoundary steer arrived during model step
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
        .start_turn(TurnRequest::new(
            StepInput::user_text("draft summary").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .expect("start_turn");
    let input = run.input();
    let control = run.control();

    let s1 = step1_started.notified();
    tokio::pin!(s1);
    s1.as_mut().enable();
    let run_task = tokio::spawn(async move { run.result().await });
    timeout(Duration::from_secs(2), s1)
        .await
        .expect("step 1 started");

    // Queue BOTH NextBoundary steer and AfterTurn follow-up, and extend budget past ceiling (2 + 10 => clamped to 3!)
    input.steer("include metric X").await.expect("steer");
    input
        .queue("now polish for after-turn")
        .await
        .expect("after-turn queue");
    let updated_limit = control.extend_budget(10).await.expect("extend_budget");
    assert_eq!(
        updated_limit, 3,
        "extend_budget must clamp to max_turns_ceiling"
    );
    step1_release.notify_one();

    let result = timeout(Duration::from_secs(2), run_task)
        .await
        .expect("turn finishes")
        .expect("join")
        .expect("result");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert_eq!(
        result.model_turns_run(),
        3,
        "model_turns_run must not reset on extend_budget"
    );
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

    // 2. AfterTurn is NEVER consumed when turn finishes Blocked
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
        .start_turn(TurnRequest::new(
            StepInput::user_text("start").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .expect("start_turn");
    let input_b = run_blocked.input();
    let control_b = run_blocked.control();
    let entered_b = gated.entered.notified();
    tokio::pin!(entered_b);
    entered_b.as_mut().enable();
    let blocked_task = tokio::spawn(async move { run_blocked.result().await });
    timeout(Duration::from_secs(2), entered_b)
        .await
        .expect("entered");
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
    assert_eq!(
        provider_blocked.requests().len(),
        1,
        "AfterTurn queue must never be consumed when turn terminates Blocked"
    );
}
