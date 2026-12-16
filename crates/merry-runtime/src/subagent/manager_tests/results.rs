use super::*;
use crate::subagent::{
    activity::SubagentActivityReducer,
    child::{ChildLoopLaunch, finish_child_with_status},
    manager_helpers::{error_info, generation_config_for_child_task_with_parent},
};
use merry_core::ErrorInfo;

#[tokio::test(flavor = "current_thread")]
async fn manager_wait_returns_compact_statuses() {
    let factory = Arc::new(FakeChildFactory::new());
    let manager = SubagentManager::new(
        SessionId::new("parent").expect("valid id"),
        SubagentConfig::default(),
        factory,
    );
    let output = manager
        .spawn(
            vec![SubagentTaskSpec::new("Complete task.", Some(1)).expect("valid")],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("spawn should succeed");
    let agent_id = output.spawned[0].agent_id.clone();

    let wait = manager
        .wait(&[agent_id], WaitMode::All, Some(Duration::from_millis(10)))
        .await
        .expect("wait should return status");

    assert_eq!(wait.agents.len(), 1);
    assert!(matches!(
        wait.agents[0].status,
        SubagentStatusLabel::Completed | SubagentStatusLabel::Failed | SubagentStatusLabel::Running
    ));
    assert!(wait.agents[0].summary.len() < 256);
    assert!(wait.agents[0].output_paths.len() <= 1);
}

#[tokio::test(flavor = "current_thread")]
async fn completed_child_has_no_output_paths_until_artifact_handoff_exists() {
    let manager = SubagentManager::new(
        SessionId::new("parent").expect("valid id"),
        SubagentConfig::default(),
        Arc::new(FakeChildFactory::new()),
    );
    let output = manager
        .spawn(
            vec![SubagentTaskSpec::new("Complete without artifact.", Some(1)).expect("valid")],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("spawn should succeed");
    let agent_id = output.spawned[0].agent_id.clone();

    let wait = manager
        .wait(
            std::slice::from_ref(&agent_id),
            WaitMode::All,
            Some(Duration::from_millis(100)),
        )
        .await
        .expect("wait should return terminal child");

    assert_eq!(wait.agents[0].status, SubagentStatusLabel::Completed);
    assert!(wait.agents[0].output_paths.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn completed_child_reports_explicit_result_and_changed_paths() {
    let manager = SubagentManager::new(
        SessionId::new("parent").expect("valid id"),
        SubagentConfig::default(),
        Arc::new(ReportingChildFactory),
    );
    let output = manager
        .spawn(
            vec![SubagentTaskSpec::new("Patch the status file.", Some(4)).expect("valid")],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("spawn should succeed");
    let agent_id = output.spawned[0].agent_id.clone();

    let wait = manager
        .wait(
            std::slice::from_ref(&agent_id),
            WaitMode::All,
            Some(Duration::from_millis(100)),
        )
        .await
        .expect("wait should return terminal child");

    assert_eq!(wait.agents[0].status, SubagentStatusLabel::Completed);
    assert_eq!(wait.agents[0].summary, "child completed");
    assert_eq!(
        wait.agents[0]
            .result
            .as_ref()
            .map(|result| result.conclusion.as_str()),
        Some("Patched subagent-output.txt to status: done.")
    );
    assert_eq!(
        wait.agents[0].changed_paths,
        vec!["subagent-output.txt".to_owned()]
    );
    assert!(wait.agents[0].output_paths.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn child_model_request_uses_task_reasoning_effort() {
    let factory = Arc::new(RecordingModelChildFactory::new());
    let activity_hub = Arc::new(SubagentActivityHub::new());
    let parent_id = SessionId::new("parent").expect("valid id");
    let manager = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::default(),
        factory.clone(),
    );
    let _parent = Runtime::builder(parent_id)
        .subagent_activity_hub(activity_hub)
        .subagent_manager(manager.clone())
        .build()
        .expect("parent runtime should build");
    let task = SubagentTaskSpec::new("Run a cheap child task.", Some(1))
        .expect("valid task")
        .with_reasoning_effort(Some(
            ReasoningEffort::new("low").expect("valid reasoning effort"),
        ));
    let output = manager
        .spawn(vec![task], Some(1), CancellationToken::new())
        .await
        .expect("spawn should succeed");
    let agent_id = output.spawned[0].agent_id.clone();

    manager
        .wait(
            std::slice::from_ref(&agent_id),
            WaitMode::All,
            Some(Duration::from_millis(100)),
        )
        .await
        .expect("child should complete");
    let requests = factory.recorded_requests();

    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0]
            .generation()
            .reasoning_effort()
            .map(|effort| effort.as_str()),
        Some("low")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn child_model_request_omits_reasoning_effort_when_task_does_not_set_it() {
    let factory = Arc::new(RecordingModelChildFactory::new());
    let manager = SubagentManager::new(
        SessionId::new("parent").expect("valid id"),
        SubagentConfig::default(),
        factory.clone(),
    );
    let output = manager
        .spawn(
            vec![SubagentTaskSpec::new("Run a default child task.", Some(1)).expect("valid task")],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("spawn should succeed");
    let agent_id = output.spawned[0].agent_id.clone();

    manager
        .wait(
            std::slice::from_ref(&agent_id),
            WaitMode::All,
            Some(Duration::from_millis(100)),
        )
        .await
        .expect("child should complete");
    let requests = factory.recorded_requests();

    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].generation().reasoning_effort(), None);
}

#[tokio::test(flavor = "current_thread")]
async fn manager_cancel_marks_selected_children_cancelled() {
    let factory = Arc::new(FakeChildFactory::new());
    let manager = SubagentManager::new(
        SessionId::new("parent").expect("valid id"),
        SubagentConfig::new(1, 1).expect("valid config"),
        factory,
    );
    let output = manager
        .spawn(
            vec![
                SubagentTaskSpec::new("Cancel this task.", Some(2)).expect("valid"),
                SubagentTaskSpec::new("Leave this task queued.", Some(2)).expect("valid"),
            ],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("spawn should succeed");

    let cancelled_id = output.spawned[0].agent_id.clone();
    let untouched_id = output.spawned[1].agent_id.clone();
    let cancelled = manager
        .cancel(std::slice::from_ref(&cancelled_id))
        .await
        .expect("cancel should return selected status");
    let snapshot = manager.snapshot().await;

    assert_eq!(cancelled.agents.len(), 1);
    assert_eq!(cancelled.agents[0].status, SubagentStatusLabel::Cancelled);
    assert_eq!(
        snapshot
            .iter()
            .find(|agent| agent.agent_id == cancelled_id)
            .expect("cancelled child remains in snapshot")
            .status,
        SubagentStatusLabel::Cancelled
    );
    assert_ne!(
        snapshot
            .iter()
            .find(|agent| agent.agent_id == untouched_id)
            .expect("untouched child remains in snapshot")
            .status,
        SubagentStatusLabel::Cancelled
    );
}

#[tokio::test(flavor = "current_thread")]
async fn manager_cancel_cancels_selected_child_token() {
    let factory = Arc::new(FakeChildFactory::new());
    let manager = SubagentManager::new(
        SessionId::new("parent").expect("valid id"),
        SubagentConfig::default(),
        factory,
    );
    let output = manager
        .spawn(
            vec![SubagentTaskSpec::new("Cancel token.", Some(2)).expect("valid")],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("spawn should succeed");
    let agent_id = output.spawned[0].agent_id.clone();
    let token = manager
        .cancellation_token_for_test(&agent_id)
        .await
        .expect("managed token exists");

    manager
        .cancel(&[agent_id])
        .await
        .expect("cancel should succeed");

    assert!(token.is_cancelled());
}

#[tokio::test(flavor = "current_thread")]
async fn manager_cancel_does_not_rewrite_terminal_children() {
    let factory = Arc::new(FakeChildFactory::new());
    let manager = SubagentManager::new(
        SessionId::new("parent").expect("valid id"),
        SubagentConfig::default(),
        factory,
    );
    let output = manager
        .spawn(
            vec![SubagentTaskSpec::new("Complete then cancel.", Some(1)).expect("valid")],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("spawn should succeed");
    let agent_id = output.spawned[0].agent_id.clone();

    manager
        .wait(
            std::slice::from_ref(&agent_id),
            WaitMode::All,
            Some(Duration::from_millis(100)),
        )
        .await
        .expect("wait should complete");
    let cancelled = manager
        .cancel(std::slice::from_ref(&agent_id))
        .await
        .expect("cancel should return selected terminal status");

    assert_eq!(cancelled.agents.len(), 1);
    assert_ne!(cancelled.agents[0].status, SubagentStatusLabel::Cancelled);
}

#[tokio::test(flavor = "current_thread")]
async fn cancelled_child_completion_does_not_overwrite_parent_cancellation() {
    let factory = Arc::new(FakeChildFactory::new());
    let manager = SubagentManager::new(
        SessionId::new("parent").expect("valid id"),
        SubagentConfig::default(),
        factory,
    );
    let output = manager
        .spawn(
            vec![SubagentTaskSpec::new("Cancel before loop settles.", Some(2)).expect("valid")],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("spawn should succeed");
    let agent_id = output.spawned[0].agent_id.clone();

    manager
        .cancel(std::slice::from_ref(&agent_id))
        .await
        .expect("cancel should succeed");
    tokio::task::yield_now().await;
    let snapshot = manager.snapshot().await;

    assert_eq!(
        snapshot
            .iter()
            .find(|agent| agent.agent_id == agent_id)
            .expect("child remains in snapshot")
            .status,
        SubagentStatusLabel::Cancelled
    );
}

#[tokio::test(flavor = "current_thread")]
async fn cancelled_child_start_failure_handler_does_not_overwrite_parent_cancellation() {
    let manager = SubagentManager::new(
        SessionId::new("parent").expect("valid id"),
        SubagentConfig::default(),
        Arc::new(FakeChildFactory::new()),
    );
    let output = manager
        .spawn(
            vec![
                SubagentTaskSpec::new("Cancel before start failure handler.", Some(2))
                    .expect("valid"),
            ],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("spawn should succeed");
    let agent_id = output.spawned[0].agent_id.clone();

    manager
        .cancel(std::slice::from_ref(&agent_id))
        .await
        .expect("cancel should succeed");
    manager
        .mark_failed_and_schedule(
            &agent_id,
            1,
            "child runtime start failed",
            error_info(
                "subagent_start_error",
                "synthetic failure after cancellation",
            ),
        )
        .await;
    let snapshot = manager.snapshot().await;

    assert_eq!(
        snapshot
            .iter()
            .find(|agent| agent.agent_id == agent_id)
            .expect("child remains in snapshot")
            .status,
        SubagentStatusLabel::Cancelled
    );
}

pub(super) fn test_managed_subagent(
    agent_id: SubagentId,
    task_id: SubagentTaskId,
    task: SubagentTaskSpec,
    status: SubagentStatusLabel,
    summary: &str,
) -> ManagedSubagent {
    let task_anchor = TaskAnchor::new(task.task()).expect("valid task anchor");
    ManagedSubagent {
        batch_id: 1,
        agent_id,
        task_id,
        task,
        task_anchor,
        status,
        summary: summary.to_owned(),
        result: None,
        output_paths: Vec::new(),
        changed_paths: Vec::new(),
        diagnostics: None,
        cancellation_token: CancellationToken::new(),
        completion_notification_acknowledged: false,
        agent: None,
        run_state: crate::subagent::manager::ChildRunState::PendingStart,
        generation_config: None,
        inherits_parent_primary_model: true,
        pinned_reasoning_effort: None,
        synced_parent_settings_epoch: 0,
        event_tx: tokio::sync::broadcast::channel(16).0,
        pending_queued_messages: VecDeque::new(),
        started_at: None,
        turns_used: 0,
        tool_calls: 0,
        elapsed_ms: 0,
        usage: None,
        raw_output_bytes: 0,
        run_epoch: 1,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn startup_error_after_terminal_claim_does_not_republish_terminal_activity() {
    let hub = Arc::new(SubagentActivityHub::new());
    let parent_id = SessionId::new("startup-error-terminal-race").expect("valid session id");
    let manager = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::default(),
        Arc::new(FakeChildFactory::new()),
    );
    let _parent = Runtime::builder(parent_id)
        .subagent_activity_hub(Arc::clone(&hub))
        .subagent_manager(manager.clone())
        .build()
        .expect("parent runtime should build");

    let task =
        SubagentTaskSpec::new("Fail after parent cancellation.", Some(1)).expect("valid task");
    let task_anchor = TaskAnchor::new(task.task()).expect("valid task anchor");
    let agent_id = SubagentId::new("agent-terminal-race").expect("valid agent id");
    let task_id = SubagentTaskId::new("task-terminal-race").expect("valid task id");
    let cancellation_token = CancellationToken::new();
    {
        let mut state = manager.inner.state.lock().await;
        state
            .batches
            .insert(1, SubagentBatch { max_concurrency: 1 });
        let mut managed = test_managed_subagent(
            agent_id.clone(),
            task_id.clone(),
            task.clone(),
            SubagentStatusLabel::Running,
            "child running",
        );
        managed.cancellation_token = cancellation_token.clone();
        state.agents.insert(agent_id.clone(), managed);
    }

    manager
        .cancel(std::slice::from_ref(&agent_id))
        .await
        .expect("parent cancellation should succeed");
    assert_eq!(
        hub.published_phases(),
        vec![merry_core::SubagentActivityPhase::Cancelled]
    );

    let runtime = Runtime::builder(
        SessionId::new("startup-error-terminal-child").expect("valid child session id"),
    )
    .task_anchor(task_anchor.clone())
    .build()
    .expect("child runtime should build");
    let generation_config = generation_config_for_child_task_with_parent(
        &task,
        &merry_llm::GenerationConfig::default(),
    );
    let launch = ChildLoopLaunch {
        agent_id: agent_id.clone(),
        task_id: task_id.clone(),
        run_epoch: 1,
        prompt: task.task().to_owned(),
        task,
        token: cancellation_token,
        agent: wrap_child_agent(runtime),
        generation_config,
        activity_hub: Some(Arc::clone(&hub)),
        event_tx: tokio::sync::broadcast::channel(16).0,
    };
    let mut reducer = SubagentActivityReducer::new(agent_id.clone(), task_id, 1);

    finish_child_with_status(
        manager.clone(),
        &launch,
        &mut reducer,
        SubagentStatusLabel::Failed,
        "child startup failed",
        error_info("subagent_start_error", "synthetic startup failure"),
    )
    .await;

    assert_eq!(
        hub.published_phases(),
        vec![merry_core::SubagentActivityPhase::Cancelled]
    );
    assert_eq!(
        manager
            .snapshot()
            .await
            .into_iter()
            .find(|agent| agent.agent_id == agent_id)
            .expect("terminal child remains tracked")
            .status,
        SubagentStatusLabel::Cancelled
    );
}

#[tokio::test(flavor = "current_thread")]
async fn manager_wait_without_timeout_observes_status_changed_before_await() {
    let manager = SubagentManager::new(
        SessionId::new("parent").expect("valid id"),
        SubagentConfig::default(),
        Arc::new(FakeChildFactory::new()),
    );
    let output = manager
        .spawn(
            vec![SubagentTaskSpec::new("Already complete before wait.", Some(1)).expect("valid")],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("spawn should succeed");
    let agent_id = output.spawned[0].agent_id.clone();

    loop {
        let snapshot = manager.snapshot().await;
        if snapshot
            .iter()
            .any(|agent| agent.agent_id == agent_id && agent.status.is_terminal())
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    let wait = tokio::time::timeout(
        Duration::from_millis(100),
        manager.wait(std::slice::from_ref(&agent_id), WaitMode::All, None),
    )
    .await
    .expect("wait should not hang after prior completion")
    .expect("wait should succeed");

    assert_eq!(wait.agents.len(), 1);
    assert!(wait.agents[0].status.is_terminal());
}

#[tokio::test(flavor = "current_thread")]
async fn runtime_builder_stores_manager_and_runtime_returns_subagent_snapshot() {
    let manager = SubagentManager::new(
        SessionId::new("parent").expect("valid id"),
        SubagentConfig::default(),
        Arc::new(FakeChildFactory::new()),
    );
    manager
        .spawn(
            vec![SubagentTaskSpec::new("Snapshot task.", Some(1)).expect("valid")],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("spawn should succeed");

    let runtime = Runtime::builder(SessionId::new("parent").expect("valid id"))
        .subagent_manager(manager)
        .build()
        .expect("runtime builds");
    let snapshot = runtime
        .subagent_snapshot()
        .await
        .expect("manager snapshot is present");

    assert_eq!(snapshot.len(), 1);
    assert!(matches!(
        snapshot[0].status,
        SubagentStatusLabel::Running | SubagentStatusLabel::Completed
    ));
}

#[test]
fn max_model_turns_result_is_exposed_as_recoverable_blocked_child() {
    let task = SubagentTaskSpec::new("Continue the implementation.", Some(40)).expect("valid task");
    let agent_id = SubagentId::new("agent-budget-blocked").expect("valid agent id");
    let task_id = SubagentTaskId::new("task-budget-blocked").expect("valid task id");
    let mut agent = test_managed_subagent(
        agent_id,
        task_id,
        task,
        SubagentStatusLabel::Running,
        "child running",
    );
    let result = AgentTurnResult::new(
        AgentLoopStatus::Blocked {
            reason: AgentLoopBlockedReason::MaxModelTurnsReached {
                max_model_turns: 40,
            },
        },
        Vec::new(),
        40,
        None,
        None,
        None,
    );

    apply_loop_result(&mut agent, &result, &ChildLoopProjection::default());

    assert_eq!(agent.status, SubagentStatusLabel::Blocked);
    assert_eq!(
        agent.diagnostics.as_ref().map(ErrorInfo::code),
        Some("subagent_max_model_turns_reached")
    );
    let diagnostic = agent.diagnostics.as_ref().expect("blocked diagnostic");
    assert!(diagnostic.message().contains("send_subagent_message"));
    assert!(diagnostic.message().contains("message=..."));
    assert!(!diagnostic.message().contains("extra_model_turns"));
}

#[test]
fn blocked_reasons_map_to_dedicated_subagent_diagnostics_and_summaries() {
    let cases = [
        (
            AgentLoopBlockedReason::ActiveTimeout {
                timeout_secs: 30,
                elapsed_wall_secs: 45,
            },
            "subagent_active_timeout",
            "30s active",
        ),
        (
            AgentLoopBlockedReason::WaitTimeout {
                wall_timeout_secs: 1800,
            },
            "subagent_wait_timeout",
            "1800s",
        ),
        (
            AgentLoopBlockedReason::TokenBudgetExceeded {
                used_tokens: 1500,
                max_total_tokens: 1000,
            },
            "subagent_token_budget_exceeded",
            "1500/1000",
        ),
        (
            AgentLoopBlockedReason::Interrupted {
                reason: crate::InterruptReason::ParentRedirect,
            },
            "subagent_interrupted",
            "parent_redirect",
        ),
    ];

    for (reason, expected_code, expected_summary_fragment) in cases {
        let task = SubagentTaskSpec::new("Test blocked projection.", Some(10)).expect("valid task");
        let mut agent = test_managed_subagent(
            SubagentId::new("agent-proj").expect("valid"),
            SubagentTaskId::new("task-proj").expect("valid"),
            task,
            SubagentStatusLabel::Running,
            "running",
        );
        let result = AgentTurnResult::new(
            AgentLoopStatus::Blocked { reason },
            Vec::new(),
            3,
            None,
            None,
            None,
        );
        apply_loop_result(&mut agent, &result, &ChildLoopProjection::default());
        assert_eq!(agent.status, SubagentStatusLabel::Blocked);
        assert_eq!(
            agent.diagnostics.as_ref().map(ErrorInfo::code),
            Some(expected_code)
        );
        assert!(
            agent.summary.contains(expected_summary_fragment),
            "expected summary {:?} to contain {:?}",
            agent.summary,
            expected_summary_fragment
        );
        assert!(
            !agent.summary.contains("child blocked:"),
            "summary must use dedicated wording instead of Debug fallback: {:?}",
            agent.summary
        );
    }
}
