use crate::unified_agent::support::{
    EchoTool, ProviderStep, ScriptedProvider, await_notified, extract_user_texts, model_name,
    run_text_turn, session_id, tool_call, tool_calls_event, turn_req,
};
use merry_runtime::{
    AfterModelDecision, AfterModelStepContext, Agent, AgentConfig, AgentError,
    AgentLoopBlockedReason, AgentLoopStatus, AgentRunMessage, BeforeModelDecision, HookDecision,
    HookFuture, HookRegistry, HookSubscriptions, InterruptReason, Runtime, RuntimeHookHandler,
    ToolHookFilter, TurnBudget, UserMessageInput,
};
use serde_json::json;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{sync::Notify, time::timeout};
use tokio_util::sync::CancellationToken;

#[tokio::test(flavor = "current_thread")]
async fn bridged_hooks_respond_to_interrupt_cancel_and_active_timeout() {
    // 1. Bridged before_model_step interrupted with redirect=Some(msg).
    {
        let provider = ScriptedProvider::text_steps(&["redirected after before_model hook"]);
        let runtime = Runtime::builder(session_id("bridged-before-model-interrupt"))
            .model_provider(Arc::new(provider.clone()), model_name())
            .bridge_hook_subscriptions(HookSubscriptions::none().with_before_model_step(true))
            .build()
            .expect("runtime builds");
        let agent = Agent::new(runtime, AgentConfig::default());
        let mut run = agent.start_turn(turn_req("initial")).expect("start_turn");
        let control = run.control();

        let mut saw_hook = false;
        while let Some(msg) = run.next_message().await.expect("msg") {
            if matches!(msg, AgentRunMessage::HookInvocation { .. }) {
                saw_hook = true;
                break;
            }
        }
        assert!(saw_hook);
        control
            .interrupt(
                InterruptReason::ParentRedirect,
                Some(UserMessageInput::text_only("new redirected instruction").expect("msg")),
            )
            .await
            .expect("interrupt accepted");

        let mut saw_second_hook = false;
        while let Some(msg) = run.next_message().await.expect("msg") {
            if let AgentRunMessage::HookInvocation { invocation } = msg {
                saw_second_hook = true;
                run.submit_hook_decision(
                    invocation.id(),
                    HookDecision::BeforeModelStep(BeforeModelDecision::continue_normally()),
                )
                .await
                .expect("submit decision");
            }
        }
        assert!(saw_second_hook);
        assert_eq!(
            run.result().await.expect("result").status(),
            &AgentLoopStatus::Completed
        );
        assert!(
            extract_user_texts(&provider.requests()[0])
                .iter()
                .any(|t| t.contains("new redirected instruction"))
        );
    }

    // 2 & 3. Bridged before_tool_call (cancel) and after_tool_call (interrupt) settle pending calls.
    for (id, subs, do_cancel) in [
        (
            "bridged-before-tool-cancel",
            HookSubscriptions::none().with_before_tool_call(ToolHookFilter::All),
            true,
        ),
        (
            "bridged-after-tool-interrupt",
            HookSubscriptions::none().with_after_tool_call(ToolHookFilter::All),
            false,
        ),
    ] {
        let provider = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(
            tool_calls_event(vec![tool_call("t1", "quick_tool", json!({"query": "a"}))]),
        )])]);
        let runtime = Runtime::builder(session_id(id))
            .model_provider(Arc::new(provider), model_name())
            .register_tool(EchoTool::registered("quick_tool"))
            .bridge_hook_subscriptions(subs)
            .build()
            .expect("runtime builds");
        let agent = Agent::new(runtime.clone(), AgentConfig::default());
        let mut run = agent.start_turn(turn_req("run tool")).expect("start_turn");
        let control = run.control();

        while let Some(msg) = run.next_message().await.expect("msg") {
            if matches!(msg, AgentRunMessage::HookInvocation { .. }) {
                if do_cancel {
                    control.cancel().await.expect("cancel accepted");
                } else {
                    control
                        .interrupt(InterruptReason::UserCancel, None)
                        .await
                        .expect("interrupt accepted");
                }
                break;
            }
        }
        while run.next_message().await.expect("drain").is_some() {}
        let res = run.result().await.expect("result");
        if do_cancel {
            assert!(matches!(res.status(), AgentLoopStatus::Cancelled { .. }));
        } else {
            assert_eq!(
                res.status(),
                &AgentLoopStatus::Blocked {
                    reason: AgentLoopBlockedReason::Interrupted {
                        reason: InterruptReason::UserCancel,
                    },
                }
            );
        }
        assert!(runtime.pending_tool_calls().await.is_empty());
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn bridged_after_model_hook_trips_active_timeout() {
    let provider = ScriptedProvider::text_steps(&["waiting in after_model_step"]);
    let runtime = Runtime::builder(session_id("bridged-after-model-timeout"))
        .model_provider(Arc::new(provider), model_name())
        .bridge_hook_subscriptions(HookSubscriptions::none().with_after_model_step(true))
        .build()
        .expect("runtime builds");
    let agent = Agent::new(runtime, AgentConfig::default());
    let mut run = agent
        .start_turn(
            turn_req("check hook timeout")
                .with_budget(TurnBudget::default().with_active_timeout(Duration::from_secs(3))),
        )
        .expect("start_turn");

    let mut saw_hook = false;
    while let Some(msg) = run.next_message().await.expect("msg") {
        if matches!(msg, AgentRunMessage::HookInvocation { .. }) {
            saw_hook = true;
            break;
        }
    }
    assert!(saw_hook);
    tokio::time::advance(Duration::from_secs(4)).await;
    tokio::task::yield_now().await;
    while run.next_message().await.expect("drain").is_some() {}
    assert!(matches!(
        run.result().await.expect("result").status(),
        AgentLoopStatus::Blocked {
            reason: AgentLoopBlockedReason::ActiveTimeout {
                timeout_secs: 3,
                ..
            }
        }
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn multithread_hook_interrupt_has_no_pending_race() {
    for iteration in 0..5 {
        let provider = ScriptedProvider::text_steps(&["redirected cleanly"]);
        let runtime = Runtime::builder(session_id(&format!("mt-hook-interrupt-{iteration}")))
            .model_provider(Arc::new(provider.clone()), model_name())
            .bridge_hook_subscriptions(HookSubscriptions::none().with_before_model_step(true))
            .build()
            .expect("runtime builds");
        let agent = Agent::new(runtime, AgentConfig::default());
        let mut run = agent.start_turn(turn_req("initial")).expect("start_turn");
        let control = run.control();

        let mut saw_first = false;
        while let Some(msg) = run.next_message().await.expect("msg") {
            if matches!(msg, AgentRunMessage::HookInvocation { .. }) {
                saw_first = true;
                break;
            }
        }
        assert!(saw_first);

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
        done_rx.await.expect("signaled").expect("interrupt ack");
        interrupt_thread.join().expect("thread joins");

        let mut saw_redirect_hook = false;
        while let Some(msg) = timeout(Duration::from_secs(2), run.next_message())
            .await
            .expect("next_message must not stall")
            .expect("no HookInvocationPending race")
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
        assert_eq!(
            run.result().await.expect("result").status(),
            &AgentLoopStatus::Completed
        );
        assert!(
            extract_user_texts(&provider.requests()[0])
                .iter()
                .any(|t| t.contains("fresh redirect"))
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn split_reader_parked_in_next_message_across_interrupt_accepts_redirect_hook() {
    let step1_started = Arc::new(Notify::new());
    let step1_release = Arc::new(Notify::new());
    let provider = ScriptedProvider::gated_first(
        Arc::clone(&step1_started),
        step1_release,
        "old step",
        &["redirected step done"],
    );
    let runtime = Runtime::builder(session_id("split-reader-redirect-hook"))
        .model_provider(Arc::new(provider.clone()), model_name())
        .bridge_hook_subscriptions(HookSubscriptions::none().with_before_model_step(true))
        .build()
        .expect("runtime builds");
    let agent = Agent::new(runtime, AgentConfig::default());
    let (mut stream, _input, control) = agent
        .start_turn(turn_req("initial task"))
        .expect("start_turn")
        .split();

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
        Ok::<_, AgentError>((saw_redirect_hook, stream.result().await?))
    });

    await_notified(&step1_started, "step 1 started").await;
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
        .expect("redirect hook decision succeeds");
    assert!(saw_redirect_hook);
    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert_eq!(result.final_output(), Some("redirected step done"));
    assert!(
        extract_user_texts(&provider.requests()[1])
            .iter()
            .any(|t| t.contains("redirected task"))
    );
}

#[tokio::test(flavor = "current_thread")]
async fn after_model_accept_does_not_swallow_cancel() {
    struct AcceptAfterCancelHook {
        entered: Arc<Notify>,
        release: Arc<Notify>,
        returned_accept: Arc<AtomicBool>,
    }

    impl RuntimeHookHandler for AcceptAfterCancelHook {
        fn subscriptions(&self) -> HookSubscriptions {
            HookSubscriptions::none().with_after_model_step(true)
        }

        fn after_model_step<'a>(
            &'a self,
            _context: AfterModelStepContext,
            _cancellation_token: CancellationToken,
        ) -> HookFuture<'a, AfterModelDecision> {
            Box::pin(async move {
                self.entered.notify_one();
                self.release.notified().await;
                self.returned_accept.store(true, Ordering::Release);
                Ok(AfterModelDecision::Accept)
            })
        }
    }

    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let returned_accept = Arc::new(AtomicBool::new(false));
    let hooks = AcceptAfterCancelHook {
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
        returned_accept: Arc::clone(&returned_accept),
    };
    let runtime = Runtime::builder(session_id("after-model-accept-cancel"))
        .model_provider(
            Arc::new(ScriptedProvider::text_steps(&["plain reply"])),
            model_name(),
        )
        .hooks(Arc::new(hooks))
        .build()
        .expect("runtime builds");
    let agent = Agent::new(runtime, AgentConfig::default());
    let mut run = agent.start_turn(turn_req("hi")).expect("start_turn");
    let control = run.control();
    let task = tokio::spawn(async move { run.result().await });
    await_notified(&entered, "after_model_step entered").await;

    control.cancel().await.expect("cancel");
    release.notify_one();
    let res = timeout(Duration::from_secs(2), task)
        .await
        .expect("turn finishes")
        .expect("join")
        .expect("result");
    assert!(returned_accept.load(Ordering::Acquire));
    assert!(matches!(res.status(), AgentLoopStatus::Cancelled { .. }));
}

#[tokio::test(flavor = "current_thread")]
async fn after_model_hook_receives_real_max_model_turns() {
    for (id, budget_turns, continue_once, expect_completed) in [
        ("after-model-budget-7", 7, false, true),
        ("after-model-budget-1", 1, true, false),
    ] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        let hooks = HookRegistry::new().after_model_step(move |ctx| {
            seen_clone.lock().expect("lock").push(ctx.max_model_turns);
            async move {
                if continue_once {
                    AfterModelDecision::continue_with("try one more turn")
                } else {
                    AfterModelDecision::accept()
                }
            }
        });
        let rt = Runtime::builder(session_id(id))
            .model_provider(
                Arc::new(ScriptedProvider::text_steps(&["turn 1"])),
                model_name(),
            )
            .hooks(Arc::new(hooks))
            .build()
            .expect("rt");
        let agent = Agent::new(
            rt,
            AgentConfig::default()
                .with_budget(TurnBudget::default().with_max_model_turns(budget_turns)),
        );
        let res = run_text_turn(&agent, "check hook max_model_turns")
            .await
            .expect("turn ok");
        assert_eq!(*seen.lock().expect("lock"), vec![budget_turns]);
        if expect_completed {
            assert_eq!(res.status(), &AgentLoopStatus::Completed);
        } else {
            assert_eq!(
                res.status(),
                &AgentLoopStatus::Blocked {
                    reason: AgentLoopBlockedReason::MaxModelTurnsReached {
                        max_model_turns: budget_turns,
                    },
                }
            );
        }
    }
}
