//! Terminal settlement and activity publication for child loops.

use super::{
    super::{
        SubagentActivityHub, SubagentManager, SubagentStatusLabel,
        activity::SubagentActivityReducer,
        events::{PersistedSubagentRecord, SubagentEventSink},
        manager::{ChildRunState, ManagedSubagent},
        manager_helpers::{ReservedChildStart, error_info, terminal_activity_for_agent},
    },
    ChildLoopLaunch, ChildLoopProjection, apply_loop_result,
};
use merry_core::{ErrorInfo, ModelUsage, SubagentActivityPhase, SubagentId, SubagentTaskId};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

struct ChildErrorTransition {
    claimed: bool,
    terminal_activity: Option<(SubagentTaskId, u64, SubagentActivityPhase, String)>,
    terminal_view: Option<super::super::SubagentStatusView>,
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
    if status == SubagentStatusLabel::Cancelled {
        if let Some(child_manager) = launch.agent.runtime().subagent_manager() {
            Box::pin(child_manager.cancel_active_children()).await;
        }
        launch.agent.runtime().shutdown_background_processes();
    }
    let sink = manager.attached_event_sink();
    // Phase 1: Claim exclusive `CommittingTerminal` and persist preview while still non-terminal.
    let preview = {
        let mut state = manager.inner.state.lock().await;
        if let Some(agent) = state.agents.get_mut(&launch.agent_id)
            && agent.run_epoch == launch.run_epoch
            && !agent.status.is_terminal()
            && !matches!(agent.run_state, ChildRunState::CommittingTerminal)
        {
            agent.run_state = ChildRunState::CommittingTerminal;
            let elapsed_ms = agent
                .started_at
                .map(|s| u64::try_from(s.elapsed().as_millis()).unwrap_or(u64::MAX))
                .unwrap_or(agent.elapsed_ms);
            let mut preview_agent = agent.clone();
            preview_agent.elapsed_ms = elapsed_ms;
            preview_agent.status = status.clone();
            preview_agent.summary = summary.to_owned();
            preview_agent.diagnostics = Some(diagnostics.clone());
            Some((
                elapsed_ms,
                PersistedSubagentRecord::from_managed(&preview_agent),
            ))
        } else {
            None
        }
    };
    let Some((elapsed_ms, record)) = preview else {
        return;
    };
    super::super::events::persist_terminal_record(sink.as_ref(), record).await;

    // Phase 2: Atomically commit terminal status under canonical lock order.
    let transition = update_child_after_error(
        &manager,
        &launch.agent_id,
        launch.run_epoch,
        Some(elapsed_ms),
        status,
        summary,
        diagnostics,
    )
    .await;

    // Phase 3: Emit real-time journal event, activity snapshot, and wake waiters only if claimed.
    if transition.claimed {
        if let Some(view) = transition.terminal_view.as_ref() {
            super::super::events::emit_terminal_journal_event(sink.as_ref(), view).await;
        }
        if let Some((_task_id, _run_epoch, phase, summary)) = transition.terminal_activity {
            publish_terminal_activity(launch.activity_hub.as_deref(), reducer, phase, &summary);
        }
        manager.inner.completion_notify.notify_waiters();
        manager.inner.notify.notify_waiters();
        manager.start_reserved_children(transition.to_start).await;
    }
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
    run_epoch: u64,
    elapsed_ms: Option<u64>,
    status: SubagentStatusLabel,
    summary: &str,
    diagnostics: ErrorInfo,
) -> ChildErrorTransition {
    let mut notifications = manager.inner.completion_notifications.lock().await;
    let mut state = manager.inner.state.lock().await;
    let mut claimed = false;
    let mut terminal_activity = None;
    let mut terminal_view = None;
    if let Some(agent) = state.agents.get_mut(agent_id)
        && agent.run_epoch == run_epoch
        && !agent.status.is_terminal()
    {
        agent.run_state = super::super::manager::ChildRunState::PendingStart;
        agent.pending_queued_messages.clear();
        if let Some(elapsed) = elapsed_ms {
            agent.elapsed_ms = elapsed;
        }
        agent.status = status;
        agent.summary = summary.to_owned();
        agent.diagnostics = Some(diagnostics);
        terminal_activity = terminal_activity_for_agent(agent);
        if agent.status.is_terminal() {
            let view = agent.status_view();
            if !agent.completion_notification_acknowledged {
                notifications.push_back(view.clone());
            }
            terminal_view = Some(view);
        }
        claimed = true;
    }
    if claimed {
        state.handles.remove(agent_id);
    }
    let to_start = if claimed {
        manager.reserve_queued_starts_locked(&mut state)
    } else {
        Vec::new()
    };
    ChildErrorTransition {
        claimed,
        terminal_activity,
        terminal_view,
        to_start,
    }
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
    // Step 1: Enter `Draining` while keeping `status` non-terminal and `state.handles`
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

    // Step 2: Execute pre-terminal resource teardown and persist parent record BEFORE
    // committing observable terminal status or completion notifications.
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
    super::super::events::flush_and_teardown_child_runtime(
        sink,
        &launch.agent_id,
        launch.agent.runtime(),
        reported_usage,
        final_usage,
    )
    .await;

    let preview = {
        let mut state_guard = manager.inner.state.lock().await;
        if let Some(agent) = state_guard.agents.get_mut(&launch.agent_id)
            && agent.run_epoch == launch.run_epoch
            && !agent.status.is_terminal()
            && !matches!(agent.run_state, ChildRunState::CommittingTerminal)
        {
            agent.run_state = ChildRunState::CommittingTerminal;
            let elapsed_ms = agent
                .started_at
                .map(|s| u64::try_from(s.elapsed().as_millis()).unwrap_or(u64::MAX))
                .unwrap_or(agent.elapsed_ms);
            let mut preview_agent = agent.clone();
            apply_child_turn_outcome(
                &mut preview_agent,
                &launch.token,
                &turn_result,
                &child_projection,
                elapsed_ms,
            );
            Some((
                elapsed_ms,
                PersistedSubagentRecord::from_managed(&preview_agent),
            ))
        } else {
            None
        }
    };
    let Some((elapsed_ms, record)) = preview else {
        return;
    };
    super::super::events::persist_terminal_record(sink, record).await;

    // Step 3: Atomically commit terminal status, clear queued buffer, remove handle,
    // enqueue completion notification, and reserve queued starts under canonical lock
    // order (`completion_notifications` then `state`).
    let (claimed, terminal_activity, terminal_view, to_start) = {
        let mut notifications = manager.inner.completion_notifications.lock().await;
        let mut state_guard = manager.inner.state.lock().await;
        let mut claimed = false;
        let mut terminal_activity = None;
        let mut terminal_view = None;
        if let Some(agent) = state_guard.agents.get_mut(&launch.agent_id)
            && agent.run_epoch == launch.run_epoch
            && !agent.status.is_terminal()
        {
            claimed = true;
            agent.run_state = ChildRunState::PendingStart;
            agent.pending_queued_messages.clear();
            apply_child_turn_outcome(
                agent,
                &launch.token,
                &turn_result,
                &child_projection,
                elapsed_ms,
            );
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
            state_guard.handles.remove(&launch.agent_id);
        }
        let to_start = if claimed {
            manager.reserve_queued_starts_locked(&mut state_guard)
        } else {
            Vec::new()
        };
        (claimed, terminal_activity, terminal_view, to_start)
    };

    // Step 4: Emit real-time journal event, publish terminal activity, and wake waiters only if claimed.
    if claimed {
        if let Some(view) = terminal_view.as_ref() {
            super::super::events::emit_terminal_journal_event(sink, view).await;
        }
        if let Some((_task_id, _run_epoch, phase, summary)) = terminal_activity {
            publish_terminal_activity(
                launch.activity_hub.as_deref(),
                activity_reducer,
                phase,
                &summary,
            );
        }
        manager.inner.completion_notify.notify_waiters();
        manager.inner.notify.notify_waiters();
        manager.start_reserved_children(to_start).await;
    }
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
            if child_projection.turns_used > 0 {
                agent.turns_used = agent.turns_used.saturating_add(child_projection.turns_used);
            }
            if child_projection.tool_calls > 0 {
                agent.tool_calls = agent.tool_calls.saturating_add(child_projection.tool_calls);
            }
            if !child_projection.changed_paths.is_empty() {
                let mut merged: std::collections::BTreeSet<String> =
                    agent.changed_paths.iter().cloned().collect();
                merged.extend(child_projection.changed_paths.iter().cloned());
                agent.changed_paths = merged.into_iter().collect();
            }
            if token.is_cancelled() {
                agent.status = SubagentStatusLabel::Cancelled;
                agent.summary = "child cancelled before turn result".to_owned();
                agent.result = None;
                agent.diagnostics = Some(error_info(
                    "subagent_cancelled",
                    "child stream ended after cancellation without a result",
                ));
            } else {
                agent.status = SubagentStatusLabel::Failed;
                agent.summary = "child agent run failed".to_owned();
                agent.result = None;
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
