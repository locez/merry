pub(super) use super::test_support::*;
use serde_json::json;
use tokio::sync::Notify;

mod final_output;
mod final_output_wake;
mod persistence;
mod policy;
mod results;
mod scheduler;

fn gated_child_factory(release: Arc<Notify>) -> Arc<dyn ChildAgentFactory> {
    Arc::new(ProviderChildFactory::new(Arc::new(
        GatedStepProvider::gated_texts(None, release, &["gated child finished"]),
    )))
}

#[tokio::test(flavor = "current_thread")]
async fn spawn_reports_partial_rejections_alongside_spawned_tasks() {
    let release = Arc::new(Notify::new());
    release.notify_one();
    let config = SubagentConfig::new(2, 1)
        .expect("valid config")
        .with_model_turn_bounds(2, Some(10))
        .expect("valid bounds");
    let manager = SubagentManager::new(
        SessionId::new("partial-reject-parent").expect("valid session id"),
        config,
        gated_child_factory(release),
    );

    let valid = SubagentTaskSpec::new("Valid child task.", Some(4))
        .expect("valid task")
        .with_write_scope(Vec::<&str>::new())
        .expect("valid empty write scope");
    let invalid_budget = SubagentTaskSpec::new("Out-of-bounds budget task.", Some(1))
        .expect("valid spec")
        .with_write_scope(Vec::<&str>::new())
        .expect("valid empty write scope");

    let output = manager
        .spawn(vec![valid, invalid_budget], None, CancellationToken::new())
        .await
        .expect("spawn should succeed with partial rejections");
    assert_eq!(output.spawned.len(), 1);
    assert_eq!(output.rejected.len(), 1);
    assert_eq!(output.rejected[0].task_index, 1);
    manager.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn spawn_tool_decouples_child_cancellation_from_tool_phase_token() {
    let release = Arc::new(Notify::new());
    let manager = SubagentManager::new(
        SessionId::new("decoupled-phase-parent").expect("valid session id"),
        SubagentConfig::new(2, 1).expect("valid config"),
        gated_child_factory(Arc::clone(&release)),
    );
    let [spawn_tool, _, _, _] =
        crate::subagent_registered_tools(manager.clone()).expect("subagent tools build");
    let phase_token = CancellationToken::new();
    let call = PendingToolCall::new(
        merry_core::ToolCallId::new("spawn-call-1").expect("valid call id"),
        ToolName::new("spawn_subagents").expect("valid tool name"),
        merry_core::ToolCallArguments::try_from(json!({
            "tasks": [{ "task": "Wait on gate.", "write_scope": [] }]
        }))
        .expect("valid arguments"),
    );

    let outcome = spawn_tool
        .executor()
        .execute(call, ToolExecutionContext::new(phase_token.clone()))
        .await
        .expect("spawn tool should succeed");
    assert_eq!(
        outcome.status(),
        merry_core::ToolCallResultStatus::Succeeded
    );

    // Cancelling the tool phase token after spawn must NOT cancel the child.
    phase_token.cancel();
    tokio::task::yield_now().await;
    let snapshot = manager.snapshot().await;
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].status, SubagentStatusLabel::Running);

    release.notify_one();
    let waited = manager
        .wait(&[snapshot[0].agent_id.clone()], WaitMode::All, None)
        .await
        .expect("wait should complete");
    assert_eq!(waited.agents[0].status, SubagentStatusLabel::Completed);
    manager.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn shutdown_cancels_active_children_and_reclaims_handles() {
    let release = Arc::new(Notify::new());
    let manager = SubagentManager::new(
        SessionId::new("shutdown-parent").expect("valid session id"),
        SubagentConfig::new(2, 1).expect("valid config"),
        gated_child_factory(release),
    );
    let task = SubagentTaskSpec::new("Long running task.", Some(4))
        .expect("valid task")
        .with_write_scope(Vec::<&str>::new())
        .expect("valid scope");
    let spawned = manager
        .spawn(vec![task], None, CancellationToken::new())
        .await
        .expect("spawn should succeed");
    assert_eq!(spawned.spawned.len(), 1);
    assert!(manager.has_active_agents().await);

    manager.shutdown().await;
    assert!(!manager.has_active_agents().await);
    assert_eq!(
        manager.snapshot().await[0].status,
        SubagentStatusLabel::Cancelled
    );
}
