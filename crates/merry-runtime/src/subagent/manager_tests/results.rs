use super::*;
use crate::subagent::{
    activity::SubagentActivityReducer,
    child::{ChildLoopLaunch, finish_child_with_status},
    manager_helpers::{error_info, generation_config_for_child_task_with_parent},
};
use merry_core::ErrorInfo;
use serde_json::json;

fn default_manager() -> SubagentManager {
    SubagentManager::new(
        SessionId::new("parent").expect("valid id"),
        SubagentConfig::default(),
        Arc::new(CountingChildFactory::new()),
    )
}

#[tokio::test(flavor = "current_thread")]
async fn manager_wait_returns_compact_statuses() {
    let manager = default_manager();
    let output = manager
        .spawn(
            vec![SubagentTaskSpec::new("Complete task.", Some(1)).expect("valid")],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("spawn succeeds");
    let wait = manager
        .wait(
            &[output.spawned[0].agent_id.clone()],
            WaitMode::All,
            Some(Duration::from_millis(10)),
        )
        .await
        .expect("wait returns status");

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
    let manager = default_manager();
    let (_, status) = spawn_and_wait_one(
        &manager,
        SubagentTaskSpec::new("Complete without artifact.", Some(1)).expect("valid"),
    )
    .await;
    assert_eq!(status.status, SubagentStatusLabel::Completed);
    assert!(status.output_paths.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn completed_child_reports_explicit_result_and_changed_paths() {
    let provider = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(tool_call_event(
            "call-child-patch",
            "apply_patch",
            json!({}),
        ))],
        vec![Ok(text_event(
            "Patched subagent-output.txt to status: done.",
        ))],
    ]));
    let manager = SubagentManager::new(
        SessionId::new("parent").expect("valid id"),
        SubagentConfig::default(),
        Arc::new(
            ProviderChildFactory::new(provider)
                .with_tool(fake_apply_patch_tool("subagent-output.txt")),
        ),
    );
    let (_, status) = spawn_and_wait_one(
        &manager,
        SubagentTaskSpec::new("Patch the status file.", Some(4)).expect("valid"),
    )
    .await;

    assert_eq!(status.status, SubagentStatusLabel::Completed);
    assert_eq!(status.summary, "child completed");
    assert_eq!(
        status.result.as_ref().map(|r| r.conclusion.as_str()),
        Some("Patched subagent-output.txt to status: done.")
    );
    assert_eq!(status.changed_paths, vec!["subagent-output.txt".to_owned()]);
    assert!(status.output_paths.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn child_model_request_uses_task_reasoning_effort() {
    let provider = Arc::new(FakeModelProvider::new(vec![Ok(text_event("child done"))]));
    let parent_id = SessionId::new("parent").expect("valid id");
    let manager = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::default(),
        Arc::new(ProviderChildFactory::new(provider.clone())),
    );
    let _parent = Runtime::builder(parent_id)
        .subagent_activity_hub(Arc::new(SubagentActivityHub::new()))
        .subagent_manager(manager.clone())
        .build()
        .expect("parent builds");
    let task = SubagentTaskSpec::new("Run a cheap child task.", Some(1))
        .expect("valid task")
        .with_reasoning_effort(Some(ReasoningEffort::new("low").expect("effort")));
    let _ = spawn_and_wait_one(&manager, task).await;

    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0]
            .generation()
            .reasoning_effort()
            .map(|e| e.as_str()),
        Some("low")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn child_model_request_omits_reasoning_effort_when_task_does_not_set_it() {
    let provider = Arc::new(FakeModelProvider::new(vec![Ok(text_event("child done"))]));
    let manager = SubagentManager::new(
        SessionId::new("parent").expect("valid id"),
        SubagentConfig::default(),
        Arc::new(ProviderChildFactory::new(provider.clone())),
    );
    let _ = spawn_and_wait_one(
        &manager,
        SubagentTaskSpec::new("Run a default child task.", Some(1)).expect("valid task"),
    )
    .await;

    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].generation().reasoning_effort(), None);
}

#[tokio::test(flavor = "current_thread")]
async fn manager_cancel_marks_selected_children_cancelled() {
    let manager = SubagentManager::new(
        SessionId::new("parent").expect("valid id"),
        SubagentConfig::new(1, 1).expect("valid config"),
        Arc::new(CountingChildFactory::new()),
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
        .expect("spawn succeeds");
    let (cancelled_id, untouched_id) = (
        output.spawned[0].agent_id.clone(),
        output.spawned[1].agent_id.clone(),
    );

    let cancelled = manager
        .cancel(std::slice::from_ref(&cancelled_id))
        .await
        .expect("cancel returns selected status");
    let snapshot = manager.snapshot().await;

    assert_eq!(cancelled.agents.len(), 1);
    assert_eq!(cancelled.agents[0].status, SubagentStatusLabel::Cancelled);
    assert_eq!(
        snapshot
            .iter()
            .find(|a| a.agent_id == cancelled_id)
            .expect("c")
            .status,
        SubagentStatusLabel::Cancelled
    );
    assert_ne!(
        snapshot
            .iter()
            .find(|a| a.agent_id == untouched_id)
            .expect("u")
            .status,
        SubagentStatusLabel::Cancelled
    );
}

#[tokio::test(flavor = "current_thread")]
async fn manager_cancel_cancels_selected_child_token() {
    let manager = default_manager();
    let agent_id = manager
        .spawn(
            vec![SubagentTaskSpec::new("Cancel token.", Some(2)).expect("valid")],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("spawn")
        .spawned[0]
        .agent_id
        .clone();
    let token = manager
        .cancellation_token_for_test(&agent_id)
        .await
        .expect("managed token exists");
    manager.cancel(&[agent_id]).await.expect("cancel succeeds");
    assert!(token.is_cancelled());
}

#[tokio::test(flavor = "current_thread")]
async fn manager_cancel_does_not_rewrite_terminal_children() {
    let manager = default_manager();
    let (agent_id, _) = spawn_and_wait_one(
        &manager,
        SubagentTaskSpec::new("Complete then cancel.", Some(1)).expect("valid"),
    )
    .await;
    let cancelled = manager
        .cancel(&[agent_id])
        .await
        .expect("cancel returns selected terminal status");
    assert_eq!(cancelled.agents.len(), 1);
    assert_ne!(cancelled.agents[0].status, SubagentStatusLabel::Cancelled);
}

#[tokio::test(flavor = "current_thread")]
async fn cancelled_child_completion_does_not_overwrite_parent_cancellation() {
    let manager = default_manager();
    let agent_id = manager
        .spawn(
            vec![SubagentTaskSpec::new("Cancel before loop settles.", Some(2)).expect("valid")],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("spawn")
        .spawned[0]
        .agent_id
        .clone();
    manager
        .cancel(std::slice::from_ref(&agent_id))
        .await
        .expect("cancel");
    tokio::task::yield_now().await;
    assert_eq!(
        manager
            .snapshot()
            .await
            .iter()
            .find(|a| a.agent_id == agent_id)
            .expect("tracked")
            .status,
        SubagentStatusLabel::Cancelled
    );
}

#[tokio::test(flavor = "current_thread")]
async fn cancelled_child_start_failure_handler_does_not_overwrite_parent_cancellation() {
    let manager = default_manager();
    let agent_id = manager
        .spawn(
            vec![SubagentTaskSpec::new("Cancel before start failure.", Some(2)).expect("valid")],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("spawn")
        .spawned[0]
        .agent_id
        .clone();
    manager
        .cancel(std::slice::from_ref(&agent_id))
        .await
        .expect("cancel");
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
    assert_eq!(
        manager
            .snapshot()
            .await
            .iter()
            .find(|a| a.agent_id == agent_id)
            .expect("tracked")
            .status,
        SubagentStatusLabel::Cancelled
    );
}

#[tokio::test(flavor = "current_thread")]
async fn startup_error_after_terminal_claim_does_not_republish_terminal_activity() {
    let hub = Arc::new(SubagentActivityHub::new());
    let parent_id = SessionId::new("startup-error-terminal-race").expect("valid session id");
    let manager = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::default(),
        Arc::new(CountingChildFactory::new()),
    );
    let _parent = Runtime::builder(parent_id)
        .subagent_activity_hub(Arc::clone(&hub))
        .subagent_manager(manager.clone())
        .build()
        .expect("parent builds");

    let task = SubagentTaskSpec::new("Fail after parent cancellation.", Some(1)).expect("task");
    let task_anchor = TaskAnchor::new(task.task()).expect("anchor");
    let agent_id = SubagentId::new("agent-terminal-race").expect("id");
    let task_id = SubagentTaskId::new("task-terminal-race").expect("task id");
    let token = CancellationToken::new();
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
        managed.cancellation_token = token.clone();
        state.agents.insert(agent_id.clone(), managed);
    }

    manager
        .cancel(std::slice::from_ref(&agent_id))
        .await
        .expect("cancel");
    assert_eq!(
        hub.published_phases(),
        vec![merry_core::SubagentActivityPhase::Cancelled]
    );

    let runtime = Runtime::builder(SessionId::new("startup-error-child").expect("id"))
        .task_anchor(task_anchor)
        .build()
        .expect("child builds");
    let launch = ChildLoopLaunch {
        agent_id: agent_id.clone(),
        task_id: task_id.clone(),
        run_epoch: 1,
        prompt: task.task().to_owned(),
        generation_config: generation_config_for_child_task_with_parent(
            &task,
            &merry_llm::GenerationConfig::default(),
        ),
        task,
        token,
        agent: wrap_child_agent(runtime),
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
            .find(|a| a.agent_id == agent_id)
            .expect("tracked")
            .status,
        SubagentStatusLabel::Cancelled
    );
}

#[tokio::test(flavor = "current_thread")]
async fn manager_wait_without_timeout_observes_status_changed_before_await() {
    let manager = default_manager();
    let agent_id = manager
        .spawn(
            vec![SubagentTaskSpec::new("Already complete before wait.", Some(1)).expect("valid")],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("spawn")
        .spawned[0]
        .agent_id
        .clone();

    loop {
        if manager
            .snapshot()
            .await
            .iter()
            .any(|a| a.agent_id == agent_id && a.status.is_terminal())
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    let wait = tokio::time::timeout(
        Duration::from_millis(100),
        manager.wait(&[agent_id], WaitMode::All, None),
    )
    .await
    .expect("wait does not hang")
    .expect("wait ok");
    assert_eq!(wait.agents.len(), 1);
    assert!(wait.agents[0].status.is_terminal());
}

#[tokio::test(flavor = "current_thread")]
async fn runtime_builder_stores_manager_and_runtime_returns_subagent_snapshot() {
    let manager = default_manager();
    manager
        .spawn(
            vec![SubagentTaskSpec::new("Snapshot task.", Some(1)).expect("valid")],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("spawn");

    let runtime = Runtime::builder(SessionId::new("parent").expect("valid id"))
        .subagent_manager(manager)
        .build()
        .expect("runtime builds");
    let snapshot = runtime.subagent_snapshot().await.expect("snapshot");
    assert_eq!(snapshot.len(), 1);
    assert!(matches!(
        snapshot[0].status,
        SubagentStatusLabel::Running | SubagentStatusLabel::Completed
    ));
}

#[test]
fn max_model_turns_result_is_exposed_as_recoverable_blocked_child() {
    let task = SubagentTaskSpec::new("Continue the implementation.", Some(40)).expect("task");
    let mut agent = test_managed_subagent(
        SubagentId::new("agent-budget-blocked").expect("id"),
        SubagentTaskId::new("task-budget-blocked").expect("task id"),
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
    let diag = agent.diagnostics.as_ref().expect("blocked diagnostic");
    assert_eq!(diag.code(), "subagent_max_model_turns_reached");
    assert!(diag.message().contains("send_subagent_message"));
    assert!(diag.message().contains("message=..."));
    assert!(!diag.message().contains("extra_model_turns"));
}

#[test]
fn blocked_reasons_map_to_dedicated_subagent_diagnostics_and_summaries() {
    for (reason, expected_code, expected_fragment) in [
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
    ] {
        let task = SubagentTaskSpec::new("Test blocked projection.", Some(10)).expect("task");
        let mut agent = test_managed_subagent(
            SubagentId::new("agent-proj").expect("id"),
            SubagentTaskId::new("task-proj").expect("task id"),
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
        assert!(agent.summary.contains(expected_fragment));
        assert!(!agent.summary.contains("child blocked:"));
    }
}
