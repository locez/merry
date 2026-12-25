use super::*;
use crate::{CodingSubagentsConfig, SubagentRoleOverlay};
use merry_runtime::{
    FileSessionStore, LoadedSession, SessionTranscriptItem, SubagentPersistencePolicy,
    SubagentStatusLabel,
};

#[tokio::test(flavor = "current_thread")]
async fn override_model_prevents_parent_context_window_pollution() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fast_provider = Arc::new(FakeModelProvider::new(vec![Ok(completed_text_with_usage(
        "fast done",
    ))]));
    let catalog = catalog_with_explore_overlay(SubagentRoleOverlay {
        model_override: Some(explore_override(
            fast_provider.clone(),
            "small-64k-model",
            Some(64_000),
        )),
        ..Default::default()
    });

    let mut env = live_env_for(
        temp.path(),
        Arc::new(FakeModelProvider::new(Vec::new())),
        "big-200k-parent",
        vec![ToolName::new("read_file").expect("tool")],
        default_governance(),
    );
    env.primary_context_window = NonZeroU64::new(200_000);
    env.primary_catalog_context_window = Some(CatalogContextWindowHint::ModelRegistry(
        NonZeroU64::new(200_000).expect("nz"),
    ));
    env.automatic_compaction = Some(CompactionConfig::enabled(
        CitationCompactionPolicy::new(None, None, 1).expect("policy"),
    ));

    let factory = CodingChildAgentFactory {
        host: host_for_test(temp.path(), catalog, 1),
    };
    let task = SubagentTaskSpec::new("Explore codebase.", Some(4))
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

    let _ = run_text_step(built.agent.runtime(), "Check window.").await;
    assert_eq!(
        resolved_model_window(built.agent.runtime()).await,
        Some(64_000)
    );
    assert_eq!(
        fast_provider.recorded_requests()[0].model().as_str(),
        "small-64k-model"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn role_default_tools_enforced_through_manager_spawn_and_cold_wake() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let sessions_dir = temp.path().join("sessions");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::write(workspace.join("target.txt"), "original\n").expect("seed file");

    let patch_args = json!({
        "patch": "*** Begin Patch\n*** Update File: target.txt\n@@\n-original\n+mutated\n*** End Patch\n"
    });
    // 1. review role denies apply_patch.
    let review_provider = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(tool_calls_turn(&[(
            "rev-patch",
            "apply_patch",
            patch_args.clone(),
        )]))],
        vec![Ok(completed_text("review done"))],
    ]));
    let review_root = build_coding_root(
        "role-review-root",
        &workspace,
        review_provider,
        "test-model",
        CodingSubagentsConfig::enabled(SubagentConfig::new(2, 1).expect("cfg")),
        None,
        None,
    );
    let (_, rev_status) = spawn_and_wait_one(
        review_root.subagent_manager().expect("mgr"),
        SubagentTaskSpec::new("Review target.txt.", Some(4))
            .expect("task")
            .with_role(Some("review".to_owned()))
            .expect("role"),
    )
    .await;
    assert_eq!(rev_status.status, SubagentStatusLabel::Completed);
    assert_eq!(rev_status.model.as_deref(), Some("test-model"));
    assert!(
        rev_status.context_window_tokens.is_some_and(|w| w > 0),
        "coding child factory should populate effective context_window_tokens: {rev_status:?}"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("target.txt")).expect("r"),
        "original\n"
    );
    review_root.close().await.expect("close");

    // 2. explore role denies request_permissions & browser_tab; cold-wake keeps read_file & denies apply_patch.
    let explore_provider = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(tool_calls_turn(&[
            (
                "exp-perm",
                "request_permissions",
                json!({
                    "reason": "should be denied",
                    "requested": {"network": true},
                    "for_action": { "command": "printf nope", "cwd": "." }
                }),
            ),
            ("exp-browser", "browser_tab", json!({"action": "list"})),
        ]))],
        vec![Ok(completed_text("explore initial done"))],
    ]));
    let store = FileSessionStore::new(&sessions_dir);
    let explore_root = build_coding_root(
        "role-explore-root",
        &workspace,
        explore_provider,
        "test-model",
        CodingSubagentsConfig::enabled(SubagentConfig::new(2, 1).expect("cfg")),
        Some(store.clone()),
        None,
    );
    let (explore_id, exp_status) = spawn_and_wait_one(
        explore_root.subagent_manager().expect("mgr"),
        SubagentTaskSpec::new("Explore workspace.", Some(4))
            .expect("task")
            .with_role(Some("explore".to_owned()))
            .expect("role")
            .with_persistence(SubagentPersistencePolicy::InheritParent),
    )
    .await;
    assert_eq!(exp_status.status, SubagentStatusLabel::Completed);
    let inspect_before = explore_root
        .inspect_subagent(&explore_id)
        .await
        .expect("inspect");
    let failed_ids: Vec<&str> = inspect_before
        .transcript
        .iter()
        .filter_map(|item| match item {
            SessionTranscriptItem::ToolResult {
                call_id, result, ..
            } if result.status() == ToolCallResultStatus::Failed => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    assert!(failed_ids.contains(&"exp-perm") && failed_ids.contains(&"exp-browser"));
    explore_root.save_session().await.expect("save root");
    explore_root.close().await.expect("close");

    let wake_provider = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(tool_calls_turn(&[
            ("wake-read", "read_file", json!({ "path": "target.txt" })),
            ("wake-patch", "apply_patch", patch_args),
        ]))],
        vec![Ok(completed_text("cold wake done"))],
    ]));
    let loaded = LoadedSession::load(&store, &SessionId::new("role-explore-root").expect("id"))
        .await
        .expect("load");
    let resumed_root = build_coding_root(
        "role-explore-root",
        &workspace,
        wake_provider,
        "test-model",
        CodingSubagentsConfig::enabled(SubagentConfig::new(2, 1).expect("cfg")),
        Some(store),
        Some(loaded),
    );
    let after_wake = wake_and_wait(
        resumed_root.subagent_manager().expect("mgr"),
        &explore_id,
        "Read target.txt after resume.",
    )
    .await;
    assert_eq!(after_wake.status, SubagentStatusLabel::Completed);
    let inspect_after = resumed_root
        .inspect_subagent(&explore_id)
        .await
        .expect("inspect");
    assert!(inspect_after.transcript.iter().any(|item| matches!(
        item,
        SessionTranscriptItem::ToolResult { call_id, result, .. }
            if call_id.as_str() == "wake-read"
                && result.status() == ToolCallResultStatus::Succeeded
    )));
    assert_eq!(
        std::fs::read_to_string(workspace.join("target.txt")).expect("r"),
        "original\n"
    );
    resumed_root.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn parallel_explore_children_sharing_working_dir_stay_read_only_without_conflict() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let crate_dir = workspace.join("crates/foo");
    std::fs::create_dir_all(&crate_dir).expect("crates/foo");
    std::fs::write(crate_dir.join("lib.rs"), "pub fn untouched() {}\n").expect("lib.rs");

    let provider = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(tool_calls_turn(&[(
            "spawn-two-explore",
            "spawn_subagents",
            json!({
                "tasks": [
                    { "task": "Explore crates/foo (child A).", "name": "explore-a", "role": "explore", "working_dir": "crates/foo" },
                    { "task": "Explore crates/foo (child B).", "name": "explore-b", "role": "explore", "working_dir": "crates/foo" }
                ],
                "wait": "all"
            }),
        )]))],
        vec![Ok(tool_calls_turn(&[(
            "a-patch",
            "apply_patch",
            json!({
                "patch": "*** Begin Patch\n*** Update File: lib.rs\n@@\n-pub fn untouched() {}\n+pub fn mutated() {}\n*** End Patch\n"
            }),
        )]))],
        vec![Ok(completed_text("explore B done"))],
        vec![Ok(completed_text("explore A done"))],
        vec![Ok(completed_text("parent synthesized both explores"))],
    ]));

    let root = build_coding_root(
        "parallel-explore-working-dir",
        &workspace,
        provider.clone(),
        "test-model",
        CodingSubagentsConfig::enabled(SubagentConfig::new(4, 1).expect("cfg")),
        None,
        None,
    );
    run_completed_agent_turn(&root, 4, "Run two parallel explore checks.").await;

    let spawn_json = read_tool_json(&root, "spawn-two-explore").await;
    assert_eq!(spawn_json["spawned"].as_array().map(Vec::len), Some(2));
    assert_eq!(spawn_json["rejected"].as_array().map(Vec::len), Some(0));
    for spawned in spawn_json["spawned"].as_array().expect("arr") {
        assert!(spawned.get("write_scope").is_none());
    }

    let child_reqs: Vec<_> = provider
        .recorded_requests()
        .into_iter()
        .filter(|req| {
            req.dynamic_messages().iter().any(|m| {
                let t = m.content().as_text();
                t.contains("<merry_subagent_workspace_scope>")
                    && t.contains("working_dir: \"crates/foo\"")
            })
        })
        .collect();
    assert!(child_reqs.len() >= 2);
    for req in &child_reqs {
        let text = req
            .dynamic_messages()
            .iter()
            .map(|m| m.content().as_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("writable: false"));
        assert!(!text.contains("write_scope"));
    }
    assert_eq!(
        std::fs::read_to_string(crate_dir.join("lib.rs")).expect("r"),
        "pub fn untouched() {}\n"
    );
    root.close().await.expect("close");
}
