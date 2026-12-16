use crate::unified_agent::support::{
    GatedTool, ProviderStep, ScriptedProvider, extract_user_texts, model_name, session_id,
    text_event, tool_call, tool_calls_event,
};
use merry_core::{RuntimeEvent, SubagentActivityPhase};
use merry_llm::ModelEvent;
use merry_runtime::{
    AfterModelDecision, AfterModelStepContext, Agent, AgentConfig, AgentLoopBlockedReason,
    AgentLoopStatus, ChildAgentFactory, ChildAgentInput, FileSessionStore, HookError,
    HookSubscriptions, Runtime, RuntimeError, RuntimeHookHandler, SendSubagentMessageOptions,
    SendSubagentMessageOutcome, StepContext, StepInput, SubagentConfig, SubagentManager,
    SubagentMessageDelivery, SubagentStatusLabel, SubagentTaskSpec, TurnBudget, TurnRequest,
    WaitMode, child_agent_config,
};
use serde_json::json;
use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{sync::Notify, time::timeout};
use tokio_util::sync::CancellationToken;

/// [R2-B1] Sending a follow-up message while a child is transitioning through `Draining`
/// (or hitting `AgentError::RunClosed` on the closing `Active` run) waits for teardown to
/// commit terminal status and hot-wakes the child without dropping or stranding the message.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_b1_send_message_during_draining_or_run_closed_wakes_without_losing_message() {
    struct DrainingRaceFactory {
        provider: ScriptedProvider,
    }
    impl ChildAgentFactory for DrainingRaceFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
            let mut builder = Runtime::builder(input.session_id)
                .model_provider(Arc::new(self.provider.clone()), model_name());
            if let Some(store) = input.session_store {
                builder = builder.session_store(store);
            }
            let rt = builder.build()?;
            Ok(Agent::new(rt, child_agent_config()))
        }
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());

    for iter in 0..8 {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let child_provider = ScriptedProvider::new(vec![
            ProviderStep::Gated {
                started: Arc::clone(&started),
                release: Arc::clone(&release),
                events: vec![Ok(text_event("epoch 1 done"))],
            },
            ProviderStep::Events(vec![Ok(text_event("post-drain message processed"))]),
        ]);
        let parent_id = session_id(&format!("r2-b1-parent-{iter}"));
        let manager = SubagentManager::new(
            parent_id.clone(),
            SubagentConfig::default(),
            Arc::new(DrainingRaceFactory {
                provider: child_provider.clone(),
            }),
        );
        let _parent_rt = Runtime::builder(parent_id)
            .model_provider(Arc::new(ScriptedProvider::new(Vec::new())), model_name())
            .session_store(store.clone())
            .subagent_manager(manager.clone())
            .build()
            .expect("parent builds");

        let started_wait = started.notified();
        tokio::pin!(started_wait);
        started_wait.as_mut().enable();

        let spawned = manager
            .spawn(
                vec![SubagentTaskSpec::new("finish and flush", Some(4)).expect("spec")],
                None,
                CancellationToken::new(),
            )
            .await
            .expect("spawn succeeds");
        let agent_id = spawned.spawned[0].agent_id.clone();

        timeout(Duration::from_secs(2), started_wait)
            .await
            .expect("child entered epoch 1 provider");
        let mut inspect = manager.inspect(&agent_id).await.expect("inspect exists");

        // Release epoch 1 and race `send_message_with_options` right when epoch 1 emits its
        // final assistant message (hitting either `Active -> RunClosed` or `Draining` flush).
        release.notify_one();
        let mut saw_assistant = false;
        while let Ok(Ok(ev)) = timeout(Duration::from_secs(2), inspect.events.recv()).await {
            if matches!(
                ev,
                RuntimeEvent::AssistantMessage { ref text, .. } if text.contains("epoch 1 done")
            ) {
                saw_assistant = true;
                break;
            }
        }
        assert!(
            saw_assistant,
            "iteration {iter} child must emit epoch 1 text"
        );

        let send_out = timeout(
            Duration::from_secs(5),
            manager.send_message_with_options(
                &agent_id,
                format!("FOLLOW_UP_ITER_{iter}"),
                SendSubagentMessageOptions::default(),
            ),
        )
        .await
        .expect("send must not hang")
        .expect("send ok");
        assert!(
            matches!(
                send_out.outcome,
                SendSubagentMessageOutcome::Accepted | SendSubagentMessageOutcome::Woken
            ),
            "iteration {iter} must accept or wake, never lose/close: {send_out:?}"
        );

        let waited = timeout(
            Duration::from_secs(5),
            manager.wait(
                std::slice::from_ref(&agent_id),
                WaitMode::All,
                Some(Duration::from_secs(5)),
            ),
        )
        .await
        .expect("wait completes")
        .expect("wait ok");
        assert_eq!(waited.agents[0].status, SubagentStatusLabel::Completed);
        assert_eq!(
            waited.agents[0]
                .result
                .as_ref()
                .map(|r| r.conclusion.as_str()),
            Some("post-drain message processed"),
            "iteration {iter} must run the follow-up message after draining"
        );
        let reqs = child_provider.requests();
        assert!(
            reqs.iter().any(|r| {
                extract_user_texts(r)
                    .iter()
                    .any(|t| t.contains(&format!("FOLLOW_UP_ITER_{iter}")))
            }),
            "iteration {iter} follow-up message must reach child model"
        );
    }
}

/// [R2-B2] Buffered pre-start messages plus >40 `OutputTextDelta` events (exceeding the 32-slot
/// stream channel) must make concurrent progress without deadlocking and preserve FIFO-within-priority.
#[tokio::test(flavor = "current_thread")]
async fn r2_b2_buffered_messages_and_high_volume_text_deltas_do_not_deadlock() {
    let blocker_tool = GatedTool::new();
    let child1_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "hold-slot",
            "hold_tool",
            json!({"query": "block"}),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("child 1 finished"))]),
    ]);

    let mut delta_events: Vec<Result<ModelEvent, merry_llm::ModelError>> = (0..48)
        .map(|i| {
            Ok(ModelEvent::OutputTextDelta {
                delta: format!("chunk-{i} "),
            })
        })
        .collect();
    delta_events.push(Ok(tool_calls_event(vec![tool_call(
        "c2-tool",
        "hold_tool",
        json!({"query": "step1"}),
    )])));
    let child2_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(delta_events),
        ProviderStep::Events(vec![Ok(text_event("child 2 handled steers"))]),
        ProviderStep::Events(vec![Ok(text_event("child 2 handled queues"))]),
    ]);
    let child2_tool = GatedTool::new();

    struct TwoChildFactory {
        built: AtomicUsize,
        p1: ScriptedProvider,
        t1: GatedTool,
        p2: ScriptedProvider,
        t2: GatedTool,
    }
    impl ChildAgentFactory for TwoChildFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
            let idx = self.built.fetch_add(1, Ordering::SeqCst);
            let (provider, tool) = if idx == 0 {
                (self.p1.clone(), self.t1.clone())
            } else {
                (self.p2.clone(), self.t2.clone())
            };
            let rt = Runtime::builder(input.session_id)
                .model_provider(Arc::new(provider), model_name())
                .register_tool(tool.registered("hold_tool"))
                .build()?;
            Ok(Agent::new(rt, child_agent_config()))
        }
    }

    let parent_id = session_id("r2-b2-no-deadlock");
    let manager = SubagentManager::new(
        parent_id,
        SubagentConfig::default(),
        Arc::new(TwoChildFactory {
            built: AtomicUsize::new(0),
            p1: child1_provider,
            t1: blocker_tool.clone(),
            p2: child2_provider.clone(),
            t2: child2_tool.clone(),
        }),
    );

    let c1_entered = blocker_tool.entered.notified();
    tokio::pin!(c1_entered);
    c1_entered.as_mut().enable();

    let spawned = manager
        .spawn(
            vec![
                SubagentTaskSpec::new("hold concurrency slot", Some(4)).expect("spec 1"),
                SubagentTaskSpec::new("burst deltas with buffered msgs", Some(6)).expect("spec 2"),
            ],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("spawn batch");
    let child1_id = spawned.spawned[0].agent_id.clone();
    let child2_id = spawned.spawned[1].agent_id.clone();

    timeout(Duration::from_secs(2), c1_entered)
        .await
        .expect("child 1 entered hold_tool");

    // Child 2 is still Queued (`PendingStart`). Buffer mixed Steer + Queue messages before it starts.
    for (delivery, text) in [
        (SubagentMessageDelivery::Steer, "STEER_FIRST"),
        (SubagentMessageDelivery::Queue, "QUEUE_FIRST"),
        (SubagentMessageDelivery::Steer, "STEER_SECOND"),
        (SubagentMessageDelivery::Queue, "QUEUE_SECOND"),
    ] {
        let out = manager
            .send_message_with_options(
                &child2_id,
                text.to_owned(),
                SendSubagentMessageOptions {
                    delivery,
                    extra_model_turns: None,
                },
            )
            .await
            .expect("buffer message");
        assert_eq!(out.outcome, SendSubagentMessageOutcome::Accepted);
    }

    // Release child 1 so child 2 starts, then release child 2's tool once entered.
    let c2_entered = child2_tool.entered.notified();
    tokio::pin!(c2_entered);
    c2_entered.as_mut().enable();
    blocker_tool.release.notify_one();

    timeout(Duration::from_secs(2), c2_entered).await.expect(
        "child 2 emitted 48 deltas + entered tool without deadlocking on buffered delivery",
    );
    child2_tool.release.notify_one();

    let waited = timeout(
        Duration::from_secs(2),
        manager.wait(
            &[child1_id, child2_id.clone()],
            WaitMode::All,
            Some(Duration::from_secs(2)),
        ),
    )
    .await
    .expect("both children must complete promptly without deadlock")
    .expect("wait ok");
    let c2_status = waited
        .agents
        .iter()
        .find(|a| a.agent_id == child2_id)
        .expect("child 2 status");
    assert_eq!(c2_status.status, SubagentStatusLabel::Completed);

    let reqs = child2_provider.requests();
    assert_eq!(
        reqs.len(),
        3,
        "expected tool step + steer step + queue step"
    );
    let step2_text = extract_user_texts(&reqs[1]).join("\n");
    let pos_s1 = step2_text
        .find("STEER_FIRST")
        .expect("STEER_FIRST in step 2");
    let pos_s2 = step2_text
        .find("STEER_SECOND")
        .expect("STEER_SECOND in step 2");
    assert!(
        pos_s1 < pos_s2,
        "steers must stay in strict FIFO order: {step2_text}"
    );
    let step3_text = extract_user_texts(&reqs[2]).join("\n");
    let pos_q1 = step3_text
        .find("QUEUE_FIRST")
        .expect("QUEUE_FIRST in step 3");
    let pos_q2 = step3_text
        .find("QUEUE_SECOND")
        .expect("QUEUE_SECOND in step 3");
    assert!(
        pos_q1 < pos_q2,
        "queues must stay in strict FIFO order: {step3_text}"
    );
}

/// [R2-B3] Late epoch-1 pre-start failure/cancellation cleanup must never overwrite or kill a
/// live epoch-2 child after cold-wake.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_b3_stale_epoch1_pre_start_cleanup_never_kills_epoch2() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());

    for epoch1_returns_err in [true, false] {
        let (ep1_entered_tx, ep1_entered_rx) = std::sync::mpsc::channel::<()>();
        let (ep1_release_tx, ep1_release_rx) = std::sync::mpsc::channel::<()>();
        let ep2_tool = GatedTool::new();
        let ep2_provider = ScriptedProvider::new(vec![
            ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
                "ep2-work",
                "ep2_tool",
                json!({"query": "stay alive"}),
            )]))]),
            ProviderStep::Events(vec![Ok(text_event("epoch 2 survived stale cleanup"))]),
        ]);

        struct StaleEpochFactory {
            calls: AtomicUsize,
            epoch1_returns_err: bool,
            ep1_entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
            ep1_release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
            ep2_provider: ScriptedProvider,
            ep2_tool: GatedTool,
        }
        impl ChildAgentFactory for StaleEpochFactory {
            fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
                let call_idx = self.calls.fetch_add(1, Ordering::SeqCst);
                if call_idx == 0 {
                    if let Some(tx) = self.ep1_entered.lock().expect("lock").take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = self.ep1_release.lock().expect("lock").take() {
                        let _ = rx.recv();
                    }
                    if self.epoch1_returns_err {
                        return Err(RuntimeError::ChildRuntimeBuild {
                            message: "late epoch 1 factory failure".to_owned(),
                        });
                    }
                    let rt = Runtime::builder(input.session_id)
                        .model_provider(Arc::new(ScriptedProvider::new(Vec::new())), model_name())
                        .build()?;
                    return Ok(Agent::new(rt, child_agent_config()));
                }
                let rt = Runtime::builder(input.session_id)
                    .model_provider(Arc::new(self.ep2_provider.clone()), model_name())
                    .register_tool(self.ep2_tool.registered("ep2_tool"))
                    .build()?;
                Ok(Agent::new(rt, child_agent_config()))
            }
        }

        let parent_id = session_id(&format!("r2-b3-parent-{epoch1_returns_err}"));
        let manager = SubagentManager::new(
            parent_id.clone(),
            SubagentConfig::default(),
            Arc::new(StaleEpochFactory {
                calls: AtomicUsize::new(0),
                epoch1_returns_err,
                ep1_entered: Mutex::new(Some(ep1_entered_tx)),
                ep1_release: Mutex::new(Some(ep1_release_rx)),
                ep2_provider,
                ep2_tool: ep2_tool.clone(),
            }),
        );
        let _parent_rt = Runtime::builder(parent_id)
            .model_provider(Arc::new(ScriptedProvider::new(Vec::new())), model_name())
            .session_store(store.clone())
            .subagent_manager(manager.clone())
            .build()
            .expect("parent builds");

        // `manager.spawn()` awaits initial `build_child` inline, so run it on a task so
        // we can cancel epoch 1 and cold-wake epoch 2 while epoch 1 is blocked in the factory.
        let spawn_manager = manager.clone();
        let spawn_task = tokio::spawn(async move {
            spawn_manager
                .spawn(
                    vec![SubagentTaskSpec::new("slow epoch 1 build", Some(4)).expect("spec")],
                    None,
                    CancellationToken::new(),
                )
                .await
        });

        // Wait until epoch 1 is blocked inside `build_child` (before mounting any handle).
        tokio::task::spawn_blocking(move || {
            ep1_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("epoch 1 entered factory");
        })
        .await
        .expect("join");

        let agent_id = manager
            .snapshot()
            .await
            .into_iter()
            .next()
            .expect("agent registered before build_child")
            .agent_id;

        // Cancel epoch 1 while it has no handle -> marks epoch 1 Cancelled immediately.
        let cancelled = manager
            .cancel(std::slice::from_ref(&agent_id))
            .await
            .expect("cancel epoch 1");
        assert_eq!(cancelled.agents[0].status, SubagentStatusLabel::Cancelled);

        // Cold-wake immediately into epoch 2 while epoch 1's factory call is still in flight.
        let ep2_entered = ep2_tool.entered.notified();
        tokio::pin!(ep2_entered);
        ep2_entered.as_mut().enable();

        let wake = manager
            .send_message_with_options(
                &agent_id,
                "start epoch 2 now".to_owned(),
                SendSubagentMessageOptions::default(),
            )
            .await
            .expect("cold wake epoch 2");
        assert_eq!(wake.outcome, SendSubagentMessageOutcome::Woken);

        timeout(Duration::from_secs(2), ep2_entered)
            .await
            .expect("epoch 2 entered its gated tool");

        // Now unblock stale epoch 1 so `spawn_task` finishes `mark_failed_and_schedule` or
        // `commit_and_spawn_prepared_child -> false -> mark_cancelled_and_schedule` with epoch 1.
        let _ = ep1_release_tx.send(());
        timeout(Duration::from_secs(2), spawn_task)
            .await
            .expect("spawn_task finishes promptly after factory unblocks")
            .expect("spawn_task joins")
            .expect("spawn_task returns Ok");

        // Epoch 2 MUST still be Running and finish cleanly when released.
        let status_mid = manager
            .snapshot()
            .await
            .into_iter()
            .find(|a| a.agent_id == agent_id)
            .expect("agent exists");
        assert_eq!(
            status_mid.status,
            SubagentStatusLabel::Running,
            "stale epoch 1 cleanup (returns_err={epoch1_returns_err}) must not overwrite live epoch 2"
        );

        ep2_tool.release.notify_one();
        let waited = timeout(
            Duration::from_secs(2),
            manager.wait(
                std::slice::from_ref(&agent_id),
                WaitMode::All,
                Some(Duration::from_secs(2)),
            ),
        )
        .await
        .expect("epoch 2 completes")
        .expect("wait ok");
        assert_eq!(waited.agents[0].status, SubagentStatusLabel::Completed);
        assert_eq!(
            waited.agents[0]
                .result
                .as_ref()
                .map(|r| r.conclusion.as_str()),
            Some("epoch 2 survived stale cleanup")
        );
    }
}

/// [R2-S1] `AfterModelStepContext.max_model_turns` receives the real active turn budget
/// (not `usize::MAX`), and `ContinueWithInput` at budget limit blocks cleanly via `check_pre_step_stop`.
#[tokio::test(flavor = "current_thread")]
async fn r2_s1_after_model_hook_receives_real_max_model_turns() {
    struct InspectAfterModelHook {
        seen_max_turns: Arc<Mutex<Vec<usize>>>,
        continue_once: bool,
    }
    impl RuntimeHookHandler for InspectAfterModelHook {
        fn subscriptions(&self) -> HookSubscriptions {
            HookSubscriptions::none().with_after_model_step(true)
        }

        fn after_model_step<'a>(
            &'a self,
            context: AfterModelStepContext,
            _cancellation_token: CancellationToken,
        ) -> Pin<Box<dyn Future<Output = Result<AfterModelDecision, HookError>> + Send + 'a>>
        {
            self.seen_max_turns
                .lock()
                .expect("lock")
                .push(context.max_model_turns);
            let continue_once = self.continue_once;
            Box::pin(async move {
                if continue_once {
                    Ok(AfterModelDecision::continue_with("try one more turn"))
                } else {
                    Ok(AfterModelDecision::accept())
                }
            })
        }
    }

    // 1. Real budget (7) is exposed to `after_model_step`.
    let seen = Arc::new(Mutex::new(Vec::new()));
    let rt = Runtime::builder(session_id("r2-s1-budget-7"))
        .model_provider(
            Arc::new(ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(
                text_event("done"),
            )])])),
            model_name(),
        )
        .hooks(Arc::new(InspectAfterModelHook {
            seen_max_turns: Arc::clone(&seen),
            continue_once: false,
        }))
        .build()
        .expect("runtime builds");
    let agent = Agent::new(
        rt,
        AgentConfig::default().with_budget(TurnBudget::default().with_max_model_turns(7)),
    );
    let result = agent
        .run_turn(TurnRequest::new(
            StepInput::user_text("check hook max_model_turns").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .await
        .expect("turn ok");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert_eq!(*seen.lock().expect("lock"), vec![7]);

    // 2. Budget = 1 with `ContinueWithInput` blocks cleanly at `MaxModelTurnsReached { max_model_turns: 1 }`.
    let seen_blocked = Arc::new(Mutex::new(Vec::new()));
    let rt_blocked = Runtime::builder(session_id("r2-s1-budget-1"))
        .model_provider(
            Arc::new(ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(
                text_event("turn 1"),
            )])])),
            model_name(),
        )
        .hooks(Arc::new(InspectAfterModelHook {
            seen_max_turns: Arc::clone(&seen_blocked),
            continue_once: true,
        }))
        .build()
        .expect("runtime builds");
    let agent_blocked = Agent::new(
        rt_blocked,
        AgentConfig::default().with_budget(TurnBudget::default().with_max_model_turns(1)),
    );
    let blocked = agent_blocked
        .run_turn(TurnRequest::new(
            StepInput::user_text("hit budget").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .await
        .expect("turn ok");
    assert_eq!(*seen_blocked.lock().expect("lock"), vec![1]);
    assert_eq!(
        blocked.status(),
        &AgentLoopStatus::Blocked {
            reason: AgentLoopBlockedReason::MaxModelTurnsReached { max_model_turns: 1 }
        }
    );
}

/// [R2-S2 & R2-S5] Waking an epoch-1 child clears its unread stale completion notification so
/// epoch-2's completion notification is delivered cleanly (not swallowed), and control-only
/// input `"\x07"` is rejected at `send_message_with_options` entry.
#[tokio::test(flavor = "current_thread")]
async fn r2_s2_and_s5_wake_clears_stale_notification_and_rejects_control_only_input() {
    let ep2_started = Arc::new(Notify::new());
    let ep2_release = Arc::new(Notify::new());
    let child_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(text_event("EPOCH_1_RESULT"))]),
        ProviderStep::Gated {
            started: Arc::clone(&ep2_started),
            release: Arc::clone(&ep2_release),
            events: vec![Ok(text_event("EPOCH_2_RESULT"))],
        },
    ]);
    struct WakeNotifFactory {
        provider: ScriptedProvider,
    }
    impl ChildAgentFactory for WakeNotifFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
            let rt = Runtime::builder(input.session_id)
                .model_provider(Arc::new(self.provider.clone()), model_name())
                .build()?;
            Ok(Agent::new(rt, child_agent_config()))
        }
    }

    let parent_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(text_event("parent initial step"))]),
        ProviderStep::Events(vec![Ok(text_event("parent received epoch 2 notification"))]),
    ]);
    let parent_id = session_id("r2-s2-s5-parent");
    let manager = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::default(),
        Arc::new(WakeNotifFactory {
            provider: child_provider,
        }),
    );
    let parent_rt = Runtime::builder(parent_id)
        .model_provider(Arc::new(parent_provider.clone()), model_name())
        .subagent_manager(manager.clone())
        .build()
        .expect("parent builds");
    let mut activity_rx = parent_rt.subscribe_subagent_activity();

    let spawned = manager
        .spawn(
            vec![SubagentTaskSpec::new("run epoch 1", Some(4)).expect("spec")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn");
    let agent_id = spawned.spawned[0].agent_id.clone();

    // Wait for epoch 1 to complete (leaving an unread epoch-1 completion notification).
    timeout(
        Duration::from_secs(2),
        activity_rx.wait_for(|snaps| {
            snaps.iter().any(|s| {
                s.subagent_id == agent_id
                    && s.run_epoch == 1
                    && s.phase == SubagentActivityPhase::Completed
            })
        }),
    )
    .await
    .expect("epoch 1 completed")
    .expect("activity open");

    // [R2-S5] Control-only input must be rejected at entry with `InvalidSubagentSelection`.
    let err = manager
        .send_message_with_options(
            &agent_id,
            "\x07\0\x1b".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect_err("control-only input must be rejected");
    assert!(
        matches!(
            err,
            RuntimeError::InvalidSubagentSelection {
                operation: "send_subagent_message"
            }
        ),
        "expected InvalidSubagentSelection, got {err:?}"
    );

    // [R2-S2] Hot-wake into epoch 2 while epoch 1's notification is still unread.
    // Waking must clear the stale epoch-1 notification so parent does NOT prematurely consume
    // epoch-1 or mark epoch-2 acknowledged.
    let ep2_started_wait = ep2_started.notified();
    tokio::pin!(ep2_started_wait);
    ep2_started_wait.as_mut().enable();

    let wake = manager
        .send_message_with_options(
            &agent_id,
            "run epoch 2".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("hot wake succeeds");
    assert_eq!(wake.outcome, SendSubagentMessageOutcome::Woken);
    timeout(Duration::from_secs(2), ep2_started_wait)
        .await
        .expect("epoch 2 started");

    // Start parent `ExitAfterTurn`: step 1 should run the user input directly (NOT stale epoch 1
    // notification!), then wait for active epoch 2, and step 2 must receive epoch 2's notification!
    let parent_agent = Agent::new(parent_rt, AgentConfig::default());
    let mut parent_run = parent_agent
        .start_turn(TurnRequest::new(
            StepInput::user_text("PARENT_DIRECT_PROMPT").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .expect("parent turn starts");
    let mut released_ep2 = false;
    while let Some(msg) = timeout(Duration::from_secs(3), parent_run.next_message())
        .await
        .expect("parent turn must not hang")
        .expect("healthy stream")
    {
        if !released_ep2
            && matches!(
                &msg,
                merry_runtime::AgentRunMessage::Event(RuntimeEvent::AssistantMessage { text, .. })
                    if text.contains("parent initial step")
            )
        {
            released_ep2 = true;
            ep2_release.notify_one();
        }
    }
    let result = parent_run.result().await.expect("parent completes");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert_eq!(
        result.final_output(),
        Some("parent received epoch 2 notification")
    );
    let reqs = parent_provider.requests();
    assert_eq!(reqs.len(), 2);
    let req1_text = extract_user_texts(&reqs[0]).join("\n");
    assert!(
        req1_text.contains("PARENT_DIRECT_PROMPT") && !req1_text.contains("EPOCH_1_RESULT"),
        "stale epoch-1 notification must have been cleared on wake: {req1_text}"
    );
    let req2_text = extract_user_texts(&reqs[1]).join("\n");
    assert!(
        req2_text.contains("EPOCH_2_RESULT"),
        "epoch-2 completion notification must be delivered cleanly: {req2_text}"
    );
}
