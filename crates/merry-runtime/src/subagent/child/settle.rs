//! Terminal settlement and activity publication for child loops.

use super::{
    super::{
        SubagentActivityHub, SubagentManager, SubagentStatusLabel,
        activity::SubagentActivityReducer,
        manager_helpers::{ReservedChildStart, terminal_activity_for_agent},
    },
    ChildLoopLaunch,
};
use merry_core::{ErrorInfo, SubagentActivityPhase, SubagentId, SubagentTaskId};
use std::sync::Arc;

struct ChildErrorTransition {
    claimed: bool,
    to_start: Vec<ReservedChildStart>,
}

pub(in crate::subagent) async fn finish_child_with_status(
    manager: SubagentManager,
    launch: &ChildLoopLaunch,
    reducer: &mut SubagentActivityReducer,
    status: SubagentStatusLabel,
    summary: &str,
    diagnostics: ErrorInfo,
) {
    let transition = update_child_after_error(
        &manager,
        &launch.agent_id,
        status.clone(),
        summary,
        diagnostics,
    )
    .await;
    if status == SubagentStatusLabel::Cancelled {
        if let Some(child_manager) = launch.runtime.subagent_manager() {
            Box::pin(child_manager.cancel_active_children()).await;
        }
        launch.runtime.shutdown_background_processes();
    }
    if transition.claimed {
        settle_child_terminal(
            manager,
            &launch.agent_id,
            reducer,
            launch.activity_hub.clone(),
            transition.to_start,
        )
        .await;
    } else {
        manager.inner.notify.notify_waiters();
        manager.start_reserved_children(transition.to_start).await;
    }
}

async fn settle_child_terminal(
    manager: SubagentManager,
    agent_id: &SubagentId,
    reducer: &mut SubagentActivityReducer,
    activity_hub: Option<Arc<SubagentActivityHub>>,
    to_start: Vec<ReservedChildStart>,
) {
    let (terminal_activity, terminal_record, terminal_notification) = manager
        .inner
        .state
        .lock()
        .await
        .agents
        .get(agent_id)
        .map(|agent| {
            let is_terminal = agent.status.is_terminal();
            (
                terminal_activity_for_agent(agent),
                is_terminal
                    .then(|| super::super::events::PersistedSubagentRecord::from_managed(agent)),
                is_terminal.then(|| agent.status_view()),
            )
        })
        .unwrap_or((None, None, None));
    if let Some((_task_id, _run_epoch, phase, summary)) = terminal_activity {
        publish_terminal_activity(activity_hub.as_deref(), reducer, phase, &summary);
    }
    if let (Some(status), Some(record)) = (terminal_notification, terminal_record) {
        let sink = manager.attached_event_sink();
        super::super::events::emit_terminal_event_and_persist(sink.as_ref(), record, &status).await;
        manager.enqueue_completion_notification(status).await;
    }
    manager.inner.notify.notify_waiters();
    manager.start_reserved_children(to_start).await;
}

pub(super) fn publish_terminal_activity(
    hub: Option<&SubagentActivityHub>,
    reducer: &mut SubagentActivityReducer,
    phase: SubagentActivityPhase,
    summary: &str,
) {
    if let Some(hub) = hub {
        hub.publish(reducer.terminal(phase, summary, crate::plan::unix_time_ms()));
    }
}

pub(in crate::subagent) fn publish_terminal_activity_snapshot(
    hub: Option<Arc<SubagentActivityHub>>,
    agent_id: SubagentId,
    task_id: SubagentTaskId,
    run_epoch: u64,
    phase: SubagentActivityPhase,
    summary: &str,
) {
    let Some(hub) = hub else {
        return;
    };
    let mut reducer = SubagentActivityReducer::new(agent_id, task_id, run_epoch);
    publish_terminal_activity(Some(&hub), &mut reducer, phase, summary);
}

async fn update_child_after_error(
    manager: &SubagentManager,
    agent_id: &SubagentId,
    status: SubagentStatusLabel,
    summary: &str,
    diagnostics: ErrorInfo,
) -> ChildErrorTransition {
    let mut state = manager.inner.state.lock().await;
    let mut claimed = false;
    if let Some(agent) = state.agents.get_mut(agent_id)
        && !agent.status.is_terminal()
    {
        agent.status = status;
        agent.summary = summary.to_owned();
        agent.diagnostics = Some(diagnostics);
        claimed = true;
    }
    ChildErrorTransition {
        claimed,
        to_start: manager.reserve_queued_starts_locked(&mut state),
    }
}
