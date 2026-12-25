use super::*;
use crate::{CodingRuntimeBuilder, CodingRuntimeInput, CodingSubagentsConfig};
use merry_core::{ProviderName, SubagentId};
use merry_llm::{
    ModelCapabilities, ModelEventStream, ModelProviderFuture, ModelRequest, ModelStreamContext,
};
use merry_runtime::{SubagentConfig, SubagentLimitBehavior, SubagentStatusLabel, SubagentTaskSpec};

struct ContextRecordingProvider {
    inner: FakeModelProvider,
    contexts: StdMutex<Vec<ModelStreamContext>>,
}

impl ContextRecordingProvider {
    fn new(inner: FakeModelProvider) -> Self {
        Self {
            inner,
            contexts: StdMutex::new(Vec::new()),
        }
    }

    fn recorded_requests(&self) -> Vec<ModelRequest> {
        self.inner.recorded_requests()
    }

    fn recorded_contexts(&self) -> Vec<ModelStreamContext> {
        self.contexts.lock().expect("lock").clone()
    }
}

impl ModelProvider for ContextRecordingProvider {
    fn name(&self) -> &ProviderName {
        self.inner.name()
    }

    fn capabilities(&self) -> &ModelCapabilities {
        self.inner.capabilities()
    }

    fn stream_model<'a>(
        &'a self,
        request: ModelRequest,
        context: ModelStreamContext,
    ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
        self.contexts.lock().expect("lock").push(context.clone());
        self.inner.stream_model(request, context)
    }
}

#[test]
fn default_max_depth_is_two() {
    assert_eq!(SubagentConfig::default().max_depth(), 2);
}

#[tokio::test(flavor = "current_thread")]
async fn five_bit_cache_key_uses_root_session_id_and_can_delegate_gates_subagent_tools() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");

    let provider = Arc::new(ContextRecordingProvider::new(FakeModelProvider::new(vec![
        Ok(completed_text("done 1")),
        Ok(completed_text("done 2")),
        Ok(completed_text("done 3")),
        Ok(completed_text("done 4")),
        Ok(completed_text("done 5")),
    ])));
    let root_id = SessionId::new("root-cache-session").expect("root id");
    let root = build_coding_root(
        root_id.as_str(),
        &workspace,
        provider.clone(),
        "test-model",
        CodingSubagentsConfig::enabled(SubagentConfig::new(4, 2).expect("max_depth=2")),
        None,
        None,
    );

    let root_env = root
        .subagent_manager()
        .expect("root manager")
        .live_env()
        .await
        .expect("root env");
    assert_eq!(root_env.root_session_id, root_id);

    let factory = CodingChildAgentFactory {
        host: host_for_test(&workspace, SubagentRoleCatalog::builtin(), 2),
    };

    // 1. Depth-1 `explore` (read-only, cannot delegate): NO SubagentManager, NO 4 subagent tools.
    let d1_explore_task = SubagentTaskSpec::new("Explore d1", Some(2))
        .expect("task")
        .with_role(Some("explore".to_owned()))
        .expect("role");
    let d1_explore = factory
        .build_child_with_overrides(ChildAgentInput {
            parent_session_id: root_id.clone(),
            agent_id: Some(SubagentId::new("agent-1").expect("id")),
            session_id: SessionId::new("agent-1").expect("id"),
            session_store: None,
            loaded_session: None,
            task_anchor: TaskAnchor::new(d1_explore_task.task()).expect("anchor"),
            task: d1_explore_task.clone(),
            allowed_tools: root_env.delegatable_tools.clone(),
            workspace_scope: ChildWorkspaceScope::from_task(&d1_explore_task),
            depth: 1,
            generation_config: GenerationConfig::default(),
            live_env: Some(root_env.clone()),
            activity_hub: None,
        })
        .expect("d1 explore builds")
        .agent;
    assert!(
        d1_explore.runtime().subagent_manager().is_none(),
        "explore at depth=1 must NOT mount SubagentManager when can_delegate == false"
    );

    // 2. Depth-1 `coder` (writable, can_delegate == true): mounts SubagentManager + 4 subagent tools.
    let d1_coder_task = SubagentTaskSpec::new("Code d1", Some(2))
        .expect("task")
        .with_role(Some("coder".to_owned()))
        .expect("role");
    let d1_coder = factory
        .build_child_with_overrides(ChildAgentInput {
            parent_session_id: root_id.clone(),
            agent_id: Some(SubagentId::new("agent-2").expect("id")),
            session_id: SessionId::new("agent-2").expect("id"),
            session_store: None,
            loaded_session: None,
            task_anchor: TaskAnchor::new(d1_coder_task.task()).expect("anchor"),
            task: d1_coder_task.clone(),
            allowed_tools: root_env.delegatable_tools.clone(),
            workspace_scope: ChildWorkspaceScope::from_task(&d1_coder_task),
            depth: 1,
            generation_config: GenerationConfig::default(),
            live_env: Some(root_env.clone()),
            activity_hub: None,
        })
        .expect("d1 coder builds")
        .agent;
    let d1_coder_mgr = d1_coder
        .runtime()
        .subagent_manager()
        .expect("d1 coder can delegate at depth=1 < max_depth=2");
    let d1_coder_env = d1_coder_mgr.live_env().await.expect("d1 env");
    assert_eq!(
        d1_coder_env.root_session_id, root_id,
        "root_session_id must flow unchanged across depths"
    );

    // 3. Depth-2 `explore` under `agent-2`: shares exact prompt_cache_key with depth-1 `explore`!
    let d2_explore_task = SubagentTaskSpec::new("Explore d2", Some(2))
        .expect("task")
        .with_role(Some("explore".to_owned()))
        .expect("role");
    let d2_explore = factory
        .build_child_with_overrides(ChildAgentInput {
            parent_session_id: d1_coder_env.owner_session_id.clone(),
            agent_id: Some(SubagentId::new("agent-2.1").expect("id")),
            session_id: SessionId::new("agent-2.1").expect("id"),
            session_store: None,
            loaded_session: None,
            task_anchor: TaskAnchor::new(d2_explore_task.task()).expect("anchor"),
            task: d2_explore_task.clone(),
            allowed_tools: d1_coder_env.delegatable_tools.clone(),
            workspace_scope: ChildWorkspaceScope::from_task(&d2_explore_task),
            depth: 2,
            generation_config: GenerationConfig::default(),
            live_env: Some(d1_coder_env.clone()),
            activity_hub: None,
        })
        .expect("d2 explore builds")
        .agent;
    assert!(d2_explore.runtime().subagent_manager().is_none());

    // 4. Depth-2 `coder` (depth == max_depth -> can_delegate == false): distinct 5-bit suffix from d1 coder.
    let d2_coder = factory
        .build_child_with_overrides(ChildAgentInput {
            parent_session_id: d1_coder_env.owner_session_id.clone(),
            agent_id: Some(SubagentId::new("agent-2.2").expect("id")),
            session_id: SessionId::new("agent-2.2").expect("id"),
            session_store: None,
            loaded_session: None,
            task_anchor: TaskAnchor::new(d1_coder_task.task()).expect("anchor"),
            task: d1_coder_task.clone(),
            allowed_tools: d1_coder_env.delegatable_tools.clone(),
            workspace_scope: ChildWorkspaceScope::from_task(&d1_coder_task),
            depth: 2,
            generation_config: GenerationConfig::default(),
            live_env: Some(d1_coder_env.clone()),
            activity_hub: None,
        })
        .expect("d2 coder builds")
        .agent;
    assert!(d2_coder.runtime().subagent_manager().is_none());

    // 5. Read-only depth-2 `coder` (`writable == false` strips `apply_patch`): distinct 5-bit suffix from rw d2 coder.
    let d2_ro_coder_task = d1_coder_task.clone().with_writable(false);
    let d2_ro_coder = factory
        .build_child_with_overrides(ChildAgentInput {
            parent_session_id: d1_coder_env.owner_session_id.clone(),
            agent_id: Some(SubagentId::new("agent-2.3").expect("id")),
            session_id: SessionId::new("agent-2.3").expect("id"),
            session_store: None,
            loaded_session: None,
            task_anchor: TaskAnchor::new(d2_ro_coder_task.task()).expect("anchor"),
            task: d2_ro_coder_task.clone(),
            allowed_tools: d1_coder_env.delegatable_tools.clone(),
            workspace_scope: ChildWorkspaceScope::from_task(&d2_ro_coder_task),
            depth: 2,
            generation_config: GenerationConfig::default(),
            live_env: Some(d1_coder_env),
            activity_hub: None,
        })
        .expect("d2 ro coder builds")
        .agent;

    // Trigger one step on each runtime to inspect actual ModelRequest prompt_cache_key & tool list.
    for rt in [
        d1_explore.runtime(),
        d1_coder.runtime(),
        d2_explore.runtime(),
        d2_coder.runtime(),
        d2_ro_coder.runtime(),
    ] {
        let _ = run_text_step(rt, "probe").await;
    }

    let reqs = provider.recorded_requests();
    let ctxs = provider.recorded_contexts();
    assert_eq!(reqs.len(), 5);
    assert_eq!(ctxs.len(), 5);
    let key = |idx: usize| {
        ctxs[idx]
            .prompt_cache_key()
            .expect("cache key set")
            .as_str()
            .to_owned()
    };
    let has_spawn = |idx: usize| {
        reqs[idx]
            .tools()
            .iter()
            .any(|t| t.name().as_str() == "spawn_subagents")
    };

    // d1 explore and d2 explore share the EXACT same cache key anchored on root_session_id (not agent-2!)
    // and neither registers `spawn_subagents`.
    assert_eq!(key(0), key(2));
    assert!(key(0).starts_with("root-cache-session-role-explore-"));
    assert!(!key(2).contains("agent-2"));
    assert!(!has_spawn(0));
    assert!(!has_spawn(2));

    // d1 coder (delegating) vs d2 coder (leaf rw) vs d2 ro coder (leaf ro) have 3 distinct 5-bit keys.
    assert!(has_spawn(1));
    assert!(!has_spawn(3));
    assert!(!has_spawn(4));
    assert_ne!(key(1), key(3));
    assert_ne!(key(3), key(4));
    assert_ne!(key(1), key(4));
    assert!(key(1).starts_with("root-cache-session-role-coder-"));
    assert!(key(3).starts_with("root-cache-session-role-coder-"));
    assert!(key(4).starts_with("root-cache-session-role-coder-"));

    // Long root session ID must stay <= 128 chars while keeping `-role-<role>-<cap_bits>` suffix intact.
    let long_root_id = SessionId::new(&"r".repeat(120)).expect("valid long root id");
    let mut long_env = root_env;
    long_env.root_session_id = long_root_id;
    let long_spec = ResolvedAgentSpec::derive_child(
        &long_env,
        &ChildAgentInput {
            parent_session_id: long_env.owner_session_id.clone(),
            agent_id: Some(SubagentId::new("agent-9").expect("id")),
            session_id: SessionId::new("agent-9").expect("id"),
            session_store: None,
            loaded_session: None,
            task_anchor: TaskAnchor::new("long root").expect("anchor"),
            task: d1_coder_task,
            allowed_tools: long_env.delegatable_tools.clone(),
            workspace_scope: ChildWorkspaceScope::workspace_root(),
            depth: 1,
            generation_config: GenerationConfig::default(),
            live_env: Some(long_env.clone()),
            activity_hub: None,
        },
        host_for_test(&workspace, SubagentRoleCatalog::builtin(), 2),
    )
    .expect("long spec derives");
    let long_key = long_spec.prompt_cache_key.expect("cache key");
    assert!(long_key.as_str().len() <= 128);
    assert!(long_key.as_str().contains("-role-coder-"));

    root.close().await.expect("root closes");
}

#[tokio::test(flavor = "current_thread")]
async fn single_slot_fractal_depth_two_succeeds_in_fail_and_queue_modes_without_deadlock() {
    for (label, limit_behavior, wait_arg) in [
        ("fail-wait-all", SubagentLimitBehavior::Fail, "all"),
        ("queue-wait-none", SubagentLimitBehavior::Queue, "none"),
    ] {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");

        // Turn sequence:
        // - `fail-wait-all`:
        //   1. depth-1 coder calls `spawn_subagents(wait="all")` (lends its 1 tree slot).
        //   2. depth-2 explore completes on the lent slot.
        //   3. depth-1 coder reacquires the slot and synthesizes depth-2's result.
        // - `queue-wait-none`:
        //   1. depth-1 coder calls `spawn_subagents(wait="none")` (depth-2 starts Queued).
        //   2. depth-1 coder finishes its turn and enters `wait_for_active_subagents` (yields slot).
        //   3. depth-2 explore wakes from Queued -> Running on the yielded slot and completes.
        //   4. depth-1 coder reacquires the slot with `<subagent-notification>` and synthesizes.
        let mut turns = vec![vec![Ok(tool_calls_turn(&[(
            "d1-spawn-d2",
            "spawn_subagents",
            json!({
                "tasks": [{ "task": "Inspect workspace at depth 2", "role": "explore" }],
                "wait": wait_arg
            }),
        )]))]];
        if wait_arg == "none" {
            turns.push(vec![Ok(completed_text("waiting for depth-2"))]);
        }
        turns.push(vec![Ok(completed_text("grandchild completed cleanly"))]);
        turns.push(vec![Ok(completed_text(
            "depth-1 lead synthesized grandchild",
        ))]);
        let provider = Arc::new(FakeModelProvider::new_turns(turns));

        let config = SubagentConfig::new(1, 2)
            .expect("max_threads=1, max_depth=2")
            .with_limit_behavior(limit_behavior);
        let root = CodingRuntimeBuilder::new(
            CodingRuntimeInput::new(
                SessionId::new(&format!("single-slot-{label}")).expect("id"),
                &workspace,
                provider,
                ModelName::new("test-model").expect("model"),
                process_backend_at(&workspace),
            )
            .with_subagents(CodingSubagentsConfig::enabled(config)),
        )
        .build()
        .expect("root builds")
        .into_runtime();

        let root_mgr = root.subagent_manager().expect("root manager");
        let (child_id, status) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            spawn_and_wait_one(
                root_mgr,
                SubagentTaskSpec::new("Act as depth-1 lead and delegate to depth-2.", Some(6))
                    .expect("task"),
            ),
        )
        .await
        .expect("single-slot depth-2 tree must not deadlock");

        assert_eq!(child_id.as_str(), "agent-1");
        assert_eq!(
            status.status,
            SubagentStatusLabel::Completed,
            "case {label} failed: {:?}",
            status.diagnostics
        );
        assert_eq!(
            status.result.as_ref().map(|r| r.conclusion.as_str()),
            Some("depth-1 lead synthesized grandchild")
        );
        root.close().await.expect("root closes");
    }
}
