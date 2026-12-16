//! Graceful bounded cancellation for managed subagents.

use super::{
    SubagentManager, SubagentStatusLabel,
    child::{error_info, publish_terminal_activity_snapshot},
    events::{PersistedSubagentRecord, emit_terminal_journal_event, persist_terminal_record},
    manager::ChildRunState,
    protocol::WaitSubagentsOutput,
};
use crate::RuntimeError;
use merry_core::{ErrorInfo, SubagentActivityPhase, SubagentId, SubagentTaskId};
use std::{collections::HashSet, time::Duration};

const CANCEL_GRACE: Duration = Duration::from_secs(5);
const ABORT_UNWIND_TIMEOUT: Duration = Duration::from_millis(200);

type TerminalActivityItem = (
    SubagentId,
    SubagentTaskId,
    u64,
    SubagentActivityPhase,
    String,
);

impl SubagentManager {
    /// Gracefully cancels selected children, awaiting bounded supervisor settlement
    /// so partial `turns_used`, `tool_calls`, `changed_paths`, usage, and child
    /// journals are preserved before returning compact statuses.
    pub async fn cancel(
        &self,
        agent_ids: &[SubagentId],
    ) -> Result<WaitSubagentsOutput, RuntimeError> {
        if agent_ids.is_empty() {
            return Err(RuntimeError::InvalidSubagentSelection {
                operation: "cancel_subagents",
            });
        }
        let mut seen = HashSet::with_capacity(agent_ids.len());
        let unique_ids: Vec<SubagentId> = agent_ids
            .iter()
            .filter(|id| seen.insert((*id).clone()))
            .cloned()
            .collect();

        let direct_diag = error_info(
            "subagent_cancelled",
            "child cancellation requested by parent",
        );
        let mut claimed_activities: Vec<TerminalActivityItem> = Vec::new();
        let mut claimed_views = Vec::new();
        let mut running_controls = Vec::new();
        let mut graceful_wait_ids = Vec::new();
        let mut direct_cancel_targets = Vec::new();
        {
            let mut state = self.inner.state.lock().await;
            for agent_id in &unique_ids {
                let has_handle = state.handles.contains_key(agent_id);
                let Some(agent) = state.agents.get_mut(agent_id) else {
                    continue;
                };
                if agent.status.is_terminal() {
                    continue;
                }
                agent.cancellation_token.cancel();
                agent.completion_notification_acknowledged = true;
                if has_handle || !matches!(agent.run_state, ChildRunState::PendingStart) {
                    if let ChildRunState::Active(active_run) = &agent.run_state {
                        running_controls.push(active_run.control.clone());
                    }
                    graceful_wait_ids.push((agent_id.clone(), agent.run_epoch));
                } else {
                    agent.run_state = ChildRunState::CommittingTerminal;
                    let elapsed_ms = agent
                        .started_at
                        .map(|s| u64::try_from(s.elapsed().as_millis()).unwrap_or(u64::MAX))
                        .unwrap_or(agent.elapsed_ms);
                    let mut preview = agent.clone();
                    preview.elapsed_ms = elapsed_ms;
                    preview.status = SubagentStatusLabel::Cancelled;
                    preview.summary = "child cancelled by parent".to_owned();
                    preview.diagnostics = Some(direct_diag.clone());
                    direct_cancel_targets.push((
                        agent_id.clone(),
                        agent.run_epoch,
                        elapsed_ms,
                        PersistedSubagentRecord::from_managed(&preview),
                    ));
                }
            }
        }

        let sink = self.attached_event_sink();
        if !direct_cancel_targets.is_empty() {
            for (_, _, _, record) in &direct_cancel_targets {
                persist_terminal_record(sink.as_ref(), record.clone()).await;
            }
            self.commit_cancelled_targets(
                &direct_cancel_targets,
                &direct_diag,
                &mut claimed_activities,
                &mut claimed_views,
            )
            .await;
        }

        let deadline = tokio::time::Instant::now() + CANCEL_GRACE;
        if !running_controls.is_empty() {
            let _ = tokio::time::timeout_at(
                deadline,
                futures_util::future::join_all(running_controls.into_iter().map(
                    |control| async move {
                        let _ = control.cancel().await;
                    },
                )),
            )
            .await;
        }
        if !graceful_wait_ids.is_empty() {
            self.wait_or_abort_cancelled_children(
                &graceful_wait_ids,
                deadline,
                sink.as_ref(),
                &mut claimed_activities,
                &mut claimed_views,
            )
            .await;
        }
        let activity_hub = self.attached_activity_hub();
        for (agent_id, task_id, run_epoch, phase, summary) in claimed_activities {
            publish_terminal_activity_snapshot(
                activity_hub.clone(),
                agent_id,
                task_id,
                run_epoch,
                phase,
                &summary,
            );
        }
        for view in &claimed_views {
            emit_terminal_journal_event(sink.as_ref(), view).await;
        }
        let agents = self.status_for(agent_ids).await;
        self.acknowledge_waited_statuses(&agents).await;
        self.inner.completion_notify.notify_waiters();
        self.inner.notify.notify_waiters();
        let to_start = {
            let mut state = self.inner.state.lock().await;
            self.reserve_queued_starts_locked(&mut state)
        };
        self.start_reserved_children(to_start).await;
        Ok(WaitSubagentsOutput::new(agents))
    }

    async fn commit_cancelled_targets(
        &self,
        targets: &[(SubagentId, u64, u64, PersistedSubagentRecord)],
        diagnostic: &ErrorInfo,
        claimed_activities: &mut Vec<TerminalActivityItem>,
        claimed_views: &mut Vec<super::SubagentStatusView>,
    ) {
        let mut notifications = self.inner.completion_notifications.lock().await;
        let mut state = self.inner.state.lock().await;
        for (id, expected_epoch, elapsed_ms, _) in targets {
            if let Some(agent) = state.agents.get_mut(id)
                && agent.run_epoch == *expected_epoch
                && !agent.status.is_terminal()
            {
                agent.run_state = ChildRunState::PendingStart;
                agent.pending_queued_messages.clear();
                agent.elapsed_ms = *elapsed_ms;
                agent.status = SubagentStatusLabel::Cancelled;
                agent.summary = "child cancelled by parent".to_owned();
                agent.diagnostics = Some(diagnostic.clone());
                agent.completion_notification_acknowledged = true;
                notifications.retain(|status| status.agent_id != *id);
                claimed_activities.push((
                    agent.agent_id.clone(),
                    agent.task_id.clone(),
                    agent.run_epoch,
                    SubagentActivityPhase::Cancelled,
                    agent.summary.clone(),
                ));
                claimed_views.push(agent.status_view());
            }
        }
    }

    async fn wait_or_abort_cancelled_children(
        &self,
        graceful_wait_ids: &[(SubagentId, u64)],
        deadline: tokio::time::Instant,
        sink: Option<&super::events::SubagentEventSink>,
        claimed_activities: &mut Vec<TerminalActivityItem>,
        claimed_views: &mut Vec<super::SubagentStatusView>,
    ) {
        loop {
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let all_settled = {
                let state = self.inner.state.lock().await;
                graceful_wait_ids.iter().all(|(id, cancelled_epoch)| {
                    state.agents.get(id).is_none_or(|agent| {
                        agent.status.is_terminal() || agent.run_epoch != *cancelled_epoch
                    })
                })
            };
            if all_settled {
                return;
            }
            if tokio::time::timeout_at(deadline, notified.as_mut())
                .await
                .is_err()
            {
                let timeout_diag = error_info(
                    "subagent_cancelled",
                    "child cancellation timed out waiting for graceful drain",
                );
                // Phase 1: Abort stuck handles and mark targets `Draining` before unwinding.
                let mut aborted_handles = Vec::new();
                let mut aborted_ids = HashSet::new();
                let mut cascade_runtimes = Vec::new();
                let mut timed_out_candidates = Vec::new();
                {
                    let mut state = self.inner.state.lock().await;
                    for (id, cancelled_epoch) in graceful_wait_ids {
                        let matches_epoch = state.agents.get(id).is_some_and(|agent| {
                            agent.run_epoch == *cancelled_epoch && !agent.status.is_terminal()
                        });
                        if !matches_epoch {
                            continue;
                        }
                        if let Some(handle) = state.handles.remove(id) {
                            handle.abort();
                            aborted_ids.insert(id.clone());
                            aborted_handles.push(handle);
                        }
                        if let Some(agent) = state.agents.get_mut(id) {
                            if !matches!(agent.run_state, ChildRunState::CommittingTerminal) {
                                agent.run_state = ChildRunState::Draining;
                            }
                            if let Some(child_agent) = agent.agent.as_ref() {
                                cascade_runtimes.push(child_agent.runtime().clone());
                            }
                            timed_out_candidates.push((id.clone(), *cancelled_epoch));
                        }
                    }
                }
                // Phase 2: Bounded handle unwind and cascade cleanup before taking over persistence.
                if !aborted_handles.is_empty() {
                    let _ = tokio::time::timeout(
                        ABORT_UNWIND_TIMEOUT,
                        futures_util::future::join_all(aborted_handles),
                    )
                    .await;
                }
                for child_runtime in cascade_runtimes {
                    if let Some(child_manager) = child_runtime.subagent_manager() {
                        Box::pin(child_manager.cancel_active_children()).await;
                    }
                    child_runtime.shutdown_background_processes();
                }
                // Phase 2b: Claim `CommittingTerminal` and persist only surviving non-terminal targets.
                let timed_out_targets = {
                    let mut state = self.inner.state.lock().await;
                    let mut targets = Vec::new();
                    for (id, cancelled_epoch) in &timed_out_candidates {
                        if let Some(agent) = state.agents.get_mut(id)
                            && agent.run_epoch == *cancelled_epoch
                            && !agent.status.is_terminal()
                            && (!matches!(agent.run_state, ChildRunState::CommittingTerminal)
                                || aborted_ids.contains(id))
                        {
                            agent.run_state = ChildRunState::CommittingTerminal;
                            let elapsed_ms = agent
                                .started_at
                                .map(|s| u64::try_from(s.elapsed().as_millis()).unwrap_or(u64::MAX))
                                .unwrap_or(agent.elapsed_ms);
                            let mut preview = agent.clone();
                            preview.elapsed_ms = elapsed_ms;
                            preview.status = SubagentStatusLabel::Cancelled;
                            preview.summary = "child cancelled by parent".to_owned();
                            preview.diagnostics = Some(timeout_diag.clone());
                            targets.push((
                                id.clone(),
                                *cancelled_epoch,
                                elapsed_ms,
                                PersistedSubagentRecord::from_managed(&preview),
                            ));
                        }
                    }
                    targets
                };
                for (_, _, _, record) in &timed_out_targets {
                    persist_terminal_record(sink, record.clone()).await;
                }
                // Phase 3: Atomically commit `Cancelled` under canonical lock order.
                self.commit_cancelled_targets(
                    &timed_out_targets,
                    &timeout_diag,
                    claimed_activities,
                    claimed_views,
                )
                .await;
                return;
            }
        }
    }
}
