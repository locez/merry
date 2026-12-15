//! Pillar A behavior test matrix (all 6 required invariants).

use super::*;
use crate::{
    CodingRuntimeBuilder, CodingRuntimeInput, CodingSubagentsConfig, SubagentModelOverride,
    SubagentRoleOverlay,
};
use merry_core::{PendingToolCall, ToolInputSchema, ToolSpec};
use merry_runtime::{
    AgentLoopConfig, BeforeToolDecision, CatalogContextWindowHint, CitationCompactionPolicy,
    FileSessionStore, HookRegistry, InteractivePrimaryModel, InteractiveSettingsUpdate,
    RegisteredTool, RuntimeHookHandler, SendSubagentMessageOptions, SubagentPersistencePolicy,
    SubagentStatusLabel, ToolActionKind, ToolExecutionContext, ToolExecutionOutcome, ToolExecutor,
    ToolExecutorFuture, WaitMode,
};
use std::{num::NonZeroU64, sync::Mutex as StdMutex, time::Duration};

fn recording_hook(log: Arc<StdMutex<Vec<String>>>) -> Arc<dyn RuntimeHookHandler> {
    Arc::new(HookRegistry::new().before_tool_call(move |ctx| {
        let log = Arc::clone(&log);
        async move {
            log.lock()
                .expect("lock")
                .push(ctx.tool_name.as_str().to_owned());
            BeforeToolDecision::allow()
        }
    }))
}

struct CountingToolExecutor {
    calls: Arc<AtomicUsize>,
}

impl ToolExecutor for CountingToolExecutor {
    fn execute<'a>(
        &'a self,
        _call: PendingToolCall,
        _context: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ToolExecutionOutcome::succeeded_text("ok"))
        })
    }
}

pub(super) fn registered_tool(
    name: &str,
    kind: ToolActionKind,
    calls: Arc<AtomicUsize>,
) -> RegisteredTool {
    let schema = ToolInputSchema::new(
        serde_json::from_value(json!({"type": "object", "properties": {}})).expect("schema"),
    )
    .expect("schema");
    let spec =
        ToolSpec::new(ToolName::new(name).expect("name"), "test tool", schema).expect("spec");
    RegisteredTool::new(spec, Arc::new(CountingToolExecutor { calls }), kind)
}

fn bridge_tool(name: &str) -> RegisteredTool {
    let schema = ToolInputSchema::new(
        serde_json::from_value(json!({"type": "object", "properties": {}})).expect("schema"),
    )
    .expect("schema");
    let spec =
        ToolSpec::new(ToolName::new(name).expect("name"), "bridge tool", schema).expect("spec");
    RegisteredTool::bridge(spec)
}

pub(super) fn completed_text_with_usage(text: &str) -> ModelEvent {
    ModelEvent::Completed {
        response: ModelResponse::new(
            vec![ModelOutput::text(text)],
            FinishReason::Stop,
            Some(merry_core::ModelUsage {
                input_tokens: 100,
                output_tokens: 20,
                cached_input_tokens: None,
                reasoning_output_tokens: None,
                total_tokens: 120,
            }),
        ),
    }
}

pub(super) async fn resolved_model_window(runtime: &Runtime) -> Option<u64> {
    runtime
        .usage()
        .await
        .and_then(|usage| usage.context)
        .map(|ctx| ctx.resolved_model_window_tokens)
}

pub(super) async fn apply_live_settings(runtime: &Runtime, update: InteractiveSettingsUpdate) {
    let run = runtime
        .start_interactive_agent_run(
            StepContext::default(),
            AgentLoopConfig::new(8).expect("cfg"),
        )
        .expect("interactive run starts");
    let (mut stream, _input, control) = run.split();
    control
        .update_settings(update)
        .await
        .expect("settings update succeeds");
    control.close().await.expect("close interactive run");
    while stream.next_message().await.ok().flatten().is_some() {}
}

pub(super) async fn spawn_and_wait_one(
    manager: &SubagentManager,
    task: SubagentTaskSpec,
) -> (merry_core::SubagentId, merry_runtime::SubagentStatusView) {
    let spawned = manager
        .spawn(
            vec![task],
            None,
            StepContext::default().cancellation_token().clone(),
        )
        .await
        .expect("spawn succeeds");
    assert_eq!(
        spawned.spawned.len(),
        1,
        "expected 1 spawned child, rejected={:?}",
        spawned.rejected
    );
    let agent_id = spawned.spawned[0].agent_id.clone();
    let waited = manager
        .wait(
            std::slice::from_ref(&agent_id),
            WaitMode::All,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("wait succeeds");
    (agent_id, waited.agents[0].clone())
}

/// Matrix #1: Root and Child inheriting the parent's primary model align on
/// `history_retention`, `automatic_compaction`, `context_window_tokens`,
/// `catalog_context_window`, and `native_hooks`.
#[tokio::test(flavor = "current_thread")]
async fn pillar_a1_root_and_child_align_retention_compaction_windows_and_hooks() {
    let temp = tempfile::tempdir().expect("tempdir");
    let hook_log = Arc::new(StdMutex::new(Vec::new()));
    let compaction =
        CompactionConfig::enabled(CitationCompactionPolicy::new(None, None, 2).expect("policy"));
    let retention = HistoryRetention::context_only();
    let window = NonZeroU64::new(150_000).expect("non-zero");
    let catalog_hint =
        CatalogContextWindowHint::ModelRegistry(NonZeroU64::new(180_000).expect("non-zero"));

    let parent_provider = Arc::new(FakeModelProvider::new(vec![
        Ok(completed_text_with_usage("root done")),
        Ok(completed_text_with_usage("child done")),
    ]));
    let root = CodingRuntimeBuilder::new(
        CodingRuntimeInput::new(
            SessionId::new("root-align").expect("id"),
            temp.path(),
            parent_provider.clone(),
            ModelName::new("shared-model").expect("model"),
            process_backend_at(temp.path()),
        )
        .with_automatic_compaction(compaction.clone())
        .with_history_retention(retention)
        .with_context_window_tokens(window)
        .with_catalog_context_window(catalog_hint)
        .with_hooks(recording_hook(Arc::clone(&hook_log)))
        .with_subagents(CodingSubagentsConfig::enabled(
            SubagentConfig::new(2, 1).expect("cfg"),
        )),
    )
    .build()
    .expect("root builds")
    .into_runtime();

    let _ = run_text_step(&root, "root turn").await;
    assert_eq!(resolved_model_window(&root).await, Some(150_000));

    let root_env = root
        .subagent_manager()
        .expect("root manager")
        .live_env()
        .await
        .expect("root live env");
    let host = host_for_test(temp.path(), SubagentRoleCatalog::builtin(), 1);
    let task = SubagentTaskSpec::new("child align task", 4).expect("task");
    let input = child_input_with_env(
        "child-align",
        task,
        vec![ToolName::new("read_file").expect("tool")],
        root_env.clone(),
    );
    let spec = ResolvedAgentSpec::derive_child(&root_env, &input, host).expect("derive_child");
    assert_eq!(spec.history_retention, retention);
    assert_eq!(spec.automatic_compaction, compaction);
    assert_eq!(spec.context_window_tokens, Some(window));
    assert_eq!(spec.catalog_context_window, Some(catalog_hint));
    assert!(spec.native_hooks.is_some());

    let (builder, _) = assemble_coding_runtime(spec).expect("assemble");
    let child = builder.build().expect("child builds");
    assert_eq!(child.automatic_compaction_config().await, compaction);
    let _ = run_text_step(&child, "child turn").await;
    assert_eq!(resolved_model_window(&child).await, Some(150_000));
}

/// Matrix #2: Override model isolates context window from parent (parent 200k,
/// child role overrides 64k -> child effective window is strictly 64k).
#[tokio::test(flavor = "current_thread")]
async fn pillar_a2_override_model_prevents_parent_context_window_pollution() {
    let temp = tempfile::tempdir().expect("tempdir");
    let parent_provider = Arc::new(FakeModelProvider::new(Vec::new()));
    let fast_provider = Arc::new(FakeModelProvider::new(vec![Ok(completed_text_with_usage(
        "fast done",
    ))]));

    let mut catalog = SubagentRoleCatalog::builtin();
    catalog
        .apply_role_overlay(
            "explore",
            SubagentRoleOverlay {
                model_override: Some(SubagentModelOverride {
                    provider: fast_provider.clone(),
                    model: ModelName::new("small-64k-model").expect("model"),
                    context_window_tokens: NonZeroU64::new(64_000),
                    catalog_context_window: Some(CatalogContextWindowHint::ModelRegistry(
                        NonZeroU64::new(64_000).expect("non-zero"),
                    )),
                }),
                ..Default::default()
            },
        )
        .expect("overlay valid");

    let mut env = live_env_for(
        temp.path(),
        parent_provider,
        "big-200k-parent",
        vec![ToolName::new("read_file").expect("tool")],
        default_governance(),
    );
    env.primary_context_window = NonZeroU64::new(200_000);
    env.primary_catalog_context_window = Some(CatalogContextWindowHint::ModelRegistry(
        NonZeroU64::new(200_000).expect("non-zero"),
    ));
    env.automatic_compaction = Some(CompactionConfig::enabled(
        CitationCompactionPolicy::new(None, None, 1).expect("policy"),
    ));

    let factory = CodingChildRuntimeFactory {
        host: host_for_test(temp.path(), catalog, 1),
    };
    let task = SubagentTaskSpec::new("Explore codebase.", 4)
        .expect("task")
        .with_role(Some("explore".to_owned()))
        .expect("role");
    let built = factory
        .build_child_with_overrides(child_input_with_env(
            "child-64k",
            task,
            vec![ToolName::new("read_file").expect("tool")],
            env,
        ))
        .expect("child builds");
    assert!(!built.inherits_parent_primary_model);

    let _ = run_text_step(&built.runtime, "Check window.").await;
    assert_eq!(
        resolved_model_window(&built.runtime).await,
        Some(64_000),
        "override model must use strictly 64k window, never parent's 200k"
    );
    assert_eq!(
        fast_provider.recorded_requests()[0].model().as_str(),
        "small-64k-model"
    );
}

/// Matrix #3: Fractal recursion depth 0 -> 1 -> 2 with live model switch on
/// depth=1, relative working_dir narrowing, write_scope enforcement, preserved
/// root OS sandbox, max_depth rejection, and nested InheritParent stores with
/// zero duplicate child `.session.lock` directories.
#[tokio::test(flavor = "current_thread")]
async fn pillar_a3_fractal_depth_0_to_1_to_2_and_nested_persistence() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let sessions_dir = temp.path().join("sessions");
    std::fs::create_dir_all(workspace.join("crates/foo/sub")).expect("create sub");
    std::fs::write(workspace.join("root-marker.txt"), "root-visible\n").expect("root marker");
    std::fs::write(workspace.join("crates/foo/sub/file.txt"), "inside-sub\n").expect("sub file");
    std::fs::write(workspace.join("outside.txt"), "do-not-edit\n").expect("outside");

    let model_a = Arc::new(FakeModelProvider::new(Vec::new()));
    let model_b = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(ModelEvent::Completed {
            response: ModelResponse::new(
                vec![
                    ModelOutput::ToolCall {
                        call: ModelToolCall::new(
                            ModelToolCallId::new("gc-read-root").expect("id"),
                            ToolName::new("read_file").expect("tool"),
                            ToolArguments::try_from(json!({ "path": "../../../root-marker.txt" }))
                                .expect("args"),
                        ),
                    },
                    ModelOutput::ToolCall {
                        call: ModelToolCall::new(
                            ModelToolCallId::new("gc-read-sub").expect("id"),
                            ToolName::new("read_file").expect("tool"),
                            ToolArguments::try_from(json!({ "path": "file.txt" })).expect("args"),
                        ),
                    },
                    ModelOutput::ToolCall {
                        call: ModelToolCall::new(
                            ModelToolCallId::new("gc-illegal-patch").expect("id"),
                            ToolName::new("apply_patch").expect("tool"),
                            ToolArguments::try_from(json!({
                                "patch": "*** Begin Patch\n*** Update File: ../../../outside.txt\n@@\n-do-not-edit\n+hacked\n*** End Patch\n"
                            }))
                            .expect("args"),
                        ),
                    },
                ],
                FinishReason::ToolCalls,
                None,
            ),
        })],
        vec![Ok(completed_text("grandchild complete"))],
    ]));

    let store = FileSessionStore::new(&sessions_dir);
    let root_id = SessionId::new("fractal-root").expect("id");
    let mut reservation = Some(store.reserve_session(&root_id).await.expect("reserve root"));
    let root = CodingRuntimeBuilder::new(
        CodingRuntimeInput::new(
            root_id.clone(),
            &workspace,
            model_a,
            ModelName::new("model-a").expect("model"),
            process_backend_at(&workspace),
        )
        .with_subagents(CodingSubagentsConfig::enabled(
            SubagentConfig::new(4, 2).expect("max_depth=2"),
        )),
    )
    .session_store(store.clone())
    .build_with_reservation(&mut reservation)
    .expect("root builds")
    .into_runtime();

    let root_manager = root.subagent_manager().expect("root has manager");
    let root_env = root_manager.live_env().await.expect("root live env");
    assert_eq!(root_env.depth, 0);
    assert_eq!(root_env.workspace_root, workspace);
    assert_eq!(root_env.effective_working_dir, PathBuf::from("."));

    // Depth 0 -> Depth 1 (`working_dir = "crates/foo"`, `write_scope = ["crates/foo"]`).
    let d1_task = SubagentTaskSpec::new("Depth 1 lead.", 8)
        .expect("task")
        .with_working_dir(Some(PathBuf::from("crates/foo")))
        .expect("wd")
        .with_write_scope(["crates/foo"])
        .expect("ws")
        .with_persistence(SubagentPersistencePolicy::InheritParent);
    let d1_factory = CodingChildRuntimeFactory {
        host: host_for_test(&workspace, SubagentRoleCatalog::builtin(), 2),
    };
    let d1_id = merry_core::SubagentId::new("agent-1").expect("id");
    let d1_session = SessionId::new("agent-1").expect("id");
    let depth1 = d1_factory
        .build_child_with_overrides(ChildRuntimeInput {
            parent_session_id: root_env.owner_session_id.clone(),
            agent_id: Some(d1_id),
            session_id: d1_session,
            session_store: root_env.child_session_store.clone(),
            loaded_session: None,
            task_anchor: TaskAnchor::new(d1_task.task()).expect("anchor"),
            task: d1_task.clone(),
            allowed_tools: root_env.delegatable_tools.clone(),
            workspace_scope: ChildWorkspaceScope::from_task(&d1_task),
            depth: 1,
            generation_config: GenerationConfig::default(),
            live_env: Some(root_env),
            activity_hub: None,
        })
        .expect("depth=1 builds")
        .runtime;

    // Switch depth=1 live primary model to model_b (zero push locks!).
    apply_live_settings(
        &depth1,
        InteractiveSettingsUpdate::default().with_primary_model(InteractivePrimaryModel::new(
            model_b.clone(),
            ModelName::new("model-b").expect("model-b"),
            ModelRetryPolicy::disabled(),
        )),
    )
    .await;

    let d1_manager = depth1
        .subagent_manager()
        .expect("depth=1 (< max_depth=2) must mount its own SubagentManager");
    let d1_env = d1_manager.live_env().await.expect("depth=1 live env");
    assert_eq!(d1_env.depth, 1);
    assert_eq!(d1_env.primary_model.as_str(), "model-b");
    assert_eq!(d1_env.workspace_root, workspace);
    assert_eq!(d1_env.effective_working_dir, PathBuf::from("crates/foo"));

    // Depth 1 -> Depth 2 with relative working_dir = "sub" -> normalized to "crates/foo/sub".
    let (gc_id, d2_status) = spawn_and_wait_one(
        d1_manager,
        SubagentTaskSpec::new("Grandchild task.", 6)
            .expect("task")
            .with_working_dir(Some(PathBuf::from("sub")))
            .expect("relative wd")
            .with_persistence(SubagentPersistencePolicy::InheritParent),
    )
    .await;
    assert_eq!(
        d2_status.status,
        SubagentStatusLabel::Completed,
        "depth=2 failed: summary={:?}, diagnostics={:?}",
        d2_status.summary,
        d2_status.diagnostics
    );

    assert_eq!(model_b.recorded_requests().len(), 2);
    assert_eq!(model_b.recorded_requests()[0].model().as_str(), "model-b");
    assert_eq!(
        std::fs::read_to_string(workspace.join("outside.txt")).expect("outside untouched"),
        "do-not-edit\n"
    );
    assert!(
        !model_b.recorded_requests()[0]
            .tools()
            .iter()
            .any(|t| t.name().as_str() == "spawn_subagents"),
        "depth == max_depth grandchild must not advertise spawn_subagents"
    );

    // Nested persistence layout + single root OS lock.
    let gc_journal = sessions_dir
        .join(root_id.as_str())
        .join("subagents")
        .join("agent-1")
        .join("subagents")
        .join(gc_id.as_str())
        .join("journal.jsonl");
    assert!(
        gc_journal.is_file(),
        "grandchild journal must nest at {}",
        gc_journal.display()
    );
    let d1_lock = sessions_dir
        .join(root_id.as_str())
        .join("subagents")
        .join("agent-1")
        .join(".session.lock");
    let gc_lock = gc_journal.parent().unwrap().join(".session.lock");
    assert!(
        !d1_lock.exists(),
        "depth=1 child must not create OS session lock"
    );
    assert!(
        !gc_lock.exists(),
        "depth=2 grandchild must not create OS session lock"
    );
    assert!(
        sessions_dir
            .join(root_id.as_str())
            .join(".session.lock")
            .exists(),
        "root retains the single OS session lock"
    );

    root.close().await.expect("root closes cleanly");
}

/// Matrix #4: Live settings hot-update without push locks + shared
/// `LivePermissionGovernance` (in-flight tightening & monotonic child ceiling)
/// + hot-wake child settings_epoch sync.
#[tokio::test(flavor = "current_thread")]
async fn pillar_a4_live_permission_governance_and_hot_wake_settings_sync() {
    let temp = tempfile::tempdir().expect("tempdir");

    // Part A: Shared LivePermissionGovernance + monotonic strictness ceiling.
    let source_a = CountingAdmission::approving();
    let source_b = CountingAdmission::approving();
    let parent_gov = LivePermissionGovernance::new(
        PermissionReviewMode::FullyTrusted,
        Some(Arc::new(source_a.clone())),
        PermissionReviewRules::default(),
        SessionReviewGuidance::new(),
        WorkspaceReviewNotes::new(),
    );
    let capped_child_gov = parent_gov.with_narrowed_review_mode(PermissionReviewMode::DenyAll);
    assert_eq!(
        capped_child_gov.effective_review_mode(),
        PermissionReviewMode::DenyAll,
        "child with DenyAll ceiling must not relax when parent is FullyTrusted"
    );

    let permission_call_2 = ModelEvent::Completed {
        response: ModelResponse::new(
            vec![ModelOutput::tool_call(ModelToolCall::new(
                ModelToolCallId::new("child-permission-call-2").expect("id"),
                ToolName::new("request_permissions").expect("tool"),
                ToolArguments::try_from(json!({
                    "reason": "Run second child command.",
                    "requested": {"network": true},
                    "for_action": { "command": "printf second", "cwd": "." }
                }))
                .expect("args"),
            ))],
            FinishReason::ToolCalls,
            None,
        ),
    };
    let child_primary = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(permission_call_event())],
        vec![Ok(permission_call_2)],
    ]));
    let factory = CodingChildRuntimeFactory {
        host: host_for_test(temp.path(), SubagentRoleCatalog::builtin(), 1),
    };
    let perm_env = live_env_for(
        temp.path(),
        child_primary,
        "child-model",
        vec![ToolName::new("request_permissions").expect("tool")],
        parent_gov.clone(),
    );
    let in_flight_child = factory
        .build_child(child_input_with_env(
            "child-live-gov",
            SubagentTaskSpec::new("Permission test.", 4).expect("task"),
            vec![ToolName::new("request_permissions").expect("tool")],
            perm_env,
        ))
        .expect("child builds");

    // Parent tightens review_mode FullyTrusted -> HostDecisionOnly & swaps admission_source.
    parent_gov.set_review_mode(PermissionReviewMode::HostDecisionOnly);
    parent_gov.set_admission_source(Some(Arc::new(source_b.clone())));

    run_text_step(&in_flight_child, "Trigger permission review.").await;
    let pending = in_flight_child.pending_tool_calls().await;
    let events = in_flight_child
        .execute_tool_call(pending[0].id(), ToolExecutionContext::default())
        .await
        .expect("executes");
    assert!(resolved_success(&events));
    assert_eq!(
        source_a.calls(),
        0,
        "old admission source must not be called"
    );
    assert_eq!(
        source_b.calls(),
        1,
        "in-flight child must observe swapped source"
    );

    // Parent tightens further to DenyAll -> in-flight child immediately denies.
    parent_gov.set_review_mode(PermissionReviewMode::DenyAll);
    run_text_step(&in_flight_child, "Trigger denied permission.").await;
    let pending2 = in_flight_child.pending_tool_calls().await;
    let events2 = in_flight_child
        .execute_tool_call(pending2[0].id(), ToolExecutionContext::default())
        .await
        .expect("executes");
    assert!(
        !resolved_success(&events2),
        "DenyAll must reject in-flight child"
    );
    assert_eq!(
        source_b.calls(),
        1,
        "DenyAll must not consult admission source"
    );

    // Part B: Hot-wake settings_epoch sync on parent model/window/compaction update,
    // plus negative check that an override-model (64k) child keeps its override model & 64k window.
    let provider_v1 = Arc::new(FakeModelProvider::new(vec![Ok(completed_text(
        "turn 1 on v1",
    ))]));
    let provider_v2 = Arc::new(FakeModelProvider::new(vec![Ok(completed_text(
        "turn 2 on v2",
    ))]));
    let override_64k = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(completed_text_with_usage("override turn 1"))],
        vec![Ok(completed_text_with_usage("override turn 2"))],
    ]));
    let mut catalog = SubagentRoleCatalog::builtin();
    catalog
        .apply_role_overlay(
            "explore",
            SubagentRoleOverlay {
                model_override: Some(SubagentModelOverride {
                    provider: override_64k.clone(),
                    model: ModelName::new("override-64k").expect("model"),
                    context_window_tokens: NonZeroU64::new(64_000),
                    catalog_context_window: Some(CatalogContextWindowHint::ModelRegistry(
                        NonZeroU64::new(64_000).expect("non-zero"),
                    )),
                }),
                ..Default::default()
            },
        )
        .expect("overlay");
    let root = CodingRuntimeBuilder::new(
        CodingRuntimeInput::new(
            SessionId::new("hot-wake-root").expect("id"),
            temp.path(),
            provider_v1.clone(),
            ModelName::new("model-v1").expect("model"),
            process_backend_at(temp.path()),
        )
        .with_context_window_tokens(NonZeroU64::new(100_000).expect("non-zero"))
        .with_subagents(
            CodingSubagentsConfig::enabled(SubagentConfig::new(2, 1).expect("cfg"))
                .with_role_catalog(catalog),
        ),
    )
    .build()
    .expect("root builds")
    .into_runtime();

    let manager = root.subagent_manager().expect("root manager");
    let (agent_id, status1) = spawn_and_wait_one(
        manager,
        SubagentTaskSpec::new("Initial turn.", 4).expect("task"),
    )
    .await;
    assert_eq!(status1.status, SubagentStatusLabel::Completed);
    let tools_before: Vec<String> = provider_v1.recorded_requests()[0]
        .tools()
        .iter()
        .map(|t| t.name().as_str().to_owned())
        .collect();

    let (override_id, override_status1) = spawn_and_wait_one(
        manager,
        SubagentTaskSpec::new("Explore on 64k.", 4)
            .expect("task")
            .with_role(Some("explore".to_owned()))
            .expect("role"),
    )
    .await;
    assert_eq!(override_status1.status, SubagentStatusLabel::Completed);

    apply_live_settings(
        &root,
        InteractiveSettingsUpdate::default()
            .with_primary_model(InteractivePrimaryModel::new(
                provider_v2.clone(),
                ModelName::new("model-v2").expect("model"),
                ModelRetryPolicy::disabled(),
            ))
            .with_context_window_tokens(NonZeroU64::new(200_000))
            .with_automatic_compaction(CompactionConfig::enabled(
                CitationCompactionPolicy::new(None, None, 3).expect("policy"),
            )),
    )
    .await;

    let wake = manager
        .send_message_with_options(
            &agent_id,
            "Follow up on v2.".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("hot wake");
    assert_eq!(
        wake.outcome,
        merry_runtime::SendSubagentMessageOutcome::Woken
    );
    let waited2 = manager
        .wait(
            std::slice::from_ref(&agent_id),
            WaitMode::All,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("wait 2");
    assert_eq!(waited2.agents[0].status, SubagentStatusLabel::Completed);
    assert_eq!(provider_v2.recorded_requests().len(), 1);
    assert_eq!(
        provider_v2.recorded_requests()[0].model().as_str(),
        "model-v2"
    );
    let tools_after: Vec<String> = provider_v2.recorded_requests()[0]
        .tools()
        .iter()
        .map(|t| t.name().as_str().to_owned())
        .collect();
    assert_eq!(
        tools_before, tools_after,
        "hot-wake must keep tool list/order identical"
    );

    // Override-model child hot-woken after parent switches to 200k still uses override-64k & 64k window.
    let mut override_events = manager
        .inspect(&override_id)
        .await
        .expect("inspect override")
        .events;
    let wake_override = manager
        .send_message_with_options(
            &override_id,
            "Follow up on override.".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("override hot wake");
    assert_eq!(
        wake_override.outcome,
        merry_runtime::SendSubagentMessageOutcome::Woken
    );
    let waited_override = manager
        .wait(
            std::slice::from_ref(&override_id),
            WaitMode::All,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("wait override");
    assert_eq!(
        waited_override.agents[0].status,
        SubagentStatusLabel::Completed
    );
    assert_eq!(override_64k.recorded_requests().len(), 2);
    assert_eq!(
        override_64k.recorded_requests()[1].model().as_str(),
        "override-64k"
    );
    assert_eq!(
        provider_v2.recorded_requests().len(),
        1,
        "override child must not switch onto parent model-v2"
    );
    let mut observed_override_window = None;
    while let Ok(event) = override_events.try_recv() {
        if let merry_core::RuntimeEvent::UsageUpdated { usage, .. } = event
            && let Some(ctx) = usage.context
        {
            observed_override_window = Some(ctx.resolved_model_window_tokens);
        }
    }
    assert_eq!(
        observed_override_window,
        Some(64_000),
        "override-model child must preserve its 64k window after parent switches to 200k"
    );
}

/// Matrix #5: Parent configured with `SummaryMemory` spawns a child; child
/// completes its turn and `SummaryMemory` mock call count is strictly 0.
#[tokio::test(flavor = "current_thread")]
async fn pillar_a5_zero_session_topic_leak_from_parent_summary_memory() {
    let temp = tempfile::tempdir().expect("tempdir");
    let primary = Arc::new(FakeModelProvider::new(vec![Ok(completed_text(
        "child finished",
    ))]));
    let summary_provider = Arc::new(FakeModelProvider::new(vec![Ok(completed_text(
        "unexpected summary",
    ))]));

    let root = CodingRuntimeBuilder::new(
        CodingRuntimeInput::new(
            SessionId::new("root-with-summary").expect("id"),
            temp.path(),
            primary,
            ModelName::new("primary-model").expect("model"),
            process_backend_at(temp.path()),
        )
        .with_model_role(
            CodingModelRoleConfig::new(
                RuntimeModelRole::SummaryMemory,
                summary_provider.clone(),
                ModelName::new("summary-model").expect("model"),
            )
            .expect("summary role"),
        )
        .with_subagents(CodingSubagentsConfig::enabled(
            SubagentConfig::new(2, 1).expect("cfg"),
        )),
    )
    .build()
    .expect("root builds")
    .into_runtime();

    let manager = root.subagent_manager().expect("manager");
    let (_agent_id, status) = spawn_and_wait_one(
        manager,
        SubagentTaskSpec::new("Inspect file.", 4).expect("task"),
    )
    .await;
    assert_eq!(
        status.status,
        SubagentStatusLabel::Completed,
        "child failed: summary={:?}, diagnostics={:?}",
        status.summary,
        status.diagnostics
    );
    tokio::task::yield_now().await;
    root.close().await.expect("close");
    assert_eq!(
        summary_provider.recorded_requests().len(),
        0,
        "SummaryMemory must never be registered or invoked on child subagents"
    );
}

/// Matrix #6: `delegatable_tool_names` excludes Bridge and Plan tools; native
/// Rust `RuntimeHookHandler` flows to child; read-only child allows `mcp_search`
/// (`ReadOnly`) and fail-closed denies `mcp_call` (`TrustedExternal`) even under
/// `FullyTrusted` while keeping tool definitions static.
#[tokio::test(flavor = "current_thread")]
async fn pillar_a6_delegatable_tools_native_hooks_and_readonly_mcp_fail_closed() {
    let temp = tempfile::tempdir().expect("tempdir");
    let hook_log = Arc::new(StdMutex::new(Vec::new()));
    let mcp_search_calls = Arc::new(AtomicUsize::new(0));
    let mcp_call_calls = Arc::new(AtomicUsize::new(0));

    let mcp_search_tool = registered_tool(
        "mcp_search",
        ToolActionKind::ReadOnly,
        Arc::clone(&mcp_search_calls),
    );
    let mcp_call_tool = registered_tool(
        "mcp_call",
        ToolActionKind::TrustedExternal,
        Arc::clone(&mcp_call_calls),
    );

    let root_provider = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(ModelEvent::Completed {
            response: ModelResponse::new(
                vec![
                    ModelOutput::ToolCall {
                        call: ModelToolCall::new(
                            ModelToolCallId::new("c-search").expect("id"),
                            ToolName::new("mcp_search").expect("tool"),
                            ToolArguments::try_from(json!({})).expect("args"),
                        ),
                    },
                    ModelOutput::ToolCall {
                        call: ModelToolCall::new(
                            ModelToolCallId::new("c-call").expect("id"),
                            ToolName::new("mcp_call").expect("tool"),
                            ToolArguments::try_from(json!({})).expect("args"),
                        ),
                    },
                ],
                FinishReason::ToolCalls,
                None,
            ),
        })],
        vec![Ok(completed_text("ro child done"))],
    ]));
    let root_for_delegation = Runtime::builder(SessionId::new("root-bridge-plan").expect("id"))
        .model_provider(root_provider.clone(), ModelName::new("m").expect("m"))
        .coordinator_plan_tools()
        .allow_bridge_tools()
        .register_tool(bridge_tool("host_bridge_tool"))
        .register_tool(mcp_search_tool.clone())
        .register_tool(mcp_call_tool.clone())
        .hooks(recording_hook(Arc::clone(&hook_log)))
        .subagent_manager(SubagentManager::new(
            SessionId::new("root-bridge-plan").expect("id"),
            SubagentConfig::new(2, 1).expect("cfg"),
            Arc::new(CodingChildRuntimeFactory {
                host: host_for_test(temp.path(), SubagentRoleCatalog::builtin(), 1),
            }),
        ))
        .build()
        .expect("root builds");

    let deleg_env = root_for_delegation
        .subagent_manager()
        .expect("mgr")
        .live_env()
        .await
        .expect("live env");
    let deleg_names: Vec<&str> = deleg_env
        .delegatable_tools
        .iter()
        .map(ToolName::as_str)
        .collect();
    assert!(
        !deleg_names.contains(&"host_bridge_tool"),
        "Bridge tool must be excluded"
    );
    assert!(
        !deleg_names.contains(&"enter_plan_mode"),
        "Plan tool must be excluded"
    );
    assert!(
        !deleg_names.contains(&"update_todos"),
        "Todo/Plan tool must be excluded"
    );
    assert!(deleg_names.contains(&"mcp_search"));
    assert!(deleg_names.contains(&"mcp_call"));
    assert!(deleg_env.native_hooks.is_some());

    let root = CodingRuntimeBuilder::new(
        CodingRuntimeInput::new(
            SessionId::new("root-mcp-ro").expect("id"),
            temp.path(),
            root_provider.clone(),
            ModelName::new("primary").expect("m"),
            process_backend_at(temp.path()),
        )
        .with_extra_tools([mcp_search_tool, mcp_call_tool])
        .with_hooks(recording_hook(Arc::clone(&hook_log)))
        .with_subagents(CodingSubagentsConfig::enabled(
            SubagentConfig::new(2, 1).expect("cfg"),
        )),
    )
    .permission_policy(CodingPermissionPolicy::fully_trusted())
    .build()
    .expect("root builds")
    .into_runtime();

    let manager = root.subagent_manager().expect("mgr");
    let (_agent_id, status) = spawn_and_wait_one(
        manager,
        SubagentTaskSpec::new("Search MCP only.", 4)
            .expect("task")
            .with_write_scope(Vec::<&str>::new())
            .expect("ro write scope"),
    )
    .await;
    assert_eq!(
        status.status,
        SubagentStatusLabel::Completed,
        "ro child failed: summary={:?}, diagnostics={:?}",
        status.summary,
        status.diagnostics
    );

    let hooked = hook_log.lock().expect("lock").clone();
    assert!(
        hooked.iter().any(|name| name == "mcp_search"),
        "native Rust before_tool_call hook must fire in child: {hooked:?}"
    );
    assert_eq!(mcp_search_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        mcp_call_calls.load(Ordering::SeqCst),
        0,
        "read-only child must fail-closed deny mcp_call even under FullyTrusted"
    );
    let reqs = root_provider.recorded_requests();
    assert_eq!(reqs.len(), 2);
    let names_0: Vec<&str> = reqs[0].tools().iter().map(|t| t.name().as_str()).collect();
    let names_1: Vec<&str> = reqs[1].tools().iter().map(|t| t.name().as_str()).collect();
    assert!(names_0.contains(&"mcp_search") && names_0.contains(&"mcp_call"));
    assert_eq!(
        names_0, names_1,
        "tool definitions must stay static across steps"
    );
}
