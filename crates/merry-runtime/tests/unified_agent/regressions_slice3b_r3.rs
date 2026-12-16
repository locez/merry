use crate::unified_agent::support::{
    GatedTool, ProviderStep, ScriptedProvider, extract_user_texts, model_name, session_id,
    text_event, tool_call, tool_calls_event,
};
use merry_core::{PendingToolCall, ToolInputSchema, ToolName, ToolSpec};
use merry_runtime::{
    Agent, BeforeModelDecision, ChildAgentFactory, ChildAgentInput, FileSessionStore, HookRegistry,
    LoadedSession, RegisteredTool, Runtime, RuntimeError, SendSubagentMessageOptions,
    SendSubagentMessageOutcome, SubagentConfig, SubagentManager, SubagentMessageDelivery,
    SubagentStatusLabel, SubagentTaskSpec, ToolExecutionContext, ToolExecutionOutcome,
    ToolExecutor, ToolExecutorFuture, WaitMode, child_agent_config,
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

async fn assert_fast_turn_prebuffered_messages_all_delivered(label: &str) {
    let slot_tool = GatedTool::new();
    let child1_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "slot-hold",
            "slot_tool",
            json!({"query": "hold"}),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("slot holder done"))]),
    ]);
    // Pure-text fast responses (zero blocking tools): exercises R3-B1 continuation across segments.
    let child2_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(text_event("fast step 1"))]),
        ProviderStep::Events(vec![Ok(text_event("fast step 2"))]),
        ProviderStep::Events(vec![Ok(text_event("fast step 3"))]),
        ProviderStep::Events(vec![Ok(text_event("fast step 4 final"))]),
    ]);

    struct FastBufFactory {
        built: AtomicUsize,
        p1: ScriptedProvider,
        t1: GatedTool,
        p2: ScriptedProvider,
    }
    impl ChildAgentFactory for FastBufFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
            let mut builder = Runtime::builder(input.session_id);
            if self.built.fetch_add(1, Ordering::SeqCst) == 0 {
                builder = builder
                    .model_provider(Arc::new(self.p1.clone()), model_name())
                    .register_tool(self.t1.registered("slot_tool"));
            } else {
                builder = builder.model_provider(Arc::new(self.p2.clone()), model_name());
            }
            Ok(Agent::new(builder.build()?, child_agent_config()))
        }
    }

    let manager = SubagentManager::new(
        session_id(label),
        SubagentConfig::default(),
        Arc::new(FastBufFactory {
            built: AtomicUsize::new(0),
            p1: child1_provider,
            t1: slot_tool.clone(),
            p2: child2_provider.clone(),
        }),
    );

    let c1_entered = slot_tool.entered.notified();
    tokio::pin!(c1_entered);
    c1_entered.as_mut().enable();

    let spawned = manager
        .spawn(
            vec![
                SubagentTaskSpec::new("hold slot", Some(4)).expect("spec 1"),
                SubagentTaskSpec::new("fast pure text child", Some(8)).expect("spec 2"),
            ],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("spawn batch");
    let c1 = spawned.spawned[0].agent_id.clone();
    let c2 = spawned.spawned[1].agent_id.clone();

    timeout(Duration::from_secs(2), c1_entered)
        .await
        .expect("child 1 entered slot tool");

    for (delivery, msg) in [
        (SubagentMessageDelivery::Steer, "FAST_STEER_ONE"),
        (SubagentMessageDelivery::Queue, "FAST_QUEUE_ONE"),
        (SubagentMessageDelivery::Queue, "FAST_QUEUE_TWO"),
    ] {
        let out = manager
            .send_message_with_options(
                &c2,
                msg.to_owned(),
                SendSubagentMessageOptions {
                    delivery,
                    extra_model_turns: None,
                },
            )
            .await
            .expect("buffer ok");
        assert_eq!(out.outcome, SendSubagentMessageOutcome::Accepted);
    }

    slot_tool.release.notify_one();
    let waited = timeout(
        Duration::from_secs(3),
        manager.wait(
            &[c1, c2.clone()],
            WaitMode::All,
            Some(Duration::from_secs(3)),
        ),
    )
    .await
    .expect("wait completes")
    .expect("wait ok");
    let c2_view = waited
        .agents
        .iter()
        .find(|a| a.agent_id == c2)
        .expect("c2 status");
    assert_eq!(c2_view.status, SubagentStatusLabel::Completed);

    let all_user_text = child2_provider
        .requests()
        .iter()
        .flat_map(extract_user_texts)
        .collect::<Vec<_>>()
        .join("\n");
    for expected in ["FAST_STEER_ONE", "FAST_QUEUE_ONE", "FAST_QUEUE_TWO"] {
        assert!(
            all_user_text.contains(expected),
            "{label}: fast-turn child dropped pre-buffered message `{expected}`: {all_user_text}"
        );
    }
}

/// [R3-B1] Fast pure-text child never drops pre-buffered messages under `current_thread`.
#[tokio::test(flavor = "current_thread")]
async fn r3_b1_fast_turn_prebuffered_messages_never_dropped_current_thread() {
    assert_fast_turn_prebuffered_messages_all_delivered("r3-b1-ct").await;
}

/// [R3-B1] Fast pure-text child never drops pre-buffered messages under `multi_thread`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r3_b1_fast_turn_prebuffered_messages_never_dropped_multi_thread() {
    assert_fast_turn_prebuffered_messages_all_delivered("r3-b1-mt").await;
}

/// [R3-B2 & R3-S2] Cascading `cancel_active_children()` unwinds child handles cleanly so
/// grandchildren can immediately hot-wake without `AlreadyRunning`, and marks them acknowledged
/// so `wait_default` does not re-return them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r3_b2_s2_cascade_cancel_allows_immediate_hot_wake_and_acknowledges() {
    let grand_tool = GatedTool::new();
    let grand_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "gc-hold",
            "gc_tool",
            json!({"query": "wait"}),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("grandchild hot woke cleanly"))]),
    ]);
    struct GrandchildFactory {
        provider: ScriptedProvider,
        tool: GatedTool,
    }
    impl ChildAgentFactory for GrandchildFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
            let rt = Runtime::builder(input.session_id)
                .model_provider(Arc::new(self.provider.clone()), model_name())
                .register_tool(self.tool.registered("gc_tool"))
                .build()?;
            Ok(Agent::new(rt, child_agent_config()))
        }
    }

    let child_tool = GatedTool::new();
    let child_provider =
        ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(tool_calls_event(
            vec![tool_call("c-hold", "c_tool", json!({"query": "hold"}))],
        ))])]);
    let grandchild_mgr_slot: Arc<Mutex<Option<SubagentManager>>> = Arc::new(Mutex::new(None));
    struct MiddleChildFactory {
        provider: ScriptedProvider,
        tool: GatedTool,
        grand_provider: ScriptedProvider,
        grand_tool: GatedTool,
        grand_mgr_slot: Arc<Mutex<Option<SubagentManager>>>,
    }
    impl ChildAgentFactory for MiddleChildFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
            let grand_mgr = SubagentManager::new(
                input.session_id.clone(),
                SubagentConfig::default(),
                Arc::new(GrandchildFactory {
                    provider: self.grand_provider.clone(),
                    tool: self.grand_tool.clone(),
                }),
            );
            *self.grand_mgr_slot.lock().expect("lock") = Some(grand_mgr.clone());
            let rt = Runtime::builder(input.session_id)
                .model_provider(Arc::new(self.provider.clone()), model_name())
                .register_tool(self.tool.registered("c_tool"))
                .subagent_manager(grand_mgr)
                .build()?;
            Ok(Agent::new(rt, child_agent_config()))
        }
    }

    let root_mgr = SubagentManager::new(
        session_id("r3-b2-root"),
        SubagentConfig::default(),
        Arc::new(MiddleChildFactory {
            provider: child_provider,
            tool: child_tool.clone(),
            grand_provider,
            grand_tool: grand_tool.clone(),
            grand_mgr_slot: Arc::clone(&grandchild_mgr_slot),
        }),
    );

    let c_entered = child_tool.entered.notified();
    tokio::pin!(c_entered);
    c_entered.as_mut().enable();
    let child_id = root_mgr
        .spawn(
            vec![SubagentTaskSpec::new("middle child", Some(4)).expect("spec")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn child")
        .spawned[0]
        .agent_id
        .clone();
    timeout(Duration::from_secs(2), c_entered)
        .await
        .expect("middle child active");

    let grand_mgr = grandchild_mgr_slot
        .lock()
        .expect("lock")
        .clone()
        .expect("grand_mgr installed");
    let gc_entered = grand_tool.entered.notified();
    tokio::pin!(gc_entered);
    gc_entered.as_mut().enable();
    let gc_id = grand_mgr
        .spawn(
            vec![SubagentTaskSpec::new("grandchild", Some(4)).expect("spec")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn grandchild")
        .spawned[0]
        .agent_id
        .clone();
    timeout(Duration::from_secs(2), gc_entered)
        .await
        .expect("grandchild active");

    // Cancelling the middle child cascades `grand_mgr.cancel_active_children()`.
    let cancelled = timeout(Duration::from_secs(5), root_mgr.cancel(&[child_id]))
        .await
        .expect("root cancel completes")
        .expect("root cancel ok");
    assert_eq!(cancelled.agents[0].status, SubagentStatusLabel::Cancelled);

    // [R3-S2] Grandchild must be Cancelled AND acknowledged (`wait_default` returns empty).
    let default_wait = grand_mgr
        .wait_default(WaitMode::All, Some(Duration::from_secs(1)))
        .await
        .expect("wait_default ok");
    assert!(
        default_wait.agents.is_empty(),
        "cascade-cancelled grandchild must be acknowledged: {:?}",
        default_wait.agents
    );

    // [R3-B2] Grandchild's handle & permit must already be unwound: immediate hot-wake succeeds.
    let wake = grand_mgr
        .send_message_with_options(
            &gc_id,
            "resume grandchild immediately".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("grandchild hot wake");
    assert_eq!(wake.outcome, SendSubagentMessageOutcome::Woken);
    let waited = timeout(
        Duration::from_secs(3),
        grand_mgr.wait(&[gc_id], WaitMode::All, Some(Duration::from_secs(3))),
    )
    .await
    .expect("grandchild finishes")
    .expect("wait ok");
    assert_eq!(waited.agents[0].status, SubagentStatusLabel::Completed);
    assert_eq!(
        waited.agents[0]
            .result
            .as_ref()
            .map(|r| r.conclusion.as_str()),
        Some("grandchild hot woke cleanly")
    );
}

/// [R3-S1] Cold-wake failure rollback clears `pending_queued_messages` and notifies waiters so
/// concurrent `wait()` returns promptly instead of hanging.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r3_s1_cold_wake_rollback_clears_buffer_and_wakes_concurrent_wait() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let (wake_entered_tx, wake_entered_rx) = std::sync::mpsc::channel::<()>();
    let (wake_release_tx, wake_release_rx) = std::sync::mpsc::channel::<()>();
    let wake_provider = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(text_event(
        "clean second wake",
    ))])]);

    struct RollbackFactory {
        calls: AtomicUsize,
        entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        wake_provider: ScriptedProvider,
    }
    impl ChildAgentFactory for RollbackFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
            match self.calls.fetch_add(1, Ordering::SeqCst) {
                0 => {
                    if let Some(tx) = self.entered.lock().expect("lock").take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = self.release.lock().expect("lock").take() {
                        let _ = rx.recv();
                    }
                    Err(RuntimeError::ChildRuntimeBuild {
                        message: "synthetic cold-wake build error".to_owned(),
                    })
                }
                _ => {
                    let rt = Runtime::builder(input.session_id)
                        .model_provider(Arc::new(self.wake_provider.clone()), model_name())
                        .build()?;
                    Ok(Agent::new(rt, child_agent_config()))
                }
            }
        }
    }

    let parent_id = session_id("r3-s1-rollback-parent");
    let manager = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::default(),
        Arc::new(RollbackFactory {
            calls: AtomicUsize::new(0),
            entered: Mutex::new(Some(wake_entered_tx)),
            release: Mutex::new(Some(wake_release_rx)),
            wake_provider: wake_provider.clone(),
        }),
    );
    let _parent_rt = Runtime::builder(parent_id)
        .model_provider(Arc::new(ScriptedProvider::new(Vec::new())), model_name())
        .session_store(store)
        .subagent_manager(manager.clone())
        .build()
        .expect("parent builds");

    // Pre-cancelled spawn creates a terminal persisted-eligible agent with `agent: None` (cold-wake path).
    let pre_cancel = CancellationToken::new();
    pre_cancel.cancel();
    let agent_id = manager
        .spawn(
            vec![SubagentTaskSpec::new("pre-cancelled for cold wake", Some(4)).expect("spec")],
            None,
            pre_cancel,
        )
        .await
        .expect("spawn")
        .spawned[0]
        .agent_id
        .clone();

    // Start cold-wake #1 in a task; it blocks inside `build_child` while agent is `Running`/`PendingStart`.
    let wake_mgr = manager.clone();
    let wake_id = agent_id.clone();
    let wake_task = tokio::spawn(async move {
        wake_mgr
            .send_message_with_options(
                &wake_id,
                "failing cold wake".to_owned(),
                SendSubagentMessageOptions::default(),
            )
            .await
    });
    tokio::task::spawn_blocking(move || {
        wake_entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("cold wake entered factory");
    })
    .await
    .expect("join");

    // Buffer a follow-up message while cold-wake #1 is in `PendingStart`, and start a concurrent `wait()`.
    let buffered = manager
        .send_message_with_options(
            &agent_id,
            "STALE_BUFFERED_ON_FAILED_WAKE".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("buffer accepted");
    assert_eq!(buffered.outcome, SendSubagentMessageOutcome::Accepted);

    let wait_mgr = manager.clone();
    let wait_id = agent_id.clone();
    let wait_task = tokio::spawn(async move {
        wait_mgr
            .wait(&[wait_id], WaitMode::All, Some(Duration::from_secs(5)))
            .await
    });
    tokio::task::yield_now().await;

    // Unblock cold-wake #1 to fail -> rollback must wake `wait_task` immediately AND clear stale buffer!
    let _ = wake_release_tx.send(());
    assert!(wake_task.await.expect("wake joins").is_err());
    let wait_out = timeout(Duration::from_secs(2), wait_task)
        .await
        .expect("concurrent wait() must wake immediately on cold-wake rollback, not hang 5s")
        .expect("wait joins")
        .expect("wait ok");
    assert_eq!(wait_out.agents[0].status, SubagentStatusLabel::Cancelled);

    // Cold-wake #2 succeeds and must NOT replay `STALE_BUFFERED_ON_FAILED_WAKE`.
    let wake2 = manager
        .send_message_with_options(
            &agent_id,
            "CLEAN_SECOND_WAKE_PROMPT".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("second wake ok");
    assert_eq!(wake2.outcome, SendSubagentMessageOutcome::Woken);
    let final_wait = timeout(
        Duration::from_secs(2),
        manager.wait(&[agent_id], WaitMode::All, Some(Duration::from_secs(2))),
    )
    .await
    .expect("second wake completes")
    .expect("wait ok");
    assert_eq!(final_wait.agents[0].status, SubagentStatusLabel::Completed);
    let all_text = wake_provider
        .requests()
        .iter()
        .flat_map(extract_user_texts)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(all_text.contains("CLEAN_SECOND_WAKE_PROMPT"));
    assert!(
        !all_text.contains("STALE_BUFFERED_ON_FAILED_WAKE"),
        "rolled-back buffered message must not leak into subsequent wake: {all_text}"
    );
}

struct FakePatchTool {
    path: &'static str,
}

impl ToolExecutor for FakePatchTool {
    fn execute<'a>(
        &'a self,
        _call: PendingToolCall,
        _context: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        let path = self.path;
        Box::pin(async move {
            Ok(ToolExecutionOutcome::succeeded_json(
                json!({
                    "ok": true,
                    "tool": "apply_patch",
                    "changes": [{ "path": path }]
                })
                .to_string(),
            ))
        })
    }
}

fn apply_patch_tool_spec() -> ToolSpec {
    let schema = Schema::try_from(json!({ "type": "object", "properties": {} })).expect("schema");
    ToolSpec::new(
        ToolName::new("apply_patch").expect("valid"),
        "Apply patch",
        ToolInputSchema::new(schema).expect("valid"),
    )
    .expect("valid")
}

/// [R4-P0] Cascading `cancel_active_children()` must NOT overwrite the authoritative persisted
/// `PersistedSubagentRecord` (with real `turns_used`, `tool_calls`, `changed_paths`) written
/// when a child settles gracefully during Phase 2.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r4_cascade_cancel_preserves_persisted_turns_tools_and_changed_paths() {
    let temp = tempfile::tempdir().expect("tempdir");
    let middle_store = FileSessionStore::new(temp.path());
    let middle_session_id_slot: Arc<Mutex<Option<merry_core::SessionId>>> =
        Arc::new(Mutex::new(None));

    let grand_tool = GatedTool::new();
    let grand_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "gc-patch",
            "apply_patch",
            json!({}),
        )]))]),
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "gc-hold",
            "gc_tool",
            json!({"query": "wait"}),
        )]))]),
    ]);
    struct GrandchildFactory {
        provider: ScriptedProvider,
        tool: GatedTool,
    }
    impl ChildAgentFactory for GrandchildFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
            let rt = Runtime::builder(input.session_id)
                .model_provider(Arc::new(self.provider.clone()), model_name())
                .register_tool(RegisteredTool::read_only(
                    apply_patch_tool_spec(),
                    Arc::new(FakePatchTool { path: "src/lib.rs" }),
                ))
                .register_tool(self.tool.registered("gc_tool"))
                .build()?;
            Ok(Agent::new(rt, child_agent_config()))
        }
    }

    let child_tool = GatedTool::new();
    let child_provider =
        ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(tool_calls_event(
            vec![tool_call("c-hold", "c_tool", json!({"query": "hold"}))],
        ))])]);
    let grandchild_mgr_slot: Arc<Mutex<Option<SubagentManager>>> = Arc::new(Mutex::new(None));
    struct MiddleFactory {
        store: FileSessionStore,
        session_id_slot: Arc<Mutex<Option<merry_core::SessionId>>>,
        provider: ScriptedProvider,
        tool: GatedTool,
        grand_provider: ScriptedProvider,
        grand_tool: GatedTool,
        grand_mgr_slot: Arc<Mutex<Option<SubagentManager>>>,
    }
    impl ChildAgentFactory for MiddleFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
            *self.session_id_slot.lock().expect("lock") = Some(input.session_id.clone());
            let grand_mgr = SubagentManager::new(
                input.session_id.clone(),
                SubagentConfig::default(),
                Arc::new(GrandchildFactory {
                    provider: self.grand_provider.clone(),
                    tool: self.grand_tool.clone(),
                }),
            );
            *self.grand_mgr_slot.lock().expect("lock") = Some(grand_mgr.clone());
            let rt = Runtime::builder(input.session_id)
                .model_provider(Arc::new(self.provider.clone()), model_name())
                .session_store(self.store.clone())
                .register_tool(self.tool.registered("c_tool"))
                .subagent_manager(grand_mgr)
                .build()?;
            Ok(Agent::new(rt, child_agent_config()))
        }
    }

    let root_mgr = SubagentManager::new(
        session_id("r4-p0-root"),
        SubagentConfig::default(),
        Arc::new(MiddleFactory {
            store: middle_store.clone(),
            session_id_slot: Arc::clone(&middle_session_id_slot),
            provider: child_provider,
            tool: child_tool.clone(),
            grand_provider,
            grand_tool: grand_tool.clone(),
            grand_mgr_slot: Arc::clone(&grandchild_mgr_slot),
        }),
    );

    let c_entered = child_tool.entered.notified();
    tokio::pin!(c_entered);
    c_entered.as_mut().enable();
    let child_id = root_mgr
        .spawn(
            vec![SubagentTaskSpec::new("middle child", Some(4)).expect("spec")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn")
        .spawned[0]
        .agent_id
        .clone();
    timeout(Duration::from_secs(2), c_entered)
        .await
        .expect("middle active");

    let grand_mgr = grandchild_mgr_slot
        .lock()
        .expect("lock")
        .clone()
        .expect("grand_mgr");
    let gc_entered = grand_tool.entered.notified();
    tokio::pin!(gc_entered);
    gc_entered.as_mut().enable();
    let gc_id = grand_mgr
        .spawn(
            vec![SubagentTaskSpec::new("patch then hold", Some(6)).expect("spec")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn gc")
        .spawned[0]
        .agent_id
        .clone();
    timeout(Duration::from_secs(2), gc_entered)
        .await
        .expect("grandchild finished apply_patch and entered gc_tool");

    // Cancel middle child -> cascades `grand_mgr.cancel_active_children()`.
    let cancelled = timeout(Duration::from_secs(5), root_mgr.cancel(&[child_id]))
        .await
        .expect("cancel completes")
        .expect("cancel ok");
    assert_eq!(cancelled.agents[0].status, SubagentStatusLabel::Cancelled);

    // Reload middle session from disk into a fresh runtime + manager and verify the persisted
    // grandchild record kept its real turns_used, tool_calls, and changed_paths (not zeroed).
    let middle_sid = middle_session_id_slot
        .lock()
        .expect("lock")
        .clone()
        .expect("middle session id");
    let loaded = LoadedSession::load(&middle_store, &middle_sid)
        .await
        .expect("middle session persisted on disk");
    let restored_mgr = SubagentManager::new(
        middle_sid.clone(),
        SubagentConfig::default(),
        Arc::new(GrandchildFactory {
            provider: ScriptedProvider::new(Vec::new()),
            tool: GatedTool::new(),
        }),
    );
    let _restored_rt = Runtime::builder(middle_sid)
        .with_loaded_session(loaded)
        .subagent_manager(restored_mgr.clone())
        .build()
        .expect("restored runtime builds");
    let persisted_gc = restored_mgr
        .snapshot()
        .await
        .into_iter()
        .find(|a| a.agent_id == gc_id)
        .expect("grandchild restored from disk");
    assert_eq!(persisted_gc.status, SubagentStatusLabel::Cancelled);
    assert!(
        persisted_gc.turns_used >= 2,
        "persisted turns_used must not be overwritten to 0: {persisted_gc:?}"
    );
    assert!(
        persisted_gc.tool_calls >= 1,
        "persisted tool_calls must not be overwritten to 0: {persisted_gc:?}"
    );
    assert_eq!(
        persisted_gc.changed_paths,
        vec!["src/lib.rs".to_owned()],
        "persisted changed_paths must be preserved: {persisted_gc:?}"
    );
}

/// [R4-P1] Verifies both:
/// (A) Under `max_threads = 1`, cold-wake rollback releases the concurrency slot and immediately
/// starts a waiting `Queued` sibling;
/// (B) During multi-segment buffered continuation, a concurrent `send_message_with_options` wakes
/// immediately on `segment_id` advance instead of timing out 8s into `SessionClosing`.
#[tokio::test]
async fn r4_cold_wake_rollback_starts_queued_sibling_and_segment2_wakes_immediately() {
    // Part A: Cold-wake rollback under `max_threads = 1` unblocks queued sibling immediately.
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let (wake_entered_tx, wake_entered_rx) = std::sync::mpsc::channel::<()>();
    let (wake_release_tx, wake_release_rx) = std::sync::mpsc::channel::<()>();

    struct SlotReleaseFactory {
        calls: AtomicUsize,
        entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }
    impl ChildAgentFactory for SlotReleaseFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                if let Some(tx) = self.entered.lock().expect("lock").take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.release.lock().expect("lock").take() {
                    let _ = rx.recv();
                }
                return Err(RuntimeError::ChildRuntimeBuild {
                    message: "failed cold wake".to_owned(),
                });
            }
            let provider = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(text_event(
                "queued sibling ran after rollback",
            ))])]);
            let rt = Runtime::builder(input.session_id)
                .model_provider(Arc::new(provider), model_name())
                .build()?;
            Ok(Agent::new(rt, child_agent_config()))
        }
    }

    let parent_id = session_id("r4-slot-parent");
    let config = SubagentConfig::new(1, 1).expect("max_threads = 1");
    let mgr_a = SubagentManager::new(
        parent_id.clone(),
        config,
        Arc::new(SlotReleaseFactory {
            calls: AtomicUsize::new(0),
            entered: Mutex::new(Some(wake_entered_tx)),
            release: Mutex::new(Some(wake_release_rx)),
        }),
    );
    let _parent_rt = Runtime::builder(parent_id)
        .model_provider(Arc::new(ScriptedProvider::new(Vec::new())), model_name())
        .session_store(store)
        .subagent_manager(mgr_a.clone())
        .build()
        .expect("parent builds");

    let pre_cancel = CancellationToken::new();
    pre_cancel.cancel();
    let agent1 = mgr_a
        .spawn(
            vec![SubagentTaskSpec::new("pre-cancelled agent1", Some(4)).expect("spec")],
            None,
            pre_cancel,
        )
        .await
        .expect("spawn 1")
        .spawned[0]
        .agent_id
        .clone();

    let wake_mgr = mgr_a.clone();
    let wake_id = agent1.clone();
    let wake_task = tokio::spawn(async move {
        wake_mgr
            .send_message_with_options(
                &wake_id,
                "cold wake fail".to_owned(),
                SendSubagentMessageOptions::default(),
            )
            .await
    });
    tokio::task::spawn_blocking(move || {
        wake_entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("cold wake entered factory");
    })
    .await
    .expect("join");

    // Spawn sibling while agent1 holds the sole `max_threads = 1` slot -> stays Queued.
    let agent2 = mgr_a
        .spawn(
            vec![SubagentTaskSpec::new("queued sibling", Some(4)).expect("spec")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn 2")
        .spawned[0]
        .agent_id
        .clone();
    assert_eq!(
        mgr_a
            .snapshot()
            .await
            .into_iter()
            .find(|a| a.agent_id == agent2)
            .expect("agent2")
            .status,
        SubagentStatusLabel::Queued
    );

    // Fail cold wake -> rollback must release the slot and start agent2 immediately.
    let _ = wake_release_tx.send(());
    assert!(wake_task.await.expect("wake joins").is_err());
    let sibling_out = timeout(
        Duration::from_secs(2),
        mgr_a.wait(&[agent2], WaitMode::All, Some(Duration::from_secs(2))),
    )
    .await
    .expect("queued sibling must start immediately after cold-wake rollback")
    .expect("wait ok");
    assert_eq!(sibling_out.agents[0].status, SubagentStatusLabel::Completed);
    assert_eq!(
        sibling_out.agents[0]
            .result
            .as_ref()
            .map(|r| r.conclusion.as_str()),
        Some("queued sibling ran after rollback")
    );

    // Part B: Multi-segment `segment_id` wakeup delivers concurrent message to segment 2 promptly.
    // Hook stops segment 1 immediately before model execution so buffered `SEG2_PROMPT` stays
    // undelivered across `RunClosed` and genuinely launches `segment_id == 2`.
    let slot_tool = GatedTool::new();
    let seg1_stopped = Arc::new(Notify::new());
    let seg2_started = Arc::new(Notify::new());
    let seg2_release = Arc::new(Notify::new());
    let c2_provider = ScriptedProvider::new(vec![
        ProviderStep::Gated {
            started: Arc::clone(&seg2_started),
            release: Arc::clone(&seg2_release),
            events: vec![Ok(text_event("SEG2_DONE"))],
        },
        ProviderStep::Events(vec![Ok(text_event("SEG2_SAW_CONCURRENT"))]),
        ProviderStep::Events(vec![Ok(text_event("SEG2_EXTRA"))]),
    ]);
    struct SegFactory {
        built: AtomicUsize,
        slot_tool: GatedTool,
        seg1_stopped: Arc<Notify>,
        c2_provider: ScriptedProvider,
    }
    impl ChildAgentFactory for SegFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
            let mut builder = Runtime::builder(input.session_id);
            if self.built.fetch_add(1, Ordering::SeqCst) == 0 {
                let p1 = ScriptedProvider::new(vec![
                    ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
                        "s-hold",
                        "slot_tool",
                        json!({"query": "hold"}),
                    )]))]),
                    ProviderStep::Events(vec![Ok(text_event("slot done"))]),
                ]);
                builder = builder
                    .model_provider(Arc::new(p1), model_name())
                    .register_tool(self.slot_tool.registered("slot_tool"));
            } else {
                let calls = Arc::new(AtomicUsize::new(0));
                let seg1_stopped = Arc::clone(&self.seg1_stopped);
                let hooks = HookRegistry::new().before_model_step(move |_ctx| {
                    let call = calls.fetch_add(1, Ordering::SeqCst);
                    let seg1_stopped = Arc::clone(&seg1_stopped);
                    async move {
                        if call == 0 {
                            seg1_stopped.notify_one();
                            BeforeModelDecision::stop_turn("end segment 1", None)
                        } else {
                            BeforeModelDecision::continue_normally()
                        }
                    }
                });
                builder = builder
                    .model_provider(Arc::new(self.c2_provider.clone()), model_name())
                    .hooks(Arc::new(hooks));
            }
            Ok(Agent::new(builder.build()?, child_agent_config()))
        }
    }

    let mgr_b = SubagentManager::new(
        session_id("r4-seg2-parent"),
        SubagentConfig::default(),
        Arc::new(SegFactory {
            built: AtomicUsize::new(0),
            slot_tool: slot_tool.clone(),
            seg1_stopped: Arc::clone(&seg1_stopped),
            c2_provider: c2_provider.clone(),
        }),
    );
    let c1_entered = slot_tool.entered.notified();
    tokio::pin!(c1_entered);
    c1_entered.as_mut().enable();
    let spawned = mgr_b
        .spawn(
            vec![
                SubagentTaskSpec::new("hold slot", Some(4)).expect("spec 1"),
                SubagentTaskSpec::new("multi-segment child", Some(8)).expect("spec 2"),
            ],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("spawn");
    let c1 = spawned.spawned[0].agent_id.clone();
    let c2 = spawned.spawned[1].agent_id.clone();
    timeout(Duration::from_secs(2), c1_entered)
        .await
        .expect("c1 active");

    // Pre-buffer two Queue messages so at least one remains undelivered when segment 1 stops
    // via hook, deterministically launching `segment_id == 2`.
    let queue_opts = || SendSubagentMessageOptions {
        delivery: SubagentMessageDelivery::Queue,
        extra_model_turns: None,
    };
    for msg in ["SEG2_PROMPT_1", "SEG2_PROMPT_2"] {
        mgr_b
            .send_message_with_options(&c2, msg.to_owned(), queue_opts())
            .await
            .expect("buffer seg2 prompt");
    }

    let s1_stop_wait = seg1_stopped.notified();
    let s2_wait = seg2_started.notified();
    tokio::pin!(s1_stop_wait);
    tokio::pin!(s2_wait);
    s1_stop_wait.as_mut().enable();
    s2_wait.as_mut().enable();
    slot_tool.release.notify_one();
    timeout(Duration::from_secs(2), s1_stop_wait)
        .await
        .expect("c2 ended segment 1");

    // Concurrently deliver during segment 1 -> segment 2 handoff; must wake promptly (< 2s, NOT 8s!).
    let send_out = timeout(
        Duration::from_secs(2),
        mgr_b.send_message_with_options(&c2, "CONCURRENT_FOR_SEG2".to_owned(), queue_opts()),
    )
    .await
    .expect("send during segment switch must not stall 8s")
    .expect("send ok");
    assert_eq!(send_out.outcome, SendSubagentMessageOutcome::Accepted);

    timeout(Duration::from_secs(2), s2_wait)
        .await
        .expect("c2 genuinely entered segment 2");
    seg2_release.notify_one();

    let waited = timeout(
        Duration::from_secs(3),
        mgr_b.wait(&[c1, c2], WaitMode::All, Some(Duration::from_secs(3))),
    )
    .await
    .expect("all complete")
    .expect("wait ok");
    assert!(
        waited
            .agents
            .iter()
            .all(|a| a.status == SubagentStatusLabel::Completed)
    );
    let requests = c2_provider.requests();
    assert!(
        requests.len() >= 2,
        "expected segment 2 prompt + concurrent follow-up: {}",
        requests.len()
    );
    let seg2_req_text = extract_user_texts(&requests[0]).join("\n");
    let all_req_text = requests
        .iter()
        .flat_map(extract_user_texts)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        seg2_req_text.contains("SEG2_PROMPT_"),
        "segment 2 must run buffered SEG2_PROMPT first: {seg2_req_text}"
    );
    assert!(
        all_req_text.contains("CONCURRENT_FOR_SEG2"),
        "concurrent message must reach segment 2: {all_req_text}"
    );
}
