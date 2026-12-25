//! Projection for `spawn_subagents` / `wait_subagents` into cohesive Main Crew Cards
//! (`TimelineItem::SubagentCrew`) and TUI-only human-readable activity formatting.

use crate::tui::{
    state::{SubagentCrewNotice, SubagentCrewView, SubagentUpdate, TimelineItem, TuiState},
    subagent_view::SubagentPhase,
};
use serde::Deserialize;
use serde_json::{Map, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SubagentOrchestrationCall {
    Spawn { crew_timeline_index: usize },
    Wait { crew_timeline_index: Option<usize> },
}

impl SubagentOrchestrationCall {
    pub(super) fn index_mut(&mut self) -> Option<&mut usize> {
        match self {
            Self::Spawn {
                crew_timeline_index,
            } => Some(crew_timeline_index),
            Self::Wait {
                crew_timeline_index,
            } => crew_timeline_index.as_mut(),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct SpawnResultEnvelope {
    spawned: Vec<SpawnedAgentRecord>,
    rejected: Vec<RejectedAgentRecord>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct SpawnedAgentRecord {
    agent_id: String,
    task_id: Option<String>,
    display_name: Option<String>,
    name: Option<String>,
    role: Option<String>,
    status: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RejectedAgentRecord {
    reason: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct WaitResultEnvelope {
    timed_out: bool,
    yielded_for_steer: bool,
    pending_agent_ids: Vec<String>,
}

fn mutate_crew(state: &mut TuiState, idx: usize, f: impl FnOnce(&mut SubagentCrewView)) {
    state.mutate_timeline_item(idx, |slot| match slot {
        TimelineItem::SubagentCrew(crew) => {
            f(crew);
            true
        }
        _ => false,
    });
}

pub(super) fn start_spawn_subagents(args: &Map<String, Value>, state: &mut TuiState) -> usize {
    let pending_labels = args
        .get("tasks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(i, task)| {
            ["display_name", "name", "role"]
                .into_iter()
                .find_map(|k| task.get(k).and_then(Value::as_str).map(str::trim))
                .filter(|s| !s.is_empty())
                .map(crate::text::without_control_chars)
                .unwrap_or_else(|| format!("agent-{}", i + 1))
        })
        .collect();
    let idx = state.timeline().len();
    state.push_timeline_item(TimelineItem::SubagentCrew(SubagentCrewView {
        agent_ids: Vec::new(),
        pending_labels,
        notice: None,
        collapsed: false,
    }));
    idx
}

pub(super) fn attach_agent_to_crew(state: &mut TuiState, crew_idx: usize, agent_id: &str) {
    mutate_crew(state, crew_idx, |crew| {
        if !crew.agent_ids.iter().any(|id| id == agent_id) {
            crew.agent_ids.push(agent_id.to_owned());
        }
        if crew.agent_ids.len() >= crew.pending_labels.len() {
            crew.pending_labels.clear();
        }
    });
}

/// Finishes `spawn_subagents` (live or resume replay), binding `spawned[].agent_id`
/// in place on `SubagentCrew` without clobbering live/terminal phase, conclusion, or diagnostics.
pub(super) fn finish_spawn_subagents(
    state: &mut TuiState,
    crew_idx: usize,
    output_text: &str,
    failed: bool,
    cancelled_by_user: bool,
    diagnostic_body: Option<String>,
) {
    if cancelled_by_user {
        mutate_crew(state, crew_idx, |crew| {
            crew.pending_labels.clear();
            crew.notice = SubagentCrewNotice::warning("cancelled by user");
        });
        return;
    }
    let fail_diag = |state: &mut TuiState, body: String| {
        state.replace_timeline_item(
            crew_idx,
            TimelineItem::Diagnostic {
                title: "spawn_subagents failed".to_owned(),
                body,
            },
        );
    };
    let Ok(envelope) = serde_json::from_str::<SpawnResultEnvelope>(output_text) else {
        if failed {
            fail_diag(
                state,
                diagnostic_body.unwrap_or_else(|| output_text.to_owned()),
            );
        } else {
            mutate_crew(state, crew_idx, |crew| crew.pending_labels.clear());
        }
        return;
    };

    let mut bound_ids = Vec::with_capacity(envelope.spawned.len());
    for s in envelope.spawned {
        let phase = match s.status.as_deref() {
            Some("running") => SubagentPhase::Running,
            Some("completed") => SubagentPhase::Completed,
            Some("failed") => SubagentPhase::Failed,
            Some("cancelled") => SubagentPhase::Cancelled,
            Some("blocked") => SubagentPhase::Blocked,
            _ => SubagentPhase::Starting,
        };
        bound_ids.push(s.agent_id.clone());
        let mut u = SubagentUpdate::new(s.agent_id, s.task_id.unwrap_or_default(), phase, "");
        u.display_name = s.display_name.or(s.name);
        u.role = s.role;
        u.crew_timeline_index = Some(crew_idx);
        state.bind_or_insert_crew_subagent(crew_idx, u);
    }
    if bound_ids.is_empty() && failed {
        fail_diag(state, output_text.to_owned());
        return;
    }
    for other_idx in 0..state.timeline().len() {
        if other_idx != crew_idx
            && matches!(state.timeline()[other_idx], TimelineItem::SubagentCrew(_))
        {
            state.mutate_timeline_item(other_idx, |slot| {
                let TimelineItem::SubagentCrew(crew) = slot else {
                    return false;
                };
                let before = crew.agent_ids.len();
                crew.agent_ids.retain(|id| !bound_ids.contains(id));
                crew.agent_ids.len() != before
            });
        }
    }
    let notice = envelope
        .rejected
        .first()
        .map(|r| {
            let reason = r.reason.trim();
            let reason = if reason.is_empty() {
                "request rejected"
            } else {
                reason
            };
            format!("{} rejected: {reason}", envelope.rejected.len())
        })
        .or_else(|| failed.then_some(diagnostic_body).flatten())
        .and_then(SubagentCrewNotice::warning);
    mutate_crew(state, crew_idx, |crew| {
        for id in &bound_ids {
            if !crew.agent_ids.iter().any(|existing| existing == id) {
                crew.agent_ids.push(id.clone());
            }
        }
        crew.pending_labels.clear();
        if notice.is_some() {
            crew.notice = notice;
        }
    });
}

fn wait_handoff_hint(env: &WaitResultEnvelope) -> Option<String> {
    let n = env.pending_agent_ids.len();
    if env.yielded_for_steer {
        Some(match n {
            0 => "Wait yielded for steering".to_owned(),
            n => format!("Wait yielded for steering ({n} running)"),
        })
    } else if env.timed_out {
        Some(match n {
            0 => "Continuing in background".to_owned(),
            n => format!("Continuing in background ({n} running)"),
        })
    } else {
        None
    }
}

fn wait_target_crew_indices(
    state: &TuiState,
    crew_idx: Option<usize>,
    pending_agent_ids: &[String],
) -> Vec<usize> {
    let mut indices = Vec::new();
    for agent_id in pending_agent_ids {
        if let Some(idx) = state
            .subagent_by_id(agent_id)
            .and_then(|entry| entry.timeline_index)
            && matches!(
                state.timeline().get(idx),
                Some(TimelineItem::SubagentCrew(_))
            )
            && !indices.contains(&idx)
        {
            indices.push(idx);
        }
    }
    if indices.is_empty()
        && let Some(idx) = crew_idx
    {
        indices.push(idx);
    }
    indices
}

pub(super) fn finish_wait_subagents(
    state: &mut TuiState,
    crew_idx: Option<usize>,
    output_text: &str,
    failed: bool,
    cancelled_by_user: bool,
    diagnostic_body: Option<String>,
) {
    if cancelled_by_user {
        let detail = "wait cancelled by user".to_owned();
        if let Some(idx) = crew_idx {
            mutate_crew(state, idx, |crew| {
                crew.notice = SubagentCrewNotice::warning(detail.clone());
            });
        }
        state.push_timeline_item(TimelineItem::Muted {
            title: "Subagents wait".to_owned(),
            detail,
        });
        return;
    }
    if failed {
        state.push_timeline_item(TimelineItem::Diagnostic {
            title: "wait_subagents failed".to_owned(),
            body: diagnostic_body.unwrap_or_else(|| output_text.to_owned()),
        });
        return;
    }
    let Ok(env) = serde_json::from_str::<WaitResultEnvelope>(output_text) else {
        return;
    };
    let Some(detail) = wait_handoff_hint(&env) else {
        return;
    };
    let target_indices = wait_target_crew_indices(state, crew_idx, &env.pending_agent_ids);
    for idx in target_indices {
        let should_attach = matches!(
            state.timeline().get(idx),
            Some(TimelineItem::SubagentCrew(crew))
                if !crew.has_warning_notice() && state.is_subagent_crew_active(crew)
        );
        if should_attach {
            mutate_crew(state, idx, |crew| {
                crew.notice = SubagentCrewNotice::info(detail.clone());
            });
        }
    }
    state.push_timeline_item(TimelineItem::Muted {
        title: "Subagents still running".to_owned(),
        detail,
    });
}
