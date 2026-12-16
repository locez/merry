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

    let state = manager.inner.state.lock().await;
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
    let task = SubagentTaskSpec::new("Audit crate contracts", Some(24))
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
    let implicit_task = SubagentTaskSpec::new("Implicit budget", Some(80))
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
    let held_guard = manager.inner.state.lock().await;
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
    let state = manager.inner.state.lock().await;
    let restored = state.agents.get(&agent_id).expect("restored agent exists");
    assert_eq!(restored.task.max_model_turns(), Some(24));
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
        captured: Arc<StdMutex<Option<ChildAgentInput>>>,
    }
    impl ChildAgentFactory for CapturingWakeFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, crate::RuntimeError> {
            *self.captured.lock().expect("lock") = Some(input.clone());
            let provider = Arc::new(FakeModelProvider::new(vec![Ok(completed_text(
                "Cold-woken reply",
            ))]));
            Runtime::builder(input.session_id)
                .model_provider(provider, ModelName::new("test-model").expect("model"))
                .task_anchor(input.task_anchor)
                .build()
                .map(wrap_child_agent)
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
    let _parent = Runtime::builder(parent_id.clone())
        .session_store(store.clone())
        .register_tool(crate::subagent::test_support::noop_read_only_tool(
            ToolName::new("read_file").expect("tool"),
        ))
        .subagent_parent_scope(ChildWorkspaceScope {
            read_scope: vec![PathBuf::from("crates/foo")],
            write_scope: Vec::new(),
            forbidden_paths: vec![PathBuf::from("crates/foo/secret")],
            working_dir: None,
        })
        .subagent_manager(manager.clone())
        .build()
        .expect("parent runtime should build");

    let old_task = SubagentTaskSpec::new("Original broad task", Some(10))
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
    impl ChildAgentFactory for TwoTurnFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, crate::RuntimeError> {
            let mut builder = Runtime::builder(input.session_id)
                .model_provider(
                    Arc::clone(&self.provider),
                    ModelName::new("test-model").expect("model"),
                )
                .task_anchor(input.task_anchor);
            if let Some(store) = input.session_store {
                builder = builder.session_store(store);
            }
            builder.build().map(wrap_child_agent)
        }
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let parent_id = SessionId::new("ephemeral-parent").expect("session");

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
    let _parent = Runtime::builder(parent_id.clone())
        .session_store(store.clone())
        .subagent_activity_hub(Arc::clone(&hub))
        .subagent_manager(manager.clone())
        .build()
        .expect("parent runtime should build");

    let spawned = manager
        .spawn(
            vec![
                SubagentTaskSpec::new("Ephemeral probe", Some(4))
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
        let state = manager.inner.state.lock().await;
        PersistedSubagentRecord::from_managed(state.agents.get(&agent_id).expect("agent"))
    };
    let restarted = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::new(2, 1).expect("config"),
        Arc::new(FakeChildFactory::new()),
    );
    let _restarted_parent = Runtime::builder(parent_id)
        .session_store(store)
        .subagent_manager(restarted.clone())
        .build()
        .expect("restarted parent runtime should build");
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

struct BlockingChildFactory {
    entered_tx: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release_rx: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    provider: Arc<FakeModelProvider>,
}

impl BlockingChildFactory {
    fn new(
        provider: Arc<FakeModelProvider>,
    ) -> (
        Self,
        tokio::sync::oneshot::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        (
            Self {
                entered_tx: std::sync::Mutex::new(Some(entered_tx)),
                release_rx: std::sync::Mutex::new(Some(release_rx)),
                provider,
            },
            entered_rx,
            release_tx,
        )
    }
}

impl ChildAgentFactory for BlockingChildFactory {
    fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
        if let Some(tx) = self.entered_tx.lock().expect("lock").take() {
            let _ = tx.send(());
        }
        if let Some(rx) = self.release_rx.lock().expect("lock").take() {
            let _ = rx.recv();
        }
        Runtime::builder(input.session_id)
            .model_provider(
                Arc::clone(&self.provider) as Arc<dyn merry_llm::ModelProvider>,
                ModelName::new("blocking-child").expect("valid model"),
            )
            .build()
            .map(wrap_child_agent)
    }
}

#[tokio::test(flavor = "current_thread")]
async fn blocker3_cancel_during_cold_wake_does_not_resurrect_child() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let parent_id = SessionId::new("blocker3-cancel-parent").expect("id");
    let agent_id = SubagentId::new("agent-1").expect("id");
    let task_id = SubagentTaskId::new("task-1").expect("id");
    let child_provider = Arc::new(FakeModelProvider::new(vec![Ok(completed_text(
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
        task_id,
        SubagentTaskSpec::new("Persisted child", Some(4))
            .expect("task")
            .with_persistence(SubagentPersistencePolicy::InheritParent),
        SubagentStatusLabel::Completed,
        "done previously",
    );
    let record = PersistedSubagentRecord::from_managed(&managed);
    manager.hydrate_persisted(vec![record]).expect("hydrate");

    let wake_manager = manager.clone();
    let wake_agent_id = agent_id.clone();
    let wake_task = tokio::spawn(async move {
        wake_manager
            .send_message_with_options(
                &wake_agent_id,
                "Cold wake follow-up".to_owned(),
                SendSubagentMessageOptions::default(),
            )
            .await
    });

    tokio::time::timeout(Duration::from_secs(5), entered_rx)
        .await
        .expect("factory entered")
        .expect("entered channel open");

    // Cancel while cold-wake is awaiting factory build off the async pool.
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
    assert!(
        state.handles.is_empty(),
        "cancelled cold-wake must not spawn or leak any task handle"
    );
    assert_eq!(
        state.agents.get(&agent_id).expect("agent").status,
        SubagentStatusLabel::Cancelled
    );
    assert_eq!(
        child_provider.recorded_requests().len(),
        0,
        "cancelled cold-wake must not execute any model step"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn blocker3_shutdown_during_start_child_leaks_zero_handles() {
    let parent_id = SessionId::new("blocker3-shutdown-parent").expect("id");
    let child_provider = Arc::new(FakeModelProvider::new(vec![Ok(completed_text(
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

    let spawn_manager = manager.clone();
    let spawn_task = tokio::spawn(async move {
        spawn_manager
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
        .expect("entered channel open");

    // Shutdown while start_child is awaiting factory build.
    manager.shutdown().await;
    release_tx.send(()).expect("release factory");

    let spawn_result = tokio::time::timeout(Duration::from_secs(5), spawn_task)
        .await
        .expect("spawn finishes")
        .expect("join ok")
        .expect("spawn returns ok");
    assert_eq!(spawn_result.spawned.len(), 1);
    let agent_id = spawn_result.spawned[0].agent_id.clone();

    let state = manager.inner.state.lock().await;
    assert!(
        state.handles.is_empty(),
        "shutdown during start_child must leak zero task handles"
    );
    assert_eq!(
        state.agents.get(&agent_id).expect("agent").status,
        SubagentStatusLabel::Cancelled
    );
    assert_eq!(
        child_provider.recorded_requests().len(),
        0,
        "child cancelled by shutdown must not execute any model step"
    );
}
