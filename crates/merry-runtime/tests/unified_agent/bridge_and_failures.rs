use crate::unified_agent::support::{
    EchoTool, FailingInfraTool, GatedTool, ProviderStep, ScriptedProvider, await_notified,
    close_session, drain_until_waiting, model_name, query_tool_spec, run_text_turn, session_id,
    start_session_waiting, text_event, tool_call, tool_calls_event, turn_req,
};
use merry_core::{
    AgentRunState, RuntimeEvent, RuntimeJournalPayload, ToolCallResultStatus, ToolName,
};
use merry_runtime::{
    Agent, AgentConfig, AgentError, AgentLoopBlockedReason, AgentLoopStatus, AgentRunMessage,
    BeforeModelDecision, BridgePolicy, HookDecision, HookSubscriptions, InterruptReason,
    RegisteredTool, Runtime, RuntimeError, ToolExecutionOutcome, ToolFailurePolicy, ToolHookFilter,
    TurnBudget,
};
use serde_json::json;
use std::{collections::BTreeSet, num::NonZeroUsize, sync::Arc, time::Duration};
use tokio::time::timeout;

#[tokio::test(flavor = "current_thread")]
async fn host_driven_bridge_handles_hooks_and_tool_invocations() {
    let provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "bh-1",
            "host_tool",
            json!({"query": "run"}),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("bridge done"))]),
    ]);
    let runtime = Runtime::builder(session_id("host-driven-bridge"))
        .model_provider(Arc::new(provider), model_name())
        .allow_bridge_tools()
        .register_tool(RegisteredTool::bridge(query_tool_spec("host_tool")))
        .bridge_hook_subscriptions(HookSubscriptions::none().with_before_model_step(true))
        .build()
        .expect("runtime builds");
    let agent = Agent::new(
        runtime,
        AgentConfig::default().with_bridge_policy(BridgePolicy::HostDriven),
    );
    let mut run = agent
        .start_turn(turn_req("use host tool"))
        .expect("start_turn");
    let (mut handled_hook, mut handled_batch) = (0, 0);
    while let Some(msg) = run.next_message().await.expect("msg") {
        match msg {
            AgentRunMessage::HookInvocation { invocation } => {
                handled_hook += 1;
                run.submit_hook_decision(
                    invocation.id(),
                    HookDecision::BeforeModelStep(BeforeModelDecision::continue_normally()),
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
                run.submit_bridge_tool_outcomes(batch.id(), outcomes)
                    .await
                    .expect("submit bridge outcomes");
            }
            _ => {}
        }
    }
    assert_eq!(
        run.result().await.expect("bridge result").status(),
        &AgentLoopStatus::Completed
    );
    assert_eq!((handled_hook, handled_batch), (2, 1));

    // Under default AgentConfig, `Agent::run_turn` auto-switches to BlockOnBridge when a
    // registered bridge tool is requested and returns `Blocked(BridgeToolCallRequested)`.
    let default_provider = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(
        tool_calls_event(vec![tool_call(
            "bh-default",
            "host_tool",
            json!({"query": "run"}),
        )]),
    )])]);
    let default_rt = Runtime::builder(session_id("default-run-turn-bridge-block"))
        .model_provider(Arc::new(default_provider), model_name())
        .allow_bridge_tools()
        .register_tool(RegisteredTool::bridge(query_tool_spec("host_tool")))
        .build()
        .expect("default bridge runtime builds");
    let default_agent = Agent::new(default_rt, AgentConfig::default());
    let blocked = run_text_turn(&default_agent, "trigger bridge via run_turn")
        .await
        .expect("run_turn returns Blocked");
    assert!(matches!(
        blocked.status(),
        AgentLoopStatus::Blocked {
            reason: AgentLoopBlockedReason::BridgeToolCallRequested { .. }
        }
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn bridge_policy_fail_closed_for_bridge_tools_and_bridge_hooks() {
    // 1. FailClosed on bridge tool -> Failed(subagent_bridge_unavailable), no ToolInvocations.
    let tool_provider =
        ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(tool_calls_event(
            vec![tool_call("br-1", "host_only_tool", json!({"query": "x"}))],
        ))])]);
    let tool_rt = Runtime::builder(session_id("fail-closed-bridge-tool"))
        .model_provider(Arc::new(tool_provider), model_name())
        .allow_bridge_tools()
        .register_tool(RegisteredTool::bridge(query_tool_spec("host_only_tool")))
        .build()
        .expect("rt");
    let tool_agent = Agent::new(
        tool_rt.clone(),
        AgentConfig::default().with_bridge_policy(BridgePolicy::FailClosed),
    );
    let mut run = tool_agent
        .start_turn(turn_req("call host tool"))
        .expect("start_turn");
    while let Some(msg) = run.next_message().await.expect("next_message") {
        assert!(!matches!(msg, AgentRunMessage::ToolInvocations { .. }));
    }
    match run.result().await.expect("result").status() {
        AgentLoopStatus::Failed { diagnostic } => {
            assert_eq!(diagnostic.code(), "subagent_bridge_unavailable");
        }
        other => panic!("expected Failed(subagent_bridge_unavailable), got {other:?}"),
    }
    assert!(tool_rt.pending_tool_calls().await.is_empty());

    // 2. FailClosed on all 4 bridge hook points -> Failed(subagent_hook_bridge_unavailable).
    let local_tool_set = BTreeSet::from([ToolName::new("local_tool").expect("name")]);
    for (label, subs) in [
        (
            "before-model",
            HookSubscriptions::none().with_before_model_step(true),
        ),
        (
            "after-model",
            HookSubscriptions::none().with_after_model_step(true),
        ),
        (
            "before-tool",
            HookSubscriptions::none()
                .with_before_tool_call(ToolHookFilter::Only(local_tool_set.clone())),
        ),
        (
            "after-tool",
            HookSubscriptions::none().with_after_tool_call(ToolHookFilter::Only(local_tool_set)),
        ),
    ] {
        let provider = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(
            tool_calls_event(vec![tool_call("hk-1", "local_tool", json!({"query": "x"}))]),
        )])]);
        let rt = Runtime::builder(session_id(&format!("fail-closed-hook-{label}")))
            .model_provider(Arc::new(provider), model_name())
            .register_tool(EchoTool::registered("local_tool"))
            .bridge_hook_subscriptions(subs)
            .build()
            .expect("rt");
        let agent = Agent::new(
            rt.clone(),
            AgentConfig::default().with_bridge_policy(BridgePolicy::FailClosed),
        );
        let mut hrun = agent
            .start_turn(turn_req("trigger hook"))
            .expect("start_turn");
        while let Some(msg) = hrun.next_message().await.expect("msg") {
            assert!(!matches!(msg, AgentRunMessage::HookInvocation { .. }));
        }
        match hrun.result().await.expect("result").status() {
            AgentLoopStatus::Failed { diagnostic } => {
                assert_eq!(diagnostic.code(), "subagent_hook_bridge_unavailable");
            }
            other => panic!("expected Failed for {label}, got {other:?}"),
        }
        assert!(rt.pending_tool_calls().await.is_empty());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn all_pending_tool_calls_settle_across_fail_closed_infra_abort_and_interrupt() {
    // 1. Mixed runtime + bridge batch with BridgePolicy::FailClosed settles ALL calls.
    let provider_fc = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(
        tool_calls_event(vec![
            tool_call("br-1", "host_bridge", json!({"query": "b"})),
            tool_call("rt-2", "later_tool", json!({"query": "c"})),
        ]),
    )])]);
    let rt_fc = Runtime::builder(session_id("mixed-fail-closed"))
        .model_provider(Arc::new(provider_fc), model_name())
        .register_tool(RegisteredTool::bridge(query_tool_spec("host_bridge")))
        .allow_bridge_tools()
        .register_tool(RegisteredTool::read_only(
            query_tool_spec("later_tool"),
            Arc::new(FailingInfraTool::new()),
        ))
        .build()
        .expect("rt");
    let res_fc = run_text_turn(
        &Agent::new(
            rt_fc.clone(),
            AgentConfig::default().with_bridge_policy(BridgePolicy::FailClosed),
        ),
        "mixed fail closed",
    )
    .await
    .expect("returns Failed");
    assert!(matches!(
        res_fc.status(),
        AgentLoopStatus::Failed { diagnostic } if diagnostic.code() == "subagent_bridge_unavailable"
    ));
    assert!(rt_fc.pending_tool_calls().await.is_empty());

    // 2. AbortOnInfrastructure in a 2-call batch settles BOTH calls.
    let provider_infra = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(
        tool_calls_event(vec![
            tool_call("f-1", "infra_fail", json!({"query": "boom"})),
            tool_call("f-2", "after_fail", json!({"query": "never-ran"})),
        ]),
    )])]);
    let rt_infra = Runtime::builder(session_id("infra-abort-2calls"))
        .model_provider(Arc::new(provider_infra), model_name())
        .register_tool(RegisteredTool::read_only(
            query_tool_spec("infra_fail"),
            Arc::new(FailingInfraTool::new()),
        ))
        .register_tool(RegisteredTool::read_only(
            query_tool_spec("after_fail"),
            Arc::new(FailingInfraTool::new()),
        ))
        .build()
        .expect("rt");
    let err_infra = run_text_turn(
        &Agent::new(
            rt_infra.clone(),
            AgentConfig::default()
                .with_tool_failure_policy(ToolFailurePolicy::AbortOnInfrastructure),
        ),
        "infra fail",
    )
    .await
    .expect_err("AbortOnInfrastructure returns RuntimeError::ToolExecutionFailed");
    assert!(matches!(
        err_infra,
        AgentError::Runtime {
            source: RuntimeError::ToolExecutionFailed { .. }
        }
    ));
    assert!(rt_infra.pending_tool_calls().await.is_empty());

    // 3. Multi-call sequential wave interrupted mid-flight settles ALL pending calls.
    let gated = GatedTool::new();
    let provider_seq = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(
        tool_calls_event(vec![
            tool_call("p-1", "slow_a", json!({"query": "1"})),
            tool_call("p-2", "slow_b", json!({"query": "2"})),
        ]),
    )])]);
    let rt_seq = Runtime::builder(session_id("interrupt-seq-settle"))
        .model_provider(Arc::new(provider_seq), model_name())
        .register_tool(gated.registered("slow_a"))
        .register_tool(gated.registered("slow_b"))
        .max_parallel_tool_calls(NonZeroUsize::new(1).expect("1"))
        .build()
        .expect("rt");
    let agent_seq = Agent::new(rt_seq.clone(), AgentConfig::default());
    let (mut stream, _in, ctrl) = agent_seq
        .start_turn(turn_req("two tools"))
        .expect("start_turn")
        .split();
    let wait_task = tokio::spawn(async move {
        let _ = stream.next_message().await;
        stream
    });
    await_notified(&gated.entered, "tool 1 entered").await;
    let mut stream = wait_task.await.expect("join");
    ctrl.interrupt(InterruptReason::UserCancel, None)
        .await
        .expect("interrupt");
    stream
        .cancel_and_wait_with_grace(Duration::from_secs(2))
        .await;
    assert!(rt_seq.pending_tool_calls().await.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn result_joins_and_releases_permit_on_unhandled_bridge_tool() {
    let provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "br-1",
            "host_tool",
            json!({"query": "x"}),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("next turn succeeds"))]),
    ]);
    let rt = Runtime::builder(session_id("result-joins-bridge"))
        .model_provider(Arc::new(provider), model_name())
        .register_tool(RegisteredTool::bridge(query_tool_spec("host_tool")))
        .allow_bridge_tools()
        .build()
        .expect("rt");
    let agent = Agent::new(rt, AgentConfig::default());
    let mut run = agent
        .start_turn(turn_req("call bridge"))
        .expect("start_turn");
    assert!(matches!(
        run.result().await,
        Err(AgentError::ToolInvocationsPending)
    ));
    let next = run_text_turn(&agent, "after bridge err")
        .await
        .expect("permit released immediately");
    assert_eq!(next.status(), &AgentLoopStatus::Completed);
    assert_eq!(next.final_output(), Some("next turn succeeds"));
}

#[tokio::test(flavor = "current_thread")]
async fn recover_as_tool_result_single_and_two_tool_batch_recovers_and_continues() {
    let provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "single-fail",
            "flaky_infra",
            json!({"query": "one"}),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("recovered single failure"))]),
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![
            tool_call("batch-fail", "flaky_infra", json!({"query": "a"})),
            tool_call("batch-ok", "fast_echo", json!({"query": "b"})),
        ]))]),
        ProviderStep::Events(vec![Ok(text_event("recovered batch failure"))]),
    ]);
    let runtime = Runtime::builder(session_id("recover-policy"))
        .model_provider(Arc::new(provider.clone()), model_name())
        .register_tool(
            RegisteredTool::read_only(
                query_tool_spec("flaky_infra"),
                Arc::new(FailingInfraTool::with_message("backend socket reset")),
            )
            .with_parallel_safe_execution(),
        )
        .register_tool(EchoTool::registered("fast_echo").with_parallel_safe_execution())
        .build()
        .expect("runtime builds");
    let agent = Agent::new(
        runtime.clone(),
        AgentConfig::default().with_tool_failure_policy(ToolFailurePolicy::RecoverAsToolResult),
    );

    let single = run_text_turn(&agent, "run single flaky tool")
        .await
        .expect("single recovers");
    assert_eq!(single.status(), &AgentLoopStatus::Completed);
    assert_eq!(single.final_output(), Some("recovered single failure"));
    assert!(runtime.pending_tool_calls().await.is_empty());

    let batch = run_text_turn(&agent, "run parallel batch")
        .await
        .expect("batch recovers");
    assert_eq!(batch.status(), &AgentLoopStatus::Completed);
    assert_eq!(batch.final_output(), Some("recovered batch failure"));
    assert!(runtime.pending_tool_calls().await.is_empty());

    let resolved: Vec<(String, ToolCallResultStatus)> = batch
        .events()
        .iter()
        .filter_map(|e| match &e.payload {
            RuntimeJournalPayload::ToolCallResolved { result } => {
                Some((result.call_id().as_str().to_owned(), result.status()))
            }
            _ => None,
        })
        .collect();
    assert!(resolved.contains(&("batch-fail".to_owned(), ToolCallResultStatus::Failed)));
    assert!(resolved.contains(&("batch-ok".to_owned(), ToolCallResultStatus::Succeeded)));
    assert_eq!(provider.requests().len(), 4);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn stale_hook_and_bridge_tool_invocations_skipped_on_timeout() {
    for (id, is_hook) in [("stale-hook-skip", true), ("stale-tool-skip", false)] {
        let provider = if is_hook {
            ScriptedProvider::text_steps(&["should not execute"])
        } else {
            ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(tool_calls_event(
                vec![tool_call("br-stale", "host_tool", json!({"query": "x"}))],
            ))])])
        };
        let mut builder = Runtime::builder(session_id(id))
            .model_provider(Arc::new(provider.clone()), model_name());
        if is_hook {
            builder = builder
                .bridge_hook_subscriptions(HookSubscriptions::none().with_before_model_step(true));
        } else {
            builder = builder
                .register_tool(RegisteredTool::bridge(query_tool_spec("host_tool")))
                .allow_bridge_tools();
        }
        let rt = builder.build().expect("rt");
        let agent = Agent::new(rt.clone(), AgentConfig::default());
        let mut run = agent
            .start_turn(
                turn_req("timeout before consumer reads")
                    .with_budget(TurnBudget::default().with_active_timeout(Duration::from_secs(3))),
            )
            .expect("start_turn");
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_secs(4)).await;
        tokio::task::yield_now().await;

        let result = run
            .result()
            .await
            .expect("stale buffered handoff must be skipped");
        assert!(matches!(
            result.status(),
            AgentLoopStatus::Blocked {
                reason: AgentLoopBlockedReason::ActiveTimeout {
                    timeout_secs: 3,
                    ..
                }
            }
        ));
        if !is_hook {
            assert!(rt.pending_tool_calls().await.is_empty());
            assert_eq!(provider.requests().len(), 1);
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn session_concurrent_handoff_submit_and_interrupt_never_deadlocks() {
    for is_hook in [true, false] {
        let provider = if is_hook {
            ScriptedProvider::text_steps(&["turn 1 if won", "turn 2 ok"])
        } else {
            ScriptedProvider::new(vec![
                ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
                    "br-1",
                    "host_tool",
                    json!({"query": "1"}),
                )]))]),
                ProviderStep::Events(vec![Ok(text_event("after bridge or turn 2"))]),
                ProviderStep::Events(vec![Ok(text_event("turn 2 ok"))]),
            ])
        };
        let id = if is_hook {
            "concurrent-hook-submit-race"
        } else {
            "concurrent-tool-submit-race"
        };
        let mut builder =
            Runtime::builder(session_id(id)).model_provider(Arc::new(provider), model_name());
        if is_hook {
            builder = builder
                .bridge_hook_subscriptions(HookSubscriptions::none().with_before_model_step(true));
        } else {
            builder = builder
                .register_tool(RegisteredTool::bridge(query_tool_spec("host_tool")))
                .allow_bridge_tools();
        }
        let rt = builder.build().expect("rt");
        let agent = Agent::new(rt.clone(), AgentConfig::default());
        let (mut stream, input, control) = start_session_waiting(&agent).await;

        input.submit("turn 1").await.expect("submit 1");
        if is_hook {
            let inv_id = loop {
                match stream.next_message().await.expect("msg") {
                    Some(AgentRunMessage::HookInvocation { invocation }) => {
                        break invocation.id().clone();
                    }
                    Some(_) => {}
                    None => panic!("unexpected EOF"),
                }
            };
            let (int_res, sub_res) = timeout(Duration::from_secs(2), async {
                tokio::join!(
                    control.interrupt(InterruptReason::UserCancel, None),
                    stream.submit_hook_decision(
                        &inv_id,
                        HookDecision::BeforeModelStep(BeforeModelDecision::continue_normally()),
                    )
                )
            })
            .await
            .expect("concurrent hook submit + interrupt never deadlocks");
            int_res.expect("interrupt succeeds");
            assert!(matches!(
                sub_res,
                Ok(()) | Err(AgentError::NoPendingHookInvocation)
            ));
        } else {
            let batch = loop {
                match stream.next_message().await.expect("msg") {
                    Some(AgentRunMessage::ToolInvocations { batch }) => break batch,
                    Some(_) => {}
                    None => panic!("unexpected EOF"),
                }
            };
            let outcomes = batch
                .calls()
                .iter()
                .map(|c| (c.id().clone(), ToolExecutionOutcome::succeeded_text("ok")))
                .collect();
            let (int_res, sub_res) = timeout(Duration::from_secs(2), async {
                tokio::join!(
                    control.interrupt(InterruptReason::UserCancel, None),
                    stream.submit_bridge_tool_outcomes(batch.id(), outcomes)
                )
            })
            .await
            .expect("concurrent bridge submit + interrupt never deadlocks");
            int_res.expect("interrupt succeeds");
            assert!(matches!(
                sub_res,
                Ok(()) | Err(AgentError::NoPendingToolInvocations)
            ));
        }

        drain_until_waiting(&mut stream).await;
        assert!(rt.pending_tool_calls().await.is_empty());

        input.submit("turn 2").await.expect("submit 2");
        let mut completed_turn2 = false;
        while let Some(msg) = timeout(Duration::from_secs(2), stream.next_message())
            .await
            .expect("turn 2 msg")
            .expect("ok")
        {
            match msg {
                AgentRunMessage::HookInvocation { invocation } => {
                    stream
                        .submit_hook_decision(
                            invocation.id(),
                            HookDecision::BeforeModelStep(BeforeModelDecision::continue_normally()),
                        )
                        .await
                        .expect("submit turn 2 hook");
                }
                AgentRunMessage::Event(RuntimeEvent::AssistantMessage { .. }) => {
                    completed_turn2 = true;
                }
                AgentRunMessage::Event(RuntimeEvent::AgentRunStateChanged {
                    state: AgentRunState::WaitingForInput,
                }) if completed_turn2 => break,
                _ => {}
            }
        }
        assert!(completed_turn2);
        close_session(&mut stream, &control).await;
    }
}
