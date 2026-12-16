use crate::unified_agent::support::{
    DelayedPermissionSource, DelayedTool, ProviderStep, ScriptedProvider,
    build_permission_review_runtime, extract_user_texts, model_name, query_tool_spec,
    retry_policy_20s, session_id, text_event, tool_call, tool_calls_event,
};
use merry_core::{PendingToolCall, RuntimeEvent, ToolCallId, ToolOutput};
use merry_llm::{ModelError, ProviderErrorKind};
use merry_runtime::{
    Agent, AgentConfig, AgentLoopBlockedReason, AgentLoopStatus, AgentModelSelection,
    AgentRunMessage, AgentSettingsUpdate, ChildAgentFactory, ChildAgentInput, HookSubscriptions,
    PermissionReviewMode, RegisteredTool, Runtime, RuntimeModelRole, StepContext, StepInput,
    SubagentConfig, SubagentManager, ToolExecutionContext, ToolExecutionOutcome, ToolExecutor,
    ToolExecutorFuture, ToolHookFilter, TurnBudget, TurnRequest, UserMessageInput,
    WaitSubagentsToolOutput, agent::InterruptReason, subagent_registered_tools,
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
use tokio_util::sync::CancellationToken;

const VALID_APPROVE_REVIEW_JSON: &str = r#"{"schema_version":"permission_review.v1","decision":"approve","risk":"low","user_authorization":"high","rationale":"Explicitly authorized by test."}"#;

struct InstantTool;

impl ToolExecutor for InstantTool {
    fn execute<'a>(
        &'a self,
        call: PendingToolCall,
        _context: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            Ok(ToolExecutionOutcome::succeeded_text(format!(
                "ok:{}",
                call.id()
            )))
        })
    }
}

/// Two children whose completion is deterministically controlled by test gates.
struct TwoGatedChildrenFactory {
    spawn_index: AtomicUsize,
    fast_started: Arc<Notify>,
    fast_release: Arc<Notify>,
    slow_started: Arc<Notify>,
    slow_release: Arc<Notify>,
}

impl ChildAgentFactory for TwoGatedChildrenFactory {
    fn build_child(&self, input: ChildAgentInput) -> Result<Agent, merry_runtime::RuntimeError> {
        let idx = self.spawn_index.fetch_add(1, Ordering::AcqRel);
        let step = if idx == 0 {
            ProviderStep::Gated {
                started: Arc::clone(&self.fast_started),
                release: Arc::clone(&self.fast_release),
                events: vec![Ok(text_event("fast child finished"))],
            }
        } else {
            ProviderStep::Gated {
                started: Arc::clone(&self.slow_started),
                release: Arc::clone(&self.slow_release),
                events: vec![Ok(text_event("slow child finished"))],
            }
        };
        let provider = ScriptedProvider::new(vec![step]);
        Runtime::builder(input.session_id)
            .model_provider(Arc::new(provider), model_name())
            .build()
            .map(|rt| Agent::new(rt, merry_runtime::child_agent_config()))
    }
}

/// [B4] All 4 bridged hook points respond immediately to interrupt, cancel, and active_timeout
/// without deadlocking.
#[tokio::test(flavor = "current_thread")]
async fn b4_bridged_hooks_respond_to_interrupt_cancel_and_active_timeout() {
    // 1. Bridged before_model_step interrupted with redirect: Some(msg)
    {
        let provider = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(text_event(
            "redirected after before_model hook",
        ))])]);
        let runtime = Runtime::builder(session_id("b4-before-model-interrupt"))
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

        // Wait until first HookInvocation arrives; do NOT answer it—send interrupt(redirect) instead!
        let mut saw_hook = false;
        while let Some(msg) = run.next_message().await.expect("msg") {
            if matches!(msg, AgentRunMessage::HookInvocation { .. }) {
                saw_hook = true;
                break;
            }
        }
        assert!(saw_hook, "expected before_model_step HookInvocation");

        control
            .interrupt(
                InterruptReason::ParentRedirect,
                Some(UserMessageInput::text_only("new redirected instruction").expect("msg")),
            )
            .await
            .expect("interrupt accepted while hook pending");

        // Second hook invocation is for the redirected step—approve it and finish!
        let mut saw_second_hook = false;
        while let Some(msg) = run.next_message().await.expect("msg") {
            if let AgentRunMessage::HookInvocation { invocation } = msg {
                saw_second_hook = true;
                run.submit_hook_decision(
                    invocation.id(),
                    merry_runtime::HookDecision::BeforeModelStep(
                        merry_runtime::BeforeModelDecision::continue_normally(),
                    ),
                )
                .await
                .expect("submit decision");
            }
        }
        assert!(saw_second_hook);
        let result = run.result().await.expect("result");
        assert_eq!(result.status(), &AgentLoopStatus::Completed);
        assert!(
            extract_user_texts(&provider.requests()[0])
                .iter()
                .any(|t| t.contains("new redirected instruction"))
        );
    }

    // 2. Bridged before_tool_call cancelled via control.cancel() settles pending calls cleanly
    {
        let provider = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(
            tool_calls_event(vec![tool_call("t1", "quick_tool", json!({"query": "a"}))]),
        )])]);
        let runtime = Runtime::builder(session_id("b4-before-tool-cancel"))
            .model_provider(Arc::new(provider), model_name())
            .register_tool(RegisteredTool::read_only(
                query_tool_spec("quick_tool"),
                Arc::new(InstantTool),
            ))
            .bridge_hook_subscriptions(
                HookSubscriptions::none().with_before_tool_call(ToolHookFilter::All),
            )
            .build()
            .expect("runtime builds");
        let agent = Agent::new(runtime.clone(), AgentConfig::default());
        let mut run = agent
            .start_turn(TurnRequest::new(
                StepInput::user_text("run tool").expect("input"),
                StepContext::new(CancellationToken::new()),
            ))
            .expect("start_turn");
        let control = run.control();

        while let Some(msg) = run.next_message().await.expect("msg") {
            if matches!(msg, AgentRunMessage::HookInvocation { .. }) {
                control.cancel().await.expect("cancel accepted");
                break;
            }
        }
        while run.next_message().await.expect("drain").is_some() {}
        let res = run.result().await.expect("result");
        assert!(matches!(res.status(), AgentLoopStatus::Cancelled { .. }));
        assert!(runtime.pending_tool_calls().await.is_empty());
    }

    // 3. Bridged after_tool_call interrupted with redirect=None returns Blocked(Interrupted) cleanly
    {
        let provider = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(
            tool_calls_event(vec![tool_call("t2", "quick_tool", json!({"query": "b"}))]),
        )])]);
        let runtime = Runtime::builder(session_id("b4-after-tool-interrupt"))
            .model_provider(Arc::new(provider), model_name())
            .register_tool(RegisteredTool::read_only(
                query_tool_spec("quick_tool"),
                Arc::new(InstantTool),
            ))
            .bridge_hook_subscriptions(
                HookSubscriptions::none().with_after_tool_call(ToolHookFilter::All),
            )
            .build()
            .expect("runtime builds");
        let agent = Agent::new(runtime.clone(), AgentConfig::default());
        let mut run = agent
            .start_turn(TurnRequest::new(
                StepInput::user_text("run tool 2").expect("input"),
                StepContext::new(CancellationToken::new()),
            ))
            .expect("start_turn");
        let control = run.control();

        while let Some(msg) = run.next_message().await.expect("msg") {
            if matches!(msg, AgentRunMessage::HookInvocation { .. }) {
                control
                    .interrupt(InterruptReason::UserCancel, None)
                    .await
                    .expect("interrupt accepted");
                break;
            }
        }
        while run.next_message().await.expect("drain").is_some() {}
        let res = run.result().await.expect("result");
        assert_eq!(
            res.status(),
            &AgentLoopStatus::Blocked {
                reason: AgentLoopBlockedReason::Interrupted {
                    reason: InterruptReason::UserCancel,
                },
            }
        );
        assert!(runtime.pending_tool_calls().await.is_empty());
    }
}

/// [B4] Bridged `after_model_step` trips `active_timeout` cleanly without deadlocking.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn b4_bridged_after_model_hook_trips_active_timeout() {
    let provider = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(text_event(
        "waiting in after_model_step",
    ))])]);
    let runtime = Runtime::builder(session_id("b4-after-model-timeout"))
        .model_provider(Arc::new(provider), model_name())
        .bridge_hook_subscriptions(HookSubscriptions::none().with_after_model_step(true))
        .build()
        .expect("runtime builds");
    let agent = Agent::new(runtime, AgentConfig::default());

    let mut run = agent
        .start_turn(
            TurnRequest::new(
                StepInput::user_text("check hook timeout").expect("input"),
                StepContext::new(CancellationToken::new()),
            )
            .with_budget(TurnBudget::default().with_active_timeout(Duration::from_secs(3))),
        )
        .expect("start_turn");

    // Receive HookInvocation, then never respond -> ActiveTimeout(3s) must unblock and finish!
    let mut saw_hook = false;
    while let Some(msg) = run.next_message().await.expect("msg") {
        if matches!(msg, AgentRunMessage::HookInvocation { .. }) {
            saw_hook = true;
            // Advance paused time past active_timeout by continuing to poll next_message()
            // without submitting a decision (once actor resolves hook via timeout, epoch bumps).
            break;
        }
    }
    assert!(saw_hook);
    tokio::time::advance(Duration::from_secs(4)).await;
    tokio::task::yield_now().await;
    while run.next_message().await.expect("drain").is_some() {}
    let res = run.result().await.expect("result");
    assert!(matches!(
        res.status(),
        AgentLoopStatus::Blocked {
            reason: AgentLoopBlockedReason::ActiveTimeout {
                timeout_secs: 3,
                ..
            }
        }
    ));
}

/// [B5 + S2] Two concurrent `wait_subagents` calls in one parallel wave BOTH yield on a single
/// `input.steer(...)` with `yielded_for_steer = true`, AND completed children are acknowledged so
/// no duplicate `<subagent-notification>` preempts the steer step.
#[tokio::test(flavor = "current_thread")]
async fn b5_s2_concurrent_wait_subagents_all_yield_and_acknowledge_completed_children() {
    let fast_started = Arc::new(Notify::new());
    let fast_release = Arc::new(Notify::new());
    let slow_started = Arc::new(Notify::new());
    let slow_release = Arc::new(Notify::new());
    let manager = SubagentManager::new(
        session_id("b5-s2-concurrent-wait"),
        SubagentConfig::default(),
        Arc::new(TwoGatedChildrenFactory {
            spawn_index: AtomicUsize::new(0),
            fast_started: Arc::clone(&fast_started),
            fast_release: Arc::clone(&fast_release),
            slow_started: Arc::clone(&slow_started),
            slow_release: Arc::clone(&slow_release),
        }),
    );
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
    let mut builder = Runtime::builder(session_id("b5-s2-concurrent-wait"))
        .model_provider(Arc::new(provider.clone()), model_name())
        .subagent_manager(manager.clone())
        .max_parallel_tool_calls(NonZeroUsize::new(2).expect("2"));
    for tool in subagent_registered_tools(manager).expect("subagent tools") {
        builder = builder.register_tool(tool);
    }
    let runtime = builder.build().expect("runtime builds");
    let agent = Agent::new(runtime.clone(), AgentConfig::default());

    let (mut stream, input, control) = agent
        .start_session(StepContext::new(CancellationToken::new()))
        .expect("start_session")
        .split();
    input
        .submit("spawn two and wait in parallel")
        .await
        .expect("submit");
    let fast_wait = fast_started.notified();
    tokio::pin!(fast_wait);
    fast_wait.as_mut().enable();
    let slow_wait = slow_started.notified();
    tokio::pin!(slow_wait);
    slow_wait.as_mut().enable();

    let wait_batch_started = Arc::new(Notify::new());
    let wait_batch_started_clone = Arc::clone(&wait_batch_started);
    let fast_completed = Arc::new(Notify::new());
    let fast_completed_clone = Arc::clone(&fast_completed);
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
                        wait_batch_started_clone.notify_one();
                    }
                }
                AgentRunMessage::Event(RuntimeEvent::ToolCallStarted { call, .. })
                    if call.name().as_str() == "wait_subagents" =>
                {
                    wait_starts += 1;
                    if wait_starts >= 2 {
                        wait_batch_started_clone.notify_one();
                    }
                }
                AgentRunMessage::Event(RuntimeEvent::SubagentCompleted { .. }) => {
                    fast_completed_clone.notify_one();
                }
                AgentRunMessage::Event(RuntimeEvent::AssistantMessage { text, .. })
                    if text.contains("steered cleanly without dup notification") =>
                {
                    saw_steered_reply = true;
                }
                AgentRunMessage::Event(RuntimeEvent::InteractiveRunStateChanged {
                    state: merry_core::InteractiveRunState::WaitingForInput,
                }) if saw_steered_reply => {
                    break;
                }
                _ => {}
            }
        }
        Ok::<_, merry_runtime::AgentError>((saw_steered_reply, stream))
    });

    timeout(Duration::from_secs(2), fast_wait)
        .await
        .expect("fast child started");
    timeout(Duration::from_secs(2), slow_wait)
        .await
        .expect("slow child started");
    let batch_ready = wait_batch_started.notified();
    tokio::pin!(batch_ready);
    batch_ready.as_mut().enable();
    timeout(Duration::from_secs(2), batch_ready)
        .await
        .expect("both wait_subagents started");

    // Let child 1 finish while BOTH wait_subagents(mode="all") are parked waiting for child 2.
    let fast_done = fast_completed.notified();
    tokio::pin!(fast_done);
    fast_done.as_mut().enable();
    fast_release.notify_one();
    timeout(Duration::from_secs(2), fast_done)
        .await
        .expect("fast child completed");

    // One steer must latch and wake BOTH concurrent wait_subagents calls, acknowledging child 1!
    input
        .steer("pivot right now")
        .await
        .expect("steer accepted");

    let (saw_steered_reply, mut stream) = timeout(Duration::from_secs(2), run_task)
        .await
        .expect("both wait_subagents must yield without hanging")
        .expect("join")
        .expect("session yielded");
    assert!(saw_steered_reply);

    // Both wait_subagents tool results must report yielded_for_steer = true.
    for call_id in ["w-1", "w-2"] {
        let raw = runtime
            .read_tool_output(&ToolCallId::new(call_id).expect("id"))
            .await
            .expect("read")
            .expect("recorded");
        let json_str = match raw {
            ToolOutput::Json { json } | ToolOutput::Text { text: json } => json,
        };
        let parsed: WaitSubagentsToolOutput = serde_json::from_str(&json_str).expect("valid json");
        assert!(parsed.yielded_for_steer, "{call_id} must yield for steer");
    }

    // Step 3 must receive the user's steer message directly (fast child was acknowledged on yield,
    // so no duplicate <subagent-notification> preempted step 3!).
    let reqs = provider.requests();
    assert_eq!(reqs.len(), 3, "no extra notification preemption step");
    let step3_users = extract_user_texts(&reqs[2]);
    assert!(
        step3_users.iter().any(|t| t.contains("pivot right now")),
        "step 3 must carry steer input directly: {step3_users:?}"
    );
    assert!(
        !step3_users
            .iter()
            .any(|t| t.contains("<subagent-notification>")),
        "acknowledged child must not emit duplicate notification: {step3_users:?}"
    );

    slow_release.notify_one();
    control.close().await.expect("close session");
    let _ = stream.wait_until_closed().await;
}

/// [S1] ActiveBudgetClock tracks exact paused deltas across interleaved waits, prioritizes
/// `ActiveTimeout` when `active_timeout == max_wall_timeout`, and clamps sub-second display to `>= 1s`.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn s1_clock_accuracy_equal_timeout_precedence_and_subsecond_display() {
    // 1. Interleaved 20s permission waits + 2s active tools with active_timeout=5s:
    // Tool 1 (2s active) -> Perm 1 (20s paused) -> Tool 2 (2s active) -> Perm 2 (20s paused) -> Tool 3 (2s active, trips at 1s).
    {
        let perm2 = Arc::new(DelayedPermissionSource::new(Duration::from_secs(20)));
        let provider2 = ScriptedProvider::new(vec![
            ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
                "a1",
                "work_2s",
                json!({"query": "1"}),
            )]))]),
            ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
                "p1",
                "run_process",
                json!({"command": "sudo ls"}),
            )]))]),
            ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
                "a2",
                "work_2s",
                json!({"query": "2"}),
            )]))]),
            ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
                "p2",
                "run_process",
                json!({"command": "sudo ls"}),
            )]))]),
            ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
                "a3",
                "work_2s",
                json!({"query": "3"}),
            )]))]),
        ]);
        let runtime2 = Runtime::builder(session_id("s1-interleaved-accuracy-2"))
            .model_provider(Arc::new(provider2), model_name())
            .register_tool(RegisteredTool::read_only(
                query_tool_spec("work_2s"),
                Arc::new(DelayedTool {
                    delay: Duration::from_secs(2),
                }),
            ))
            .register_tool(crate::unified_agent::support::run_process_tool())
            .allow_accepted_local_workspace_process_actions(
                merry_runtime::AcceptedLocalWorkspaceProcessAdmission::accept_host(),
                Arc::new(crate::unified_agent::support::StreamingChunkProcessRunner {
                    chunks: vec!["ok\n"],
                }),
            )
            .permission_review_mode(PermissionReviewMode::HostDecisionOnly)
            .permission_admission_source(perm2)
            .build()
            .expect("runtime builds");
        let agent = Agent::new(runtime2, AgentConfig::default());
        let res = agent
            .run_turn(
                TurnRequest::new(
                    StepInput::user_text("interleaved").expect("input"),
                    StepContext::new(CancellationToken::new()),
                )
                .with_budget(
                    TurnBudget::default()
                        .with_active_timeout(Duration::from_secs(5))
                        .with_max_wall_timeout(Duration::from_secs(120)),
                ),
            )
            .await
            .expect("returns Blocked");
        match res.status() {
            AgentLoopStatus::Blocked {
                reason:
                    AgentLoopBlockedReason::ActiveTimeout {
                        timeout_secs,
                        elapsed_wall_secs,
                    },
            } => {
                assert_eq!(*timeout_secs, 5);
                assert!(
                    *elapsed_wall_secs >= 45 && *elapsed_wall_secs <= 46,
                    "expected ~45s wall (40s paused + 5s active), got {elapsed_wall_secs}s"
                );
            }
            other => panic!("expected ActiveTimeout, got {other:?}"),
        }
    }

    // 2. active_timeout == max_wall_timeout == 5s -> MUST trip ActiveTimeout (not WaitTimeout)
    {
        let provider = ScriptedProvider::new(vec![ProviderStep::DelayedEvents {
            delay: Duration::from_secs(6),
            events: vec![Ok(text_event("slow"))],
        }]);
        let runtime = Runtime::builder(session_id("s1-equal-timeout"))
            .model_provider(Arc::new(provider), model_name())
            .build()
            .expect("runtime builds");
        let agent = Agent::new(runtime, AgentConfig::default());
        let res = agent
            .run_turn(
                TurnRequest::new(
                    StepInput::user_text("equal").expect("input"),
                    StepContext::new(CancellationToken::new()),
                )
                .with_budget(
                    TurnBudget::default()
                        .with_active_timeout(Duration::from_secs(5))
                        .with_max_wall_timeout(Duration::from_secs(5)),
                ),
            )
            .await
            .expect("returns Blocked");
        assert!(
            matches!(
                res.status(),
                AgentLoopStatus::Blocked {
                    reason: AgentLoopBlockedReason::ActiveTimeout {
                        timeout_secs: 5,
                        ..
                    }
                }
            ),
            "equal active & wall timeout must prefer ActiveTimeout, got {:?}",
            res.status()
        );
    }

    // 3. Sub-second non-zero active_timeout = 250ms displays timeout_secs = 1 (never 0)
    {
        let provider = ScriptedProvider::new(vec![ProviderStep::DelayedEvents {
            delay: Duration::from_secs(2),
            events: vec![Ok(text_event("slow"))],
        }]);
        let runtime = Runtime::builder(session_id("s1-subsecond-display"))
            .model_provider(Arc::new(provider), model_name())
            .build()
            .expect("runtime builds");
        let agent = Agent::new(runtime, AgentConfig::default());
        let res = agent
            .run_turn(
                TurnRequest::new(
                    StepInput::user_text("subsecond").expect("input"),
                    StepContext::new(CancellationToken::new()),
                )
                .with_budget(
                    TurnBudget::default()
                        .with_active_timeout(Duration::from_millis(250))
                        .with_max_wall_timeout(Duration::from_secs(10)),
                ),
            )
            .await
            .expect("returns Blocked");
        assert!(matches!(
            res.status(),
            AgentLoopStatus::Blocked {
                reason: AgentLoopBlockedReason::ActiveTimeout {
                    timeout_secs: 1,
                    ..
                }
            }
        ));
    }
}

/// [S7] AI approval review model 429 retry backoff pauses `active_timeout`, while slow HTTP TTFB
/// after `AttemptStarted` still counts toward `active_timeout`.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn s7_ai_approval_model_429_pauses_clock_but_slow_ttfb_counts() {
    let budget = || {
        TurnBudget::default()
            .with_active_timeout(Duration::from_secs(5))
            .with_max_wall_timeout(Duration::from_secs(120))
    };

    // Case 1: AI approval model hits 429 (20s backoff) then approves quickly -> Completed!
    {
        let start = tokio::time::Instant::now();
        let primary = ScriptedProvider::new(vec![
            ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
                "ai-1",
                "run_process",
                json!({"command": "sudo ls"}),
            )]))]),
            ProviderStep::Events(vec![Ok(text_event("ai approved after 429"))]),
        ]);
        let reviewer = ScriptedProvider::new(vec![
            ProviderStep::SetupError(ModelError::provider(
                ProviderErrorKind::RateLimited,
                "429 approval reviewer",
            )),
            ProviderStep::Events(vec![Ok(text_event(VALID_APPROVE_REVIEW_JSON))]),
        ]);
        let runtime = build_permission_review_runtime(
            "s7-ai-review-429-ok",
            primary,
            PermissionReviewMode::Required,
            None,
        );
        let agent = Agent::new(runtime, AgentConfig::default());
        agent
            .apply_settings(AgentSettingsUpdate::default().with_role_model(
                RuntimeModelRole::ApprovalReview,
                Some(AgentModelSelection::new(
                    Arc::new(reviewer.clone()),
                    model_name(),
                    retry_policy_20s(),
                )),
            ))
            .await
            .expect("apply approval reviewer");

        let res = agent
            .run_turn(
                TurnRequest::new(
                    StepInput::user_text("please run sudo ls").expect("input"),
                    StepContext::new(CancellationToken::new()),
                )
                .with_budget(budget()),
            )
            .await
            .expect("turn completes");
        assert_eq!(reviewer.requests().len(), 2);
        assert!(start.elapsed() >= Duration::from_secs(20));
        assert_eq!(res.status(), &AgentLoopStatus::Completed);
        assert_eq!(res.final_output(), Some("ai approved after 429"));
    }

    // Case 2: AI approval model hits 429 (20s backoff) then slow 6s TTFB -> trips ActiveTimeout(5s)!
    {
        let primary = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(
            tool_calls_event(vec![tool_call(
                "ai-2",
                "run_process",
                json!({"command": "sudo ls"}),
            )]),
        )])]);
        let reviewer = ScriptedProvider::new(vec![
            ProviderStep::SetupError(ModelError::provider(
                ProviderErrorKind::RateLimited,
                "429 before slow reviewer ttfb",
            )),
            ProviderStep::DelayedEvents {
                delay: Duration::from_secs(6),
                events: vec![Ok(text_event(VALID_APPROVE_REVIEW_JSON))],
            },
        ]);
        let runtime = build_permission_review_runtime(
            "s7-ai-review-slow-ttfb",
            primary,
            PermissionReviewMode::Required,
            None,
        );
        let agent = Agent::new(runtime, AgentConfig::default());
        agent
            .apply_settings(AgentSettingsUpdate::default().with_role_model(
                RuntimeModelRole::ApprovalReview,
                Some(AgentModelSelection::new(
                    Arc::new(reviewer.clone()),
                    model_name(),
                    retry_policy_20s(),
                )),
            ))
            .await
            .expect("apply approval reviewer");

        let res = agent
            .run_turn(
                TurnRequest::new(
                    StepInput::user_text("please run sudo ls").expect("input"),
                    StepContext::new(CancellationToken::new()),
                )
                .with_budget(budget()),
            )
            .await
            .expect("turn returns Blocked");
        assert_eq!(reviewer.requests().len(), 2);
        match res.status() {
            AgentLoopStatus::Blocked {
                reason:
                    AgentLoopBlockedReason::ActiveTimeout {
                        timeout_secs,
                        elapsed_wall_secs,
                    },
            } => {
                assert_eq!(*timeout_secs, 5);
                assert!(
                    *elapsed_wall_secs >= 25,
                    "wall time must include 20s 429 backoff + 5s active TTFB, got {elapsed_wall_secs}s"
                );
            }
            other => panic!("expected Blocked(ActiveTimeout), got {other:?}"),
        }
    }
}
