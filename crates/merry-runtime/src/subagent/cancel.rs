//! Graceful bounded cancellation and shutdown for managed subagents.

use super::{
    SubagentManager, SubagentStatusLabel, SubagentStatusView,
    child::{error_info, publish_terminal_activity_snapshot},
    events::{
        PersistedSubagentRecord, SubagentEventSink, emit_terminal_journal_event,
        persist_terminal_record,
    },
    manager::{ChildRunState, ManagedSubagent},
    protocol::WaitSubagentsOutput,
};
use crate::{AgentControl, Runtime, RuntimeError};
use merry_core::{ErrorInfo, SubagentActivityPhase, SubagentId};
use std::{collections::HashSet, time::Duration};
use tokio::task::JoinHandle;

const CANCEL_GRACE: Duration = Duration::from_secs(5);
const CASCADE_GRACE: Duration = Duration::from_secs(2);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const ABORT_UNWIND_TIMEOUT: Duration = Duration::from_millis(200);

struct CancelTarget {
    agent_id: SubagentId,
    expected_epoch: u64,
    elapsed_ms: u64,
    record: PersistedSubagentRecord,
}

fn claim_cancel_target(
    agent: &mut ManagedSubagent,
    expected_epoch: u64,
    diagnostic: &ErrorInfo,
) -> CancelTarget {
    agent.run_state = ChildRunState::CommittingTerminal;
    let elapsed_ms = agent.current_elapsed_ms();
    let mut preview = agent.clone();
    preview.elapsed_ms = elapsed_ms;
    preview.status = SubagentStatusLabel::Cancelled;
    preview.summary = "child cancelled by parent".to_owned();
    preview.diagnostics = Some(diagnostic.clone());
    CancelTarget {
        agent_id: agent.agent_id.clone(),
        expected_epoch,
        elapsed_ms,
        record: PersistedSubagentRecord::from_managed(&preview),
    }
}

async fn cancel_controls_until(controls: Vec<AgentControl>, deadline: tokio::time::Instant) {
    if !controls.is_empty() {
        let _ = tokio::time::timeout_at(
            deadline,
            futures_util::future::join_all(controls.into_iter().map(|c| async move {
                let _ = c.cancel().await;
            })),
        )
        .await;
    }
}

async fn unwind_aborted_handles(aborted_handles: Vec<JoinHandle<()>>) {
    if !aborted_handles.is_empty() {
        let _ = tokio::time::timeout(
            ABORT_UNWIND_TIMEOUT,
            futures_util::future::join_all(aborted_handles),
        )
        .await;
    }
}

async fn await_or_abort_handles(
    handles: Vec<(SubagentId, JoinHandle<()>)>,
    deadline: tokio::time::Instant,
) -> HashSet<SubagentId> {
    let mut aborted_ids = HashSet::new();
    let mut aborted_handles = Vec::new();
    for (agent_id, mut handle) in handles {
        if tokio::time::timeout_at(deadline, &mut handle)
            .await
            .is_err()
        {
            handle.abort();
            aborted_ids.insert(agent_id);
            aborted_handles.push(handle);
        }
    }
    unwind_aborted_handles(aborted_handles).await;
    aborted_ids
}

pub(super) async fn cascade_cancel_runtime(runtime: &Runtime) {
    if let Some(child_manager) = runtime.subagent_manager() {
        Box::pin(child_manager.cancel_active_children()).await;
    }
    runtime.shutdown_background_processes();
}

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
        let mut claimed = Vec::new();
        let mut running_controls = Vec::new();
        let mut graceful_wait_ids = Vec::new();
        let mut direct_targets = Vec::new();
        let mut guidance = Vec::new();
        {
            let mut state = self.inner.state.lock().await;
            for agent_id in &unique_ids {
                let has_handle = state.handles.contains_key(agent_id);
                let Some(agent) = state.agents.get_mut(agent_id) else {
                    if let Some(hint) =
                        super::tree_control::descendant_guidance_hint(&state.agents, agent_id)
                    {
                        guidance.push(hint);
                    }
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
                    let epoch = agent.run_epoch;
                    direct_targets.push(claim_cancel_target(agent, epoch, &direct_diag));
                }
            }
        }

        let sink = self.attached_event_sink();
        self.persist_and_commit_cancelled(
            sink.as_ref(),
            direct_targets,
            &direct_diag,
            None,
            &mut claimed,
        )
        .await;

        let deadline = tokio::time::Instant::now() + CANCEL_GRACE;
        cancel_controls_until(running_controls, deadline).await;
        if !graceful_wait_ids.is_empty() {
            self.wait_or_abort_cancelled_children(
                &graceful_wait_ids,
                deadline,
                sink.as_ref(),
                &mut claimed,
            )
            .await;
        }
        self.publish_cancelled_outcomes(sink.as_ref(), claimed)
            .await;

        let agents = self.status_for(agent_ids).await;
        self.acknowledge_waited_statuses(&agents).await;
        self.notify_tree_settle();
        self.inner.completion_notify.notify_waiters();
        self.inner.notify.notify_waiters();
        let mut output = WaitSubagentsOutput::new(agents);
        if !guidance.is_empty() {
            output.terminal = false;
            output.guidance = guidance;
        }
        Ok(output)
    }

    /// Recursively cancels all non-terminal children and stops their background
    /// processes without cancelling `self.inner.session_token`, so this manager
    /// remains wakeable if its owning runtime is resumed later.
    pub(crate) async fn cancel_active_children(&self) {
        let cancelled_diag = error_info(
            "subagent_cancelled",
            "child cancellation cascaded from parent",
        );
        // Detach handles and transition live targets to `Draining` while keeping `status`
        // non-terminal so graceful supervisors can settle and preserve authoritative disk records.
        let (candidates, handles, running_controls, child_runtimes) = {
            let mut state = self.inner.state.lock().await;
            let mut candidates = Vec::new();
            let mut handles = Vec::new();
            let mut running_controls = Vec::new();
            let mut child_runtimes = Vec::new();
            let non_terminal_ids: Vec<SubagentId> = state
                .agents
                .values()
                .filter(|agent| !agent.status.is_terminal())
                .map(|agent| agent.agent_id.clone())
                .collect();
            for agent_id in &non_terminal_ids {
                if let Some(handle) = state.handles.remove(agent_id) {
                    handles.push((agent_id.clone(), handle));
                }
            }
            for agent in state.agents.values_mut() {
                if let Some(child_agent) = agent.agent.as_ref() {
                    child_runtimes.push(child_agent.runtime().clone());
                }
                if agent.status.is_terminal() {
                    continue;
                }
                if let ChildRunState::Active(active_run) = &agent.run_state {
                    running_controls.push(active_run.control.clone());
                }
                if !matches!(agent.run_state, ChildRunState::CommittingTerminal) {
                    agent.run_state = ChildRunState::Draining;
                }
                agent.cancellation_token.cancel();
                agent.completion_notification_acknowledged = true;
                candidates.push((agent.agent_id.clone(), agent.run_epoch));
            }
            (candidates, handles, running_controls, child_runtimes)
        };

        let deadline = tokio::time::Instant::now() + CASCADE_GRACE;
        cancel_controls_until(running_controls, deadline).await;
        let aborted_ids = await_or_abort_handles(handles, deadline).await;
        for child_runtime in child_runtimes {
            cascade_cancel_runtime(&child_runtime).await;
        }

        let sink = self.attached_event_sink();
        let mut claimed = Vec::new();
        self.claim_and_commit_surviving(
            sink.as_ref(),
            &candidates,
            &aborted_ids,
            &cancelled_diag,
            true,
            &mut claimed,
        )
        .await;
        let any_claimed = !claimed.is_empty();
        self.publish_cancelled_outcomes(sink.as_ref(), claimed)
            .await;
        if any_claimed {
            self.notify_tree_settle();
            self.inner.completion_notify.notify_waiters();
            self.inner.notify.notify_waiters();
        }
    }

    /// Cancels all live children owned by this manager, awaits their task
    /// handles up to a bounded shutdown timeout, and recursively closes all
    /// retained descendant runtimes.
    pub async fn shutdown(&self) {
        self.inner.session_token.cancel();
        let handles = {
            let mut state = self.inner.state.lock().await;
            for agent in state.agents.values_mut() {
                if !agent.status.is_terminal() {
                    agent.run_state = ChildRunState::PendingStart;
                    agent.active_guard = None;
                    agent.pending_queued_messages.clear();
                    agent.cancellation_token.cancel();
                    agent.status = SubagentStatusLabel::Cancelled;
                    agent.summary = "child cancelled during parent shutdown".to_owned();
                    agent.diagnostics = Some(error_info(
                        "subagent_cancelled",
                        "child cancelled during parent session shutdown",
                    ));
                }
            }
            std::mem::take(&mut state.handles)
                .into_iter()
                .collect::<Vec<_>>()
        };
        self.notify_tree_settle();
        self.inner.notify.notify_waiters();
        self.inner.completion_notify.notify_waiters();

        let _ =
            await_or_abort_handles(handles, tokio::time::Instant::now() + SHUTDOWN_TIMEOUT).await;

        let child_agents = {
            let state = self.inner.state.lock().await;
            state
                .agents
                .values()
                .filter_map(|agent| agent.agent.clone())
                .collect::<Vec<_>>()
        };
        for child_agent in child_agents {
            if Box::pin(child_agent.close()).await.is_err() {
                Box::pin(child_agent.runtime().shutdown_subagents()).await;
                child_agent.runtime().shutdown_background_processes();
            }
        }
    }

    async fn claim_and_commit_surviving(
        &self,
        sink: Option<&SubagentEventSink>,
        candidates: &[(SubagentId, u64)],
        aborted_ids: &HashSet<SubagentId>,
        diagnostic: &ErrorInfo,
        acknowledge_all: bool,
        claimed: &mut Vec<(SubagentStatusView, u64)>,
    ) {
        let targets = {
            let mut state = self.inner.state.lock().await;
            let mut targets = Vec::new();
            for (agent_id, expected_epoch) in candidates {
                if let Some(agent) = state.agents.get_mut(agent_id)
                    && agent.run_epoch == *expected_epoch
                    && !agent.status.is_terminal()
                    && (!matches!(agent.run_state, ChildRunState::CommittingTerminal)
                        || aborted_ids.contains(agent_id))
                {
                    targets.push(claim_cancel_target(agent, *expected_epoch, diagnostic));
                }
            }
            targets
        };
        self.persist_and_commit_cancelled(
            sink,
            targets,
            diagnostic,
            acknowledge_all.then_some(candidates),
            claimed,
        )
        .await;
    }

    async fn persist_and_commit_cancelled(
        &self,
        sink: Option<&SubagentEventSink>,
        targets: Vec<CancelTarget>,
        diagnostic: &ErrorInfo,
        acknowledge_candidates: Option<&[(SubagentId, u64)]>,
        claimed: &mut Vec<(SubagentStatusView, u64)>,
    ) {
        if targets.is_empty() && acknowledge_candidates.is_none_or(<[_]>::is_empty) {
            return;
        }
        for target in &targets {
            persist_terminal_record(sink, target.record.clone()).await;
        }
        let mut notifications = self.inner.completion_notifications.lock().await;
        let mut state = self.inner.state.lock().await;
        if let Some(candidates) = acknowledge_candidates {
            for (agent_id, expected_epoch) in candidates {
                if let Some(agent) = state.agents.get_mut(agent_id)
                    && agent.run_epoch == *expected_epoch
                {
                    agent.completion_notification_acknowledged = true;
                    notifications.retain(|(epoch, status)| {
                        !(status.agent_id == *agent_id && *epoch == *expected_epoch)
                    });
                }
            }
        }
        for target in targets {
            if let Some(agent) = state.agents.get_mut(&target.agent_id)
                && agent.run_epoch == target.expected_epoch
                && !agent.status.is_terminal()
            {
                agent.run_state = ChildRunState::PendingStart;
                agent.active_guard = None;
                agent.pending_queued_messages.clear();
                agent.elapsed_ms = target.elapsed_ms;
                agent.status = SubagentStatusLabel::Cancelled;
                agent.summary = "child cancelled by parent".to_owned();
                agent.diagnostics = Some(diagnostic.clone());
                agent.completion_notification_acknowledged = true;
                notifications.retain(|(epoch, status)| {
                    !(status.agent_id == target.agent_id && *epoch == target.expected_epoch)
                });
                claimed.push((agent.status_view(), agent.run_epoch));
            }
        }
    }

    async fn publish_cancelled_outcomes(
        &self,
        sink: Option<&SubagentEventSink>,
        claimed: Vec<(SubagentStatusView, u64)>,
    ) {
        let activity_hub = self.attached_activity_hub();
        for (view, run_epoch) in &claimed {
            publish_terminal_activity_snapshot(
                activity_hub.clone(),
                view.agent_id.clone(),
                view.task_id.clone(),
                *run_epoch,
                SubagentActivityPhase::Cancelled,
                &view.summary,
            );
        }
        for (view, _) in &claimed {
            emit_terminal_journal_event(sink, view).await;
        }
    }

    async fn wait_or_abort_cancelled_children(
        &self,
        graceful_wait_ids: &[(SubagentId, u64)],
        deadline: tokio::time::Instant,
        sink: Option<&SubagentEventSink>,
        claimed: &mut Vec<(SubagentStatusView, u64)>,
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
                let mut aborted_handles = Vec::new();
                let mut aborted_ids = HashSet::new();
                let mut cascade_runtimes = Vec::new();
                let mut timed_out_candidates = Vec::new();
                {
                    let mut state = self.inner.state.lock().await;
                    for (id, cancelled_epoch) in graceful_wait_ids {
                        if !state.agents.get(id).is_some_and(|agent| {
                            agent.run_epoch == *cancelled_epoch && !agent.status.is_terminal()
                        }) {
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
                unwind_aborted_handles(aborted_handles).await;
                for child_runtime in cascade_runtimes {
                    cascade_cancel_runtime(&child_runtime).await;
                }
                self.claim_and_commit_surviving(
                    sink,
                    &timed_out_candidates,
                    &aborted_ids,
                    &timeout_diag,
                    false,
                    claimed,
                )
                .await;
                return;
            }
        }
    }
}
