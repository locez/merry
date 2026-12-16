use crate::unified_agent::support::{
    GatedTool, ProviderStep, ScriptedProvider, extract_user_texts, model_name, query_tool_spec,
    session_id, summary_contract, text_event, tool_call, tool_calls_event,
};
use merry_core::{
    InteractiveRunState, PendingToolCall, RuntimeEvent, SubagentActivityPhase, ToolCallResultStatus,
};
use merry_runtime::{
    Agent, AgentConfig, AgentLoopStatus, AgentRunMessage, BeforeModelDecision,
    BeforeModelStepContext, ChildAgentFactory, ChildAgentInput, FINAL_OUTPUT_TOOL_NAME,
    FileSessionStore, HookError, HookSubscriptions, InterruptReason, LoadedSession, RegisteredTool,
    Runtime, RuntimeError, RuntimeHookHandler, SendSubagentMessageOptions,
    SendSubagentMessageOutcome, StepContext, StepInput, SubagentConfig, SubagentManager,
    SubagentStatusLabel, SubagentTaskSpec, ToolExecutionContext, ToolExecutionError,
    ToolExecutionOutcome, ToolExecutor, ToolExecutorFuture, ToolFailurePolicy, TurnRequest,
    WaitMode, child_agent_config, subagent_registered_tools,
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

struct InfraFailTool {
    message: &'static str,
}

impl ToolExecutor for InfraFailTool {
    fn execute<'a>(
        &'a self,
        _call: PendingToolCall,
        _context: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        let message = self.message;
        Box::pin(async move { Err(ToolExecutionError::infrastructure(message)) })
    }
}

struct FastEchoTool;

impl ToolExecutor for FastEchoTool {
    fn execute<'a>(
        &'a self,
        call: PendingToolCall,
        _context: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            Ok(ToolExecutionOutcome::succeeded_text(format!(
                "echo:{}",
                call.id()
            )))
        })
    }
}

struct StuckBeforeModelHook {
    entered: Arc<Notify>,
}

impl RuntimeHookHandler for StuckBeforeModelHook {
    fn subscriptions(&self) -> HookSubscriptions {
        HookSubscriptions::none().with_before_model_step(true)
    }

    fn before_model_step<'a>(
        &'a self,
        _context: BeforeModelStepContext,
        _cancellation_token: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<BeforeModelDecision, HookError>> + Send + 'a>> {
        let entered = Arc::clone(&self.entered);
        Box::pin(async move {
            entered.notify_one();
            std::future::pending::<Result<BeforeModelDecision, HookError>>().await
        })
    }
}

/// Restored coverage: `ToolFailurePolicy::RecoverAsToolResult` recovers from an infrastructure
/// tool failure in both a 1-tool turn and a 2-tool parallel batch and continues to completion.
#[tokio::test(flavor = "current_thread")]
async fn recover_as_tool_result_single_and_two_tool_batch_recovers_and_continues() {
    let provider = ScriptedProvider::new(vec![
        // Turn 1: single failing tool call.
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "single-fail",
            "flaky_infra",
            json!({"query": "one"}),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("recovered single failure"))]),
        // Turn 2: 2-tool parallel batch with one infrastructure failure + one succeeding tool.
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![
            tool_call("batch-fail", "flaky_infra", json!({"query": "a"})),
            tool_call("batch-ok", "fast_echo", json!({"query": "b"})),
        ]))]),
        ProviderStep::Events(vec![Ok(text_event("recovered batch failure"))]),
    ]);
    let runtime = Runtime::builder(session_id("s5-recover-policy"))
        .model_provider(Arc::new(provider.clone()), model_name())
        .register_tool(
            RegisteredTool::read_only(
                query_tool_spec("flaky_infra"),
                Arc::new(InfraFailTool {
                    message: "backend socket reset",
                }),
            )
            .with_parallel_safe_execution(),
        )
        .register_tool(
            RegisteredTool::read_only(query_tool_spec("fast_echo"), Arc::new(FastEchoTool))
                .with_parallel_safe_execution(),
        )
        .build()
        .expect("runtime builds");

    let config =
        AgentConfig::default().with_tool_failure_policy(ToolFailurePolicy::RecoverAsToolResult);
    let agent = Agent::new(runtime.clone(), config);

    // 1. Single tool failure recovers and completes.
    let single = agent
        .run_turn(TurnRequest::new(
            StepInput::user_text("run single flaky tool").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .await
        .expect("single failure should recover");
    assert_eq!(single.status(), &AgentLoopStatus::Completed);
    assert_eq!(single.final_output(), Some("recovered single failure"));
    assert!(runtime.pending_tool_calls().await.is_empty());

    // 2. 2-tool batch recovers failed tool result alongside succeeded tool and completes.
    let batch = agent
        .run_turn(TurnRequest::new(
            StepInput::user_text("run parallel batch").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .await
        .expect("batch failure should recover");
    assert_eq!(batch.status(), &AgentLoopStatus::Completed);
    assert_eq!(batch.final_output(), Some("recovered batch failure"));
    assert!(runtime.pending_tool_calls().await.is_empty());

    let resolved_statuses: Vec<(String, ToolCallResultStatus)> = batch
        .events()
        .iter()
        .filter_map(|event| match &event.payload {
            merry_core::RuntimeJournalPayload::ToolCallResolved { result } => {
                Some((result.call_id().as_str().to_owned(), result.status()))
            }
            _ => None,
        })
        .collect();
    assert!(resolved_statuses.contains(&("batch-fail".to_owned(), ToolCallResultStatus::Failed)));
    assert!(resolved_statuses.contains(&("batch-ok".to_owned(), ToolCallResultStatus::Succeeded)));
    assert_eq!(provider.requests().len(), 4);
}

/// Restored coverage: after interrupting mid-tool execution in session mode, the next turn
/// still executes runtime tools cleanly and completes.
#[tokio::test(flavor = "current_thread")]
async fn interrupt_during_tool_execution_allows_next_turn_runtime_tools() {
    let gated = GatedTool::new();
    let provider = ScriptedProvider::new(vec![
        // Turn 1: starts slow tool (will be interrupted).
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "t1-slow",
            "slow_tool",
            json!({"query": "first"}),
        )]))]),
        // Turn 2: runs normal runtime tool and completes.
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "t2-echo",
            "fast_echo",
            json!({"query": "second"}),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("turn 2 tool succeeded"))]),
    ]);
    let runtime = Runtime::builder(session_id("s5-interrupt-next-tool"))
        .model_provider(Arc::new(provider.clone()), model_name())
        .register_tool(gated.registered("slow_tool"))
        .register_tool(RegisteredTool::read_only(
            query_tool_spec("fast_echo"),
            Arc::new(FastEchoTool),
        ))
        .build()
        .expect("runtime builds");

    let agent = Agent::new(runtime.clone(), AgentConfig::default());
    let (mut stream, input, control) = agent
        .start_session(StepContext::new(CancellationToken::new()))
        .expect("session starts")
        .split();

    let entered = gated.entered.notified();
    tokio::pin!(entered);
    entered.as_mut().enable();

    input.submit("start slow turn").await.expect("submit 1");
    let turn1_done = Arc::new(Notify::new());
    let turn1_done_clone = Arc::clone(&turn1_done);
    let turn2_done = Arc::new(Notify::new());
    let turn2_done_clone = Arc::clone(&turn2_done);
    let driver = tokio::spawn(async move {
        let mut saw_t2_tool_finish = false;
        let mut saw_t2_text = false;
        let mut waiting_count = 0usize;
        while let Some(msg) = stream.next_message().await? {
            match msg {
                AgentRunMessage::Event(RuntimeEvent::ToolCallFinished { result, .. })
                    if result.call_id().as_str() == "t2-echo"
                        && result.status() == ToolCallResultStatus::Succeeded =>
                {
                    saw_t2_tool_finish = true;
                }
                AgentRunMessage::Event(RuntimeEvent::AssistantMessage { text, .. })
                    if text.contains("turn 2 tool succeeded") =>
                {
                    saw_t2_text = true;
                }
                AgentRunMessage::Event(RuntimeEvent::InteractiveRunStateChanged {
                    state: InteractiveRunState::WaitingForInput,
                }) => {
                    waiting_count += 1;
                    if waiting_count == 1 {
                        turn1_done_clone.notify_one();
                    } else if saw_t2_text {
                        turn2_done_clone.notify_one();
                        break;
                    }
                }
                _ => {}
            }
        }
        Ok::<_, merry_runtime::AgentError>((saw_t2_tool_finish, saw_t2_text, stream))
    });

    timeout(Duration::from_secs(2), entered)
        .await
        .expect("slow tool entered");
    let t1_wait = turn1_done.notified();
    tokio::pin!(t1_wait);
    t1_wait.as_mut().enable();
    control
        .interrupt(InterruptReason::UserCancel, None)
        .await
        .expect("interrupt succeeds");
    timeout(Duration::from_secs(2), t1_wait)
        .await
        .expect("turn 1 settled to WaitingForInput");
    assert!(runtime.pending_tool_calls().await.is_empty());

    let t2_wait = turn2_done.notified();
    tokio::pin!(t2_wait);
    t2_wait.as_mut().enable();
    input.submit("run normal tool").await.expect("submit 2");
    timeout(Duration::from_secs(2), t2_wait)
        .await
        .expect("turn 2 settled");

    control.close().await.expect("close");
    let (saw_t2_tool_finish, saw_t2_text, mut stream) =
        driver.await.expect("driver joins").expect("stream healthy");
    stream.wait_until_closed().await.expect("closed cleanly");
    assert!(saw_t2_tool_finish, "turn 2 must execute fast_echo tool");
    assert!(saw_t2_text, "turn 2 must produce final assistant text");
}

/// [B2] Multi-threaded stress test: `ExitAfterTurn` waiting for a background subagent never drops
/// `<subagent-notification>` across the TOCTOU window between `try_take_completion_continuation`
/// and `has_active_subagents`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b2_exit_after_turn_waits_for_background_subagent_without_dropping_notification() {
    struct GatedChildFactory {
        started: Arc<Notify>,
        release: Arc<Notify>,
    }
    impl ChildAgentFactory for GatedChildFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
            let provider = ScriptedProvider::new(vec![ProviderStep::Gated {
                started: Arc::clone(&self.started),
                release: Arc::clone(&self.release),
                events: vec![Ok(text_event("child finished right at boundary"))],
            }]);
            let rt = Runtime::builder(input.session_id)
                .model_provider(Arc::new(provider), model_name())
                .build()?;
            Ok(Agent::new(rt, child_agent_config()))
        }
    }

    for iter in 0..12 {
        let child_started = Arc::new(Notify::new());
        let child_release = Arc::new(Notify::new());
        let parent_provider = ScriptedProvider::new(vec![
            ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
                "spawn-bg",
                "spawn_subagents",
                json!({
                    "wait": "none",
                    "tasks": [{"task": "gated bg job"}]
                }),
            )]))]),
            ProviderStep::Events(vec![Ok(text_event("waiting for child"))]),
            ProviderStep::Events(vec![Ok(text_event("incorporated child notification"))]),
        ]);
        let parent_id = session_id(&format!("b2-mt-parent-{iter}"));
        let manager = SubagentManager::new(
            parent_id.clone(),
            SubagentConfig::default(),
            Arc::new(GatedChildFactory {
                started: Arc::clone(&child_started),
                release: Arc::clone(&child_release),
            }),
        );
        let mut builder = Runtime::builder(parent_id)
            .model_provider(Arc::new(parent_provider.clone()), model_name())
            .subagent_manager(manager.clone());
        for tool in subagent_registered_tools(manager).expect("subagent tools") {
            builder = builder.register_tool(tool);
        }
        let parent_rt = builder.build().expect("parent runtime builds");
        let parent_agent = Agent::new(parent_rt, AgentConfig::default());

        let mut run = parent_agent
            .start_turn(TurnRequest::new(
                StepInput::user_text("spawn background work").expect("input"),
                StepContext::new(CancellationToken::new()),
            ))
            .expect("turn starts");
        let mut released = false;
        while let Some(msg) = timeout(Duration::from_secs(5), run.next_message())
            .await
            .expect("turn must not hang")
            .expect("healthy stream")
        {
            // Release the child right as parent finishes step 2, racing completion directly
            // against `handle_completed_step` / `wait_for_active_subagents` across worker threads.
            if !released
                && matches!(
                    &msg,
                    AgentRunMessage::Event(RuntimeEvent::AssistantMessage { text, .. })
                        if text.contains("waiting for child")
                )
            {
                released = true;
                child_release.notify_one();
            }
        }
        let result = run.result().await.expect("turn succeeds");

        assert_eq!(result.status(), &AgentLoopStatus::Completed);
        assert_eq!(
            result.final_output(),
            Some("incorporated child notification"),
            "iteration {iter} dropped <subagent-notification>"
        );
        let reqs = parent_provider.requests();
        assert_eq!(reqs.len(), 3, "iteration {iter} must run 3 model turns");
        assert!(
            extract_user_texts(&reqs[2])
                .iter()
                .any(|t| t.contains("<subagent-notification>")),
            "iteration {iter} 3rd request must include <subagent-notification>"
        );
    }
}

/// [B2] Multi-threaded test: `SubagentManager::cancel()` flushes the child journal BEFORE
/// returning terminal status, and an immediate hot-wake does not collide on permit/lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b2_cancel_flushes_child_journal_before_returning_and_hot_wake_does_not_collide() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let gated = GatedTool::new();
    let child_provider = ScriptedProvider::new(vec![
        // Step 1: fast tool so child has durable journal events before cancel.
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "c-step1",
            "fast_echo",
            json!({"query": "persist me"}),
        )]))]),
        // Step 2: gated slow tool where parent cancels.
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "c-step2",
            "slow_tool",
            json!({"query": "wait here"}),
        )]))]),
        // Step 3 (after hot wake): completes cleanly.
        ProviderStep::Events(vec![Ok(text_event("hot wake succeeded after cancel"))]),
    ]);

    struct PersistedChildFactory {
        provider: ScriptedProvider,
        gated: GatedTool,
        child_session_id: Arc<Mutex<Option<merry_core::SessionId>>>,
    }
    impl ChildAgentFactory for PersistedChildFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
            *self.child_session_id.lock().expect("lock") = Some(input.session_id.clone());
            let mut builder = Runtime::builder(input.session_id)
                .model_provider(Arc::new(self.provider.clone()), model_name())
                .register_tool(RegisteredTool::read_only(
                    query_tool_spec("fast_echo"),
                    Arc::new(FastEchoTool),
                ))
                .register_tool(self.gated.registered("slow_tool"));
            if let Some(child_store) = input.session_store {
                builder = builder.session_store(child_store);
            }
            let rt = builder.build()?;
            Ok(Agent::new(rt, child_agent_config()))
        }
    }

    let child_session_id = Arc::new(Mutex::new(None));
    let parent_id = session_id("b2-cancel-flush-parent");
    let manager = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::default(),
        Arc::new(PersistedChildFactory {
            provider: child_provider,
            gated: gated.clone(),
            child_session_id: Arc::clone(&child_session_id),
        }),
    );
    let _parent_rt = Runtime::builder(parent_id)
        .model_provider(Arc::new(ScriptedProvider::new(Vec::new())), model_name())
        .session_store(store.clone())
        .subagent_manager(manager.clone())
        .build()
        .expect("parent runtime builds");

    let entered = gated.entered.notified();
    tokio::pin!(entered);
    entered.as_mut().enable();

    let spawned = manager
        .spawn(
            vec![SubagentTaskSpec::new("do work then stall", Some(6)).expect("spec")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn succeeds");
    let agent_id = spawned.spawned[0].agent_id.clone();

    timeout(Duration::from_secs(2), entered)
        .await
        .expect("child reached step 2 slow tool");

    let cancelled = timeout(
        Duration::from_secs(5),
        manager.cancel(std::slice::from_ref(&agent_id)),
    )
    .await
    .expect("cancel completes")
    .expect("cancel ok");
    assert_eq!(cancelled.agents[0].status, SubagentStatusLabel::Cancelled);
    assert!(cancelled.agents[0].turns_used >= 2);
    assert!(cancelled.agents[0].tool_calls >= 1);

    // Immediately upon `cancel()` returning, child journal MUST already be persisted on disk.
    let saved_child_id = child_session_id
        .lock()
        .expect("lock")
        .clone()
        .expect("child session id recorded");
    let child_store = store.subagents_store(&session_id("b2-cancel-flush-parent"));
    let loaded = LoadedSession::load(&child_store, &saved_child_id)
        .await
        .expect("child journal must already be flushed on disk when cancel() returns");
    let check_rt = Runtime::builder(saved_child_id)
        .with_loaded_session(loaded)
        .build()
        .expect("reloaded child runtime builds");
    assert!(
        !check_rt
            .session_transcript()
            .await
            .expect("transcript")
            .is_empty(),
        "flushed child journal must contain recorded transcript items"
    );

    // Immediate hot-wake must NOT collide on `ActiveStepPermit` or lock.
    let wake = manager
        .send_message_with_options(
            &agent_id,
            "continue after cancel".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("hot wake succeeds");
    assert_eq!(wake.outcome, SendSubagentMessageOutcome::Woken);

    let waited = timeout(
        Duration::from_secs(5),
        manager.wait(&[agent_id], WaitMode::All, Some(Duration::from_secs(5))),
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
        Some("hot wake succeeded after cancel")
    );
}

/// [B3] When a child's `AgentEventStream` surfaces a real producer error, `SubagentStatusView`
/// preserves that real error message instead of overwriting it with `"agent run is closed"`.
#[tokio::test(flavor = "current_thread")]
async fn b3_child_producer_failure_preserves_real_error_in_diagnostics() {
    struct FailingProducerChildFactory;
    impl ChildAgentFactory for FailingProducerChildFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
            let provider = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(
                tool_calls_event(vec![tool_call(
                    "boom-call",
                    "fatal_infra",
                    json!({"query": "crash"}),
                )]),
            )])]);
            let rt = Runtime::builder(input.session_id)
                .model_provider(Arc::new(provider), model_name())
                .register_tool(RegisteredTool::read_only(
                    query_tool_spec("fatal_infra"),
                    Arc::new(InfraFailTool {
                        message: "unique_storage_corruption_error",
                    }),
                ))
                .build()?;
            // Configure `AbortOnInfrastructure` so the child producer returns `Err(AgentError::Runtime)`.
            let config = AgentConfig::default()
                .with_tool_failure_policy(ToolFailurePolicy::AbortOnInfrastructure);
            Ok(Agent::new(rt, config))
        }
    }

    let parent_id = session_id("b3-error-preserve-parent");
    let manager = SubagentManager::new(
        parent_id,
        SubagentConfig::default(),
        Arc::new(FailingProducerChildFactory),
    );
    let spawned = manager
        .spawn(
            vec![SubagentTaskSpec::new("trigger producer error", Some(4)).expect("spec")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn succeeds");
    let agent_id = spawned.spawned[0].agent_id.clone();

    let waited = timeout(
        Duration::from_secs(2),
        manager.wait(&[agent_id], WaitMode::All, Some(Duration::from_secs(2))),
    )
    .await
    .expect("wait completes")
    .expect("wait ok");
    let status = &waited.agents[0];
    assert_eq!(status.status, SubagentStatusLabel::Failed);
    let diag = status
        .diagnostics
        .as_ref()
        .expect("failed child must carry diagnostics");
    assert_eq!(diag.code(), "subagent_stream_error");
    assert!(
        diag.message().contains("unique_storage_corruption_error"),
        "expected preserved producer error, got: {}",
        diag.message()
    );
    assert!(
        !diag.message().contains("agent run is closed"),
        "must not degrade producer error to RunClosed: {}",
        diag.message()
    );
}

/// [B5] `SubagentManager::cancel()` on a stuck child actor (parked in a native hook so
/// `control.cancel()` never receives an ack) converges within the shared 5s `CANCEL_GRACE`
/// budget instead of hanging forever.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn b5_cancel_stuck_child_converges_within_cancel_grace() {
    let entered = Arc::new(Notify::new());
    struct StuckChildFactory {
        entered: Arc<Notify>,
    }
    impl ChildAgentFactory for StuckChildFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
            let provider = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(text_event(
                "never reached",
            ))])]);
            let rt = Runtime::builder(input.session_id)
                .model_provider(Arc::new(provider), model_name())
                .hooks(Arc::new(StuckBeforeModelHook {
                    entered: Arc::clone(&self.entered),
                }))
                .build()?;
            Ok(Agent::new(rt, child_agent_config()))
        }
    }

    let parent_id = session_id("b5-stuck-cancel-parent");
    let manager = SubagentManager::new(
        parent_id,
        SubagentConfig::default(),
        Arc::new(StuckChildFactory {
            entered: Arc::clone(&entered),
        }),
    );

    let entered_wait = entered.notified();
    tokio::pin!(entered_wait);
    entered_wait.as_mut().enable();

    let spawned = manager
        .spawn(
            vec![SubagentTaskSpec::new("hang inside hook", Some(4)).expect("spec")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn succeeds");
    let agent_id = spawned.spawned[0].agent_id.clone();

    entered_wait.await;
    // Yield once so `spawn_child_loop` has mounted `active_run` and `cancel()` exercises
    // the bounded `control.cancel().await` + `wait_or_abort_cancelled_children` path.
    tokio::task::yield_now().await;

    // Under paused time, the shared 5s `CANCEL_GRACE` + 200ms abort unwind advance deterministically.
    let start = tokio::time::Instant::now();
    let cancelled = manager
        .cancel(&[agent_id])
        .await
        .expect("cancel must converge within grace window");
    let elapsed = start.elapsed();

    assert_eq!(cancelled.agents[0].status, SubagentStatusLabel::Cancelled);
    let diag = cancelled.agents[0]
        .diagnostics
        .as_ref()
        .expect("timeout cancellation diagnostic");
    assert_eq!(diag.code(), "subagent_cancelled");
    assert!(
        diag.message().contains("timed out"),
        "expected grace-timeout cancellation diagnostic, got: {}",
        diag.message()
    );
    assert!(
        elapsed >= Duration::from_secs(5) && elapsed < Duration::from_secs(6),
        "cancel must share one 5s CANCEL_GRACE deadline (got {elapsed:?})"
    );
}

/// [S3] `ExitAfterTurn` with a pending subagent completion notification + `FinalOutputContract`:
/// if model step 1 calls `merry_final_output` before the deferred original user input is handled,
/// the runtime preempts finalization with a failed tool result and delivers `deferred_user_input`
/// on step 2 before accepting final output.
#[tokio::test(flavor = "current_thread")]
async fn s3_deferred_user_input_preempts_final_output_tool_until_processed() {
    struct QuickChildFactory {
        calls: Arc<AtomicUsize>,
    }
    impl ChildAgentFactory for QuickChildFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let provider = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(text_event(
                "background child ready",
            ))])]);
            let rt = Runtime::builder(input.session_id)
                .model_provider(Arc::new(provider), model_name())
                .build()?;
            Ok(Agent::new(rt, child_agent_config()))
        }
    }

    let parent_provider = ScriptedProvider::new(vec![
        // Step 1 receives `<subagent-notification>` while original user input is deferred;
        // model prematurely calls `merry_final_output` -> must be preempted!
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "premature-final",
            FINAL_OUTPUT_TOOL_NAME,
            json!({"summary": "premature before user request"}),
        )]))]),
        // Step 2 receives the deferred original user request and now submits valid final output.
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "real-final",
            FINAL_OUTPUT_TOOL_NAME,
            json!({"summary": "handled deferred user request"}),
        )]))]),
    ]);

    let parent_id = session_id("s3-deferred-final-output");
    let manager = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::default(),
        Arc::new(QuickChildFactory {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
    );
    let parent_rt = Runtime::builder(parent_id)
        .model_provider(Arc::new(parent_provider.clone()), model_name())
        .subagent_manager(manager.clone())
        .build()
        .expect("parent runtime builds");

    let mut activity_rx = parent_rt.subscribe_subagent_activity();

    // Produce a pending unacknowledged subagent completion notification BEFORE starting parent turn.
    let spawned = manager
        .spawn(
            vec![SubagentTaskSpec::new("pre-turn child", Some(2)).expect("spec")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn succeeds");
    let child_id = spawned.spawned[0].agent_id.clone();
    // Wait on activity hub for terminal publication (published right after atomic notification enqueue).
    timeout(
        Duration::from_secs(2),
        activity_rx.wait_for(|snaps| {
            snaps
                .iter()
                .any(|s| s.subagent_id == child_id && s.phase == SubagentActivityPhase::Completed)
        }),
    )
    .await
    .expect("child must complete promptly")
    .expect("activity channel open");

    let config = AgentConfig::default().with_final_output_contract(summary_contract());
    let agent = Agent::new(parent_rt, config);
    let result = agent
        .run_turn(TurnRequest::new(
            StepInput::user_text("ORIGINAL_DEFERRED_USER_REQUEST").expect("input"),
            StepContext::new(CancellationToken::new()),
        ))
        .await
        .expect("turn succeeds");

    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert_eq!(result.model_turns_run(), 2);
    let final_output = result
        .final_output_json()
        .expect("structured final output recorded");
    assert!(
        final_output
            .json()
            .contains("handled deferred user request"),
        "final output must come from step 2 after deferred user input was processed, got: {}",
        final_output.json()
    );

    let reqs = parent_provider.requests();
    assert_eq!(reqs.len(), 2);
    assert!(
        extract_user_texts(&reqs[0])
            .iter()
            .any(|t| t.contains("<subagent-notification>")),
        "step 1 must deliver subagent notification first"
    );
    assert!(
        extract_user_texts(&reqs[1])
            .iter()
            .any(|t| t.contains("ORIGINAL_DEFERRED_USER_REQUEST")),
        "step 2 must deliver the deferred user request after preempting merry_final_output"
    );
    // Ensure the premature `merry_final_output` call was recorded as a failed tool result.
    let premature_failed = result.events().iter().any(|ev| {
        matches!(
            &ev.payload,
            merry_core::RuntimeJournalPayload::ToolCallResolved { result }
                if result.call_id().as_str() == "premature-final"
                    && result.status() == ToolCallResultStatus::Failed
        )
    });
    assert!(
        premature_failed,
        "premature merry_final_output must be rejected as failed tool result"
    );
}
