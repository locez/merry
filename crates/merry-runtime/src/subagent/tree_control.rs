//! Hierarchical recursive inspection, control, cold read-only lazy walk, and
//! direct-child write-boundary helpers for [`SubagentManager`].
//!
//! Host/TUI surfaces may traverse and control descendants across `.`-separated
//! subagent paths (`agent-1.1`, `agent-1.1.2`), whereas LLM-facing write tools
//! remain strictly direct-child-only and emit self-explanatory guidance hints
//! when given a descendant ID.

use super::{
    SendSubagentMessageOptions, SubagentInspectSession, SubagentManager, SubagentPersistencePolicy,
    SubagentResultView, SubagentStatusLabel, SubagentStatusView,
    events::{PersistedSubagentRecord, child_session_id_for_agent},
    manager::ManagedSubagent,
    protocol::{SendSubagentMessageOutcome, SendSubagentMessageOutput, WaitSubagentsOutput},
};
use crate::{LoadedSession, RuntimeError, SessionStore, SessionTranscriptItem, UserMessageInput};
use merry_core::{ErrorInfo, SubagentId};
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::broadcast;

/// Defensive depth bound for cold read-only `subagents_store` traversal.
const MAX_COLD_WALK_DEPTH: usize = 16;

/// Returns true when `candidate` is a strict `.`-separated descendant of `ancestor`
/// (for example `agent-1.1` or `agent-1.1.2` under `agent-1`, or `agent-1.1.2` under `agent-1.1`).
pub(super) fn is_strict_descendant_of(candidate: &SubagentId, ancestor: &SubagentId) -> bool {
    candidate
        .as_str()
        .strip_prefix(ancestor.as_str())
        .is_some_and(|rest| rest.starts_with('.') && rest.len() > 1)
}

/// Finds the longest matching direct child ID in `agents` that is a strict ancestor of `target`.
pub(super) fn find_direct_ancestor_id(
    agents: &BTreeMap<SubagentId, ManagedSubagent>,
    target: &SubagentId,
) -> Option<SubagentId> {
    agents
        .keys()
        .filter(|direct_id| is_strict_descendant_of(target, direct_id))
        .max_by_key(|direct_id| direct_id.as_str().len())
        .cloned()
}

/// Builds a self-explanatory direct-child write-boundary guidance hint when an
/// unknown ID contains `.` and matches a direct child ancestor in `agents`.
pub(super) fn descendant_guidance_hint(
    agents: &BTreeMap<SubagentId, ManagedSubagent>,
    unknown_id: &SubagentId,
) -> Option<String> {
    if !unknown_id.as_str().contains('.') {
        return None;
    }
    let parent = find_direct_ancestor_id(agents, unknown_id)?;
    Some(format!(
        "subagent {unknown_id} is a descendant of {parent}, not a direct child; coordinate via {parent}"
    ))
}

impl SubagentManager {
    /// Returns a full read-only tree snapshot of all direct children with their
    /// descendants recursively nested under each node's `children` field.
    ///
    /// Hot children are traversed through their live [`SubagentManager`].
    /// Cold persisted children (`agent: None` and non-`Ephemeral`) are lazily
    /// walked read-only via `subagents_store` + [`LoadedSession::load`] without
    /// waking any intermediate `Agent`.
    pub async fn snapshot_tree(&self) -> Vec<SubagentStatusView> {
        let entries = {
            let state = self.inner.state.lock().await;
            state
                .agents
                .values()
                .map(|agent| {
                    let is_hot = agent.agent.is_some();
                    let child_mgr = agent
                        .agent
                        .as_ref()
                        .and_then(|child| child.runtime().subagent_manager().cloned());
                    (
                        agent.status_view(),
                        is_hot,
                        child_mgr,
                        agent.task.persistence(),
                    )
                })
                .collect::<Vec<_>>()
        };

        let child_store = self.attached_child_session_store();
        let mut views = Vec::with_capacity(entries.len());
        for (mut view, is_hot, child_mgr, persistence) in entries {
            if let Some(mgr) = child_mgr {
                let children = Box::pin(mgr.snapshot_tree()).await;
                view.active_children = count_active_in_tree(&children);
                view.children = children;
            } else if !is_hot
                && persistence != SubagentPersistencePolicy::Ephemeral
                && let Some(store) = child_store.as_ref()
            {
                view.children =
                    cold_walk_children(Arc::clone(store), &view.agent_id, MAX_COLD_WALK_DEPTH)
                        .await;
                view.active_children = 0;
            }
            views.push(view);
        }
        views
    }

    /// Returns the live child [`crate::Runtime`] for a hot direct or nested descendant.
    pub(crate) async fn hot_descendant_runtime(&self, id: &SubagentId) -> Option<crate::Runtime> {
        let next = {
            let state = self.inner.state.lock().await;
            if let Some(a) = state.agents.get(id) {
                return a.agent.as_ref().map(|c| c.runtime().clone());
            }
            let anc = find_direct_ancestor_id(&state.agents, id)?;
            state
                .agents
                .get(&anc)?
                .agent
                .as_ref()?
                .runtime()
                .subagent_manager()
                .cloned()?
        };
        Box::pin(next.hot_descendant_runtime(id)).await
    }

    /// Inspects either a direct child or a nested `.`-separated descendant.
    ///
    /// Returns live transcript + live event stream when the target is hot, or
    /// performs a read-only cold lazy walk via `subagents_store` +
    /// [`LoadedSession::load`] without waking intermediate `Agent`s.
    pub async fn inspect_descendant(
        &self,
        agent_id: &SubagentId,
    ) -> Option<SubagentInspectSession> {
        let route = {
            let state = self.inner.state.lock().await;
            if state.agents.contains_key(agent_id) {
                let agent = &state.agents[agent_id];
                let is_hot = agent.agent.is_some();
                let child_mgr = agent
                    .agent
                    .as_ref()
                    .and_then(|child| child.runtime().subagent_manager().cloned());
                InspectRoute::Direct {
                    is_hot,
                    child_mgr,
                    persistence: agent.task.persistence(),
                }
            } else {
                let ancestor_id = find_direct_ancestor_id(&state.agents, agent_id)?;
                let ancestor = &state.agents[&ancestor_id];
                let child_mgr = ancestor
                    .agent
                    .as_ref()
                    .and_then(|child| child.runtime().subagent_manager().cloned());
                InspectRoute::Descendant {
                    ancestor_id,
                    ancestor_hot: ancestor.agent.is_some(),
                    child_mgr,
                    persistence: ancestor.task.persistence(),
                }
            }
        };

        match route {
            InspectRoute::Direct {
                is_hot,
                child_mgr,
                persistence,
            } => {
                let mut session = self.inspect(agent_id).await?;
                if let Some(mgr) = child_mgr {
                    let children = Box::pin(mgr.snapshot_tree()).await;
                    session.status.active_children = count_active_in_tree(&children);
                    session.status.children = children;
                } else if !is_hot
                    && persistence != SubagentPersistencePolicy::Ephemeral
                    && let Some(store) = self.attached_child_session_store()
                {
                    session.status.children =
                        cold_walk_children(store, agent_id, MAX_COLD_WALK_DEPTH).await;
                    session.status.active_children = 0;
                }
                Some(session)
            }
            InspectRoute::Descendant {
                ancestor_id,
                ancestor_hot,
                child_mgr,
                persistence,
            } => {
                if ancestor_hot {
                    let mgr = child_mgr?;
                    return Box::pin(mgr.inspect_descendant(agent_id)).await;
                }
                if persistence == SubagentPersistencePolicy::Ephemeral {
                    return None;
                }
                let store = self.attached_child_session_store()?;
                cold_inspect_descendant(store, &ancestor_id, agent_id, MAX_COLD_WALK_DEPTH).await
            }
        }
    }

    /// Sends a follow-up message to a direct child or nested descendant (host/TUI only).
    ///
    /// Hot paths forward directly through existing `ActiveChildRun` (`AgentControl` /
    /// `AgentInput`) or idle `Agent` handles. Cold dormant intermediate ancestors return
    /// [`RuntimeError::SubagentAncestorDormant`] instructing the caller to wake the
    /// ancestor first (never performs chained cold wake).
    pub async fn send_descendant_message(
        &self,
        agent_id: &SubagentId,
        message: String,
    ) -> Result<(), RuntimeError> {
        let output = self
            .send_descendant_message_with_options(
                agent_id,
                message,
                SendSubagentMessageOptions::default(),
            )
            .await?;
        match output.outcome {
            SendSubagentMessageOutcome::Accepted | SendSubagentMessageOutcome::Woken => Ok(()),
            SendSubagentMessageOutcome::NotFoundOrNotOwned
            | SendSubagentMessageOutcome::Saturated
            | SendSubagentMessageOutcome::SessionClosing => {
                Err(RuntimeError::InvalidSubagentSelection {
                    operation: "send_descendant_message",
                })
            }
        }
    }

    /// Sends a follow-up message with explicit delivery options to a direct child
    /// or nested descendant (host/TUI only).
    pub async fn send_descendant_message_with_options(
        &self,
        agent_id: &SubagentId,
        message: String,
        options: SendSubagentMessageOptions,
    ) -> Result<SendSubagentMessageOutput, RuntimeError> {
        let _ = UserMessageInput::text_only(message.trim()).map_err(|_| {
            RuntimeError::InvalidSubagentSelection {
                operation: "send_descendant_message",
            }
        })?;
        let route = {
            let state = self.inner.state.lock().await;
            if state.agents.contains_key(agent_id) {
                ControlRoute::Direct
            } else if let Some(ancestor_id) = find_direct_ancestor_id(&state.agents, agent_id) {
                let ancestor = &state.agents[&ancestor_id];
                let child_mgr = ancestor
                    .agent
                    .as_ref()
                    .and_then(|child| child.runtime().subagent_manager().cloned());
                ControlRoute::Descendant {
                    ancestor_id,
                    ancestor_hot: ancestor.agent.is_some(),
                    child_mgr,
                }
            } else {
                ControlRoute::Unknown
            }
        };

        match route {
            ControlRoute::Direct => {
                self.send_message_with_options(agent_id, message, options)
                    .await
            }
            ControlRoute::Descendant {
                ancestor_id,
                ancestor_hot,
                child_mgr,
            } => {
                if !ancestor_hot {
                    return Err(RuntimeError::SubagentAncestorDormant {
                        agent_id: agent_id.clone(),
                        ancestor_id,
                    });
                }
                let Some(mgr) = child_mgr else {
                    return Err(RuntimeError::InvalidSubagentSelection {
                        operation: "send_descendant_message",
                    });
                };
                Box::pin(mgr.send_descendant_message_with_options(agent_id, message, options)).await
            }
            ControlRoute::Unknown => Err(RuntimeError::InvalidSubagentSelection {
                operation: "send_descendant_message",
            }),
        }
    }

    /// Cancels a direct child or nested descendant (host/TUI only).
    ///
    /// Hot nodes are cancelled via existing `ActiveChildRun.control` (`AgentControl`).
    /// Already-terminal cold nodes are a read-only no-op and never wake dormant ancestors.
    pub async fn cancel_descendant(
        &self,
        agent_id: &SubagentId,
    ) -> Result<WaitSubagentsOutput, RuntimeError> {
        let route = {
            let state = self.inner.state.lock().await;
            if state.agents.contains_key(agent_id) {
                CancelRoute::Direct
            } else if let Some(ancestor_id) = find_direct_ancestor_id(&state.agents, agent_id) {
                let ancestor = &state.agents[&ancestor_id];
                let child_mgr = ancestor
                    .agent
                    .as_ref()
                    .and_then(|child| child.runtime().subagent_manager().cloned());
                CancelRoute::Descendant {
                    ancestor_id,
                    ancestor_hot: ancestor.agent.is_some(),
                    child_mgr,
                    persistence: ancestor.task.persistence(),
                }
            } else {
                CancelRoute::Unknown
            }
        };

        match route {
            CancelRoute::Direct => self.cancel(std::slice::from_ref(agent_id)).await,
            CancelRoute::Descendant {
                ancestor_id,
                ancestor_hot,
                child_mgr,
                persistence,
            } => {
                if ancestor_hot {
                    let Some(mgr) = child_mgr else {
                        return Ok(WaitSubagentsOutput::new(Vec::new()));
                    };
                    return Box::pin(mgr.cancel_descendant(agent_id)).await;
                }
                // Dormant cold ancestor: descendant is already terminal/inactive; no-op.
                if persistence == SubagentPersistencePolicy::Ephemeral {
                    return Ok(WaitSubagentsOutput::new(Vec::new()));
                }
                let Some(store) = self.attached_child_session_store() else {
                    return Ok(WaitSubagentsOutput::new(Vec::new()));
                };
                let found =
                    cold_inspect_descendant(store, &ancestor_id, agent_id, MAX_COLD_WALK_DEPTH)
                        .await;
                let agents = found.into_iter().map(|s| s.status).collect();
                Ok(WaitSubagentsOutput::new(agents))
            }
            CancelRoute::Unknown => Ok(WaitSubagentsOutput::new(Vec::new())),
        }
    }
}

enum InspectRoute {
    Direct {
        is_hot: bool,
        child_mgr: Option<SubagentManager>,
        persistence: SubagentPersistencePolicy,
    },
    Descendant {
        ancestor_id: SubagentId,
        ancestor_hot: bool,
        child_mgr: Option<SubagentManager>,
        persistence: SubagentPersistencePolicy,
    },
}

enum ControlRoute {
    Direct,
    Descendant {
        ancestor_id: SubagentId,
        ancestor_hot: bool,
        child_mgr: Option<SubagentManager>,
    },
    Unknown,
}

enum CancelRoute {
    Direct,
    Descendant {
        ancestor_id: SubagentId,
        ancestor_hot: bool,
        child_mgr: Option<SubagentManager>,
        persistence: SubagentPersistencePolicy,
    },
    Unknown,
}

fn count_active_in_tree(nodes: &[SubagentStatusView]) -> usize {
    nodes.iter().fold(0usize, |acc, node| {
        let self_active = usize::from(!node.is_terminal());
        acc.saturating_add(self_active)
            .saturating_add(count_active_in_tree(&node.children))
    })
}

async fn cold_walk_children(
    parent_subagents_store: Arc<dyn SessionStore>,
    parent_agent_id: &SubagentId,
    remaining_depth: usize,
) -> Vec<SubagentStatusView> {
    if remaining_depth == 0 {
        return Vec::new();
    }
    let parent_session_id = child_session_id_for_agent(parent_agent_id);
    let Ok(loaded) = LoadedSession::load(parent_subagents_store.as_ref(), &parent_session_id).await
    else {
        return Vec::new();
    };
    let records = loaded.persisted_subagents().to_vec();
    if records.is_empty() {
        return Vec::new();
    }
    let next_store = parent_subagents_store.subagents_store(&parent_session_id);
    let mut views = Vec::with_capacity(records.len());
    for record in records {
        let persistence = record.persistence.unwrap_or_default();
        let mut view = cold_status_view_from_record(record);
        if persistence != SubagentPersistencePolicy::Ephemeral
            && let Some(store) = next_store.as_ref()
        {
            view.children = Box::pin(cold_walk_children(
                Arc::clone(store),
                &view.agent_id,
                remaining_depth - 1,
            ))
            .await;
        }
        views.push(view);
    }
    views
}

async fn cold_inspect_descendant(
    parent_subagents_store: Arc<dyn SessionStore>,
    current_parent_id: &SubagentId,
    target_id: &SubagentId,
    remaining_depth: usize,
) -> Option<SubagentInspectSession> {
    if remaining_depth == 0 {
        return None;
    }
    let parent_session_id = child_session_id_for_agent(current_parent_id);
    let loaded = LoadedSession::load(parent_subagents_store.as_ref(), &parent_session_id)
        .await
        .ok()?;
    let records = loaded.persisted_subagents();
    let next_store = parent_subagents_store.subagents_store(&parent_session_id);

    if let Some(record) = records.iter().find(|r| r.agent_id == *target_id).cloned() {
        let persistence = record.persistence.unwrap_or_default();
        let task = if record.task.trim().is_empty() {
            record.summary.clone()
        } else {
            record.task.clone()
        };
        let mut status = cold_status_view_from_record(record);
        let transcript: Vec<SessionTranscriptItem> = if persistence
            != SubagentPersistencePolicy::Ephemeral
            && let Some(store) = next_store.as_ref()
        {
            status.children = Box::pin(cold_walk_children(
                Arc::clone(store),
                target_id,
                remaining_depth - 1,
            ))
            .await;
            LoadedSession::load(store.as_ref(), &child_session_id_for_agent(target_id))
                .await
                .map(|s| s.transcript_items())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let (_closed_tx, events) = broadcast::channel(1);
        return Some(SubagentInspectSession {
            status,
            task,
            transcript,
            events,
        });
    }

    let ancestor = records
        .iter()
        .filter(|r| is_strict_descendant_of(target_id, &r.agent_id))
        .max_by_key(|r| r.agent_id.as_str().len())?;
    if ancestor.persistence == Some(SubagentPersistencePolicy::Ephemeral) {
        return None;
    }
    let next_store = next_store?;
    let next_parent_id = ancestor.agent_id.clone();
    Box::pin(cold_inspect_descendant(
        next_store,
        &next_parent_id,
        target_id,
        remaining_depth - 1,
    ))
    .await
}

fn cold_status_view_from_record(record: PersistedSubagentRecord) -> SubagentStatusView {
    let (status, summary, diagnostics) = if record.status.is_terminal() {
        (record.status, record.summary, record.diagnostic)
    } else {
        (
            SubagentStatusLabel::Cancelled,
            "interrupted by previous session exit".to_owned(),
            Some(
                ErrorInfo::new(
                    "subagent_interrupted",
                    "subagent was still active when the previous session exited; wake its ancestor to resume",
                )
                .expect("static diagnostic code is valid"),
            ),
        )
    };
    let result = (status == SubagentStatusLabel::Completed)
        .then(|| {
            SubagentResultView::from_parts(record.conclusion.as_deref(), record.structured_output)
        })
        .flatten();
    SubagentStatusView {
        agent_id: record.agent_id,
        task_id: record.task_id,
        display_name: record.display_name,
        role: record.role,
        model: record.model,
        reasoning_effort: record.reasoning_effort,
        context_window_tokens: record.context_window_tokens,
        status,
        summary,
        result,
        changed_paths: record.changed_paths,
        commands_run: super::receipt::bounded_commands_run(record.commands_run),
        failed_tool_calls: record.failed_tool_calls,
        diagnostics,
        turns_used: record.turns_used,
        tool_calls: record.tool_calls,
        elapsed_ms: record.elapsed_ms,
        usage: record.usage,
        last_output_rate: None,
        raw_output_bytes: 0,
        active_children: 0,
        children: Vec::new(),
    }
}
