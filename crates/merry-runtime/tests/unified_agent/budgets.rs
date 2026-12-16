use crate::unified_agent::support::{
    DelayedTool, GatedTool, ProviderStep, ScriptedProvider, await_notified, close_session,
    model_name, query_tool_spec, run_budgeted_turn, run_text_turn, session_id,
    start_session_waiting, summary_contract, text_event, text_event_with_usage, tool_call,
    tool_calls_event, tool_calls_event_with_usage, turn_req,
};
use merry_core::{AgentRunState, ModelUsage, RuntimeEvent};
use merry_runtime::{
    Agent, AgentConfig, AgentError, AgentLoopBlockedReason, AgentLoopStatus, AgentRunMessage,
    FINAL_OUTPUT_TOOL_NAME, RegisteredTool, Runtime, TurnBudget,
};
use serde_json::json;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{sync::Notify, time::timeout};

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn active_timeout_and_token_budget_settle_pending_calls_and_release_permit() {
    // 1. ActiveTimeout during slow tool settles pending calls and releases permit.
    let provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "t1",
            "slow_work",
            json!({"query": "10s"}),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("next turn ok"))]),
    ]);
    let rt = Runtime::builder(session_id("active-timeout-settle"))
        .model_provider(Arc::new(provider), model_name())
        .register_tool(RegisteredTool::read_only(
            query_tool_spec("slow_work"),
            Arc::new(DelayedTool {
                delay: Duration::from_secs(10),
            }),
        ))
        .build()
        .expect("rt");
    let agent = Agent::new(rt.clone(), AgentConfig::default());
    let res = run_budgeted_turn(
        &agent,
        "slow tool",
        TurnBudget::default().with_active_timeout(Duration::from_secs(5)),
    )
    .await
    .expect("returns Blocked");
    assert!(matches!(
        res.status(),
        AgentLoopStatus::Blocked {
            reason: AgentLoopBlockedReason::ActiveTimeout {
                timeout_secs: 5,
                ..
            }
        }
    ));
    assert_eq!(res.model_turns_run(), 1);
    assert!(rt.pending_tool_calls().await.is_empty());
    assert_eq!(
        run_text_turn(&agent, "follow up")
            .await
            .expect("ok")
            .status(),
        &AgentLoopStatus::Completed
    );

    // 2. TokenBudgetExceeded settles pending calls, retains usage, and releases permit.
    let token_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event_with_usage(
            vec![tool_call("tk1", "slow_work", json!({"query": "x"}))],
            Some(ModelUsage::new(80, 40)),
        ))]),
        ProviderStep::Events(vec![Ok(text_event_with_usage("after token block", 10, 5))]),
    ]);
    let token_rt = Runtime::builder(session_id("token-budget-settle"))
        .model_provider(Arc::new(token_provider), model_name())
        .register_tool(RegisteredTool::read_only(
            query_tool_spec("slow_work"),
            Arc::new(DelayedTool {
                delay: Duration::from_millis(1),
            }),
        ))
        .build()
        .expect("rt");
    let token_agent = Agent::new(token_rt.clone(), AgentConfig::default());
    let token_res = run_budgeted_turn(
        &token_agent,
        "use tokens",
        TurnBudget::default().with_max_total_tokens(100),
    )
    .await
    .expect("returns Blocked");
    assert_eq!(
        token_res.status(),
        &AgentLoopStatus::Blocked {
            reason: AgentLoopBlockedReason::TokenBudgetExceeded {
                used_tokens: 120,
                max_total_tokens: 100,
            },
        }
    );
    assert_eq!(token_res.model_turns_run(), 1);
    assert_eq!(
        token_res
            .session_usage()
            .expect("usage")
            .total
            .total_tokens(),
        120
    );
    assert!(token_rt.pending_tool_calls().await.is_empty());
    assert_eq!(
        run_text_turn(&token_agent, "next")
            .await
            .expect("ok")
            .status(),
        &AgentLoopStatus::Completed
    );
}

#[tokio::test(flavor = "current_thread")]
async fn budget_boundaries_and_session_after_turn_fresh_turn_semantics() {
    // 1. ExitAfterTurn max_model_turns=1 + queued AfterTurn preserves Completed (FinalOutput & plain text).
    for (id, use_contract, event, expected_text, expected_json) in [
        (
            "budget-final-output",
            true,
            tool_calls_event(vec![tool_call(
                "fo-1",
                FINAL_OUTPUT_TOOL_NAME,
                json!({"summary": "kept-final"}),
            )]),
            None,
            Some(r#"{"summary":"kept-final"}"#),
        ),
        (
            "budget-plain-text",
            false,
            text_event("preserved plain answer"),
            Some("preserved plain answer"),
            None,
        ),
    ] {
        let (started, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let provider = ScriptedProvider::new(vec![ProviderStep::Gated {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            events: vec![Ok(event)],
        }]);
        let rt = Runtime::builder(session_id(id))
            .model_provider(Arc::new(provider.clone()), model_name())
            .build()
            .expect("rt");
        let mut cfg =
            AgentConfig::default().with_budget(TurnBudget::default().with_max_model_turns(1));
        if use_contract {
            cfg = cfg.with_final_output_contract(summary_contract());
        }
        let agent = Agent::new(rt, cfg);
        let mut run = agent.start_turn(turn_req("produce")).expect("start_turn");
        let input = run.input();
        let task = tokio::spawn(async move { run.result().await });
        await_notified(&started, "step 1 started").await;
        input
            .queue("after-turn exceeding max=1")
            .await
            .expect("queue");
        release.notify_one();
        let res = task.await.expect("join").expect("result");
        assert_eq!(res.status(), &AgentLoopStatus::Completed);
        if let Some(json) = expected_json {
            assert_eq!(res.final_output_json().expect("json").json(), json);
        }
        if let Some(text) = expected_text {
            assert_eq!(res.final_output(), Some(text));
        }
        assert_eq!(provider.requests().len(), 1);
    }

    // 2. Zero budgets (max_model_turns == 0 and max_total_tokens == 0) block before step 1.
    for (id, budget, expected_reason) in [
        (
            "budget-zero-turns",
            TurnBudget::default().with_max_model_turns(0),
            AgentLoopBlockedReason::MaxModelTurnsReached { max_model_turns: 0 },
        ),
        (
            "budget-zero-tokens",
            TurnBudget::default().with_max_total_tokens(0),
            AgentLoopBlockedReason::TokenBudgetExceeded {
                used_tokens: 0,
                max_total_tokens: 0,
            },
        ),
    ] {
        let provider = ScriptedProvider::text_steps(&["must not run"]);
        let rt = Runtime::builder(session_id(id))
            .model_provider(Arc::new(provider.clone()), model_name())
            .build()
            .expect("rt");
        let res = run_budgeted_turn(&Agent::new(rt, AgentConfig::default()), "zero", budget)
            .await
            .expect("returns Blocked");
        assert_eq!(
            res.status(),
            &AgentLoopStatus::Blocked {
                reason: expected_reason
            }
        );
        assert!(provider.requests().is_empty());
    }

    // 3. start_session with max_model_turns=1 runs AfterTurn as a fresh independent turn.
    let (s_started, s_release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let provider_s = ScriptedProvider::gated_first(
        Arc::clone(&s_started),
        Arc::clone(&s_release),
        "session turn 1",
        &["session after-turn fresh budget"],
    );
    let rt_s = Runtime::builder(session_id("budget-session-after-turn"))
        .model_provider(Arc::new(provider_s.clone()), model_name())
        .build()
        .expect("rt");
    let agent_s = Agent::new(
        rt_s,
        AgentConfig::default().with_budget(TurnBudget::default().with_max_model_turns(1)),
    );
    let (mut sess, input_s, control_s) = start_session_waiting(&agent_s).await;
    input_s.submit("first turn").await.expect("submit 1");
    let collected = tokio::spawn(async move {
        let mut texts = Vec::new();
        while let Some(msg) = sess.next_message().await? {
            if let AgentRunMessage::Event(RuntimeEvent::AssistantMessage { text, .. }) = msg {
                texts.push(text);
                if texts.len() == 2 {
                    break;
                }
            }
        }
        Ok::<_, AgentError>((sess, texts))
    });
    await_notified(&s_started, "turn 1 started").await;
    input_s
        .queue("second independent turn")
        .await
        .expect("queue");
    s_release.notify_one();
    let (mut sess, texts) = timeout(Duration::from_secs(2), collected)
        .await
        .expect("both turns complete")
        .expect("join")
        .expect("ok");
    assert_eq!(
        texts,
        vec!["session turn 1", "session after-turn fresh budget"]
    );
    assert_eq!(provider_s.requests().len(), 2);
    close_session(&mut sess, &control_s).await;
}

#[tokio::test(flavor = "current_thread")]
async fn idle_extend_budget_requires_active_turn_and_blocked_session_pauses_queue() {
    let (turn1_started, turn1_release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let gated = GatedTool::new();
    let provider = ScriptedProvider::new(vec![
        ProviderStep::Gated {
            started: Arc::clone(&turn1_started),
            release: Arc::clone(&turn1_release),
            events: vec![Ok(tool_calls_event(vec![tool_call(
                "blk-1",
                "work",
                json!({"query": "x"}),
            )]))],
        },
        ProviderStep::Events(vec![Ok(text_event("must NOT auto-run while paused"))]),
    ]);
    let runtime = Runtime::builder(session_id("session-blocked-pauses-queue"))
        .model_provider(Arc::new(provider.clone()), model_name())
        .register_tool(gated.registered("work"))
        .build()
        .expect("runtime builds");
    let agent = Agent::new(
        runtime,
        AgentConfig::default().with_budget(TurnBudget::default().with_max_model_turns(1)),
    );
    let (mut stream, input, control) = start_session_waiting(&agent).await;

    assert!(matches!(
        control.extend_budget(3).await,
        Err(AgentError::RequiresActiveTurn)
    ));

    input.submit("trigger blocked turn").await.expect("submit");
    await_notified(&turn1_started, "turn 1 started").await;
    input
        .queue("queued after-turn that must pause")
        .await
        .expect("queue while running");
    turn1_release.notify_one();

    let saw_paused = Arc::new(AtomicBool::new(false));
    let mut saw_running_model = false;
    while let Some(msg) = timeout(Duration::from_secs(2), stream.next_message())
        .await
        .expect("session msg")
        .expect("ok")
    {
        match msg {
            AgentRunMessage::Event(RuntimeEvent::AgentRunStateChanged {
                state: AgentRunState::RunningModel,
            }) => saw_running_model = true,
            AgentRunMessage::Event(RuntimeEvent::QueuedInputsChanged { inputs })
                if saw_running_model && inputs.paused && !inputs.items.is_empty() =>
            {
                saw_paused.store(true, Ordering::Release);
            }
            AgentRunMessage::Event(RuntimeEvent::AgentRunStateChanged {
                state: AgentRunState::WaitingForInput,
            }) if saw_running_model => break,
            _ => {}
        }
    }
    assert!(saw_paused.load(Ordering::Acquire));
    assert_eq!(provider.requests().len(), 1);
    close_session(&mut stream, &control).await;
}
