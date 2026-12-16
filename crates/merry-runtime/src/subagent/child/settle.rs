//! Terminal settlement and activity publication for child loops.

use super::{
    super::{
        SubagentActivityHub, SubagentManager, SubagentStatusLabel,
        activity::SubagentActivityReducer,
        cancel::cascade_cancel_runtime,
        events::{
            PersistedSubagentRecord, SubagentEventSink, emit_terminal_journal_event,
            flush_and_teardown_child_runtime, persist_terminal_record,
        },
        manager::{ChildRunState, ManagedSubagent},
        manager_helpers::{ReservedChildStart, error_info, terminal_activity_for_agent},
    },
    ChildLoopLaunch, ChildLoopProjection, apply_loop_result,
    projection::merge_projection_stats,
};
use merry_core::{ErrorInfo, ModelUsage, SubagentActivityPhase, SubagentId, SubagentTaskId};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Runs the canonical 3-phase single-child terminal transition:
/// 1. Claim exclusive `CommittingTerminal` under `state` and persist preview record off-lock.
/// 2. Atomically commit terminal status, remove handle, enqueue notification, and reserve queued
///    starts under canonical lock order (`completion_notifications` then `state`).
/// 3. Emit journal event, publish terminal activity, and wake waiters if this call claimed terminal.
pub(super) async fn commit_terminal_transition(
    manager: &SubagentManager,
    agent_id: &SubagentId,
    expected_run_epoch: u64,
    sink: Option<&SubagentEventSink>,
    activity_target: Option<(Option<&SubagentActivityHub>, &mut SubagentActivityReducer)>,
    reserve_if_unclaimed: bool,
    apply: impl Fn(&mut ManagedSubagent, u64),
) -> Vec<ReservedChildStart> {
    let preview = {
        let mut state = manager.inner.state.lock().await;
        if let Some(agent) = state.agents.get_mut(agent_id)
            && agent.run_epoch == expected_run_epoch
            && !agent.status.is_terminal()
            && !matches!(agent.run_state, ChildRunState::CommittingTerminal)
        {
            agent.run_state = ChildRunState::CommittingTerminal;
            let elapsed_ms = agent.current_elapsed_ms();
            let mut preview_agent = agent.clone();
            apply(&mut preview_agent, elapsed_ms);
            Some((
                elapsed_ms,
                PersistedSubagentRecord::from_managed(&preview_agent),
            ))
        } else {
            None
        }
    };
    let Some((elapsed_ms, record)) = preview else {
        return Vec::new();
    };
    persist_terminal_record(sink, record).await;

    let (claimed, terminal_activity, terminal_view, to_start) = {
        let mut notifications = manager.inner.completion_notifications.lock().await;
        let mut state = manager.inner.state.lock().await;
        let mut claimed = false;
        let mut terminal_activity = None;
        let mut terminal_view = None;
        if let Some(agent) = state.agents.get_mut(agent_id)
            && agent.run_epoch == expected_run_epoch
            && !agent.status.is_terminal()
        {
            claimed = true;
            agent.run_state = ChildRunState::PendingStart;
            agent.pending_queued_messages.clear();
            apply(agent, elapsed_ms);
            terminal_activity = terminal_activity_for_agent(agent);
            if agent.status.is_terminal() {
                let view = agent.status_view();
                if !agent.completion_notification_acknowledged {
                    notifications.push_back(view.clone());
                }
                terminal_view = Some(view);
            }
        }
        if claimed {
            state.handles.remove(agent_id);
        }
        let to_start = if claimed || reserve_if_unclaimed {
            manager.reserve_queued_starts_locked(&mut state)
        } else {
            Vec::new()
        };
        (claimed, terminal_activity, terminal_view, to_start)
    };

    if claimed {
        if let Some(view) = terminal_view.as_ref() {
            emit_terminal_journal_event(sink, view).await;
        }
        if let Some((task_id, run_epoch, phase, summary)) = terminal_activity {
            match activity_target {
                Some((hub, reducer)) => publish_terminal_activity(hub, reducer, phase, &summary),
                None => publish_terminal_activity_snapshot(
                    manager.attached_activity_hub(),
                    agent_id.clone(),
                    task_id,
                    run_epoch,
                    phase,
                    &summary,
                ),
            }
        }
        manager.inner.completion_notify.notify_waiters();
        manager.inner.notify.notify_waiters();
    }
    to_start
}

pub(in crate::subagent) async fn finish_child_with_status(
    manager: SubagentManager,
    launch: &ChildLoopLaunch,
    reducer: &mut SubagentActivityReducer,
    status: SubagentStatusLabel,
    summary: &str,
    diagnostics: ErrorInfo,
) {
    if status == SubagentStatusLabel::Cancelled {
        cascade_cancel_runtime(launch.agent.runtime()).await;
    }
    let sink = manager.attached_event_sink();
    let to_start = commit_terminal_transition(
        &manager,
        &launch.agent_id,
        launch.run_epoch,
        sink.as_ref(),
        Some((launch.activity_hub.as_deref(), reducer)),
        false,
        |agent, elapsed_ms| {
            agent.elapsed_ms = elapsed_ms;
            agent.status = status.clone();
            agent.summary = summary.to_owned();
            agent.diagnostics = Some(diagnostics.clone());
        },
    )
    .await;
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

pub(super) async fn settle_child_loop_outcome(
    manager: SubagentManager,
    launch: &ChildLoopLaunch,
    activity_reducer: &mut SubagentActivityReducer,
    sink: Option<&SubagentEventSink>,
    reported_usage: Option<ModelUsage>,
    turn_result: Result<crate::AgentTurnResult, crate::AgentError>,
    child_projection: ChildLoopProjection,
) {
    // Enter `Draining` while keeping `status` non-terminal and `state.handles`
    // intact so callers (`cancel()`, `wait()`, `send_message`) wait for teardown below.
    let prior_usage = {
        let mut state_guard = manager.inner.state.lock().await;
        if let Some(agent) = state_guard.agents.get_mut(&launch.agent_id)
            && agent.run_epoch == launch.run_epoch
            && !agent.status.is_terminal()
            && !matches!(agent.run_state, ChildRunState::CommittingTerminal)
        {
            agent.run_state = ChildRunState::Draining;
            agent.usage
        } else {
            None
        }
    };

    // Execute pre-terminal resource teardown BEFORE committing observable terminal status.
    let is_cancelled = launch.token.is_cancelled()
        || matches!(
            turn_result.as_ref().map(crate::AgentTurnResult::status),
            Ok(crate::AgentLoopStatus::Cancelled { .. })
        );
    if is_cancelled && let Some(child_manager) = launch.agent.runtime().subagent_manager() {
        Box::pin(child_manager.cancel_active_children()).await;
    }
    let runtime_usage = launch.agent.runtime().usage().await.map(|u| u.total);
    let final_usage = turn_result
        .as_ref()
        .ok()
        .and_then(|result| result.session_usage().map(|usage| usage.total))
        .or(runtime_usage)
        .or(prior_usage);
    flush_and_teardown_child_runtime(
        sink,
        &launch.agent_id,
        launch.agent.runtime(),
        reported_usage,
        final_usage,
    )
    .await;

    let to_start = commit_terminal_transition(
        &manager,
        &launch.agent_id,
        launch.run_epoch,
        sink,
        Some((launch.activity_hub.as_deref(), activity_reducer)),
        false,
        |agent, elapsed_ms| {
            apply_child_turn_outcome(
                agent,
                &launch.token,
                &turn_result,
                &child_projection,
                elapsed_ms,
            );
        },
    )
    .await;
    manager.start_reserved_children(to_start).await;
}

fn apply_child_turn_outcome(
    agent: &mut ManagedSubagent,
    token: &CancellationToken,
    turn_result: &Result<crate::AgentTurnResult, crate::AgentError>,
    child_projection: &ChildLoopProjection,
    elapsed_ms: u64,
) {
    agent.elapsed_ms = elapsed_ms;
    match turn_result {
        Ok(result) => apply_loop_result(agent, result, child_projection),
        Err(error) => {
            merge_projection_stats(agent, child_projection, 0);
            agent.result = None;
            if token.is_cancelled() {
                agent.status = SubagentStatusLabel::Cancelled;
                agent.summary = "child cancelled before turn result".to_owned();
                agent.diagnostics = Some(error_info(
                    "subagent_cancelled",
                    "child stream ended after cancellation without a result",
                ));
            } else {
                agent.status = SubagentStatusLabel::Failed;
                agent.summary = "child agent run failed".to_owned();
                agent.diagnostics = Some(error_info("subagent_stream_error", error.to_string()));
            }
        }
    }
}

pub(super) async fn finish_start_failure(
    manager: SubagentManager,
    launch: &ChildLoopLaunch,
    activity_reducer: &mut SubagentActivityReducer,
    failed_summary: &str,
    failed_code: &'static str,
    failed_detail: String,
) {
    let cancelled = launch.token.is_cancelled();
    finish_child_with_status(
        manager,
        launch,
        activity_reducer,
        if cancelled {
            SubagentStatusLabel::Cancelled
        } else {
            SubagentStatusLabel::Failed
        },
        if cancelled {
            "child cancelled before agent run started"
        } else {
            failed_summary
        },
        if cancelled {
            error_info(
                "subagent_cancelled",
                "child cancellation requested before agent run started",
            )
        } else {
            error_info(failed_code, failed_detail)
        },
    )
    .await;
}
