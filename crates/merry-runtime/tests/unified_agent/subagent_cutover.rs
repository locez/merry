use crate::unified_agent::support::{
    GatedTool, ProviderStep, ScriptedProvider, extract_user_texts, model_name, query_tool_spec,
    session_id, text_event, text_event_with_usage, tool_call, tool_calls_event,
    tool_calls_event_with_usage,
};
use merry_core::{
    ModelUsage, PendingToolCall, RuntimeEvent, SubagentActivityPhase, ToolInputSchema, ToolName,
    ToolSpec,
};
use merry_llm::{GenerationConfig, ModelName, ModelRetryPolicy, ReasoningEffort};
use merry_runtime::{
    Agent, AgentConfig, AgentModelSelection, AgentSettingsUpdate, ChildAgentFactory,
    ChildAgentInput, FileSessionStore, RegisteredTool, Runtime, RuntimeError,
    SendSubagentMessageOptions, SendSubagentMessageOutcome, SubagentConfig, SubagentManager,
    SubagentMessageDelivery, SubagentStatusLabel, SubagentTaskSpec, ToolExecutionContext,
    ToolExecutionOutcome, ToolExecutor, ToolExecutorFuture, WaitMode, child_agent_config,
    subagent_registered_tools,
};
use schemars::Schema;
use serde_json::json;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{sync::Notify, time::timeout};
use tokio_util::sync::CancellationToken;

struct FakeApplyPatchTool {
    path: String,
}

impl ToolExecutor for FakeApplyPatchTool {
    fn execute<'a>(
        &'a self,
        _call: PendingToolCall,
        _context: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        let path = self.path.clone();
        Box::pin(async move {
            Ok(ToolExecutionOutcome::succeeded_json(
                json!({
                    "ok": true,
                    "tool": "apply_patch",
                    "changes": [{ "path": path }],
                })
                .to_string(),
            ))
        })
    }
}

fn apply_patch_spec() -> ToolSpec {
    let schema = Schema::try_from(json!({
        "type": "object",
        "properties": {}
    }))
    .expect("schema");
    ToolSpec::new(
        ToolName::new("apply_patch").expect("valid"),
        "Apply patch",
        ToolInputSchema::new(schema).expect("valid"),
    )
    .expect("valid")
}

/// Slice 3b: `send_subagent_message(delivery = "interrupt")` atomically cancels a slow child
/// tool and redirects in place on the SAME `AgentRun` without incrementing `run_epoch` or
/// emitting spurious terminal notifications.
#[tokio::test(flavor = "current_thread")]
async fn subagent_interrupt_delivery_redirects_in_place_without_epoch_bump_or_terminal_event() {
    let gated = GatedTool::new();
    let child_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "c-slow",
            "slow_probe",
            json!({"query": "old"}),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("redirected child answer"))]),
    ]);

    struct InterruptChildFactory {
        provider: ScriptedProvider,
        gated: GatedTool,
        built_runtime: Arc<Mutex<Option<Runtime>>>,
    }
    impl ChildAgentFactory for InterruptChildFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
            let rt = Runtime::builder(input.session_id)
                .model_provider(Arc::new(self.provider.clone()), model_name())
                .register_tool(self.gated.registered("slow_probe"))
                .build()?;
            *self.built_runtime.lock().expect("lock") = Some(rt.clone());
            Ok(Agent::new(rt, child_agent_config()))
        }
    }

    let parent_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "p-send",
            "send_subagent_message",
            json!({
                "agent_id": "agent-1",
                "message": "pivot immediately to task B",
                "delivery": "interrupt",
                "wait": true
            }),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("parent saw redirected child"))]),
    ]);
    let built_runtime = Arc::new(Mutex::new(None));
    let parent_id = session_id("s3b-interrupt-parent");
    let manager = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::default(),
        Arc::new(InterruptChildFactory {
            provider: child_provider.clone(),
            gated: gated.clone(),
            built_runtime: Arc::clone(&built_runtime),
        }),
    );
    let mut parent_builder = Runtime::builder(parent_id)
        .model_provider(Arc::new(parent_provider), model_name())
        .subagent_manager(manager.clone());
    for tool in subagent_registered_tools(manager.clone()).expect("tools") {
        parent_builder = parent_builder.register_tool(tool);
    }
    let parent_rt = parent_builder.build().expect("parent builds");
    let activity_rx = parent_rt.subscribe_subagent_activity();

    let entered = gated.entered.notified();
    tokio::pin!(entered);
    entered.as_mut().enable();

    let spawned = manager
        .spawn(
            vec![SubagentTaskSpec::new("Run slow probe.", Some(6)).expect("valid")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn succeeds");
    let agent_id = spawned.spawned[0].agent_id.clone();
    assert_eq!(agent_id.as_str(), "agent-1");

    timeout(Duration::from_secs(2), entered)
        .await
        .expect("child entered slow tool");

    // Drive parent Agent through `send_subagent_message(delivery = "interrupt", wait = true)`.
    let parent_agent = Agent::new(parent_rt.clone(), AgentConfig::default());
    let mut parent_run = parent_agent
        .start_turn(merry_runtime::TurnRequest::new(
            merry_runtime::StepInput::user_text("Redirect child.").expect("valid"),
            merry_runtime::StepContext::new(CancellationToken::new()),
        ))
        .expect("parent turn starts");
    let mut terminal_events = Vec::new();
    while let Some(msg) = timeout(Duration::from_secs(2), parent_run.next_message())
        .await
        .expect("parent turn must not hang")
        .expect("healthy stream")
    {
        if let merry_runtime::AgentRunMessage::Event(ev @ RuntimeEvent::SubagentCompleted { .. }) =
            msg
        {
            terminal_events.push(ev);
        }
    }
    let parent_result = parent_run.result().await.expect("parent turn completes");
    assert_eq!(
        parent_result.final_output(),
        Some("parent saw redirected child")
    );

    let send_output = parent_rt
        .read_tool_output(&merry_core::ToolCallId::new("p-send").expect("id"))
        .await
        .expect("read")
        .expect("recorded");
    let raw_json = match send_output {
        merry_core::ToolOutput::Json { json } | merry_core::ToolOutput::Text { text: json } => json,
    };
    let parsed: merry_runtime::SendSubagentMessageToolOutput =
        serde_json::from_str(&raw_json).expect("valid tool output");
    assert_eq!(parsed.outcome, SendSubagentMessageOutcome::Accepted);
    assert_eq!(parsed.status, Some(SubagentStatusLabel::Completed));
    assert_eq!(
        parsed.wait_result.expect("wait_result").agents[0]
            .conclusion
            .as_deref(),
        Some("redirected child answer")
    );

    // Verify run_epoch stayed 1 (in-place redirect, no restart) and child has zero pending calls.
    let snaps = activity_rx.borrow().clone();
    assert_eq!(snaps.len(), 1);
    assert_eq!(snaps[0].run_epoch, 1);
    assert_eq!(snaps[0].phase, SubagentActivityPhase::Completed);

    let child_rt = built_runtime.lock().expect("lock").clone().expect("built");
    assert!(child_rt.pending_tool_calls().await.is_empty());

    // Verify NO spurious SubagentCancelled or premature SubagentCompleted event was emitted.
    assert_eq!(
        terminal_events.len(),
        1,
        "must emit exactly one terminal event on final completion: {terminal_events:?}"
    );

    let reqs = child_provider.requests();
    assert_eq!(reqs.len(), 2);
    assert!(
        extract_user_texts(&reqs[1])
            .iter()
            .any(|t| t.contains("pivot immediately to task B"))
    );
}

/// Slice 3b: Subagent `Steer` injects at next step boundary while `Queue` runs follow-up after
/// `Completed` and is NOT consumed when the child terminates `Blocked`.
#[tokio::test(flavor = "current_thread")]
async fn subagent_steer_and_queue_honor_completed_vs_blocked_boundaries() {
    // Part A: Steer + Queue on a completing child.
    let gated = GatedTool::new();
    let provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "c1",
            "work_tool",
            json!({"query": "step1"}),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("step 2 after steer"))]),
        ProviderStep::Events(vec![Ok(text_event("step 3 after queue"))]),
    ]);
    struct TwoModeFactory {
        provider: ScriptedProvider,
        gated: GatedTool,
    }
    impl ChildAgentFactory for TwoModeFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
            let rt = Runtime::builder(input.session_id)
                .model_provider(Arc::new(self.provider.clone()), model_name())
                .register_tool(self.gated.registered("work_tool"))
                .build()?;
            Ok(Agent::new(rt, child_agent_config()))
        }
    }

    let mgr = SubagentManager::new(
        session_id("s3b-steer-queue-parent"),
        SubagentConfig::default(),
        Arc::new(TwoModeFactory {
            provider: provider.clone(),
            gated: gated.clone(),
        }),
    );
    let entered = gated.entered.notified();
    tokio::pin!(entered);
    entered.as_mut().enable();
    let spawned = mgr
        .spawn(
            vec![SubagentTaskSpec::new("Run work.", Some(6)).expect("valid")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn");
    let agent_id = spawned.spawned[0].agent_id.clone();
    timeout(Duration::from_secs(2), entered)
        .await
        .expect("tool entered");

    let steer_out = mgr
        .send_message_with_options(
            &agent_id,
            "steer note".to_owned(),
            SendSubagentMessageOptions {
                delivery: SubagentMessageDelivery::Steer,
                extra_model_turns: None,
            },
        )
        .await
        .expect("steer sent");
    assert_eq!(steer_out.outcome, SendSubagentMessageOutcome::Accepted);
    let queue_out = mgr
        .send_message_with_options(
            &agent_id,
            "after-turn polish".to_owned(),
            SendSubagentMessageOptions {
                delivery: SubagentMessageDelivery::Queue,
                extra_model_turns: None,
            },
        )
        .await
        .expect("queue sent");
    assert_eq!(queue_out.outcome, SendSubagentMessageOutcome::Accepted);
    gated.release.notify_one();

    let waited = mgr
        .wait(
            std::slice::from_ref(&agent_id),
            WaitMode::All,
            Some(Duration::from_secs(2)),
        )
        .await
        .expect("wait");
    assert_eq!(waited.agents[0].status, SubagentStatusLabel::Completed);
    assert_eq!(
        waited.agents[0]
            .result
            .as_ref()
            .map(|r| r.conclusion.as_str()),
        Some("step 3 after queue")
    );
    let reqs = provider.requests();
    assert_eq!(reqs.len(), 3);
    assert!(
        extract_user_texts(&reqs[1])
            .iter()
            .any(|t| t.contains("steer note"))
    );
    assert!(
        extract_user_texts(&reqs[2])
            .iter()
            .any(|t| t.contains("after-turn polish"))
    );

    // Part B: Queue is NOT consumed when child hits Blocked(MaxModelTurnsReached).
    let step1_started = Arc::new(Notify::new());
    let step1_release = Arc::new(Notify::new());
    let blocked_provider = ScriptedProvider::new(vec![
        ProviderStep::Gated {
            started: Arc::clone(&step1_started),
            release: Arc::clone(&step1_release),
            events: vec![Ok(tool_calls_event(vec![tool_call(
                "b1",
                "work_tool",
                json!({"query": "hit-cap"}),
            )]))],
        },
        ProviderStep::Events(vec![Ok(text_event("must not run while blocked"))]),
    ]);
    let mgr_b = SubagentManager::new(
        session_id("s3b-queue-blocked-parent"),
        SubagentConfig::default(),
        Arc::new(TwoModeFactory {
            provider: blocked_provider.clone(),
            gated: GatedTool::new(),
        }),
    );
    let s1 = step1_started.notified();
    tokio::pin!(s1);
    s1.as_mut().enable();
    let spawn_b = mgr_b
        .spawn(
            vec![SubagentTaskSpec::new("Hit 1-turn budget.", Some(1)).expect("valid")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn");
    let id_b = spawn_b.spawned[0].agent_id.clone();
    timeout(Duration::from_secs(2), s1)
        .await
        .expect("step 1 started");

    mgr_b
        .send_message_with_options(
            &id_b,
            "queued for after-turn only".to_owned(),
            SendSubagentMessageOptions {
                delivery: SubagentMessageDelivery::Queue,
                extra_model_turns: None,
            },
        )
        .await
        .expect("queue accepted");
    step1_release.notify_one();

    let blocked = mgr_b
        .wait(
            std::slice::from_ref(&id_b),
            WaitMode::All,
            Some(Duration::from_secs(2)),
        )
        .await
        .expect("wait");
    assert_eq!(blocked.agents[0].status, SubagentStatusLabel::Blocked);
    assert_eq!(
        blocked_provider.requests().len(),
        1,
        "Queue message must NOT be consumed when child finishes Blocked"
    );
}

/// Slice 3b: `SubagentManager::cancel()` awaits graceful supervisor convergence, preserving exact
/// `turns_used`, `tool_calls`, `changed_paths`, folding token usage, and flushing child journal.
#[tokio::test(flavor = "current_thread")]
async fn subagent_graceful_cancel_preserves_stats_changed_paths_usage_and_persists_journal() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let step2_started = Arc::new(Notify::new());
    let step2_release = Arc::new(Notify::new());
    let child_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event_with_usage(
            vec![tool_call("c-patch", "apply_patch", json!({}))],
            Some(ModelUsage::new(120, 40)),
        ))]),
        ProviderStep::Gated {
            started: Arc::clone(&step2_started),
            release: Arc::clone(&step2_release),
            events: vec![Ok(text_event("should be cancelled"))],
        },
    ]);

    struct CancelTestFactory {
        provider: ScriptedProvider,
        store: FileSessionStore,
    }
    impl ChildAgentFactory for CancelTestFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
            let rt = Runtime::builder(input.session_id)
                .session_store(self.store.clone())
                .model_provider(Arc::new(self.provider.clone()), model_name())
                .register_tool(RegisteredTool::read_only(
                    apply_patch_spec(),
                    Arc::new(FakeApplyPatchTool {
                        path: "src/edited.rs".to_owned(),
                    }),
                ))
                .build()?;
            Ok(Agent::new(rt, child_agent_config()))
        }
    }

    let parent_id = session_id("s3b-graceful-cancel-parent");
    let mgr = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::default(),
        Arc::new(CancelTestFactory {
            provider: child_provider,
            store: store.clone(),
        }),
    );
    let _parent = Runtime::builder(parent_id)
        .session_store(store.clone())
        .subagent_manager(mgr.clone())
        .build()
        .expect("parent builds");

    let s2 = step2_started.notified();
    tokio::pin!(s2);
    s2.as_mut().enable();
    let spawned = mgr
        .spawn(
            vec![SubagentTaskSpec::new("Patch then pause.", Some(6)).expect("valid")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn");
    let agent_id = spawned.spawned[0].agent_id.clone();

    timeout(Duration::from_secs(2), s2)
        .await
        .expect("child reached step 2 after finishing apply_patch");

    let cancelled = mgr
        .cancel(std::slice::from_ref(&agent_id))
        .await
        .expect("cancel succeeds");
    assert_eq!(cancelled.agents.len(), 1);
    let view = &cancelled.agents[0];
    assert_eq!(view.status, SubagentStatusLabel::Cancelled);
    assert!(
        view.turns_used >= 1,
        "graceful cancel must preserve turns_used: {view:?}"
    );
    assert_eq!(
        view.tool_calls, 1,
        "graceful cancel must preserve tool_calls"
    );
    assert_eq!(
        view.changed_paths,
        vec!["src/edited.rs".to_owned()],
        "graceful cancel must preserve changed_paths"
    );
    assert_eq!(
        view.usage,
        Some(ModelUsage::new(120, 40)),
        "graceful cancel must fold accumulated token usage"
    );
    let child_session_id = merry_core::SessionId::new(agent_id.as_str()).expect("valid");
    assert!(
        store
            .contains_session(&child_session_id)
            .await
            .expect("store check"),
        "graceful cancel must flush child journal to disk"
    );
}

/// Slice 3b: Hot-wake reuses the live in-memory `Agent` (zero factory rebuild) and pushes updated
/// parent primary model + generation config via `Agent::apply_settings`.
#[tokio::test(flavor = "current_thread")]
async fn subagent_hot_wake_applies_settings_in_place_without_rebuilding_child() {
    let provider_v1 = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(
        text_event_with_usage("turn 1 on v1", 10, 5),
    )])]);
    let provider_v2 = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(
        text_event_with_usage("turn 2 on v2", 12, 6),
    )])]);
    let build_count = Arc::new(AtomicUsize::new(0));

    struct CountingChildFactory {
        provider_v1: ScriptedProvider,
        build_count: Arc<AtomicUsize>,
    }
    impl ChildAgentFactory for CountingChildFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
            self.build_count.fetch_add(1, Ordering::SeqCst);
            let rt = Runtime::builder(input.session_id)
                .model_provider(
                    Arc::new(self.provider_v1.clone()),
                    ModelName::new("model-v1").expect("valid"),
                )
                .register_tool(RegisteredTool::read_only(
                    query_tool_spec("probe"),
                    Arc::new(GatedTool::new()),
                ))
                .build()?;
            Ok(Agent::new(rt, child_agent_config()))
        }
    }

    let parent_id = session_id("s3b-hot-wake-parent");
    let mgr = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::default(),
        Arc::new(CountingChildFactory {
            provider_v1: provider_v1.clone(),
            build_count: Arc::clone(&build_count),
        }),
    );
    let parent_rt = Runtime::builder(parent_id)
        .model_provider(
            Arc::new(provider_v1.clone()),
            ModelName::new("model-v1").expect("valid"),
        )
        .subagent_manager(mgr.clone())
        .build()
        .expect("parent builds");
    let parent_agent = Agent::new(parent_rt, AgentConfig::default());

    let spawned = mgr
        .spawn(
            vec![SubagentTaskSpec::new("Initial pass.", Some(4)).expect("valid")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn");
    let agent_id = spawned.spawned[0].agent_id.clone();
    let first = mgr
        .wait(
            std::slice::from_ref(&agent_id),
            WaitMode::All,
            Some(Duration::from_secs(2)),
        )
        .await
        .expect("first wait");
    assert_eq!(first.agents[0].status, SubagentStatusLabel::Completed);
    assert_eq!(build_count.load(Ordering::SeqCst), 1);

    // Switch parent primary model + reasoning effort, then hot-wake the same child.
    parent_agent
        .apply_settings(
            AgentSettingsUpdate::default()
                .with_primary_model(AgentModelSelection::new(
                    Arc::new(provider_v2.clone()),
                    ModelName::new("model-v2").expect("valid"),
                    ModelRetryPolicy::disabled(),
                ))
                .with_generation_config(
                    GenerationConfig::default()
                        .with_reasoning_effort(Some(ReasoningEffort::new("high").expect("valid"))),
                ),
        )
        .await
        .expect("parent apply_settings succeeds");

    let woke = mgr
        .send_message_with_options(
            &agent_id,
            "Second pass on v2.".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("hot wake succeeds");
    assert_eq!(woke.outcome, SendSubagentMessageOutcome::Woken);

    let second = mgr
        .wait(
            std::slice::from_ref(&agent_id),
            WaitMode::All,
            Some(Duration::from_secs(2)),
        )
        .await
        .expect("second wait");
    assert_eq!(second.agents[0].status, SubagentStatusLabel::Completed);
    assert_eq!(
        second.agents[0]
            .result
            .as_ref()
            .map(|r| r.conclusion.as_str()),
        Some("turn 2 on v2")
    );
    assert_eq!(
        build_count.load(Ordering::SeqCst),
        1,
        "hot wake must reuse the live in-memory Agent without invoking ChildAgentFactory again"
    );
    let v2_reqs = provider_v2.requests();
    assert_eq!(v2_reqs.len(), 1);
    assert_eq!(v2_reqs[0].model().as_str(), "model-v2");
    assert_eq!(
        v2_reqs[0]
            .generation()
            .reasoning_effort()
            .map(ReasoningEffort::as_str),
        Some("high")
    );
    mgr.shutdown().await;
}
