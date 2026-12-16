use super::*;
use crate::{
    CodingAgentProfileBuilder, CodingModelRoleConfig, CodingPermissionPolicy, CodingRuntimeBuilder,
    CodingRuntimeInput, CodingSubagentsConfig,
};
use merry_core::{ToolInputSchema, ToolSpec};
use merry_runtime::{
    CapabilityPolicy, CatalogContextWindowHint, ChildWorkspacePolicyOverride,
    CitationCompactionPolicy, CompactionConfig, HistoryRetention, LivePermissionGovernance,
    LivePolicyBaseline, LivePolicyHandle, NetworkAccessPolicy, PathAccess, PathAccessRule,
    PathAccessRuleSource, PermissionReviewMode, PermissionReviewRules, ProcessSessionPermissions,
    RegisteredTool, RuntimeModelRole, SessionReviewGuidance, SubagentConfig, SubagentStatusLabel,
    SubagentTaskSpec, ToolActionKind, ToolExecutionContext, WorkspaceAccessPolicy,
    WorkspaceReviewNotes,
};
use std::num::NonZeroU64;

fn bridge_tool(name: &str) -> RegisteredTool {
    let schema = ToolInputSchema::new(
        serde_json::from_value(json!({"type": "object", "properties": {}})).expect("schema"),
    )
    .expect("schema");
    let spec = ToolSpec::new(ToolName::new(name).expect("name"), "bridge tool", schema).expect("s");
    RegisteredTool::bridge(spec)
}

#[tokio::test(flavor = "current_thread")]
async fn root_and_child_align_retention_compaction_windows_and_hooks() {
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
            parent_provider,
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
    let task = SubagentTaskSpec::new("child align task", Some(4)).expect("task");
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

#[tokio::test(flavor = "current_thread")]
async fn live_permission_governance_tightens_in_flight_child_and_enforces_monotonic_ceiling() {
    let temp = tempfile::tempdir().expect("tempdir");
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
        PermissionReviewMode::DenyAll
    );

    let child_primary = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(permission_call_event(
            "child-permission-call",
            "printf child-permission",
        ))],
        vec![Ok(permission_call_event(
            "child-permission-call-2",
            "printf second",
        ))],
    ]));
    let factory = CodingChildAgentFactory {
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
            SubagentTaskSpec::new("Permission test.", Some(4)).expect("task"),
            vec![ToolName::new("request_permissions").expect("tool")],
            perm_env,
        ))
        .expect("child builds")
        .runtime()
        .clone();

    parent_gov.set_review_mode(PermissionReviewMode::HostDecisionOnly);
    parent_gov.set_admission_source(Some(Arc::new(source_b.clone())));

    run_text_step(&in_flight_child, "Trigger permission review.").await;
    let pending = in_flight_child.pending_tool_calls().await;
    let events = in_flight_child
        .execute_tool_call(pending[0].id(), ToolExecutionContext::default())
        .await
        .expect("executes");
    assert!(resolved_success(&events));
    assert_eq!(source_a.calls(), 0);
    assert_eq!(source_b.calls(), 1);

    parent_gov.set_review_mode(PermissionReviewMode::DenyAll);
    run_text_step(&in_flight_child, "Trigger denied permission.").await;
    let pending2 = in_flight_child.pending_tool_calls().await;
    let events2 = in_flight_child
        .execute_tool_call(pending2[0].id(), ToolExecutionContext::default())
        .await
        .expect("executes");
    assert!(!resolved_success(&events2));
    assert_eq!(source_b.calls(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn zero_session_topic_leak_from_parent_summary_memory() {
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

    let (_, status) = spawn_and_wait_one(
        root.subagent_manager().expect("manager"),
        SubagentTaskSpec::new("Inspect file.", Some(4)).expect("task"),
    )
    .await;
    assert_eq!(status.status, SubagentStatusLabel::Completed);
    tokio::task::yield_now().await;
    root.close().await.expect("close");
    assert_eq!(summary_provider.recorded_requests().len(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn delegatable_tools_native_hooks_and_readonly_mcp_fail_closed() {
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
        vec![Ok(tool_calls_turn(&[
            ("c-search", "mcp_search", json!({})),
            ("c-call", "mcp_call", json!({})),
        ]))],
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
            Arc::new(CodingChildAgentFactory {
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
    assert!(!deleg_names.contains(&"host_bridge_tool"));
    assert!(!deleg_names.contains(&"enter_plan_mode"));
    assert!(!deleg_names.contains(&"update_todos"));
    assert!(deleg_names.contains(&"mcp_search") && deleg_names.contains(&"mcp_call"));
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

    let (_, status) = spawn_and_wait_one(
        root.subagent_manager().expect("mgr"),
        SubagentTaskSpec::new("Search MCP only.", Some(4))
            .expect("task")
            .with_write_scope(Vec::<&str>::new())
            .expect("ro write scope"),
    )
    .await;
    assert_eq!(status.status, SubagentStatusLabel::Completed);

    assert!(
        hook_log
            .lock()
            .expect("lock")
            .iter()
            .any(|n| n == "mcp_search")
    );
    assert_eq!(mcp_search_calls.load(Ordering::SeqCst), 1);
    assert_eq!(mcp_call_calls.load(Ordering::SeqCst), 0);
    let reqs = root_provider.recorded_requests();
    assert_eq!(reqs.len(), 2);
    let names =
        |i: usize| -> Vec<&str> { reqs[i].tools().iter().map(|t| t.name().as_str()).collect() };
    assert!(names(0).contains(&"mcp_search") && names(0).contains(&"mcp_call"));
    assert_eq!(names(0), names(1));
}

#[tokio::test(flavor = "current_thread")]
async fn read_only_child_retains_connected_session_permissions_and_static_path_rules() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let allowed_ext = temp.path().join("allowed-ext");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::create_dir_all(&allowed_ext).expect("allowed external");
    std::fs::write(allowed_ext.join("doc.txt"), "hello external\n").expect("write");

    let access =
        WorkspaceAccessPolicy::new(&workspace, true).with_static_rules([PathAccessRule::new(
            &allowed_ext,
            PathAccess::ReadOnly,
            PathAccessRuleSource::TrustedGlobalConfig,
        )]);
    let live_handle = LivePolicyHandle::new(LivePolicyBaseline::new(
        true,
        Some(access),
        Vec::new(),
        NetworkAccessPolicy::new(CapabilityPolicy::Ask, true),
    ));
    let child_perms = ProcessSessionPermissions::new();
    let child_handle = live_handle.for_child(
        Some(child_perms.view()),
        Some(ChildWorkspacePolicyOverride::new(false)),
    );
    let runner: Arc<dyn RuntimeProcessRunner> = Arc::new(TokioProcessRunner::new());
    let permissioned_factory = Arc::new(StaticPermissionedProcessRunnerFactory::new(Arc::clone(
        &runner,
    )));
    let child_session = ProcessSession::from_parts(
        AcceptedLocalWorkspaceProcessAdmission::accept_local_workspace(),
        runner,
        permissioned_factory,
    )
    .with_session_permissions(child_perms.clone())
    .with_live_policy(child_handle.clone());

    let profile = CodingAgentProfileBuilder::new(&workspace)
        .read_only_process_session(child_session)
        .build()
        .expect("profile builds");
    let read_call_event = tool_calls_turn(&[(
        "call-ro-ext",
        "read_file",
        json!({ "path": allowed_ext.join("doc.txt").display().to_string() }),
    )]);
    let builder = Runtime::builder(SessionId::new("child-ro-connected").expect("id"))
        .model_provider(
            Arc::new(FakeModelProvider::new(vec![Ok(read_call_event)])),
            ModelName::new("test-model").expect("model"),
        );
    let runtime = profile
        .apply_to(builder)
        .expect("apply")
        .build()
        .expect("build");

    let _ = run_text_step(&runtime, "read external doc").await;
    let call_id = merry_core::ToolCallId::new("call-ro-ext").expect("id");
    let read_events = runtime
        .execute_tool_call(&call_id, ToolExecutionContext::default())
        .await
        .expect("execute read_file");
    assert!(resolved_success(&read_events));

    child_perms
        .retain_domain_grants(["docs.rs".to_owned()])
        .expect("retain grant");
    assert_eq!(
        child_handle.evaluate_network_host("docs.rs", &[]),
        merry_runtime::NetworkAccessDecision::Allow
    );
}
