use crate::unified_agent::support::{
    FailingInfraTool, GatedTool, ProviderStep, ScriptedProvider, VALID_COMPACTION_JSON,
    extract_user_texts, model_name, query_tool_spec, seed_compaction_ballast, session_id,
    summary_contract, text_event, text_event_with_usage, tool_call, tool_calls_event,
};
use merry_core::{InteractiveRunState, RuntimeEvent};
use merry_llm::{GenerationConfig, ModelEvent, ModelOutputProgress, ModelRetryPolicy};
use merry_runtime::{
    Agent, AgentConfig, AgentError, AgentLoopBlockedReason, AgentLoopStatus, AgentModelSelection,
    AgentRunMessage, AgentSettingsUpdate, BeforeModelDecision, BeforeModelStepContext,
    BridgePolicy, ChildAgentFactory, ChildAgentInput, CompactionConfig, FINAL_OUTPUT_TOOL_NAME,
    HookFuture, HookSubscriptions, RegisteredTool, Runtime, RuntimeHookHandler, RuntimeModelRole,
    StepContext, StepInput, SubagentConfig, SubagentManager, ToolFailurePolicy, TurnBudget,
    TurnRequest, UserMessageInput, agent::InterruptReason, subagent_registered_tools,
};
use serde_json::json;
use std::{
    num::{NonZeroU64, NonZeroUsize},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{sync::Notify, time::timeout};
use tokio_util::sync::CancellationToken;

struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Hook that ignores `token` on its first invocation and marks `dropped` when aborted by grace timeout.
struct UncooperativeBeforeModelHook {
    block_first: AtomicBool,
    entered: Arc<Notify>,
    dropped: Arc<AtomicBool>,
}

impl RuntimeHookHandler for UncooperativeBeforeModelHook {
    fn subscriptions(&self) -> HookSubscriptions {
        HookSubscriptions::none().with_before_model_step(true)
    }

    fn before_model_step<'a>(
        &'a self,
        _context: BeforeModelStepContext,
        _token: CancellationToken,
    ) -> HookFuture<'a, BeforeModelDecision> {
        let should_block = self.block_first.swap(false, Ordering::AcqRel);
        let entered = Arc::clone(&self.entered);
        let dropped = Arc::clone(&self.dropped);
        Box::pin(async move {
            if should_block {
                let _guard = DropFlag(dropped);
                entered.notify_one();
                std::future::pending::<()>().await;
            }
            Ok(BeforeModelDecision::continue_normally())
        })
    }
}

struct FastChildFactory;

impl ChildAgentFactory for FastChildFactory {
    fn build_child(&self, input: ChildAgentInput) -> Result<Agent, merry_runtime::RuntimeError> {
        let provider = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(text_event(
            "fast child result",
        ))])]);
        Runtime::builder(input.session_id)
            .model_provider(Arc::new(provider), model_name())
            .build()
            .map(|rt| Agent::new(rt, merry_runtime::child_agent_config()))
    }
}

/// [B1] `cancel_and_wait_with_grace` must genuinely abort a stuck producer on grace timeout and release permit.
#[tokio::test(flavor = "current_thread")]
async fn b1_cancel_and_wait_with_grace_aborts_stuck_producer_and_releases_permit() {
    let entered = Arc::new(Notify::new());
    let dropped = Arc::new(AtomicBool::new(false));
    let provider = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(text_event(
        "recovered after abort",
    ))])]);
    let runtime = Runtime::builder(session_id("b1-grace-abort"))
        .model_provider(Arc::new(provider), model_name())
        .hooks(Arc::new(UncooperativeBeforeModelHook {
            block_first: AtomicBool::new(true),
            entered: Arc::clone(&entered),
            dropped: Arc::clone(&dropped),
        }))
        .build()
        .expect("runtime builds");
    let agent = Agent::new(runtime, AgentConfig::default());

    let wait_entered = entered.notified();
    tokio::pin!(wait_entered);
    wait_entered.as_mut().enable();
    let mut run = agent
        .start_turn(TurnRequest::new(
            StepInput::user_text("hang in hook").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .expect("turn starts");
    timeout(Duration::from_secs(2), wait_entered)
        .await
        .expect("uncooperative before_model_step hook entered");
    assert!(
        !dropped.load(Ordering::Acquire),
        "hook future must still be pinned before grace timeout"
    );

    // Grace timeout must abort the stuck task (dropping hook future) and release ActiveStepPermit!
    timeout(
        Duration::from_secs(2),
        run.cancel_and_wait_with_grace(Duration::from_millis(50)),
    )
    .await
    .expect("cancel_and_wait_with_grace completes promptly");
    assert!(
        dropped.load(Ordering::Acquire),
        "grace timeout must genuinely abort producer handle and drop stuck hook future"
    );

    // Immediately starting a follow-up turn proves ActiveStepPermit was released.
    let follow_up = agent
        .run_turn(TurnRequest::new(
            StepInput::user_text("next").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .await
        .expect("follow-up turn succeeds after abort");
    assert_eq!(follow_up.status(), &AgentLoopStatus::Completed);
    assert_eq!(follow_up.final_output(), Some("recovered after abort"));
}

/// [B2] Budget exhaustion preserves `Completed(final_output)` and does not drop queued inputs;
/// in `WaitForInput` (`start_session`), `AfterTurn` runs as a fresh independent turn with reset budget.
#[tokio::test(flavor = "current_thread")]
async fn b2_budget_boundaries_and_session_after_turn_fresh_turn_semantics() {
    // Part A: ExitAfterTurn with max_model_turns=1 + FinalOutput + queued AfterTurn
    // must return Completed(final_output) and leave AfterTurn unconsumed (not Blocked!).
    let step1_started = Arc::new(Notify::new());
    let step1_release = Arc::new(Notify::new());
    let provider_a = ScriptedProvider::new(vec![ProviderStep::Gated {
        started: Arc::clone(&step1_started),
        release: Arc::clone(&step1_release),
        events: vec![Ok(tool_calls_event(vec![tool_call(
            "fo-1",
            FINAL_OUTPUT_TOOL_NAME,
            json!({"summary": "kept-final"}),
        )]))],
    }]);
    let runtime_a = Runtime::builder(session_id("b2-final-output-budget"))
        .model_provider(Arc::new(provider_a.clone()), model_name())
        .build()
        .expect("runtime builds");
    let agent_a = Agent::new(
        runtime_a,
        AgentConfig::default()
            .with_final_output_contract(summary_contract())
            .with_budget(TurnBudget::default().with_max_model_turns(1)),
    );
    let mut run_a = agent_a
        .start_turn(TurnRequest::new(
            StepInput::user_text("produce final").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .expect("start_turn");
    let input_a = run_a.input();
    let s1 = step1_started.notified();
    tokio::pin!(s1);
    s1.as_mut().enable();
    let task_a = tokio::spawn(async move { run_a.result().await });
    timeout(Duration::from_secs(2), s1)
        .await
        .expect("step 1 started");
    input_a
        .queue("after-turn that exceeds max=1")
        .await
        .expect("queue after-turn");
    step1_release.notify_one();

    let res_a = task_a.await.expect("join").expect("result");
    assert_eq!(res_a.status(), &AgentLoopStatus::Completed);
    assert_eq!(
        res_a.final_output_json().expect("final json").json(),
        r#"{"summary":"kept-final"}"#
    );
    assert_eq!(provider_a.requests().len(), 1);

    // Part B: max_model_turns == 0 blocks immediately before step 1 [S3].
    let provider_zero = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(text_event(
        "must not run",
    ))])]);
    let runtime_zero = Runtime::builder(session_id("b2-zero-turns"))
        .model_provider(Arc::new(provider_zero.clone()), model_name())
        .build()
        .expect("runtime builds");
    let agent_zero = Agent::new(runtime_zero, AgentConfig::default());
    let res_zero = agent_zero
        .run_turn(
            TurnRequest::new(
                StepInput::user_text("blocked immediately").expect("input"),
                StepContext::new(CancellationToken::new()),
            )
            .with_budget(TurnBudget::default().with_max_model_turns(0)),
        )
        .await
        .expect("run_turn returns Blocked");
    assert_eq!(
        res_zero.status(),
        &AgentLoopStatus::Blocked {
            reason: AgentLoopBlockedReason::MaxModelTurnsReached { max_model_turns: 0 },
        }
    );
    assert!(provider_zero.requests().is_empty());

    // Part C: start_session (WaitForInput) with default_budget.max_model_turns = 1.
    // Submit turn 1 and queue AfterTurn while turn 1 runs -> AfterTurn MUST execute as a fresh
    // independent turn with reset max_model_turns = 1 and succeed!
    let s_started = Arc::new(Notify::new());
    let s_release = Arc::new(Notify::new());
    let provider_s = ScriptedProvider::new(vec![
        ProviderStep::Gated {
            started: Arc::clone(&s_started),
            release: Arc::clone(&s_release),
            events: vec![Ok(text_event("session turn 1"))],
        },
        ProviderStep::Events(vec![Ok(text_event("session after-turn fresh budget"))]),
    ]);
    let runtime_s = Runtime::builder(session_id("b2-session-after-turn"))
        .model_provider(Arc::new(provider_s.clone()), model_name())
        .build()
        .expect("runtime builds");
    let agent_s = Agent::new(
        runtime_s,
        AgentConfig::default().with_budget(TurnBudget::default().with_max_model_turns(1)),
    );
    let mut session = agent_s
        .start_session(StepContext::new(CancellationToken::new()))
        .expect("start_session");
    let input_s = session.input();
    let control_s = session.control();

    // Wait initial WaitingForInput
    let _ = session.next_message().await.expect("initial waiting");
    let started_wait = s_started.notified();
    tokio::pin!(started_wait);
    started_wait.as_mut().enable();
    input_s.submit("first turn").await.expect("submit 1");

    let collected = tokio::spawn(async move {
        let mut assistant_texts = Vec::new();
        while let Some(msg) = session.next_message().await? {
            if let AgentRunMessage::Event(RuntimeEvent::AssistantMessage { text, .. }) = msg {
                assistant_texts.push(text);
                if assistant_texts.len() == 2 {
                    break;
                }
            }
        }
        Ok::<_, AgentError>((session, assistant_texts))
    });

    timeout(Duration::from_secs(2), started_wait)
        .await
        .expect("turn 1 started");
    input_s
        .queue("second independent turn")
        .await
        .expect("queue after-turn");
    s_release.notify_one();

    let (mut session, texts) = timeout(Duration::from_secs(2), collected)
        .await
        .expect("both turns complete")
        .expect("join")
        .expect("ok");
    assert_eq!(
        texts,
        vec![
            "session turn 1".to_owned(),
            "session after-turn fresh budget".to_owned()
        ]
    );
    assert_eq!(provider_s.requests().len(), 2);
    control_s.close().await.expect("close");
    while session.next_message().await.expect("drain").is_some() {}
}

/// [B3] All pending tool calls settle completely even when stream closes, on mixed-wave
/// `FailClosed`, and on `AbortOnInfrastructure`.
#[tokio::test(flavor = "current_thread")]
async fn b3_all_pending_tool_calls_settle_across_closed_stream_fail_closed_and_infra_abort() {
    // 1. Mixed runtime + bridge batch with BridgePolicy::FailClosed settles ALL calls.
    let provider_fc2 = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(
        tool_calls_event(vec![
            tool_call("br-1", "host_bridge", json!({"query": "b"})),
            tool_call("rt-2", "later_tool", json!({"query": "c"})),
        ]),
    )])]);
    let runtime_fc2 = Runtime::builder(session_id("b3-mixed-fail-closed-2"))
        .model_provider(Arc::new(provider_fc2), model_name())
        .register_tool(RegisteredTool::bridge(query_tool_spec("host_bridge")))
        .allow_bridge_tools()
        .register_tool(RegisteredTool::read_only(
            query_tool_spec("later_tool"),
            Arc::new(FailingInfraTool),
        ))
        .build()
        .expect("runtime builds");
    let agent_fc = Agent::new(
        runtime_fc2.clone(),
        AgentConfig::default().with_bridge_policy(BridgePolicy::FailClosed),
    );
    let res_fc = agent_fc
        .run_turn(TurnRequest::new(
            StepInput::user_text("mixed fail closed").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .await
        .expect("returns Failed");
    assert!(matches!(
        res_fc.status(),
        AgentLoopStatus::Failed { diagnostic } if diagnostic.code() == "subagent_bridge_unavailable"
    ));
    assert!(
        runtime_fc2.pending_tool_calls().await.is_empty(),
        "FailClosed must settle ALL pending calls including subsequent waves"
    );

    // 2. AbortOnInfrastructure in a 2-call batch settles BOTH calls (failing + remaining).
    let provider_infra = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(
        tool_calls_event(vec![
            tool_call("f-1", "infra_fail", json!({"query": "boom"})),
            tool_call("f-2", "after_fail", json!({"query": "never-ran"})),
        ]),
    )])]);
    let runtime_infra = Runtime::builder(session_id("b3-infra-abort"))
        .model_provider(Arc::new(provider_infra), model_name())
        .register_tool(RegisteredTool::read_only(
            query_tool_spec("infra_fail"),
            Arc::new(FailingInfraTool),
        ))
        .register_tool(RegisteredTool::read_only(
            query_tool_spec("after_fail"),
            Arc::new(FailingInfraTool),
        ))
        .build()
        .expect("runtime builds");
    let agent_infra = Agent::new(
        runtime_infra.clone(),
        AgentConfig::default().with_tool_failure_policy(ToolFailurePolicy::AbortOnInfrastructure),
    );
    let err_infra = agent_infra
        .run_turn(TurnRequest::new(
            StepInput::user_text("infra fail").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .await
        .expect_err("AbortOnInfrastructure returns RuntimeError::ToolExecutionFailed");
    assert!(matches!(
        err_infra,
        AgentError::Runtime {
            source: merry_runtime::RuntimeError::ToolExecutionFailed { .. }
        }
    ));
    assert!(
        runtime_infra.pending_tool_calls().await.is_empty(),
        "AbortOnInfrastructure must settle ALL remaining pending calls"
    );

    // 3. Multi-call sequential wave interrupted mid-flight still settles ALL pending calls
    //    (closed-stream settlement is directly covered by `agent::output::tests`).
    let gated = GatedTool::new();
    let provider_closed = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(
        tool_calls_event(vec![
            tool_call("p-1", "slow_a", json!({"query": "1"})),
            tool_call("p-2", "slow_b", json!({"query": "2"})),
        ]),
    )])]);
    let runtime_closed = Runtime::builder(session_id("b3-closed-stream-settle"))
        .model_provider(Arc::new(provider_closed), model_name())
        .register_tool(gated.registered("slow_a"))
        .register_tool(gated.registered("slow_b"))
        .max_parallel_tool_calls(NonZeroUsize::new(1).expect("1"))
        .build()
        .expect("runtime builds");
    let agent_closed = Agent::new(runtime_closed.clone(), AgentConfig::default());
    let run_closed = agent_closed
        .start_turn(TurnRequest::new(
            StepInput::user_text("two tools").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .expect("start_turn");
    let control_closed = run_closed.control();
    let entered = gated.entered.notified();
    tokio::pin!(entered);
    entered.as_mut().enable();
    let (mut stream_closed, _in, _ctrl) = run_closed.split();
    let wait_task = tokio::spawn(async move {
        let _ = stream_closed.next_message().await;
        stream_closed
    });
    timeout(Duration::from_secs(2), entered)
        .await
        .expect("tool 1 entered");
    let mut stream_closed = wait_task.await.expect("join");
    control_closed
        .interrupt(InterruptReason::UserCancel, None)
        .await
        .expect("interrupt");
    stream_closed
        .cancel_and_wait_with_grace(Duration::from_secs(2))
        .await;
    assert!(
        runtime_closed.pending_tool_calls().await.is_empty(),
        "all pending calls must be settled cleanly"
    );
}

/// [B6] Idle `start_session` catches subagent completion without lost wakeup, and manual compaction
/// preserves `interrupt(redirect: Some(..))` sent during compaction.
#[tokio::test(flavor = "current_thread")]
async fn b6_session_idle_subagent_wakeup_and_manual_compaction_preserves_redirect() {
    // Part A: Fast child finishes around parent idle -> session automatically dispatches follow-up turn.
    let manager = SubagentManager::new(
        session_id("b6-idle-subagent-wakeup"),
        SubagentConfig::default(),
        Arc::new(FastChildFactory),
    );
    let provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "sp-1",
            "spawn_subagents",
            json!({"tasks": [{"task": "quick child"}]}),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("spawned child, going idle"))]),
        ProviderStep::Events(vec![Ok(text_event("handled child completion"))]),
    ]);
    let mut builder = Runtime::builder(session_id("b6-idle-subagent-wakeup"))
        .model_provider(Arc::new(provider.clone()), model_name())
        .subagent_manager(manager.clone());
    for tool in subagent_registered_tools(manager).expect("subagent tools") {
        builder = builder.register_tool(tool);
    }
    let runtime = builder.build().expect("runtime builds");
    let agent = Agent::new(runtime, AgentConfig::default());

    let mut session = agent
        .start_session(StepContext::new(CancellationToken::new()))
        .expect("start_session");
    let input = session.input();
    let control = session.control();
    let _ = session.next_message().await.expect("initial waiting");
    input
        .submit("spawn background child")
        .await
        .expect("submit");

    let saw_handled = timeout(Duration::from_secs(3), async {
        while let Some(msg) = session.next_message().await.expect("msg") {
            if let AgentRunMessage::Event(RuntimeEvent::AssistantMessage { text, .. }) = msg
                && text == "handled child completion"
            {
                return true;
            }
        }
        false
    })
    .await
    .expect("session must wake up on subagent completion without losing notification");
    assert!(saw_handled);
    control.close().await.expect("close");
    while session.next_message().await.expect("drain").is_some() {}

    // Part B: Manual compaction in start_session preserves interrupt(redirect: Some(..))!
    let compact_started = Arc::new(Notify::new());
    let compact_release = Arc::new(Notify::new());
    let primary = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(text_event("seed 1"))]),
        ProviderStep::Events(vec![Ok(text_event("seed 2"))]),
        ProviderStep::Events(vec![Ok(text_event("executed redirect after compact"))]),
    ]);
    let compactor = ScriptedProvider::new(vec![ProviderStep::Gated {
        started: Arc::clone(&compact_started),
        release: Arc::clone(&compact_release),
        events: vec![Ok(text_event(VALID_COMPACTION_JSON))],
    }]);
    let runtime_c = Runtime::builder(session_id("b6-manual-compact-redirect"))
        .model_provider(Arc::new(primary.clone()), model_name())
        .context_window_tokens(NonZeroU64::new(64_000).expect("window"))
        .automatic_compaction(CompactionConfig::disabled())
        .build()
        .expect("runtime builds");
    let agent_c = Agent::new(runtime_c, AgentConfig::default());
    seed_compaction_ballast(&agent_c).await;
    agent_c
        .apply_settings(AgentSettingsUpdate::default().with_role_model(
            RuntimeModelRole::ContextCompaction,
            Some(AgentModelSelection::new(
                Arc::new(compactor),
                model_name(),
                ModelRetryPolicy::disabled(),
            )),
        ))
        .await
        .expect("apply compactor");

    let mut sess = agent_c
        .start_session(StepContext::new(CancellationToken::new()))
        .expect("start_session");
    let ctrl = sess.control();
    let _ = sess.next_message().await.expect("initial waiting");

    let cs = compact_started.notified();
    tokio::pin!(cs);
    cs.as_mut().enable();
    let ctrl_compact = ctrl.clone();
    let compact_task = tokio::spawn(async move { ctrl_compact.compact(None, None).await });

    let reader = tokio::spawn(async move {
        while let Some(msg) = sess.next_message().await? {
            if let AgentRunMessage::Event(RuntimeEvent::AssistantMessage { text, .. }) = msg
                && text == "executed redirect after compact"
            {
                return Ok::<_, AgentError>((sess, true));
            }
        }
        Ok((sess, false))
    });

    timeout(Duration::from_secs(2), cs)
        .await
        .expect("manual compaction started");
    ctrl.interrupt(
        InterruptReason::UserCancel,
        Some(UserMessageInput::text_only("redirect during compaction").expect("msg")),
    )
    .await
    .expect("interrupt redirect accepted");

    let _compact_res = timeout(Duration::from_secs(2), compact_task)
        .await
        .expect("compact resolves")
        .expect("join");
    let (mut sess, saw_redirect) = timeout(Duration::from_secs(2), reader)
        .await
        .expect("redirect turn must execute after compaction")
        .expect("join")
        .expect("ok");
    assert!(saw_redirect);
    assert!(
        extract_user_texts(primary.requests().last().expect("redirect req"))
            .iter()
            .any(|t| t.contains("redirect during compaction"))
    );
    ctrl.close().await.expect("close");
    while sess.next_message().await.expect("drain").is_some() {}
}

/// [B7] `AgentEventStream::next_message` delivers `ModelOutputRateUpdated` and is monotonically terminated.
#[tokio::test(flavor = "current_thread")]
async fn b7_stream_termination_is_monotonic_with_rate_updates() {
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
    let runtime = Runtime::builder(session_id("b7-monotonic-stream"))
        .model_provider(Arc::new(provider), model_name())
        .build()
        .expect("runtime builds");
    let agent = Agent::new(runtime, AgentConfig::default());

    let mut run = agent
        .start_turn(TurnRequest::new(
            StepInput::user_text("stream").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .expect("start_turn");
    let mut saw_rate_update = false;
    while let Some(msg) = run.next_message().await.expect("msg") {
        if matches!(
            msg,
            AgentRunMessage::Event(RuntimeEvent::ModelOutputRateUpdated { .. })
        ) {
            saw_rate_update = true;
        }
    }
    assert!(
        saw_rate_update,
        "must actually observe ModelOutputRateUpdated on the watch channel"
    );
    // Subsequent polls after None must stay None forever.
    for _ in 0..5 {
        assert!(run.next_message().await.expect("after-none").is_none());
    }
    let result = run.result().await.expect("result");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);
}

/// [S6] `update_settings` generation_config persists across `start_session` restarts, and
/// `AgentRun::result()` joins producer and releases permit before returning bridge error.
#[tokio::test(flavor = "current_thread")]
async fn s6_settings_persist_across_session_restart_and_result_joins_on_bridge_error() {
    // Part A: update_settings(generation_config) in session #1 persists into session #2.
    let provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(text_event("s1"))]),
        ProviderStep::Events(vec![Ok(text_event("s2"))]),
    ]);
    let runtime = Runtime::builder(session_id("s6-settings-persist"))
        .model_provider(Arc::new(provider.clone()), model_name())
        .build()
        .expect("runtime builds");
    let agent = Agent::new(runtime, AgentConfig::default());

    let mut s1 = agent
        .start_session(StepContext::new(CancellationToken::new()))
        .expect("session 1");
    let _ = s1.next_message().await.expect("waiting");
    let updated_gen = GenerationConfig::new(Some(512), false).expect("valid gen config");
    s1.control()
        .update_settings(AgentSettingsUpdate::default().with_generation_config(updated_gen))
        .await
        .expect("update_settings");
    s1.input().submit("turn 1").await.expect("submit 1");
    while let Some(msg) = s1.next_message().await.expect("msg") {
        if matches!(
            msg,
            AgentRunMessage::Event(RuntimeEvent::InteractiveRunStateChanged {
                state: InteractiveRunState::WaitingForInput
            })
        ) {
            break;
        }
    }
    s1.control().close().await.expect("close s1");
    while s1.next_message().await.expect("drain s1").is_some() {}

    // Restart second session on SAME Agent without calling apply_settings again.
    let mut s2 = agent
        .start_session(StepContext::new(CancellationToken::new()))
        .expect("session 2");
    let _ = s2.next_message().await.expect("waiting 2");
    s2.input().submit("turn 2").await.expect("submit 2");
    while let Some(msg) = s2.next_message().await.expect("msg 2") {
        if matches!(
            msg,
            AgentRunMessage::Event(RuntimeEvent::InteractiveRunStateChanged {
                state: InteractiveRunState::WaitingForInput
            })
        ) {
            break;
        }
    }
    s2.control().close().await.expect("close s2");
    while s2.next_message().await.expect("drain s2").is_some() {}

    let reqs = provider.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(
        reqs[1].generation().max_output_tokens(),
        Some(512),
        "generation_config updated via AgentControl must persist across start_session restarts"
    );

    // Part B: AgentRun::result() encountering ToolInvocations cancels+joins producer & releases permit.
    let provider_b = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "br-1",
            "host_tool",
            json!({"query": "x"}),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("next turn succeeds"))]),
    ]);
    let runtime_b = Runtime::builder(session_id("s6-result-joins-bridge"))
        .model_provider(Arc::new(provider_b), model_name())
        .register_tool(RegisteredTool::bridge(query_tool_spec("host_tool")))
        .allow_bridge_tools()
        .build()
        .expect("runtime builds");
    let agent_b = Agent::new(runtime_b, AgentConfig::default());
    let mut run_b = agent_b
        .start_turn(TurnRequest::new(
            StepInput::user_text("call bridge").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .expect("start_turn");
    let err = run_b
        .result()
        .await
        .expect_err("result() must fail on unhandled bridge tool");
    assert!(matches!(err, AgentError::ToolInvocationsPending));

    // Immediate next turn must NOT fail with AlreadyRunning!
    let next = agent_b
        .run_turn(TurnRequest::new(
            StepInput::user_text("after bridge err").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .await
        .expect("permit must already be released when result() returns Err");
    assert_eq!(next.status(), &AgentLoopStatus::Completed);
    assert_eq!(next.final_output(), Some("next turn succeeds"));
}
