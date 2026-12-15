use crate::unified_agent::support::{
    GatedTool, ProviderStep, ScriptedProvider, extract_user_texts, model_name, query_tool_spec,
    session_id, text_event, tool_call, tool_calls_event,
};
use merry_core::{InteractiveRunState, RuntimeEvent};
use merry_runtime::{
    AfterModelDecision, AfterModelStepContext, Agent, AgentConfig, AgentError,
    AgentLoopBlockedReason, AgentLoopStatus, AgentRunMessage, BeforeModelDecision, HookDecision,
    HookFuture, HookSubscriptions, RegisteredTool, Runtime, RuntimeHookHandler, StepContext,
    StepInput, ToolExecutionOutcome, TurnBudget, TurnRequest, UserMessageInput,
    agent::InterruptReason,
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
use tokio_util::sync::CancellationToken;

/// Native `after_model_step` hook that ignores `token`, waits until `release`, and returns `Accept`.
struct IgnoringAcceptAfterModelHook {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

impl RuntimeHookHandler for IgnoringAcceptAfterModelHook {
    fn subscriptions(&self) -> HookSubscriptions {
        HookSubscriptions::none().with_after_model_step(true)
    }

    fn after_model_step<'a>(
        &'a self,
        _context: AfterModelStepContext,
        _token: CancellationToken,
    ) -> HookFuture<'a, AfterModelDecision> {
        let entered = Arc::clone(&self.entered);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            entered.notify_one();
            release.notified().await;
            Ok(AfterModelDecision::Accept)
        })
    }
}

/// [R2-B1] Multi-OS-thread test (using a second OS thread since `merry-runtime` does not enable
/// `tokio/rt-multi-thread`): pending `HookInvocation` interrupted with `redirect` from another OS
/// thread has zero `HookInvocationPending` race when `next_message()` runs immediately after ack.
#[tokio::test(flavor = "current_thread")]
async fn r2_b1_multithread_hook_interrupt_has_no_pending_race() {
    for iteration in 0..5 {
        let provider = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(text_event(
            "redirected cleanly",
        ))])]);
        let runtime = Runtime::builder(session_id(&format!("r2-b1-mt-{iteration}")))
            .model_provider(Arc::new(provider.clone()), model_name())
            .bridge_hook_subscriptions(HookSubscriptions::none().with_before_model_step(true))
            .build()
            .expect("runtime builds");
        let agent = Agent::new(runtime, AgentConfig::default());
        let mut run = agent
            .start_turn(TurnRequest::new(
                StepInput::user_text("initial").expect("input"),
                StepContext::new(CancellationToken::new()),
            ))
            .expect("start_turn");
        let control = run.control();

        let mut saw_first_hook = false;
        while let Some(msg) = run.next_message().await.expect("msg") {
            if matches!(msg, AgentRunMessage::HookInvocation { .. }) {
                saw_first_hook = true;
                break;
            }
        }
        assert!(saw_first_hook);

        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let interrupt_thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("helper rt");
            let res = rt.block_on(control.interrupt(
                InterruptReason::ParentRedirect,
                Some(UserMessageInput::text_only("fresh redirect").expect("msg")),
            ));
            let _ = done_tx.send(res);
        });
        done_rx
            .await
            .expect("interrupt thread signaled")
            .expect("interrupt ack");
        interrupt_thread.join().expect("interrupt thread joins");

        let mut saw_redirect_hook = false;
        while let Some(msg) = timeout(Duration::from_secs(2), run.next_message())
            .await
            .expect("next_message must not stall")
            .expect("must not return HookInvocationPending race")
        {
            if let AgentRunMessage::HookInvocation { invocation } = msg {
                saw_redirect_hook = true;
                run.submit_hook_decision(
                    invocation.id(),
                    HookDecision::BeforeModelStep(BeforeModelDecision::continue_normally()),
                )
                .await
                .expect("submit redirect hook decision");
            }
        }
        assert!(saw_redirect_hook);
        let result = run.result().await.expect("result");
        assert_eq!(result.status(), &AgentLoopStatus::Completed);
        assert!(
            extract_user_texts(&provider.requests()[0])
                .iter()
                .any(|t| t.contains("fresh redirect"))
        );
    }
}

/// [R2-B2 & R3-S3] With paused time, BOTH stale buffered `HookInvocation` and stale buffered
/// `ToolInvocations` are automatically skipped by `result()` after `ActiveTimeout`.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn r3_b2_stale_hook_and_bridge_tool_invocations_skipped_on_timeout() {
    // 1. Stale buffered HookInvocation skipped after ActiveTimeout
    {
        let provider = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(text_event(
            "should not execute",
        ))])]);
        let runtime = Runtime::builder(session_id("r3-b2-stale-hook-skip"))
            .model_provider(Arc::new(provider), model_name())
            .bridge_hook_subscriptions(HookSubscriptions::none().with_before_model_step(true))
            .build()
            .expect("runtime builds");
        let agent = Agent::new(runtime, AgentConfig::default());
        let mut run = agent
            .start_turn(
                TurnRequest::new(
                    StepInput::user_text("timeout before consumer reads hook").expect("input"),
                    StepContext::new(CancellationToken::new()),
                )
                .with_budget(TurnBudget::default().with_active_timeout(Duration::from_secs(3))),
            )
            .expect("start_turn");

        // Let actor start at t=0, arm ActiveBudgetClock, and enqueue HookInvocation before advancing time.
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(4)).await;
        tokio::task::yield_now().await;

        let result = run
            .result()
            .await
            .expect("stale buffered HookInvocation must be skipped");
        assert!(matches!(
            result.status(),
            AgentLoopStatus::Blocked {
                reason: AgentLoopBlockedReason::ActiveTimeout {
                    timeout_secs: 3,
                    ..
                }
            }
        ));
    }

    // 2. Stale buffered ToolInvocations skipped after ActiveTimeout
    {
        let provider =
            ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(tool_calls_event(
                vec![tool_call("br-stale", "host_tool", json!({"query": "x"}))],
            ))])]);
        let runtime = Runtime::builder(session_id("r3-b2-stale-tool-skip"))
            .model_provider(Arc::new(provider.clone()), model_name())
            .register_tool(RegisteredTool::bridge(query_tool_spec("host_tool")))
            .allow_bridge_tools()
            .build()
            .expect("runtime builds");
        let agent = Agent::new(runtime.clone(), AgentConfig::default());
        let mut run = agent
            .start_turn(
                TurnRequest::new(
                    StepInput::user_text("timeout before consumer reads tool batch")
                        .expect("input"),
                    StepContext::new(CancellationToken::new()),
                )
                .with_budget(TurnBudget::default().with_active_timeout(Duration::from_secs(3))),
            )
            .expect("start_turn");

        // Let actor run step 1 at t=0 and enqueue ToolInvocations before advancing time past ActiveTimeout.
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_secs(4)).await;
        tokio::task::yield_now().await;

        let result = run
            .result()
            .await
            .expect("stale buffered ToolInvocations must be skipped");
        assert!(matches!(
            result.status(),
            AgentLoopStatus::Blocked {
                reason: AgentLoopBlockedReason::ActiveTimeout {
                    timeout_secs: 3,
                    ..
                }
            }
        ));
        assert!(runtime.pending_tool_calls().await.is_empty());
        assert_eq!(provider.requests().len(), 1);
    }
}

/// [R3-B1] In `start_session`, racing `submit_hook_decision` / `submit_bridge_tool_outcomes` with
/// `control.interrupt(...)` never deadlocks and leaves the session healthy for subsequent turns.
#[tokio::test(flavor = "current_thread")]
async fn r3_b1_session_concurrent_handoff_submit_and_interrupt_never_deadlocks() {
    // 1. Concurrent submit_hook_decision + interrupt in start_session, followed by a clean turn
    {
        let provider = ScriptedProvider::new(vec![
            ProviderStep::Events(vec![Ok(text_event("turn 1 if won"))]),
            ProviderStep::Events(vec![Ok(text_event("turn 2 ok"))]),
        ]);
        let runtime = Runtime::builder(session_id("r3-b1-hook-submit-race"))
            .model_provider(Arc::new(provider), model_name())
            .bridge_hook_subscriptions(HookSubscriptions::none().with_before_model_step(true))
            .build()
            .expect("runtime builds");
        let agent = Agent::new(runtime, AgentConfig::default());
        let session = agent
            .start_session(StepContext::new(CancellationToken::new()))
            .expect("start_session");
        let (mut stream, input, control) = session.split();
        let _ = stream.next_message().await.expect("initial waiting");

        input.submit("turn 1").await.expect("submit 1");
        let invocation_id = loop {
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
                    &invocation_id,
                    HookDecision::BeforeModelStep(BeforeModelDecision::continue_normally()),
                )
            )
        })
        .await
        .expect("concurrent hook submit + interrupt must never deadlock");
        int_res.expect("interrupt succeeds");
        assert!(
            matches!(sub_res, Ok(()) | Err(AgentError::NoPendingHookInvocation)),
            "unexpected submit result: {sub_res:?}"
        );

        while let Some(msg) = timeout(Duration::from_secs(2), stream.next_message())
            .await
            .expect("drain msg")
            .expect("ok")
        {
            if matches!(
                msg,
                AgentRunMessage::Event(RuntimeEvent::InteractiveRunStateChanged {
                    state: InteractiveRunState::WaitingForInput
                })
            ) {
                break;
            }
        }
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
                AgentRunMessage::Event(RuntimeEvent::InteractiveRunStateChanged {
                    state: InteractiveRunState::WaitingForInput,
                }) if completed_turn2 => break,
                _ => {}
            }
        }
        assert!(completed_turn2);
        control.close().await.expect("close");
        while stream.next_message().await.expect("drain").is_some() {}
    }

    // 2. Concurrent submit_bridge_tool_outcomes + interrupt in start_session, followed by clean turn
    {
        let provider = ScriptedProvider::new(vec![
            ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
                "br-1",
                "host_tool",
                json!({"query": "1"}),
            )]))]),
            ProviderStep::Events(vec![Ok(text_event("after bridge or turn 2"))]),
            ProviderStep::Events(vec![Ok(text_event("turn 2 ok"))]),
        ]);
        let runtime = Runtime::builder(session_id("r3-b1-tool-submit-race"))
            .model_provider(Arc::new(provider), model_name())
            .register_tool(RegisteredTool::bridge(query_tool_spec("host_tool")))
            .allow_bridge_tools()
            .build()
            .expect("runtime builds");
        let agent = Agent::new(runtime.clone(), AgentConfig::default());
        let session = agent
            .start_session(StepContext::new(CancellationToken::new()))
            .expect("start_session");
        let (mut stream, input, control) = session.split();
        let _ = stream.next_message().await.expect("initial waiting");

        input.submit("call bridge").await.expect("submit 1");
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
        .expect("concurrent bridge tool submit + interrupt must never deadlock");
        int_res.expect("interrupt succeeds");
        assert!(
            matches!(sub_res, Ok(()) | Err(AgentError::NoPendingToolInvocations)),
            "unexpected bridge submit result: {sub_res:?}"
        );

        while let Some(msg) = timeout(Duration::from_secs(2), stream.next_message())
            .await
            .expect("drain msg")
            .expect("ok")
        {
            if matches!(
                msg,
                AgentRunMessage::Event(RuntimeEvent::InteractiveRunStateChanged {
                    state: InteractiveRunState::WaitingForInput
                })
            ) {
                break;
            }
        }
        assert!(runtime.pending_tool_calls().await.is_empty());

        input.submit("follow up").await.expect("submit 2");
        let mut saw_follow_up = false;
        while let Some(msg) = timeout(Duration::from_secs(2), stream.next_message())
            .await
            .expect("turn 2 msg")
            .expect("ok")
        {
            match msg {
                AgentRunMessage::Event(RuntimeEvent::AssistantMessage { .. }) => {
                    saw_follow_up = true;
                }
                AgentRunMessage::Event(RuntimeEvent::InteractiveRunStateChanged {
                    state: InteractiveRunState::WaitingForInput,
                }) if saw_follow_up => break,
                _ => {}
            }
        }
        assert!(saw_follow_up);
        control.close().await.expect("close");
        while stream.next_message().await.expect("drain").is_some() {}
    }
}

/// [R3-B2] A split reader parked inside `next_message()` across `Interrupt(ParentRedirect, Some(..))`
/// must latch the redirected `HookInvocation`'s new epoch and succeed on `submit_hook_decision`
/// (never failing with `NoPendingHookInvocation`).
#[tokio::test(flavor = "current_thread")]
async fn r3_b2_split_reader_parked_in_next_message_across_interrupt_accepts_redirect_hook() {
    let step1_started = Arc::new(Notify::new());
    let step1_release = Arc::new(Notify::new());
    let provider = ScriptedProvider::new(vec![
        ProviderStep::Gated {
            started: Arc::clone(&step1_started),
            release: Arc::clone(&step1_release),
            events: vec![Ok(text_event("old step"))],
        },
        ProviderStep::Events(vec![Ok(text_event("redirected step done"))]),
    ]);
    let runtime = Runtime::builder(session_id("r3-b2-split-reader-redirect-hook"))
        .model_provider(Arc::new(provider.clone()), model_name())
        .bridge_hook_subscriptions(HookSubscriptions::none().with_before_model_step(true))
        .build()
        .expect("runtime builds");
    let agent = Agent::new(runtime, AgentConfig::default());
    let run = agent
        .start_turn(TurnRequest::new(
            StepInput::user_text("initial task").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .expect("start_turn");
    let (mut stream, _input, control) = run.split();

    // First approve HookInvocation #1 so step 1 enters the gated provider call.
    let s1 = step1_started.notified();
    tokio::pin!(s1);
    s1.as_mut().enable();
    loop {
        match stream.next_message().await.expect("msg") {
            Some(AgentRunMessage::HookInvocation { invocation }) => {
                stream
                    .submit_hook_decision(
                        invocation.id(),
                        HookDecision::BeforeModelStep(BeforeModelDecision::continue_normally()),
                    )
                    .await
                    .expect("approve hook 1");
                break;
            }
            Some(_) => {}
            None => panic!("unexpected EOF"),
        }
    }

    // Spawn the split reader task so it parks inside `stream.next_message()` BEFORE interrupt runs!
    let reader_task = tokio::spawn(async move {
        let mut saw_redirect_hook = false;
        while let Some(msg) = stream.next_message().await? {
            if let AgentRunMessage::HookInvocation { invocation } = msg {
                saw_redirect_hook = true;
                stream
                    .submit_hook_decision(
                        invocation.id(),
                        HookDecision::BeforeModelStep(BeforeModelDecision::continue_normally()),
                    )
                    .await?;
            }
        }
        let result = stream.result().await?;
        Ok::<_, AgentError>((saw_redirect_hook, result))
    });

    timeout(Duration::from_secs(2), s1)
        .await
        .expect("step 1 started");

    control
        .interrupt(
            InterruptReason::ParentRedirect,
            Some(UserMessageInput::text_only("redirected task").expect("msg")),
        )
        .await
        .expect("interrupt redirect");

    let (saw_redirect_hook, result) = timeout(Duration::from_secs(2), reader_task)
        .await
        .expect("reader finishes")
        .expect("join")
        .expect("redirect hook decision must succeed without NoPendingHookInvocation");
    assert!(saw_redirect_hook);
    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert_eq!(result.final_output(), Some("redirected step done"));
    assert!(
        extract_user_texts(&provider.requests()[1])
            .iter()
            .any(|t| t.contains("redirected task"))
    );
}

/// [R2-B3, R2-S1, R2-S2, R2-S5] Covers:
/// - `after_model_step` returning `Accept` does NOT swallow concurrent `cancel` or `ActiveTimeout`;
/// - `ExtendBudget` while idle returns `Err(AgentError::RequiresActiveTurn)`;
/// - `start_session` ending `Blocked` pauses queued `AfterTurn` instead of auto-dispatching;
/// - `ExitAfterTurn` plain text with exhausted `max_model_turns` preserves `Completed(assistant_text)`;
/// - `max_total_tokens == 0` trips `TokenBudgetExceeded` before step 1.
#[tokio::test(flavor = "current_thread")]
async fn r2_b3_s1_s2_s5_accept_stop_signals_idle_extend_and_session_pause_on_blocked() {
    // 1. [R2-B3] after_model_step returning Accept must NOT swallow concurrent cancel!
    {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let provider = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(text_event(
            "plain reply",
        ))])]);
        let runtime = Runtime::builder(session_id("r2-b3-accept-cancel"))
            .model_provider(Arc::new(provider), model_name())
            .hooks(Arc::new(IgnoringAcceptAfterModelHook {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            }))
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
        let hook_entered = entered.notified();
        tokio::pin!(hook_entered);
        hook_entered.as_mut().enable();
        let task = tokio::spawn(async move { run.result().await });
        timeout(Duration::from_secs(2), hook_entered)
            .await
            .expect("after_model_step entered");

        // Cancel while hook is running, then let hook return Accept (ignoring token).
        control.cancel().await.expect("cancel");
        release.notify_one();

        let res = timeout(Duration::from_secs(2), task)
            .await
            .expect("turn finishes")
            .expect("join")
            .expect("result");
        assert!(
            matches!(res.status(), AgentLoopStatus::Cancelled { .. }),
            "Accept must NOT swallow cancel; got {:?}",
            res.status()
        );
    }

    // 2. [R2-S2 & R2-S1] Idle extend_budget -> RequiresActiveTurn; session Blocked pauses AfterTurn!
    {
        let turn1_started = Arc::new(Notify::new());
        let turn1_release = Arc::new(Notify::new());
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
        let runtime = Runtime::builder(session_id("r2-s1-s2-session-blocked-pauses-queue"))
            .model_provider(Arc::new(provider.clone()), model_name())
            .register_tool(gated.registered("work"))
            .build()
            .expect("runtime builds");
        let agent = Agent::new(
            runtime,
            AgentConfig::default().with_budget(TurnBudget::default().with_max_model_turns(1)),
        );
        let mut session = agent
            .start_session(StepContext::new(CancellationToken::new()))
            .expect("start_session");
        let input = session.input();
        let control = session.control();

        let _ = session.next_message().await.expect("initial waiting");

        // ExtendBudget while idle MUST return RequiresActiveTurn (NOT RequiresIdle).
        let extend_err = control
            .extend_budget(3)
            .await
            .expect_err("idle extend_budget rejected");
        assert!(
            matches!(extend_err, AgentError::RequiresActiveTurn),
            "expected RequiresActiveTurn, got {extend_err:?}"
        );

        // Start turn 1, wait until it is actively running, THEN queue AfterTurn while running;
        // when turn 1 finishes Blocked(MaxModelTurnsReached), session must pause the pending queue!
        let t1_wait = turn1_started.notified();
        tokio::pin!(t1_wait);
        t1_wait.as_mut().enable();
        input.submit("trigger blocked turn").await.expect("submit");
        timeout(Duration::from_secs(2), t1_wait)
            .await
            .expect("turn 1 started");
        input
            .queue("queued after-turn that must pause")
            .await
            .expect("queue while running");
        turn1_release.notify_one();

        let saw_paused_queue = Arc::new(AtomicBool::new(false));
        let saw_paused_clone = Arc::clone(&saw_paused_queue);
        let mut saw_running_model = false;
        while let Some(msg) = timeout(Duration::from_secs(2), session.next_message())
            .await
            .expect("session msg")
            .expect("ok")
        {
            match msg {
                AgentRunMessage::Event(RuntimeEvent::InteractiveRunStateChanged {
                    state: InteractiveRunState::RunningModel,
                }) => saw_running_model = true,
                AgentRunMessage::Event(RuntimeEvent::QueuedInputsChanged { inputs })
                    if saw_running_model && inputs.paused && !inputs.items.is_empty() =>
                {
                    saw_paused_clone.store(true, Ordering::Release);
                }
                AgentRunMessage::Event(RuntimeEvent::InteractiveRunStateChanged {
                    state: InteractiveRunState::WaitingForInput,
                }) if saw_running_model => break,
                _ => {}
            }
        }
        assert!(
            saw_paused_queue.load(Ordering::Acquire),
            "Blocked turn in start_session must pause pending queue and emit QueuedInputsChanged(paused=true)"
        );
        assert_eq!(
            provider.requests().len(),
            1,
            "queued AfterTurn must NOT auto-dispatch after Blocked turn"
        );
        control.close().await.expect("close");
        while session.next_message().await.expect("drain").is_some() {}
    }

    // 3. [R2-S1] ExitAfterTurn plain-text completion with max_model_turns=1 + queued AfterTurn
    // preserves Completed(assistant_text) instead of turning into Blocked!
    {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let provider = ScriptedProvider::new(vec![ProviderStep::Gated {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            events: vec![Ok(text_event("preserved plain answer"))],
        }]);
        let runtime = Runtime::builder(session_id("r2-s1-plain-text-budget"))
            .model_provider(Arc::new(provider.clone()), model_name())
            .build()
            .expect("runtime builds");
        let agent = Agent::new(
            runtime,
            AgentConfig::default().with_budget(TurnBudget::default().with_max_model_turns(1)),
        );
        let mut run = agent
            .start_turn(TurnRequest::new(
                StepInput::user_text("answer once").expect("input"),
                StepContext::new(CancellationToken::new()),
            ))
            .expect("start_turn");
        let input = run.input();
        let s1 = started.notified();
        tokio::pin!(s1);
        s1.as_mut().enable();
        let task = tokio::spawn(async move { run.result().await });
        timeout(Duration::from_secs(2), s1)
            .await
            .expect("step started");
        input
            .queue("after-turn exceeding budget")
            .await
            .expect("queue");
        release.notify_one();

        let res = task.await.expect("join").expect("result");
        assert_eq!(res.status(), &AgentLoopStatus::Completed);
        assert_eq!(res.final_output(), Some("preserved plain answer"));
        assert_eq!(provider.requests().len(), 1);
    }

    // 4. [R2-S5] max_total_tokens == 0 trips TokenBudgetExceeded before step 1.
    {
        let provider = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(text_event(
            "must not run",
        ))])]);
        let runtime = Runtime::builder(session_id("r2-s5-zero-token-budget"))
            .model_provider(Arc::new(provider.clone()), model_name())
            .build()
            .expect("runtime builds");
        let agent = Agent::new(runtime, AgentConfig::default());
        let res = agent
            .run_turn(
                TurnRequest::new(
                    StepInput::user_text("zero tokens").expect("input"),
                    StepContext::new(CancellationToken::new()),
                )
                .with_budget(TurnBudget::default().with_max_total_tokens(0)),
            )
            .await
            .expect("returns Blocked");
        assert_eq!(
            res.status(),
            &AgentLoopStatus::Blocked {
                reason: AgentLoopBlockedReason::TokenBudgetExceeded {
                    used_tokens: 0,
                    max_total_tokens: 0,
                },
            }
        );
        assert!(provider.requests().is_empty());
    }
}
