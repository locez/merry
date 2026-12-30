use super::*;
use crate::{
    FileSessionStore, SendSubagentMessageOutcome, SendSubagentMessageToolOutput,
    WaitSubagentsToolOutput,
    subagent::{
        CANCEL_SUBAGENTS_TOOL_NAME, SEND_SUBAGENT_MESSAGE_TOOL_NAME, WAIT_SUBAGENTS_TOOL_NAME,
        subagent_registered_tools,
    },
};
use merry_core::{ToolCallArguments, ToolCallId};
use serde_json::{Value, json};

fn tool_call(name: &str, args: Value) -> PendingToolCall {
    PendingToolCall::new(
        ToolCallId::new("tree-call-1").expect("call id"),
        ToolName::new(name).expect("tool name"),
        ToolCallArguments::try_from(args).expect("args"),
    )
}

fn outcome_json_value(outcome: &ToolExecutionOutcome) -> Value {
    let merry_core::ToolOutput::Json { json } = outcome.content() else {
        panic!("expected JSON tool output");
    };
    serde_json::from_str(json).expect("valid JSON")
}

/// Shared factory creating a multi-level fractal tree (depth 0 -> depth 1 -> depth 2 -> depth 3)
/// where each depth receives its own scripted `ModelProvider` and inherits the parent's
/// `TreeSlotPool`, `TreeSettleSender`, and nested `FileSessionStore`.
struct FractalTreeFactory {
    providers_by_depth: Arc<StdMutex<VecDeque<Arc<dyn ModelProvider>>>>,
    build_count: Arc<AtomicUsize>,
    max_depth: u8,
}

impl FractalTreeFactory {
    fn new(max_depth: u8, providers: Vec<Arc<dyn ModelProvider>>) -> (Arc<Self>, Arc<AtomicUsize>) {
        let count = Arc::new(AtomicUsize::new(0));
        let factory = Arc::new(Self {
            providers_by_depth: Arc::new(StdMutex::new(providers.into())),
            build_count: Arc::clone(&count),
            max_depth,
        });
        (factory, count)
    }
}

impl ChildAgentFactory for FractalTreeFactory {
    fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
        self.build_count.fetch_add(1, Ordering::SeqCst);
        let provider = self
            .providers_by_depth
            .lock()
            .expect("providers lock")
            .pop_front()
            .unwrap_or_else(|| Arc::new(FakeModelProvider::new(vec![Ok(text_event("fallback"))])));
        let mut builder = Runtime::builder(input.session_id.clone())
            .task_anchor(input.task_anchor)
            .model_provider(provider, ModelName::new("fractal-model").expect("model"));
        if let Some(store) = input.session_store {
            builder = builder.session_store(store);
        }
        if let Some(loaded) = input
            .loaded_session
            .as_ref()
            .and_then(crate::ResumableChildSession::take)
        {
            builder = builder.with_loaded_session(loaded);
        }
        if input.depth < self.max_depth {
            let sub_cfg = SubagentConfig::new(4, self.max_depth).expect("subagent config");
            let child_mgr = if let Some(env) = input.live_env.as_ref() {
                SubagentManager::runtime_controlled_in_tree(
                    input.session_id,
                    sub_cfg,
                    Arc::new(Self {
                        providers_by_depth: Arc::clone(&self.providers_by_depth),
                        build_count: Arc::clone(&self.build_count),
                        max_depth: self.max_depth,
                    }),
                    true,
                    input.depth,
                    Arc::clone(&env.tree_slot_pool),
                    Arc::clone(&env.tree_settle_tx),
                )
            } else {
                SubagentManager::runtime_controlled_at_depth(
                    input.session_id,
                    sub_cfg,
                    Arc::new(Self {
                        providers_by_depth: Arc::clone(&self.providers_by_depth),
                        build_count: Arc::clone(&self.build_count),
                        max_depth: self.max_depth,
                    }),
                    true,
                    input.depth,
                )
            }
            .with_owner_agent_id(input.agent_id);
            let tools = subagent_registered_tools(child_mgr.clone()).expect("subagent tools");
            builder = builder.subagent_manager(child_mgr);
            for tool in tools {
                builder = builder.register_tool(tool);
            }
        }
        builder.build().map(wrap_child_agent)
    }
}

fn build_root_with_store(
    session_name: &str,
    store: Option<FileSessionStore>,
    max_depth: u8,
    factory: Arc<dyn ChildAgentFactory>,
) -> (Runtime, SubagentManager) {
    let session_id = SessionId::new(session_name).expect("session id");
    let config = SubagentConfig::new(4, max_depth).expect("config");
    let manager = SubagentManager::runtime_controlled(session_id.clone(), config, factory, true);
    let mut builder = Runtime::builder(session_id)
        .model_provider(
            Arc::new(FakeModelProvider::new(vec![])),
            ModelName::new("root-model").expect("model"),
        )
        .subagent_manager(manager.clone());
    if let Some(store) = store {
        builder = builder.session_store(store);
    }
    let runtime = builder.build().expect("root runtime builds");
    (runtime, manager)
}

#[tokio::test(flavor = "current_thread")]
async fn cold_lazy_walk_snapshots_and_inspects_nested_tree_without_waking_and_blocks_chained_wake()
{
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let root_id = SessionId::new("cold-tree-root").expect("root id");

    // depth 1 (`agent-1`) spawns `agent-1.1` (wait=all), which spawns `agent-1.1.1` (wait=all).
    let d1_provider: Arc<dyn ModelProvider> = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(tool_call_event(
            "spawn-d2",
            "spawn_subagents",
            json!({
                "tasks": [{ "task": "Run depth-2 lead work." }],
                "wait": "all"
            }),
        ))],
        vec![Ok(text_event("Depth-1 lead completed."))],
    ]));
    let d2_provider: Arc<dyn ModelProvider> = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(tool_call_event(
            "spawn-d3",
            "spawn_subagents",
            json!({
                "tasks": [{ "task": "Run depth-3 leaf verification." }],
                "wait": "all"
            }),
        ))],
        vec![Ok(text_event("Depth-2 mid completed."))],
    ]));
    let d3_provider: Arc<dyn ModelProvider> = Arc::new(FakeModelProvider::new(vec![Ok(
        text_event("Depth-3 leaf verified."),
    )]));

    let (live_factory, _) = FractalTreeFactory::new(3, vec![d1_provider, d2_provider, d3_provider]);
    let (live_root, live_mgr) =
        build_root_with_store("cold-tree-root", Some(store.clone()), 3, live_factory);

    let (agent_1_id, status_1) = spawn_and_wait_one(
        &live_mgr,
        SubagentTaskSpec::new("Coordinate depth-1 domain.", Some(6)).expect("task"),
    )
    .await;
    assert_eq!(agent_1_id.as_str(), "agent-1");
    assert_eq!(status_1.status, SubagentStatusLabel::Completed);

    // Hot snapshot_tree sees all 3 levels nested cleanly.
    let hot_tree = live_root
        .subagent_tree_snapshot()
        .await
        .expect("tree snapshot");
    assert_eq!(hot_tree.len(), 1);
    assert_eq!(hot_tree[0].agent_id.as_str(), "agent-1");
    assert_eq!(hot_tree[0].children.len(), 1);
    assert_eq!(hot_tree[0].children[0].agent_id.as_str(), "agent-1.1");
    assert_eq!(hot_tree[0].children[0].children.len(), 1);
    assert_eq!(
        hot_tree[0].children[0].children[0].agent_id.as_str(),
        "agent-1.1.1"
    );
    assert_eq!(
        hot_tree[0].children[0].children[0]
            .result
            .as_ref()
            .map(|r| r.conclusion.as_str()),
        Some("Depth-3 leaf verified.")
    );

    live_root
        .save_session_to(store.clone())
        .await
        .expect("save root");
    live_root.close().await.expect("close live root");

    // Resume root fresh from disk: `agent-1` hydrates cold (`agent: None`).
    let (cold_factory, cold_builds) = FractalTreeFactory::new(3, vec![]);
    let loaded = crate::LoadedSession::load(&store, &root_id)
        .await
        .expect("load root");
    let resumed_mgr = SubagentManager::runtime_controlled(
        root_id.clone(),
        SubagentConfig::new(4, 3).expect("cfg"),
        cold_factory,
        true,
    );
    let resumed_root = Runtime::builder(root_id)
        .session_store(store)
        .with_loaded_session(loaded)
        .subagent_manager(resumed_mgr.clone())
        .build()
        .expect("resumed root builds");

    // 1. Cold `snapshot_tree()` lazily traverses all 3 levels WITHOUT waking any Agent.
    let cold_tree = resumed_root
        .subagent_tree_snapshot()
        .await
        .expect("cold tree");
    assert_eq!(cold_builds.load(Ordering::SeqCst), 0);
    assert_eq!(cold_tree.len(), 1);
    assert_eq!(cold_tree[0].agent_id.as_str(), "agent-1");
    assert_eq!(cold_tree[0].children.len(), 1);
    assert_eq!(cold_tree[0].children[0].agent_id.as_str(), "agent-1.1");
    assert_eq!(cold_tree[0].children[0].children.len(), 1);
    assert_eq!(
        cold_tree[0].children[0].children[0].agent_id.as_str(),
        "agent-1.1.1"
    );
    assert_eq!(
        cold_tree[0].children[0].children[0]
            .result
            .as_ref()
            .map(|r| r.conclusion.as_str()),
        Some("Depth-3 leaf verified.")
    );

    // 2. Cold `inspect_descendant()` reads grandchild and great-grandchild transcripts without waking.
    let d2_id = SubagentId::new("agent-1.1").expect("id");
    let d3_id = SubagentId::new("agent-1.1.1").expect("id");
    let d2_inspect = resumed_root
        .inspect_subagent_descendant(&d2_id)
        .await
        .expect("cold inspect agent-1.1");
    assert_eq!(d2_inspect.status.agent_id, d2_id);
    assert_eq!(d2_inspect.task, "Run depth-2 lead work.");
    assert!(!d2_inspect.transcript.is_empty());
    assert_eq!(d2_inspect.status.children.len(), 1);
    assert_eq!(d2_inspect.status.children[0].agent_id, d3_id);

    let d3_inspect = resumed_root
        .inspect_subagent_descendant(&d3_id)
        .await
        .expect("cold inspect agent-1.1.1");
    assert_eq!(d3_inspect.status.agent_id, d3_id);
    assert_eq!(d3_inspect.task, "Run depth-3 leaf verification.");
    assert!(!d3_inspect.transcript.is_empty());
    let (s, _) = resumed_root
        .subagent_trajectory_subscription(&d2_id)
        .await
        .expect("snap");
    assert!(s.session_id().as_str() == "agent-1.1" && s.is_closed() && !s.records().is_empty());
    let cid = merry_core::ToolCallId::new("spawn-d3").expect("id");
    let out = resumed_root
        .read_subagent_tool_output_preview(&d2_id, &cid, 4096)
        .await
        .expect("ok")
        .flatten()
        .expect("out");
    assert!(out.content().contains("agent-1.1.1"));
    assert_eq!(cold_builds.load(Ordering::SeqCst), 0);

    // 3. `send_descendant_message` refuses chained cold wake with actionable ancestor hint.
    let err = resumed_root
        .send_subagent_descendant_message(&d2_id, "Follow up".to_owned())
        .await
        .expect_err("dormant ancestor must fail without chained cold wake");
    assert!(
        matches!(
            &err,
            RuntimeError::SubagentAncestorDormant { agent_id, ancestor_id }
                if agent_id == &d2_id && ancestor_id.as_str() == "agent-1"
        ),
        "unexpected error: {err:?}"
    );
    assert!(err.to_string().contains("wake agent-1 first"), "{err}");
    assert_eq!(cold_builds.load(Ordering::SeqCst), 0);

    // 4. `cancel_descendant` on already-terminal cold node is a read-only no-op.
    let cancelled = resumed_root
        .cancel_subagent_descendant(&d3_id)
        .await
        .expect("cold cancel no-op");
    assert!(cancelled.terminal && !cancelled.timed_out);
    assert_eq!(cancelled.agents.len(), 1);
    assert_eq!(cancelled.agents[0].agent_id, d3_id);
    assert_eq!(cancelled.agents[0].status, SubagentStatusLabel::Completed);
    assert_eq!(cold_builds.load(Ordering::SeqCst), 0);

    resumed_root.close().await.expect("close resumed root");
}

#[tokio::test(flavor = "current_thread")]
async fn hot_descendant_control_wait_include_settled_and_direct_child_write_boundary() {
    let d2_entered = Arc::new(Notify::new());
    let d2_release = Arc::new(Notify::new());
    let d2_wake_entered = Arc::new(Notify::new());
    let d2_wake_release = Arc::new(Notify::new());
    let d2_provider = Arc::new(GatedStepProvider::new(vec![
        GatedStep::Gated {
            entered: Some(Arc::clone(&d2_entered)),
            release: Arc::clone(&d2_release),
            events: vec![Ok(text_event("Grandchild completed after steer."))],
        },
        GatedStep::Events(vec![Ok(text_event("Grandchild handled live steer."))]),
        GatedStep::Gated {
            entered: Some(Arc::clone(&d2_wake_entered)),
            release: Arc::clone(&d2_wake_release),
            events: vec![Ok(text_event("Grandchild handled idle hot wake."))],
        },
    ]));
    let d1_provider: Arc<dyn ModelProvider> = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(tool_call_event(
            "spawn-d2",
            "spawn_subagents",
            json!({
                "tasks": [{ "task": "Run gated grandchild." }],
                "wait": "all"
            }),
        ))],
        vec![Ok(text_event("Parent depth-1 finished."))],
    ]));

    let (factory, _) = FractalTreeFactory::new(2, vec![d1_provider, d2_provider.clone()]);
    let (root, root_mgr) = build_root_with_store("hot-tree-root", None, 2, factory);

    let spawn = root_mgr
        .spawn(
            vec![SubagentTaskSpec::new("Lead domain A.", Some(6)).expect("task")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn agent-1");
    assert_eq!(spawn.spawned[0].agent_id.as_str(), "agent-1");

    // Wait until grandchild `agent-1.1` has entered its gated model step.
    tokio::time::timeout(Duration::from_secs(5), d2_entered.notified())
        .await
        .expect("agent-1.1 enters model step");

    let d1_id = SubagentId::new("agent-1").expect("id");
    let d2_id = SubagentId::new("agent-1.1").expect("id");
    let unknown_dotted = SubagentId::new("agent-99.1").expect("id");
    let (hs, _) = root
        .subagent_trajectory_subscription(&d2_id)
        .await
        .expect("hot");
    assert!(hs.session_id().as_str() == "agent-1.1" && !hs.is_closed());
    assert!(
        root.subagent_trajectory_subscription(&unknown_dotted)
            .await
            .is_none()
    );

    // 1. `wait_subagents(include_settled: true)` returns immediately without blocking even with
    //    `mode: "all"` and no `timeout_secs`, nesting `agent-1.1` under `agent-1.children`.
    let [_, send_tool, wait_tool, cancel_tool] =
        subagent_registered_tools(root_mgr.clone()).expect("tools");
    let include_settled_outcome = wait_tool
        .executor()
        .execute(
            tool_call(
                WAIT_SUBAGENTS_TOOL_NAME,
                json!({ "include_settled": true, "mode": "all" }),
            ),
            ToolExecutionContext::default(),
        )
        .await
        .expect("include_settled returns immediately");
    let tree_wait: WaitSubagentsToolOutput =
        serde_json::from_value(outcome_json_value(&include_settled_outcome)).expect("parses");
    assert!(!tree_wait.timed_out);
    assert!(!tree_wait.terminal);
    assert_eq!(
        tree_wait.agents.len(),
        1,
        "descendants must be nested under children, never flattened into direct-child list"
    );
    assert_eq!(tree_wait.agents[0].agent_id, d1_id);
    assert_eq!(tree_wait.agents[0].active_children, 1);
    assert_eq!(tree_wait.agents[0].children.len(), 1);
    assert_eq!(tree_wait.agents[0].children[0].agent_id, d2_id);
    assert_eq!(
        tree_wait.agents[0].children[0].status,
        SubagentStatusLabel::Running
    );

    // 2. LLM-side `send_subagent_message` & `cancel_subagents` enforce direct-child boundary
    //    and emit self-explanatory guidance hints without touching running `agent-1.1`.
    let llm_send: SendSubagentMessageToolOutput = serde_json::from_value(outcome_json_value(
        &send_tool
            .executor()
            .execute(
                tool_call(
                    SEND_SUBAGENT_MESSAGE_TOOL_NAME,
                    json!({ "agent_id": "agent-1.1", "message": "Try bypassing parent" }),
                ),
                ToolExecutionContext::default(),
            )
            .await
            .expect("send tool resolves"),
    ))
    .expect("parses");
    assert_eq!(
        llm_send.outcome,
        SendSubagentMessageOutcome::NotFoundOrNotOwned
    );
    assert_eq!(
        llm_send.message,
        "subagent agent-1.1 is a descendant of agent-1, not a direct child; coordinate via agent-1"
    );

    let llm_send_unknown = root_mgr
        .send_message_with_options(
            &unknown_dotted,
            "No matching parent".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("unknown dotted resolves");
    assert_eq!(
        llm_send_unknown.outcome,
        SendSubagentMessageOutcome::NotFoundOrNotOwned
    );
    assert_eq!(llm_send_unknown.message, "unknown subagent id: agent-99.1");

    let llm_cancel: WaitSubagentsToolOutput = serde_json::from_value(outcome_json_value(
        &cancel_tool
            .executor()
            .execute(
                tool_call(
                    CANCEL_SUBAGENTS_TOOL_NAME,
                    json!({ "agent_ids": ["agent-1.1"] }),
                ),
                ToolExecutionContext::default(),
            )
            .await
            .expect("cancel tool resolves"),
    ))
    .expect("parses");
    assert!(!llm_cancel.terminal);
    assert!(llm_cancel.agents.is_empty());
    assert_eq!(
        llm_cancel.guidance,
        vec![
            "subagent agent-1.1 is a descendant of agent-1, not a direct child; coordinate via agent-1"
                .to_owned()
        ]
    );
    // Confirm `agent-1.1` is still running after LLM cancel rejection.
    let after_llm_cancel = root.subagent_tree_snapshot().await.expect("snapshot");
    assert_eq!(
        after_llm_cancel[0].children[0].status,
        SubagentStatusLabel::Running
    );

    // 3. Host/TUI `inspect_subagent_descendant` opens live stream & `send_subagent_descendant_message`
    //    forwards directly into running `agent-1.1`.
    let mut inspect_live = root
        .inspect_subagent_descendant(&d2_id)
        .await
        .expect("live inspect agent-1.1");
    assert_eq!(inspect_live.status.agent_id, d2_id);
    assert_eq!(inspect_live.task, "Run gated grandchild.");

    root.send_subagent_descendant_message(&d2_id, "Live host steer.".to_owned())
        .await
        .expect("host steer to running descendant succeeds");

    // Release gated step -> `agent-1.1` finishes, handles steer, and `agent-1` completes.
    d2_release.notify_one();
    let waited = root_mgr
        .wait(
            std::slice::from_ref(&d1_id),
            WaitMode::All,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("agent-1 completes");
    assert!(waited.terminal);
    assert_eq!(waited.agents[0].status, SubagentStatusLabel::Completed);
    // Live broadcast receiver observed events from `agent-1.1` before finishing.
    assert!(
        inspect_live.events.try_recv().is_ok(),
        "hot inspect_descendant must attach to live broadcast stream"
    );

    // 4. `wait_subagents(include_settled: true)` after settlement still returns already-acked
    //    `agent-1` and nested `agent-1.1` without mutating unread notifications of new children.
    let settled_outcome = wait_tool
        .executor()
        .execute(
            tool_call(WAIT_SUBAGENTS_TOOL_NAME, json!({ "include_settled": true })),
            ToolExecutionContext::default(),
        )
        .await
        .expect("include_settled returns settled tree");
    let settled_out: WaitSubagentsToolOutput =
        serde_json::from_value(outcome_json_value(&settled_outcome)).expect("parses");
    assert!(settled_out.terminal && !settled_out.timed_out);
    assert_eq!(settled_out.agents.len(), 1);
    assert_eq!(settled_out.agents[0].children.len(), 1);
    assert_eq!(settled_out.agents[0].children[0].agent_id, d2_id);

    // 5. Host `send_subagent_descendant_message` also wakes an idle hot descendant via its retained Agent.
    root.send_subagent_descendant_message(&d2_id, "Wake idle grandchild.".to_owned())
        .await
        .expect("host hot-wake on idle descendant succeeds");
    tokio::time::timeout(Duration::from_secs(5), d2_wake_entered.notified())
        .await
        .expect("idle grandchild woke on host descendant message");
    d2_wake_release.notify_one();
    let mut tree_settle_rx = root_mgr.subscribe_tree_settle();
    loop {
        tree_settle_rx.borrow_and_update();
        let snap = root.subagent_tree_snapshot().await.expect("tree snap");
        if snap[0].children[0]
            .result
            .as_ref()
            .is_some_and(|r| r.conclusion == "Grandchild handled idle hot wake.")
        {
            break;
        }
        tokio::time::timeout(Duration::from_secs(5), tree_settle_rx.changed())
            .await
            .expect("tree settle notification")
            .expect("watch channel open");
    }

    root.close().await.expect("close root");
}

#[tokio::test(flavor = "current_thread")]
async fn hot_cancel_descendant_cancels_running_grandchild_and_include_settled_preserves_unread_notifications()
 {
    let d2_entered = Arc::new(Notify::new());
    let d2_provider: Arc<dyn ModelProvider> =
        Arc::new(GatedStepProvider::new(vec![GatedStep::Pending {
            entered: Some(Arc::clone(&d2_entered)),
        }]));
    let d1_provider: Arc<dyn ModelProvider> = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(tool_call_event(
            "spawn-d2",
            "spawn_subagents",
            json!({
                "tasks": [{ "task": "Long running grandchild." }],
                "wait": "all"
            }),
        ))],
        vec![Ok(text_event("Parent recovered after grandchild cancel."))],
    ]));
    // Second direct child completes immediately so its completion notification stays unread.
    let fast_d1_provider: Arc<dyn ModelProvider> = Arc::new(FakeModelProvider::new(vec![Ok(
        text_event("Fast child done."),
    )]));

    let (factory, _) = FractalTreeFactory::new(2, vec![d1_provider, fast_d1_provider, d2_provider]);
    let (root, root_mgr) = build_root_with_store("hot-cancel-tree", None, 2, factory);

    let spawn = root_mgr
        .spawn(
            vec![
                SubagentTaskSpec::new("Domain with long grandchild.", Some(6)).expect("t1"),
                SubagentTaskSpec::new("Fast independent child.", Some(4)).expect("t2"),
            ],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn both");
    assert_eq!(spawn.spawned.len(), 2);

    tokio::time::timeout(Duration::from_secs(5), d2_entered.notified())
        .await
        .expect("grandchild entered pending step");
    // Wait until fast child `agent-2` pushes its unread completion notification.
    let notify = root_mgr.completion_notify();
    loop {
        let waiter = notify.notified();
        tokio::pin!(waiter);
        waiter.as_mut().enable();
        if root_mgr.has_completion_notifications().await {
            break;
        }
        tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("fast child notifies");
    }

    // `include_settled: true` must NOT consume `agent-2`'s unread completion notification!
    let [_, _, wait_tool, _] = subagent_registered_tools(root_mgr.clone()).expect("tools");
    let _ = wait_tool
        .executor()
        .execute(
            tool_call(WAIT_SUBAGENTS_TOOL_NAME, json!({ "include_settled": true })),
            ToolExecutionContext::default(),
        )
        .await
        .expect("include_settled succeeds");
    assert!(
        root_mgr.has_completion_notifications().await,
        "include_settled=true must be read-only and never consume completion notifications"
    );

    // Host `cancel_subagent_descendant("agent-1.1")` cancels the running grandchild cleanly.
    let d1_id = SubagentId::new("agent-1").expect("id");
    let d2_id = SubagentId::new("agent-1.1").expect("id");
    let cancelled = root
        .cancel_subagent_descendant(&d2_id)
        .await
        .expect("cancel hot descendant");
    assert!(cancelled.terminal);
    assert_eq!(cancelled.agents.len(), 1);
    assert_eq!(cancelled.agents[0].agent_id, d2_id);
    assert_eq!(cancelled.agents[0].status, SubagentStatusLabel::Cancelled);

    // Parent `agent-1` observes the cancelled grandchild and completes cleanly without being killed.
    let waited = root_mgr
        .wait(
            std::slice::from_ref(&d1_id),
            WaitMode::All,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("agent-1 finishes");
    assert!(waited.terminal);
    assert_eq!(waited.agents[0].status, SubagentStatusLabel::Completed);

    root.close().await.expect("close root");
}
