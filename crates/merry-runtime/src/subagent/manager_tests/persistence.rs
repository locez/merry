use super::*;
use crate::{
    FileSessionStore, SendSubagentMessageOutcome, SubagentActivityHub, SubagentPersistencePolicy,
    subagent::PersistedSubagentRecord,
};
use merry_core::SubagentActivityPhase;
use serde_json::json;

#[tokio::test(flavor = "current_thread")]
async fn legacy_0_1_x_and_0_2_0_journal_records_ignore_scope_fields_and_hydrate_fail_closed() {
    let legacy_0_1_json = json!({
        "agent_id": "agent-7",
        "task_id": "task-7",
        "task": "Legacy worktree task",
        "display_name": "Legacy",
        "role": "coder",
        "status": "completed",
        "summary": "Finished legacy run",
        "conclusion": "Done",
        "changed_paths": ["src/lib.rs"],
        "turns_used": 3,
        "tool_calls": 2,
        "elapsed_ms": 1500,
        "worktree": {
            "path": "/cache/merry/worktrees/pid-1/s/agent-7",
            "baseline_oid": "deadbeef",
            "retained": true
        }
    });
    let legacy_0_2_json = json!({
        "agent_id": "agent-8",
        "task_id": "task-8",
        "task": "Legacy 0.2.0 scoped task",
        "role": "coder",
        "status": "completed",
        "summary": "Finished 0.2.0 run",
        "conclusion": "Done",
        "read_scope": ["."],
        "write_scope": ["crates/merry-runtime"],
        "forbidden_paths": [".git", "../escape"],
        "working_dir": "crates/merry-runtime",
        "persistence": "inherit_parent"
    });
    let record_0_1: PersistedSubagentRecord =
        serde_json::from_value(legacy_0_1_json).expect("0.1.x record deserializes");
    let record_0_2: PersistedSubagentRecord =
        serde_json::from_value(legacy_0_2_json).expect("0.2.0 record deserializes");
    assert!(record_0_1.legacy_worktree);
    assert_eq!(record_0_1.writable, None);
    assert_eq!(record_0_2.writable, None);

    for record in [&record_0_1, &record_0_2] {
        let serialized = serde_json::to_value(record).expect("ser");
        for dropped in ["worktree", "read_scope", "write_scope", "forbidden_paths"] {
            assert!(
                serialized.get(dropped).is_none(),
                "re-serialized legacy record must omit {dropped}"
            );
        }
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let captured = Arc::new(StdMutex::new(None));
    let cap = Arc::clone(&captured);
    let parent_id = SessionId::new("legacy-hydrate-parent").expect("valid session");
    let manager = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::new(2, 1).expect("valid config"),
        child_factory(move |input| {
            *cap.lock().expect("lock") = Some(input.clone());
            let provider = Arc::new(FakeModelProvider::new(vec![Ok(text_event(
                "Cold-woken legacy reply",
            ))]));
            Runtime::builder(input.session_id)
                .model_provider(provider, ModelName::new("test-model").expect("model"))
                .task_anchor(input.task_anchor)
                .build()
                .map(wrap_child_agent)
        }),
    );
    let _parent = Runtime::builder(parent_id)
        .session_store(store)
        .subagent_parent_scope(ChildWorkspaceScope::workspace_root())
        .subagent_manager(manager.clone())
        .build()
        .expect("writable parent builds");

    manager
        .hydrate_persisted(vec![record_0_1, record_0_2])
        .expect("hydrates cleanly");

    {
        let state = manager.inner.state.lock().await;
        let agent_0_1 = state
            .agents
            .get(&SubagentId::new("agent-7").expect("valid id"))
            .expect("hydrated 0.1.x agent exists");
        assert!(
            agent_0_1.task.allowed_tools_are_explicit()
                && agent_0_1.task.allowed_tools().is_empty()
        );
        assert!(!agent_0_1.task.writable());
        assert_eq!(agent_0_1.task.working_dir(), None);

        let agent_0_2 = state
            .agents
            .get(&SubagentId::new("agent-8").expect("valid id"))
            .expect("hydrated 0.2.0 agent exists");
        assert!(!agent_0_2.task.writable());
        assert_eq!(
            agent_0_2.task.working_dir(),
            Some(std::path::Path::new("crates/merry-runtime"))
        );
    }

    // Cold-waking a legacy 0.2.0 `coder` record under a writable parent MUST stay read-only.
    let legacy_id = SubagentId::new("agent-8").expect("id");
    let (wake_out, _) = wake_and_wait(&manager, &legacy_id, "Resume safely").await;
    assert_eq!(wake_out.outcome, SendSubagentMessageOutcome::Woken);
    let input = captured.lock().expect("lock").clone().expect("captured");
    assert!(!input.workspace_scope.writable());
}

#[tokio::test(flavor = "current_thread")]
async fn persisted_subagent_record_round_trips_all_contract_fields_and_reports_lock_contention() {
    let task = SubagentTaskSpec::new("Audit crate contracts", Some(24))
        .expect("valid task")
        .with_display_name(Some("Contract Audit".to_owned()))
        .with_role(Some("coder".to_owned()))
        .expect("valid role")
        .with_allowed_tools([
            ToolName::new("read_file").expect("tool"),
            ToolName::new("apply_patch").expect("tool"),
        ])
        .with_writable(true)
        .with_working_dir(Some(PathBuf::from("crates/merry-core")))
        .expect("working_dir")
        .with_timeout_secs(Some(180))
        .expect("timeout")
        .with_max_total_tokens(Some(32_000))
        .with_reasoning_effort(Some(ReasoningEffort::new("high").expect("effort")))
        .with_persistence(SubagentPersistencePolicy::Ephemeral);

    let agent_id = SubagentId::new("agent-12").expect("valid agent id");
    let mut managed = test_managed_subagent(
        agent_id.clone(),
        SubagentTaskId::new("task-12").expect("valid task id"),
        task.clone(),
        SubagentStatusLabel::Completed,
        "Audited",
    );
    managed.changed_paths = vec!["crates/merry-core/src/lib.rs".to_owned()];
    managed.completion_notification_acknowledged = true;
    managed.turns_used = 4;
    managed.tool_calls = 5;
    managed.elapsed_ms = 900;
    managed.run_epoch = 2;

    let persisted = PersistedSubagentRecord::from_managed(&managed);
    assert_eq!(persisted.writable, Some(true));
    let decoded: PersistedSubagentRecord =
        serde_json::from_str(&serde_json::to_string(&persisted).expect("ser")).expect("de");
    assert_eq!(decoded, persisted);

    let ro_task = SubagentTaskSpec::new("Implicit budget", Some(80))
        .expect("valid task")
        .with_max_model_turns_explicit(false)
        .with_writable(false);
    let ro_managed = test_managed_subagent(
        SubagentId::new("agent-13").expect("id"),
        SubagentTaskId::new("task-13").expect("task id"),
        ro_task,
        SubagentStatusLabel::Completed,
        "Done",
    );
    let ro_persisted = PersistedSubagentRecord::from_managed(&ro_managed);
    assert_eq!(ro_persisted.max_model_turns, None);
    assert_eq!(ro_persisted.writable, Some(false));

    let manager = SubagentManager::new(
        SessionId::new("full-roundtrip-parent").expect("valid session"),
        SubagentConfig::new(2, 1).expect("valid config"),
        Arc::new(CountingChildFactory::new()),
    );

    let held_guard = manager.inner.state.lock().await;
    let contention = manager
        .hydrate_persisted(vec![decoded.clone()])
        .expect_err("lock contention returns Err");
    assert!(matches!(
        contention,
        RuntimeError::SubagentStateContention {
            operation: "hydrate_persisted"
        }
    ));
    drop(held_guard);

    let mut zero_turns_ro = decoded.clone();
    zero_turns_ro.agent_id = SubagentId::new("agent-14").expect("id");
    zero_turns_ro.writable = Some(false);
    zero_turns_ro.max_model_turns = Some(0);

    manager
        .hydrate_persisted(vec![decoded, zero_turns_ro])
        .expect("hydration succeeds when unlocked");
    let state = manager.inner.state.lock().await;
    let restored = state.agents.get(&agent_id).expect("restored agent exists");
    assert_eq!(restored.task.max_model_turns(), Some(24));
    assert!(restored.task.max_model_turns_is_explicit());
    assert_eq!(restored.task.allowed_tools(), task.allowed_tools());
    assert!(restored.task.writable());
    assert_eq!(restored.task.working_dir(), task.working_dir());
    assert_eq!(restored.task.timeout_secs(), Some(180));
    assert_eq!(restored.task.max_total_tokens(), Some(32_000));
    assert_eq!(restored.task.reasoning_effort(), task.reasoning_effort());
    assert_eq!(
        restored.task.persistence(),
        SubagentPersistencePolicy::Ephemeral
    );

    let restored_ro = state
        .agents
        .get(&SubagentId::new("agent-14").expect("id"))
        .expect("read-only agent hydrated");
    assert!(!restored_ro.task.writable());
    assert!(!restored_ro.task.max_model_turns_is_explicit());
}

#[tokio::test(flavor = "current_thread")]
async fn cold_wake_clamps_restored_task_to_tightened_parent_capabilities() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let captured = Arc::new(StdMutex::new(None));
    let cap = Arc::clone(&captured);
    let parent_id = SessionId::new("tightened-parent").expect("session");
    let manager = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::new(2, 1).expect("config"),
        child_factory(move |input| {
            *cap.lock().expect("lock") = Some(input.clone());
            let provider = Arc::new(FakeModelProvider::new(vec![Ok(text_event(
                "Cold-woken reply",
            ))]));
            Runtime::builder(input.session_id)
                .model_provider(provider, ModelName::new("test-model").expect("model"))
                .task_anchor(input.task_anchor)
                .build()
                .map(wrap_child_agent)
        }),
    );
    let _parent = Runtime::builder(parent_id)
        .session_store(store)
        .register_tool(noop_read_only_tool(
            ToolName::new("read_file").expect("tool"),
        ))
        .subagent_parent_scope(ChildWorkspaceScope::read_only_workspace_root())
        .subagent_manager(manager.clone())
        .build()
        .expect("parent builds");

    let old_task = SubagentTaskSpec::new("Original broad task", Some(10))
        .expect("task")
        .with_allowed_tools([
            ToolName::new("read_file").expect("tool"),
            ToolName::new("run_process").expect("tool"),
        ])
        .with_writable(true);
    let agent_id = SubagentId::new("agent-20").expect("id");
    let managed = test_managed_subagent(
        agent_id.clone(),
        SubagentTaskId::new("task-20").expect("task id"),
        old_task,
        SubagentStatusLabel::Completed,
        "Done",
    );
    manager
        .hydrate_persisted(vec![PersistedSubagentRecord::from_managed(&managed)])
        .expect("hydrate");

    let (output, _) = wake_and_wait(&manager, &agent_id, "Continue safely").await;
    assert_eq!(output.outcome, SendSubagentMessageOutcome::Woken);

    let input = captured.lock().expect("lock").clone().expect("captured");
    assert_eq!(
        input.allowed_tools,
        vec![ToolName::new("read_file").expect("tool")]
    );
    assert!(!input.workspace_scope.writable());
}

#[tokio::test(flavor = "current_thread")]
async fn ephemeral_subagent_skips_disk_journal_allows_hot_wake_rejects_cold_wake_and_advances_activity_epoch()
 {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let parent_id = SessionId::new("ephemeral-parent").expect("session");
    let provider = Arc::new(FakeModelProvider::new(vec![
        Ok(text_event("Turn 1 done.")),
        Ok(text_event("Hot wake turn 2 done.")),
    ]));
    let hub = Arc::new(SubagentActivityHub::new());
    let manager = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::new(2, 1).expect("config"),
        Arc::new(ProviderChildFactory::new(provider)),
    );
    let _parent = Runtime::builder(parent_id.clone())
        .session_store(store.clone())
        .subagent_activity_hub(Arc::clone(&hub))
        .subagent_manager(manager.clone())
        .build()
        .expect("parent builds");

    let (agent_id, s1) = spawn_and_wait_one(
        &manager,
        SubagentTaskSpec::new("Ephemeral probe", Some(4))
            .expect("task")
            .with_persistence(SubagentPersistencePolicy::Ephemeral),
    )
    .await;
    assert_eq!(s1.status, SubagentStatusLabel::Completed);
    assert_eq!(hub.current()[0].run_epoch, 1);
    assert_eq!(hub.current()[0].phase, SubagentActivityPhase::Completed);
    assert!(
        !temp
            .path()
            .join(parent_id.as_str())
            .join("subagents")
            .exists()
    );

    let (hot_wake, s2) = wake_and_wait(&manager, &agent_id, "Follow up while hot").await;
    assert_eq!(hot_wake.outcome, SendSubagentMessageOutcome::Woken);
    assert_eq!(s2.status, SubagentStatusLabel::Completed);
    assert_eq!(hub.current()[0].run_epoch, 2);
    assert_eq!(hub.current()[0].phase, SubagentActivityPhase::Completed);

    let persisted_record = {
        let state = manager.inner.state.lock().await;
        PersistedSubagentRecord::from_managed(state.agents.get(&agent_id).expect("agent"))
    };
    let restarted = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::new(2, 1).expect("config"),
        Arc::new(CountingChildFactory::new()),
    );
    let _restarted_parent = Runtime::builder(parent_id)
        .session_store(store)
        .subagent_manager(restarted.clone())
        .build()
        .expect("restarted parent builds");
    restarted
        .hydrate_persisted(vec![persisted_record])
        .expect("hydrate");

    let cold_wake = restarted
        .send_message_with_options(
            &agent_id,
            "Try cold wake".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("cold wake returns outcome");
    assert_eq!(
        cold_wake.outcome,
        SendSubagentMessageOutcome::NotFoundOrNotOwned
    );
    assert!(cold_wake.message.contains("ephemeral"));
    assert!(
        restarted
            .inspect(&agent_id)
            .await
            .expect("inspectable")
            .transcript
            .is_empty()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn cancel_during_cold_wake_does_not_resurrect_child() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let parent_id = SessionId::new("cancel-cold-wake-parent").expect("id");
    let agent_id = SubagentId::new("agent-1").expect("id");
    let child_provider = Arc::new(FakeModelProvider::new(vec![Ok(text_event(
        "should never run",
    ))]));
    let (factory, entered_rx, release_tx) = BlockingChildFactory::new(Arc::clone(&child_provider));

    let manager = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::new(2, 1).expect("cfg"),
        Arc::new(factory),
    );
    let _parent = Runtime::builder(parent_id)
        .session_store(store)
        .subagent_manager(manager.clone())
        .build()
        .expect("parent builds");

    let managed = test_managed_subagent(
        agent_id.clone(),
        SubagentTaskId::new("task-1").expect("id"),
        SubagentTaskSpec::new("Persisted child", Some(4))
            .expect("task")
            .with_persistence(SubagentPersistencePolicy::InheritParent),
        SubagentStatusLabel::Completed,
        "done previously",
    );
    manager
        .hydrate_persisted(vec![PersistedSubagentRecord::from_managed(&managed)])
        .expect("hydrate");

    let (wake_mgr, wake_id) = (manager.clone(), agent_id.clone());
    let wake_task = tokio::spawn(async move {
        wake_mgr
            .send_message_with_options(
                &wake_id,
                "Cold wake follow-up".to_owned(),
                SendSubagentMessageOptions::default(),
            )
            .await
    });

    tokio::time::timeout(Duration::from_secs(5), entered_rx)
        .await
        .expect("factory entered")
        .expect("channel open");

    let cancelled = manager
        .cancel(std::slice::from_ref(&agent_id))
        .await
        .expect("cancel succeeds");
    assert_eq!(cancelled.agents[0].status, SubagentStatusLabel::Cancelled);

    release_tx.send(()).expect("release factory");
    let wake_result = tokio::time::timeout(Duration::from_secs(5), wake_task)
        .await
        .expect("wake finishes")
        .expect("join ok")
        .expect("wake returns ok");
    assert_eq!(wake_result.status, Some(SubagentStatusLabel::Cancelled));

    let state = manager.inner.state.lock().await;
    assert!(state.handles.is_empty());
    assert_eq!(
        state.agents.get(&agent_id).expect("agent").status,
        SubagentStatusLabel::Cancelled
    );
    assert!(child_provider.recorded_requests().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn shutdown_during_start_child_leaks_zero_handles() {
    let parent_id = SessionId::new("shutdown-start-child-parent").expect("id");
    let child_provider = Arc::new(FakeModelProvider::new(vec![Ok(text_event(
        "should never run",
    ))]));
    let (factory, entered_rx, release_tx) = BlockingChildFactory::new(Arc::clone(&child_provider));
    let manager = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::new(2, 1).expect("cfg"),
        Arc::new(factory),
    );
    let _parent = Runtime::builder(parent_id)
        .subagent_manager(manager.clone())
        .build()
        .expect("parent builds");

    let spawn_mgr = manager.clone();
    let spawn_task = tokio::spawn(async move {
        spawn_mgr
            .spawn(
                vec![SubagentTaskSpec::new("Blocked build", Some(4)).expect("task")],
                None,
                CancellationToken::new(),
            )
            .await
    });

    tokio::time::timeout(Duration::from_secs(5), entered_rx)
        .await
        .expect("factory entered")
        .expect("channel open");
    manager.shutdown().await;
    release_tx.send(()).expect("release factory");

    let spawn_result = tokio::time::timeout(Duration::from_secs(5), spawn_task)
        .await
        .expect("spawn finishes")
        .expect("join ok")
        .expect("spawn returns ok");
    let agent_id = spawn_result.spawned[0].agent_id.clone();

    let state = manager.inner.state.lock().await;
    assert!(state.handles.is_empty());
    assert_eq!(
        state.agents.get(&agent_id).expect("agent").status,
        SubagentStatusLabel::Cancelled
    );
    assert!(child_provider.recorded_requests().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn subagent_status_view_and_persisted_record_roundtrip_model_effort_and_context_window() {
    let task = SubagentTaskSpec::new("Inspect telemetry plumbing", Some(4))
        .expect("task")
        .with_reasoning_effort(Some(ReasoningEffort::new("medium").expect("effort")));
    let agent_id = SubagentId::new("agent-telemetry").expect("id");
    let mut managed = test_managed_subagent(
        agent_id.clone(),
        SubagentTaskId::new("task-telemetry").expect("task id"),
        task,
        SubagentStatusLabel::Completed,
        "Done",
    );
    managed.resolved_model = Some(ModelName::new("claude-haiku-4.5").expect("model"));
    managed.context_window_tokens = Some(200_000);

    let view = managed.status_view();
    assert_eq!(view.model.as_deref(), Some("claude-haiku-4.5"));
    assert_eq!(
        view.reasoning_effort.as_ref().map(ReasoningEffort::as_str),
        Some("medium")
    );
    assert_eq!(view.context_window_tokens, Some(200_000));

    let view_json = serde_json::to_string(&view).expect("serialize status view");
    let decoded_view: crate::SubagentStatusView =
        serde_json::from_str(&view_json).expect("deserialize status view");
    assert_eq!(decoded_view, view);

    let persisted = PersistedSubagentRecord::from_managed(&managed);
    assert_eq!(persisted.model.as_deref(), Some("claude-haiku-4.5"));
    assert_eq!(persisted.context_window_tokens, Some(200_000));
    let decoded_record: PersistedSubagentRecord =
        serde_json::from_str(&serde_json::to_string(&persisted).expect("ser")).expect("de");
    assert_eq!(decoded_record, persisted);

    // Legacy persisted records without `model` or `context_window_tokens` must
    // still deserialize cleanly under `#[serde(deny_unknown_fields)]`.
    let mut legacy_value = serde_json::to_value(&persisted).expect("to_value");
    let obj = legacy_value.as_object_mut().expect("object");
    obj.remove("model");
    obj.remove("context_window_tokens");
    let legacy_record: PersistedSubagentRecord =
        serde_json::from_value(legacy_value).expect("legacy record deserializes");
    assert_eq!(legacy_record.model, None);
    assert_eq!(legacy_record.context_window_tokens, None);

    let manager = SubagentManager::new(
        SessionId::new("telemetry-hydrate-parent").expect("session"),
        SubagentConfig::new(2, 1).expect("cfg"),
        Arc::new(CountingChildFactory::new()),
    );
    manager
        .hydrate_persisted(vec![decoded_record])
        .expect("hydrate");
    let restored = manager
        .snapshot()
        .await
        .into_iter()
        .find(|s| s.agent_id == agent_id)
        .expect("restored view");
    assert_eq!(restored.model.as_deref(), Some("claude-haiku-4.5"));
    assert_eq!(restored.context_window_tokens, Some(200_000));
    assert_eq!(
        restored
            .reasoning_effort
            .as_ref()
            .map(ReasoningEffort::as_str),
        Some("medium")
    );
}
