use super::*;
use crate::{CodingRuntimeBuilder, CodingRuntimeInput, CodingSubagentsConfig, SubagentRoleOverlay};
use merry_llm::ReasoningEffort;
use merry_runtime::{
    AgentModelSelection, AgentSettingsUpdate, FileSessionStore, LoadedSession, SubagentStatusLabel,
};

fn many_read_turns(prefix: &str, count: usize) -> Vec<Vec<Result<ModelEvent, ModelError>>> {
    (1..=count)
        .map(|idx| {
            vec![Ok(tool_calls_turn(&[(
                &format!("{prefix}-t{idx}"),
                "read_file",
                json!({ "path": "README.md" }),
            )]))]
        })
        .collect()
}

#[tokio::test(flavor = "current_thread")]
async fn hot_wake_syncs_parent_settings_while_isolating_override_model_child() {
    let temp = tempfile::tempdir().expect("tempdir");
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
    let catalog = catalog_with_explore_overlay(SubagentRoleOverlay {
        model_override: Some(explore_override(
            override_64k.clone(),
            "override-64k",
            Some(64_000),
        )),
        ..Default::default()
    });
    let root = CodingRuntimeBuilder::new(
        CodingRuntimeInput::new(
            SessionId::new("hot-wake-root").expect("id"),
            temp.path(),
            provider_v1.clone(),
            ModelName::new("model-v1").expect("model"),
            process_backend_at(temp.path()),
        )
        .with_context_window_tokens(NonZeroU64::new(100_000).expect("nz"))
        .with_subagents(
            CodingSubagentsConfig::enabled(SubagentConfig::new(2, 1).expect("cfg"))
                .with_role_catalog(catalog),
        ),
    )
    .build()
    .expect("root builds")
    .into_runtime();

    let manager = root.subagent_manager().expect("root manager");
    let (agent_id, s1) = spawn_and_wait_one(
        manager,
        SubagentTaskSpec::new("Initial turn.", Some(4)).expect("t"),
    )
    .await;
    assert_eq!(s1.status, SubagentStatusLabel::Completed);
    let tools_before: Vec<String> = provider_v1.recorded_requests()[0]
        .tools()
        .iter()
        .map(|t| t.name().as_str().to_owned())
        .collect();

    let (override_id, os1) = spawn_and_wait_one(
        manager,
        SubagentTaskSpec::new("Explore on 64k.", Some(4))
            .expect("task")
            .with_role(Some("explore".to_owned()))
            .expect("role"),
    )
    .await;
    assert_eq!(os1.status, SubagentStatusLabel::Completed);

    apply_live_settings(
        &root,
        AgentSettingsUpdate::default()
            .with_primary_model(AgentModelSelection::new(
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

    let s2 = wake_and_wait(manager, &agent_id, "Follow up on v2.").await;
    assert_eq!(s2.status, SubagentStatusLabel::Completed);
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
    assert_eq!(tools_before, tools_after);

    let mut override_events = manager.inspect(&override_id).await.expect("inspect").events;
    let os2 = wake_and_wait(manager, &override_id, "Follow up on override.").await;
    assert_eq!(os2.status, SubagentStatusLabel::Completed);
    assert_eq!(override_64k.recorded_requests().len(), 2);
    assert_eq!(
        override_64k.recorded_requests()[1].model().as_str(),
        "override-64k"
    );
    assert_eq!(provider_v2.recorded_requests().len(), 1);
    let mut observed_window = None;
    while let Ok(ev) = override_events.try_recv() {
        if let merry_core::RuntimeEvent::UsageUpdated { usage, .. } = ev
            && let Some(ctx) = usage.context
        {
            observed_window = Some(ctx.resolved_model_window_tokens);
        }
    }
    assert_eq!(observed_window, Some(64_000));
}

#[tokio::test(flavor = "current_thread")]
async fn hot_wake_preserves_role_pinned_reasoning_effort() {
    let temp = tempfile::tempdir().expect("tempdir");
    let provider_v1 = Arc::new(FakeModelProvider::new(vec![Ok(completed_text(
        "turn 1 low",
    ))]));
    let provider_v2 = Arc::new(FakeModelProvider::new(vec![Ok(completed_text(
        "turn 2 low on v2",
    ))]));
    let catalog = catalog_with_explore_overlay(SubagentRoleOverlay {
        reasoning_effort: Some(ReasoningEffort::new("low").expect("low")),
        ..Default::default()
    });
    let root = build_coding_root(
        "pinned-effort-root",
        temp.path(),
        provider_v1.clone(),
        "model-v1",
        CodingSubagentsConfig::enabled(SubagentConfig::new(2, 1).expect("cfg"))
            .with_role_catalog(catalog),
        None,
        None,
    );

    let high_gen = GenerationConfig::default()
        .with_reasoning_effort(Some(ReasoningEffort::new("high").expect("high")));
    apply_live_settings(
        &root,
        AgentSettingsUpdate::default().with_generation_config(high_gen.clone()),
    )
    .await;

    let manager = root.subagent_manager().expect("mgr");
    let (agent_id, s1) = spawn_and_wait_one(
        manager,
        SubagentTaskSpec::new("Explore with low reasoning.", Some(4))
            .expect("task")
            .with_role(Some("explore".to_owned()))
            .expect("role"),
    )
    .await;
    assert_eq!(s1.status, SubagentStatusLabel::Completed);
    assert_eq!(
        provider_v1.recorded_requests()[0]
            .generation()
            .reasoning_effort()
            .map(ReasoningEffort::as_str),
        Some("low")
    );

    apply_live_settings(
        &root,
        AgentSettingsUpdate::default()
            .with_primary_model(AgentModelSelection::new(
                provider_v2.clone(),
                ModelName::new("model-v2").expect("model"),
                ModelRetryPolicy::disabled(),
            ))
            .with_context_window_tokens(NonZeroU64::new(180_000))
            .with_generation_config(high_gen),
    )
    .await;

    let s2 = wake_and_wait(manager, &agent_id, "Continue exploring.").await;
    assert_eq!(s2.status, SubagentStatusLabel::Completed);
    assert_eq!(provider_v2.recorded_requests().len(), 1);
    assert_eq!(
        provider_v2.recorded_requests()[0].model().as_str(),
        "model-v2"
    );
    assert_eq!(
        provider_v2.recorded_requests()[0]
            .generation()
            .reasoning_effort()
            .map(ReasoningEffort::as_str),
        Some("low")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn waking_blocked_role_child_preserves_role_turn_cap_on_hot_and_cold_wake() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let sessions_dir = temp.path().join("sessions");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::create_dir_all(&sessions_dir).expect("sessions");
    std::fs::write(workspace.join("README.md"), "hello\n").expect("readme");

    let store = FileSessionStore::new(&sessions_dir);
    let build_root = |parent: Arc<FakeModelProvider>, explore: Arc<FakeModelProvider>, loaded| {
        let catalog = catalog_with_explore_overlay(SubagentRoleOverlay {
            max_model_turns: Some(2),
            model_override: Some(explore_override(explore, "explore-model", None)),
            ..Default::default()
        });
        let cfg = SubagentConfig::new(2, 1)
            .expect("cfg")
            .with_model_turn_bounds(1, Some(80))
            .expect("bounds");
        build_coding_root(
            "role-cap-wake-root",
            &workspace,
            parent,
            "parent-model",
            CodingSubagentsConfig::enabled(cfg).with_role_catalog(catalog),
            Some(store.clone()),
            loaded,
        )
    };

    let parent_v1 = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(tool_calls_turn(&[(
            "parent-spawn-explore",
            "spawn_subagents",
            json!({ "tasks": [{ "task": "Explore README.md.", "role": "explore" }], "wait": "all" }),
        )]))],
        vec![Ok(tool_calls_turn(&[(
            "parent-hot-wake",
            "send_subagent_message",
            json!({ "agent_id": "agent-1", "message": "Continue exploring (hot wake).", "wait": true }),
        )]))],
        vec![Ok(completed_text("parent phase 1+2 done"))],
    ]));
    let explore_v1 = Arc::new(FakeModelProvider::new_turns(many_read_turns("hot", 10)));
    let root = build_root(parent_v1, explore_v1.clone(), None);
    run_completed_agent_turn(&root, 5, "Delegate and hot-wake explore.").await;
    assert_eq!(explore_v1.recorded_requests().len(), 4);
    let snap1 = root.subagent_snapshot().await.expect("snap");
    assert_eq!(snap1[0].status, SubagentStatusLabel::Blocked);
    assert_eq!(snap1[0].turns_used, 4);
    let hot_json = read_tool_json(&root, "parent-hot-wake").await;
    assert_eq!(hot_json["status"], "blocked");
    assert_eq!(
        hot_json["wait_result"]["agents"][0]["error"]["code"],
        "subagent_max_model_turns_reached"
    );
    root.save_session().await.expect("save");
    root.close().await.expect("close");

    let parent_v2 = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(tool_calls_turn(&[(
            "parent-cold-wake",
            "send_subagent_message",
            json!({ "agent_id": "agent-1", "message": "Continue exploring (cold wake).", "wait": true }),
        )]))],
        vec![Ok(completed_text("parent cold-wake done"))],
    ]));
    let explore_v2 = Arc::new(FakeModelProvider::new_turns(many_read_turns("cold", 10)));
    let loaded = LoadedSession::load(&store, &SessionId::new("role-cap-wake-root").expect("id"))
        .await
        .expect("load");
    let resumed_root = build_root(parent_v2, explore_v2.clone(), Some(loaded));
    run_completed_agent_turn(&resumed_root, 4, "Cold-wake explore child.").await;
    assert_eq!(explore_v2.recorded_requests().len(), 2);
    let snap2 = resumed_root.subagent_snapshot().await.expect("snap");
    assert_eq!(snap2[0].status, SubagentStatusLabel::Blocked);
    assert_eq!(snap2[0].turns_used, 6);
    let cold_json = read_tool_json(&resumed_root, "parent-cold-wake").await;
    assert_eq!(cold_json["status"], "blocked");
    assert_eq!(
        cold_json["wait_result"]["agents"][0]["error"]["code"],
        "subagent_max_model_turns_reached"
    );
    resumed_root.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn hot_waking_explicit_capped_role_child_under_unbounded_global_obeys_role_cap() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::write(workspace.join("README.md"), "hello\n").expect("readme");

    let explore_provider = Arc::new(FakeModelProvider::new_turns(many_read_turns("exp", 10)));
    let catalog = catalog_with_explore_overlay(SubagentRoleOverlay {
        max_model_turns: Some(2),
        model_override: Some(explore_override(
            explore_provider.clone(),
            "explore-model",
            None,
        )),
        ..Default::default()
    });
    let root = build_coding_root(
        "role-cap-hot-wake-unbounded",
        &workspace,
        Arc::new(FakeModelProvider::new(Vec::new())),
        "parent-model",
        CodingSubagentsConfig::enabled(SubagentConfig::new(2, 1).expect("cfg"))
            .with_role_catalog(catalog),
        None,
        None,
    );

    let manager = root.subagent_manager().expect("mgr");
    let (agent_id, blocked) = spawn_and_wait_one(
        manager,
        SubagentTaskSpec::new("Explore with explicit 1-turn cap.", Some(1))
            .expect("task")
            .with_role(Some("explore".to_owned()))
            .expect("role"),
    )
    .await;
    assert_eq!(blocked.status, SubagentStatusLabel::Blocked);
    assert_eq!(
        blocked.diagnostics.as_ref().map(|d| d.code()),
        Some("subagent_max_model_turns_reached")
    );
    assert_eq!(explore_provider.recorded_requests().len(), 1);

    let after = wake_and_wait(manager, &agent_id, "Continue exploring.").await;
    assert_eq!(after.status, SubagentStatusLabel::Blocked);
    assert_eq!(explore_provider.recorded_requests().len(), 3);
    root.close().await.expect("close");
}
