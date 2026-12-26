//! Semantic `ToolBatch` projection, mixed-batch partitioning, scoped cancellation,
//! and conservative historical replay aggregation.

use super::{
    StartedToolView,
    mcp_output::{completed_mcp_view, parse_mcp_search_display, parse_mcp_tool_name},
    patch_output::parse_apply_patch_view,
    tool_output::{
        compact_tool_output, completed_plan_or_todo_view, completed_process_view,
        completed_read_item, completed_tool_title, expanded_tool_title, failed_tool_body,
        permission_output_bodies, started_tool_title_and_detail,
    },
};
use crate::tui::{
    process_output::process_exit_code,
    state::{
        CommandView, TimelineItem, ToolBatchChild, ToolBatchChildKind, ToolBatchChildStatus,
        ToolBatchView, TuiState,
    },
};
use merry::events::{PendingToolCall, ToolCallId, ToolCallResult};
use merry::tools::{APPLY_PATCH_TOOL, READ_FILE_TOOL};
use serde_json::{Map, Value};
use tokio::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolLocation {
    Standalone(usize),
    BatchChild {
        batch_timeline_index: usize,
        child_index: usize,
    },
}

impl ToolLocation {
    pub(super) fn index_mut(&mut self) -> &mut usize {
        match self {
            Self::Standalone(idx)
            | Self::BatchChild {
                batch_timeline_index: idx,
                ..
            } => idx,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ReplayExploreAnchor {
    pub(super) timeline_index: usize,
    pub(super) first_child: Option<(ToolBatchChildKind, String)>,
}

pub(super) fn is_subagent_orchestration_tool(name: &str) -> bool {
    matches!(name, "spawn_subagents" | "wait_subagents")
}

fn classify_tool_batch_kind(name: &str, args: &Map<String, Value>) -> ToolBatchChildKind {
    match name {
        READ_FILE_TOOL | "read_plan" => ToolBatchChildKind::Read,
        merry::mcp::MCP_SEARCH_TOOL
        | "glob"
        | "grep"
        | "search_files"
        | "list_dir"
        | "list_files"
        | "web_search"
        | "web_fetch" => ToolBatchChildKind::Search,
        APPLY_PATCH_TOOL => ToolBatchChildKind::Patch,
        "run_process" => ToolBatchChildKind::Run,
        merry::mcp::MCP_CALL_TOOL
            if args
                .get("tool")
                .and_then(Value::as_str)
                .is_some_and(is_read_only_mcp) =>
        {
            ToolBatchChildKind::ReadOnlyMcp
        }
        _ if parse_mcp_tool_name(name).is_some_and(|(_, t)| is_read_only_mcp(t)) => {
            ToolBatchChildKind::ReadOnlyMcp
        }
        _ => ToolBatchChildKind::Other,
    }
}

fn is_read_only_mcp(tool: &str) -> bool {
    let lower = tool.trim().to_ascii_lowercase();
    const MUT: &[&str] = &[
        "write", "create", "delete", "remove", "update", "edit", "patch", "post", "put", "exec",
        "run", "mutate", "set_", "send", "cancel", "stop",
    ];
    const READ: &[&str] = &[
        "get", "read", "list", "search", "find", "query", "describe", "inspect", "fetch", "show",
        "view", "lookup",
    ];
    !lower.is_empty()
        && !MUT.iter().any(|tok| lower.contains(tok))
        && READ.iter().any(|p| {
            lower.starts_with(p)
                && matches!(lower.as_bytes().get(p.len()), None | Some(b'_' | b'-'))
        })
}

fn mutate_batch(state: &mut TuiState, idx: usize, f: impl FnOnce(&mut ToolBatchView) -> bool) {
    state.mutate_timeline_item(idx, |slot| match slot {
        TimelineItem::ToolBatch(batch) => f(batch),
        _ => false,
    });
}

pub(super) fn finalize_batch_child(
    state: &mut TuiState,
    batch_idx: usize,
    child_idx: usize,
    item: TimelineItem,
    status: ToolBatchChildStatus,
    diagnostic_summary: Option<String>,
) {
    mutate_batch(state, batch_idx, |batch| {
        let Some(child) = batch.children.get_mut(child_idx) else {
            return false;
        };
        child.item = item;
        child.status = status;
        child.diagnostic_summary = diagnostic_summary;
        if status.is_problem() {
            batch.collapsed = false;
            batch.auto_collapse_disabled = true;
        }
        batch.apply_semantic_fold_on_completion();
        true
    });
}

pub(super) fn finish_pending_batch_child(
    state: &mut TuiState,
    batch_idx: usize,
    child_idx: usize,
    tool: &StartedToolView,
    status_label: &str,
) {
    let status = match status_label {
        "cancelled" => ToolBatchChildStatus::Cancelled,
        "failed" => ToolBatchChildStatus::Failed,
        _ => ToolBatchChildStatus::Interrupted,
    };
    mutate_batch(state, batch_idx, |batch| {
        let Some(child) = batch.children.get_mut(child_idx) else {
            return false;
        };
        if child.status.is_finished() {
            return false;
        }
        child.status = status;
        child.item = TimelineItem::Muted {
            title: completed_tool_title(tool, status_label),
            detail: String::new(),
        };
        child.diagnostic_summary = Some(status_label.to_owned());
        batch.collapsed = false;
        batch.auto_collapse_disabled = true;
        if !batch.has_running() {
            batch.elapsed = batch
                .elapsed
                .or_else(|| batch.started_at.map(|s| s.elapsed()));
        }
        true
    });
}

/// Aggregates contiguous succeeded read-only exploration calls during historical replay.
pub(super) fn try_merge_replay_explore(
    anchor: &mut Option<ReplayExploreAnchor>,
    state: &mut TuiState,
    kind: ToolBatchChildKind,
    target: String,
    timeline_index: usize,
) -> Option<usize> {
    if !kind.is_read_only_exploration() {
        *anchor = None;
        return None;
    }
    if let Some(prev) = anchor.as_mut()
        && prev.timeline_index.saturating_add(1) == timeline_index
        && let Some(item) = state.remove_timeline_item(timeline_index)
    {
        let mk = |kind, target, item| ToolBatchChild {
            kind,
            target,
            status: ToolBatchChildStatus::Succeeded,
            item,
            diagnostic_summary: None,
        };
        let next = mk(kind, target, item);
        let prev_idx = prev.timeline_index;
        if let Some((k, t)) = prev.first_child.take()
            && let Some(first_item) = state.timeline().get(prev_idx).cloned()
        {
            state.replace_timeline_item(
                prev_idx,
                TimelineItem::ToolBatch(ToolBatchView {
                    children: vec![mk(k, t, first_item), next],
                    started_at: None,
                    elapsed: None,
                    collapsed: true,
                    auto_collapse_disabled: false,
                }),
            );
        } else {
            mutate_batch(state, prev_idx, |batch| {
                batch.children.push(next);
                batch.collapsed = true;
                true
            });
        }
        return Some(timeline_index);
    }
    *anchor = Some(ReplayExploreAnchor {
        timeline_index,
        first_child: Some((kind, target)),
    });
    None
}

pub(super) fn push_tool_batch(
    calls: Vec<PendingToolCall>,
    started_tools: &mut std::collections::HashMap<ToolCallId, StartedToolView>,
    state: &mut TuiState,
) {
    let batch_timeline_index = state.timeline().len();
    let started_at = Instant::now();
    let mut children = Vec::with_capacity(calls.len());
    for (child_index, call) in calls.into_iter().enumerate() {
        let (call_id, item, started) = build_started_tool(
            call,
            ToolLocation::BatchChild {
                batch_timeline_index,
                child_index,
            },
            started_at,
        );
        children.push(ToolBatchChild {
            kind: started.kind,
            target: started.target.clone(),
            status: ToolBatchChildStatus::Running,
            item,
            diagnostic_summary: None,
        });
        started_tools.insert(call_id, started);
    }
    state.push_timeline_item(TimelineItem::ToolBatch(ToolBatchView {
        children,
        started_at: Some(started_at),
        elapsed: None,
        collapsed: false,
        auto_collapse_disabled: false,
    }));
}

pub(super) fn build_started_tool(
    call: PendingToolCall,
    location: ToolLocation,
    started_at: Instant,
) -> (ToolCallId, TimelineItem, StartedToolView) {
    let (call_id, tool_name) = (call.id().clone(), call.name().clone());
    let args = call.arguments().as_object();
    let str_arg = |k: &str| args.get(k).and_then(Value::as_str);
    let (title, detail) = started_tool_title_and_detail(tool_name.as_str(), args);
    let kind = classify_tool_batch_kind(tool_name.as_str(), args);
    let head = detail
        .split_once("  ")
        .map_or(detail.as_str(), |(h, _)| h)
        .trim();
    let target = if head.is_empty() {
        tool_name.as_str().to_owned()
    } else {
        head.to_owned()
    };
    let item = if tool_name.as_str() == "run_process" {
        TimelineItem::Command {
            view: CommandView::Running {
                detail: detail.clone(),
                started_at,
                live_preview: crate::tui::state::LiveCommandOutput::default(),
                expanded: false,
                user_shell: None,
            },
        }
    } else {
        TimelineItem::ToolRunning {
            title: title.clone(),
            detail: detail.clone(),
            started_at,
            expanded: false,
        }
    };
    let started = StartedToolView {
        mcp_search: (tool_name.as_str() == merry::mcp::MCP_SEARCH_TOOL)
            .then(|| parse_mcp_search_display(args)),
        name: tool_name,
        location,
        kind,
        target,
        title,
        detail,
        started_at: Some(started_at),
        command: str_arg("command").unwrap_or_default().to_owned(),
        cwd: str_arg("cwd").unwrap_or(".").to_owned(),
        patch_argument: str_arg("patch").map(str::to_owned),
    };
    (call_id, item, started)
}

pub(super) fn build_finished_tool_item(
    tool: Option<&StartedToolView>,
    result: &ToolCallResult,
    text: &str,
    failed: bool,
    cancelled_by_user: bool,
) -> (TimelineItem, ToolBatchChildStatus, Option<String>) {
    if let Some(tool) = tool
        && tool.name.as_str() == "run_process"
    {
        let code = process_exit_code(text);
        let item = completed_process_view(tool, text, code, result);
        let (status, diag) = if cancelled_by_user {
            (
                ToolBatchChildStatus::Cancelled,
                Some("cancelled by user".to_owned()),
            )
        } else if failed || code.is_some_and(|c| c != 0) {
            (
                ToolBatchChildStatus::Failed,
                result
                    .diagnostic()
                    .map(|d| d.message().to_owned())
                    .or_else(|| code.map(|c| format!("exit code {c}"))),
            )
        } else {
            (ToolBatchChildStatus::Succeeded, None)
        };
        return (item, status, diag);
    }
    if cancelled_by_user {
        let title = tool.map_or_else(
            || "Tool -> cancelled".to_owned(),
            |t| completed_tool_title(t, "cancelled"),
        );
        let msg = "cancelled by user".to_owned();
        return (
            TimelineItem::Muted {
                title,
                detail: msg.clone(),
            },
            ToolBatchChildStatus::Cancelled,
            Some(msg),
        );
    }
    if failed {
        let body = failed_tool_body(result.diagnostic(), text);
        let first = body
            .lines()
            .find_map(|l| (!l.trim().is_empty()).then(|| l.trim().to_owned()));
        let title = tool.map_or_else(
            || "tool failed".to_owned(),
            |t| completed_tool_title(t, "failed"),
        );
        return (
            TimelineItem::Diagnostic { title, body },
            ToolBatchChildStatus::Failed,
            first,
        );
    }
    let Some(tool) = tool else {
        let item = TimelineItem::Muted {
            title: String::new(),
            detail: String::new(),
        };
        return (item, ToolBatchChildStatus::Succeeded, None);
    };
    let expanded = |title, body| TimelineItem::Expanded {
        title,
        body,
        expanded: false,
    };
    let item = match tool.name.as_str() {
        APPLY_PATCH_TOOL => parse_apply_patch_view(text, tool.patch_argument.as_deref())
            .unwrap_or_else(|| expanded("patch".to_owned(), compact_tool_output(text))),
        READ_FILE_TOOL => completed_read_item(tool, text),
        "request_permissions" => expanded(
            expanded_tool_title(tool),
            permission_output_bodies(text).unwrap_or_else(|| compact_tool_output(text)),
        ),
        _ => completed_plan_or_todo_view(tool, text)
            .or_else(|| completed_mcp_view(tool, text))
            .unwrap_or_else(|| expanded(expanded_tool_title(tool), compact_tool_output(text))),
    };
    (item, ToolBatchChildStatus::Succeeded, None)
}
