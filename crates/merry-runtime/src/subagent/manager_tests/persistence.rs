use super::{results::test_managed_subagent, *};
use crate::{
    FileSessionStore, SendSubagentMessageOptions, SendSubagentMessageOutcome, SubagentActivityHub,
    SubagentPersistencePolicy, subagent::PersistedSubagentRecord,
};
use merry_core::SubagentActivityPhase;
use std::path::PathBuf;

fn completed_text(text: &str) -> ModelEvent {
    ModelEvent::Completed {
        response: ModelResponse::new(vec![ModelOutput::text(text)], FinishReason::Stop, None),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn legacy_0_1_x_journal_record_with_worktree_hydrates_fail_closed() {
    let legacy_json = json!({
        "agent_id": "agent-7",
        "task_id": "task-7",
        "task": "Legacy worktree task",
        "display_name": "Legacy",
        "role": "coder",
        "status": "completed",
        "summary": "Finished legacy run",
        "conclusion": "Done",
        "output_paths": ["out.md"],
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
    let record: PersistedSubagentRecord =
        serde_json::from_value(legacy_json).expect("0.1.x record with worktree must deserialize");
    assert!(record.legacy_worktree);
    let reserialized = serde_json::to_value(&record).expect("record serializes");
    assert!(
        reserialized.get("worktree").is_none(),
        "legacy_worktree must not be re-serialized"
    );

    let manager = SubagentManager::new(
        SessionId::new("legacy-hydrate-parent").expect("valid session"),
        SubagentConfig::new(2, 1).expect("valid config"),
        Arc::new(FakeChildFactory::new()),
    );
    manager
        .hydrate_persisted(vec![record])
        .expect("0.1.x record hydrates cleanly");

    let state = manager.state.lock().await;
    let agent = state
        .agents
        .get(&SubagentId::new("agent-7").expect("valid id"))
        .expect("hydrated agent exists");
    assert!(
        agent.task.allowed_tools_are_explicit() && agent.task.allowed_tools().is_empty(),
        "0.1.x record missing allowed_tools must hydrate fail-closed with empty allowed_tools"
    );
    assert!(
        agent.task.write_scope_is_explicit() && agent.task.write_scope().is_empty(),
        "0.1.x record missing write_scope must hydrate fail-closed with empty write_scope"
    );
    assert!(
        agent.task.read_scope_is_explicit() && agent.task.read_scope().is_empty(),
        "0.1.x record missing read_scope must hydrate fail-closed with empty read_scope"
    );
    assert_eq!(agent.task.working_dir(), None);
}

#[tokio::test(flavor = "current_thread")]
async fn persisted_subagent_record_round_trips_all_contract_fields_and_reports_lock_contention() {
    let task = SubagentTaskSpec::new("Audit crate contracts", 24)
        .expect("valid task")
        .with_display_name(Some("Contract Audit".to_owned()))
        .with_role(Some("coder".to_owned()))
        .expect("valid role")
        .with_allowed_tools([
            ToolName::new("read_file").expect("tool"),
            ToolName::new("apply_patch").expect("tool"),
        ])
        .with_read_scope([PathBuf::from("crates/merry-core")])
        .expect("read scope")
        .with_write_scope([PathBuf::from("crates/merry-core/src")])
        .expect("write scope")
        .with_forbidden_paths([PathBuf::from(".git")])
        .expect("forbidden paths")
        .with_working_dir(Some(PathBuf::from("crates/merry-core")))
        .expect("working_dir")
        .with_timeout_secs(Some(180))
        .expect("timeout")
        .with_max_total_tokens(Some(32_000))
        .with_reasoning_effort(Some(ReasoningEffort::new("high").expect("effort")))
        .with_persistence(SubagentPersistencePolicy::Ephemeral);

    let agent_id = SubagentId::new("agent-12").expect("valid agent id");
    let task_id = SubagentTaskId::new("task-12").expect("valid task id");
    let mut managed = test_managed_subagent(
        agent_id.clone(),
        task_id,
        task.clone(),
        SubagentStatusLabel::Completed,
        "Audited",
    );
    managed.output_paths = vec!["report.md".to_owned()];
    managed.changed_paths = vec!["crates/merry-core/src/lib.rs".to_owned()];
    managed.completion_notification_acknowledged = true;
    managed.turns_used = 4;
    managed.tool_calls = 5;
    managed.elapsed_ms = 900;
    managed.run_epoch = 2;

    let persisted = PersistedSubagentRecord::from_managed(&managed);
    let wire = serde_json::to_string(&persisted).expect("record serializes");
    let decoded: PersistedSubagentRecord =
        serde_json::from_str(&wire).expect("record deserializes");
    assert_eq!(decoded, persisted);

    // Implicit max_model_turns must serialize as None instead of freezing the default.
    let implicit_task = SubagentTaskSpec::new("Implicit budget", 80)
        .expect("valid task")
        .with_max_model_turns_explicit(false);
    let implicit_managed = test_managed_subagent(
        SubagentId::new("agent-13").expect("id"),
        SubagentTaskId::new("task-13").expect("task id"),
        implicit_task,
        SubagentStatusLabel::Completed,
        "Done",
    );
    assert_eq!(
        PersistedSubagentRecord::from_managed(&implicit_managed).max_model_turns,
        None
    );

    let manager = SubagentManager::new(
        SessionId::new("full-roundtrip-parent").expect("valid session"),
        SubagentConfig::new(2, 1).expect("valid config"),
        Arc::new(FakeChildFactory::new()),
    );

    // Holding the state lock must fail explicitly instead of silently skipping hydration.
    let held_guard = manager.state.lock().await;
    let contention = manager
        .hydrate_persisted(vec![decoded.clone()])
        .expect_err("lock contention must return Err");
    assert!(matches!(
        contention,
        crate::RuntimeError::SubagentStateContention {
            operation: "hydrate_persisted"
        }
    ));
    drop(held_guard);

    // Invalid forbidden_paths must hydrate fail-closed (never silently dropped).
    let mut bad_forbidden = decoded.clone();
    bad_forbidden.agent_id = SubagentId::new("agent-14").expect("id");
    bad_forbidden.forbidden_paths = Some(vec![PathBuf::from("../escape")]);
    bad_forbidden.max_model_turns = Some(0);

    manager
        .hydrate_persisted(vec![decoded, bad_forbidden])
        .expect("hydration succeeds when unlocked");
    let state = manager.state.lock().await;
    let restored = state.agents.get(&agent_id).expect("restored agent exists");
    assert_eq!(restored.task.max_model_turns(), 24);
    assert!(restored.task.max_model_turns_is_explicit());
    assert_eq!(restored.task.allowed_tools(), task.allowed_tools());
    assert_eq!(restored.task.read_scope(), task.read_scope());
    assert_eq!(restored.task.write_scope(), task.write_scope());
    assert_eq!(restored.task.forbidden_paths(), task.forbidden_paths());
    assert_eq!(restored.task.working_dir(), task.working_dir());
    assert_eq!(restored.task.timeout_secs(), Some(180));
    assert_eq!(restored.task.max_total_tokens(), Some(32_000));
    assert_eq!(restored.task.reasoning_effort(), task.reasoning_effort());
    assert_eq!(
        restored.task.persistence(),
        SubagentPersistencePolicy::Ephemeral
    );

    let locked_down = state
        .agents
        .get(&SubagentId::new("agent-14").expect("id"))
        .expect("bad forbidden agent hydrated fail-closed");
    assert!(locked_down.task.read_scope().is_empty());
    assert!(locked_down.task.write_scope().is_empty());
    assert_eq!(locked_down.task.forbidden_paths(), &[PathBuf::from(".")]);
    assert!(!locked_down.task.max_model_turns_is_explicit());
}

#[tokio::test(flavor = "current_thread")]
async fn cold_wake_clamps_restored_task_to_tightened_parent_capabilities() {
    struct CapturingWakeFactory {
        captured: Arc<StdMutex<Option<ChildRuntimeInput>>>,
    }
    impl ChildRuntimeFactory for CapturingWakeFactory {
        fn build_child(&self, input: ChildRuntimeInput) -> Result<Runtime, crate::RuntimeError> {
            *self.captured.lock().expect("lock") = Some(input.clone());
            let provider = Arc::new(FakeModelProvider::new(vec![Ok(completed_text(
                "Cold-woken reply",
            ))]));
            Runtime::builder(input.session_id)
                .model_provider(provider, ModelName::new("test-model").expect("model"))
                .task_anchor(input.task_anchor)
                .build()
        }
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let captured = Arc::new(StdMutex::new(None));
    let parent_id = SessionId::new("tightened-parent").expect("session");
    let manager = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::new(2, 1).expect("config"),
        Arc::new(CapturingWakeFactory {
            captured: Arc::clone(&captured),
        }),
    );
    manager.attach_child_session_store(store.subagents_store(&parent_id));
    manager.attach_parent_capabilities(
        vec![ToolName::new("read_file").expect("tool")],
        ChildWorkspaceScope {
            read_scope: vec![PathBuf::from("crates/foo")],
            write_scope: Vec::new(),
            forbidden_paths: vec![PathBuf::from("crates/foo/secret")],
            working_dir: None,
        },
    );

    let old_task = SubagentTaskSpec::new("Original broad task", 10)
        .expect("task")
        .with_allowed_tools([
            ToolName::new("read_file").expect("tool"),
            ToolName::new("run_process").expect("tool"),
        ])
        .with_read_scope([PathBuf::from(".")])
        .expect("read scope")
        .with_write_scope([PathBuf::from("crates")])
        .expect("write scope")
        .with_forbidden_paths([PathBuf::from(".git")])
        .expect("forbidden");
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

    let output = manager
        .send_message_with_options(
            &agent_id,
            "Continue safely".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("cold wake succeeds");
    assert_eq!(output.outcome, SendSubagentMessageOutcome::Woken);
    let _ = manager
        .wait(
            std::slice::from_ref(&agent_id),
            WaitMode::All,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("wait completes");

    let input = captured
        .lock()
        .expect("lock")
        .clone()
        .expect("factory received cold-wake input");
    assert_eq!(
        input.allowed_tools,
        vec![ToolName::new("read_file").expect("tool")],
        "cold wake must intersect restored allowed_tools with tightened parent"
    );
    assert_eq!(
        input.workspace_scope.read_scope(),
        &[PathBuf::from("crates/foo")]
    );
    assert!(input.workspace_scope.write_scope().is_empty());
    assert_eq!(
        input.workspace_scope.forbidden_paths(),
        &[PathBuf::from(".git"), PathBuf::from("crates/foo/secret")]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn ephemeral_subagent_skips_disk_journal_allows_hot_wake_rejects_cold_wake_and_advances_activity_epoch()
 {
    struct TwoTurnFactory {
        provider: Arc<dyn ModelProvider>,
    }
    impl ChildRuntimeFactory for TwoTurnFactory {
        fn build_child(&self, input: ChildRuntimeInput) -> Result<Runtime, crate::RuntimeError> {
            let mut builder = Runtime::builder(input.session_id)
                .model_provider(
                    Arc::clone(&self.provider),
                    ModelName::new("test-model").expect("model"),
                )
                .task_anchor(input.task_anchor);
            if let Some(store) = input.session_store {
                builder = builder.session_store(store);
            }
            builder.build()
        }
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let parent_id = SessionId::new("ephemeral-parent").expect("session");
    let child_store = store.subagents_store(&parent_id);

    let provider = Arc::new(FakeModelProvider::new(vec![
        Ok(completed_text("Turn 1 done.")),
        Ok(completed_text("Hot wake turn 2 done.")),
    ]));
    let hub = Arc::new(SubagentActivityHub::new());
    let manager = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::new(2, 1).expect("config"),
        Arc::new(TwoTurnFactory { provider }),
    );
    manager.attach_child_session_store(child_store.clone());
    manager.attach_activity_hub(Arc::clone(&hub));

    let spawned = manager
        .spawn(
            vec![
                SubagentTaskSpec::new("Ephemeral probe", 4)
                    .expect("task")
                    .with_persistence(SubagentPersistencePolicy::Ephemeral),
            ],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn");
    let agent_id = spawned.spawned[0].agent_id.clone();
    let waited1 = manager
        .wait(
            std::slice::from_ref(&agent_id),
            WaitMode::All,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("wait turn 1");
    assert_eq!(waited1.agents[0].status, SubagentStatusLabel::Completed);
    assert_eq!(hub.current()[0].run_epoch, 1);
    assert_eq!(hub.current()[0].phase, SubagentActivityPhase::Completed);

    // Ephemeral child must NOT write any on-disk subagents/<agent_id> directory.
    let subagents_dir = temp.path().join(parent_id.as_str()).join("subagents");
    assert!(
        !subagents_dir.exists(),
        "ephemeral child must not create child journal directory on disk"
    );

    // Hot wake while parent is alive succeeds and advances activity hub to epoch 2.
    let hot_wake = manager
        .send_message_with_options(
            &agent_id,
            "Follow up while hot".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("hot wake");
    assert_eq!(hot_wake.outcome, SendSubagentMessageOutcome::Woken);
    let waited2 = manager
        .wait(
            std::slice::from_ref(&agent_id),
            WaitMode::All,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("wait turn 2");
    assert_eq!(waited2.agents[0].status, SubagentStatusLabel::Completed);
    assert_eq!(hub.current()[0].run_epoch, 2);
    assert_eq!(hub.current()[0].phase, SubagentActivityPhase::Completed);

    // Capture persisted parent registry record and simulate parent restart.
    let persisted_record = {
        let state = manager.state.lock().await;
        PersistedSubagentRecord::from_managed(state.agents.get(&agent_id).expect("agent"))
    };
    let restarted = SubagentManager::new(
        parent_id,
        SubagentConfig::new(2, 1).expect("config"),
        Arc::new(FakeChildFactory::new()),
    );
    restarted.attach_child_session_store(child_store);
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
    assert!(
        cold_wake.message.contains("ephemeral"),
        "cold wake rejection must explain ephemeral policy: {}",
        cold_wake.message
    );
    let inspected = restarted
        .inspect(&agent_id)
        .await
        .expect("parent registry entry still inspectable");
    assert!(inspected.transcript.is_empty());
}
