use crate::tui::{
    projector::{
        mcp_output::McpSearchDisplay,
        subagent_crew::{
            SubagentOrchestrationCall, attach_agent_to_crew, finish_spawn_subagents,
            finish_wait_subagents, start_spawn_subagents,
        },
        tool_batch::{
            ReplayExploreAnchor, ToolLocation, build_finished_tool_item, build_started_tool,
            finalize_batch_child, finish_pending_batch_child, is_subagent_orchestration_tool,
            push_tool_batch, try_merge_replay_explore,
        },
        tool_output::{completed_tool_title, failed_tool_body, tool_output_text},
    },
    state::{TimelineItem, ToolBatchChildKind, ToolBatchChildStatus, TuiState},
};
use merry::events::SessionTranscriptItem;
use merry::events::{
    PendingToolCall, PlanDocumentStatus, PlanModeState, PlanReviewDecision, RuntimeEvent,
    TOOL_CANCELLED_BY_USER_CODE, ToolCallId, ToolCallResultStatus, ToolName,
};
use std::collections::HashMap;
use tokio::time::Instant;

mod mcp_output;
mod patch_output;
mod subagent_crew;
mod tool_batch;
mod tool_output;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TuiProjector {
    started_tools: HashMap<ToolCallId, StartedToolView>,
    subagent_calls: HashMap<ToolCallId, SubagentOrchestrationCall>,
    active_crew_index: Option<usize>,
    replay_explore_run: Option<ReplayExploreAnchor>,
    in_transcript_replay: bool,
    streaming_assistant_index: Option<usize>,
    compaction_timeline_index: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StartedToolView {
    name: ToolName,
    location: ToolLocation,
    kind: ToolBatchChildKind,
    target: String,
    title: String,
    detail: String,
    patch_argument: Option<String>,
    mcp_search: Option<McpSearchDisplay>,
    command: String,
    cwd: String,
    started_at: Option<Instant>,
}

impl TuiProjector {
    fn adjust_timeline_indices(&mut self, mut map: impl FnMut(&mut usize)) {
        for tool in self.started_tools.values_mut() {
            map(tool.location.index_mut());
        }
        for index in self
            .subagent_calls
            .values_mut()
            .filter_map(SubagentOrchestrationCall::index_mut)
        {
            map(index);
        }
        for index in [
            &mut self.active_crew_index,
            &mut self.streaming_assistant_index,
            &mut self.compaction_timeline_index,
        ]
        .into_iter()
        .flatten()
        {
            map(index);
        }
    }

    /// Shifts live timeline indices when older archived segments are prepended.
    pub(crate) fn shift_timeline_indices(&mut self, shift: usize) {
        if shift == 0 {
            return;
        }
        self.adjust_timeline_indices(|idx| *idx = idx.saturating_add(shift));
        if let Some(anchor) = &mut self.replay_explore_run {
            anchor.timeline_index = anchor.timeline_index.saturating_add(shift);
        }
    }

    fn adjust_indices_after_remove(&mut self, removed: usize) {
        self.adjust_timeline_indices(|idx| {
            if *idx > removed {
                *idx -= 1;
            }
        });
    }

    /// Projects archived transcript items into standalone `TimelineItem`s using
    /// the same formatting and tool-preview rules as live session resume.
    pub(crate) fn project_archived_transcript_items(
        items: Vec<SessionTranscriptItem>,
        template: &TuiState,
    ) -> Vec<TimelineItem> {
        let mut scratch = TuiState::new(
            template.workspace_root().to_path_buf(),
            String::new(),
            template.keymap().clone(),
            template.theme().clone(),
        )
        .with_successful_command_output(template.show_successful_command_output());
        let mut projector = Self::default();
        for item in items {
            projector.apply_transcript_item(item, &mut scratch);
        }
        scratch.into_timeline()
    }

    pub(crate) fn apply_transcript_item(
        &mut self,
        item: SessionTranscriptItem,
        state: &mut TuiState,
    ) {
        match item {
            SessionTranscriptItem::UserMessage { text, .. } => {
                self.replay_explore_run = None;
                state.confirm_or_push_user_input(
                    crate::tui::handoff_launch::display_user_message_text(text),
                );
            }
            SessionTranscriptItem::AssistantText { text } => {
                self.replay_explore_run = None;
                self.streaming_assistant_index = None;
                state.push_timeline_item(TimelineItem::Assistant { text });
            }
            SessionTranscriptItem::AssistantReasoning { text } => {
                self.replay_explore_run = None;
                state.append_reasoning_delta(&text);
                state.finish_reasoning();
            }
            SessionTranscriptItem::ToolCall { call } => {
                let call_id = call.id().clone();
                self.in_transcript_replay = true;
                self.apply(
                    RuntimeEvent::ToolCallStarted {
                        call,
                        source: transcript_source(),
                    },
                    state,
                );
                self.in_transcript_replay = false;
                if let Some(tool) = self.started_tools.get_mut(&call_id) {
                    tool.started_at = None;
                }
            }
            SessionTranscriptItem::ToolResult { result, output, .. } => {
                self.in_transcript_replay = true;
                self.apply(
                    RuntimeEvent::ToolCallFinished {
                        result,
                        output,
                        source: transcript_source(),
                    },
                    state,
                );
                self.in_transcript_replay = false;
            }
        }
    }

    pub(crate) fn apply(&mut self, event: RuntimeEvent, state: &mut TuiState) {
        state.observe_output_rate(&event);
        match event {
            RuntimeEvent::ReasoningDelta { delta, .. } if !delta.is_empty() => {
                state.clear_model_retry();
                state.append_reasoning_delta(&delta);
            }
            RuntimeEvent::ReasoningDelta { .. } => {}
            RuntimeEvent::AssistantMessage { text, .. } => {
                state.clear_model_retry();
                state.finish_reasoning();
                if let Some(index) = self.streaming_assistant_index.take() {
                    state.replace_timeline_item(index, TimelineItem::Assistant { text });
                } else {
                    state.push_timeline_item(TimelineItem::Assistant { text });
                }
            }
            RuntimeEvent::AssistantMessageDelta { delta, .. } if !delta.is_empty() => {
                state.clear_model_retry();
                state.finish_reasoning();
                self.streaming_assistant_index =
                    Some(state.append_assistant_delta(self.streaming_assistant_index, &delta));
            }
            RuntimeEvent::AssistantMessageDelta { .. } => {}
            RuntimeEvent::ModelRetryAttemptStarted {
                attempt,
                max_attempts,
                ..
            } => {
                state.set_model_retry_attempt_started(attempt, max_attempts);
            }
            RuntimeEvent::ModelRetryScheduled {
                attempt,
                next_attempt,
                max_attempts,
                delay_ms,
                error_kind,
                ..
            } => {
                state.finish_reasoning();
                if let Some(index) = self.streaming_assistant_index.take() {
                    state.discard_streaming_assistant(index);
                }
                let first_quota_wait = max_attempts == 0
                    && state
                        .active_model_retry()
                        .is_none_or(|retry| !retry.is_quota_wait());
                state.set_model_retry_scheduled(
                    attempt,
                    next_attempt,
                    max_attempts,
                    delay_ms,
                    error_kind.clone(),
                );
                if first_quota_wait {
                    let countdown = crate::tui::state::format_retry_countdown(
                        std::time::Duration::from_millis(delay_ms),
                    );
                    let title = if error_kind == "quota_exceeded" {
                        "Waiting for quota"
                    } else {
                        "Rate limited"
                    };
                    state.push_timeline_item(TimelineItem::Muted {
                        title: title.to_owned(),
                        detail: format!("retrying in {countdown} (press Esc to cancel)"),
                    });
                }
            }
            RuntimeEvent::ModelRetryExhausted { .. } => {
                state.clear_model_retry();
            }
            RuntimeEvent::AgentRunStateChanged { state: run_state } => {
                state.apply_runtime_run_state(run_state);
            }
            RuntimeEvent::QueuedInputsChanged { inputs } => {
                state.update_queue_preview(inputs);
            }
            RuntimeEvent::QueuedInputAccepted { inputs } => {
                state.confirm_local_run_start();
                for input in inputs {
                    state.confirm_or_push_user_input(
                        crate::tui::handoff_launch::display_user_message_text(input.text),
                    );
                }
            }
            RuntimeEvent::CompactionStarted { .. } => {
                self.streaming_assistant_index = None;
                let timeline_index = state.timeline().len();
                state.push_timeline_item(TimelineItem::Muted {
                    title: "Compacting".to_owned(),
                    detail: "preparing checkpoint".to_owned(),
                });
                self.compaction_timeline_index = Some(timeline_index);
            }
            RuntimeEvent::CompactionCompleted {
                checkpoint_id,
                covered_history_item_count,
                ..
            } => {
                state.clear_model_retry();
                let item = TimelineItem::Muted {
                    title: "Compacted".to_owned(),
                    detail: format!("{covered_history_item_count} history items · {checkpoint_id}"),
                };
                if let Some(index) = self.compaction_timeline_index.take() {
                    state.replace_timeline_item(index, item);
                } else {
                    state.push_timeline_item(item);
                }
            }
            RuntimeEvent::UsageUpdated { usage, .. } => {
                state.set_usage(usage);
            }
            RuntimeEvent::ToolCallStarted { call, .. } => {
                state.clear_model_retry();
                state.finish_reasoning();
                if is_subagent_orchestration_tool(call.name().as_str()) {
                    self.replay_explore_run = None;
                    self.start_subagent_orchestration_call(call, state);
                } else {
                    self.start_tool(call, state);
                }
            }
            RuntimeEvent::ToolCallBatchStarted { batch, .. } => {
                state.clear_model_retry();
                state.finish_reasoning();
                self.replay_explore_run = None;
                let (sub_calls, mut reg_calls): (Vec<_>, Vec<_>) = batch
                    .calls()
                    .iter()
                    .cloned()
                    .partition(|call| is_subagent_orchestration_tool(call.name().as_str()));
                for call in sub_calls {
                    self.start_subagent_orchestration_call(call, state);
                }
                match reg_calls.len() {
                    0 => {}
                    1 => self.start_tool(reg_calls.remove(0), state),
                    _ => {
                        self.discard_blank_streaming_assistant(state);
                        push_tool_batch(reg_calls, &mut self.started_tools, state);
                    }
                }
            }
            RuntimeEvent::ToolCallOutputDelta { call_id, delta, .. } if !delta.is_empty() => {
                if let Some(tool) = self.started_tools.get(&call_id)
                    && tool.name.as_str() == "run_process"
                {
                    let (idx, child) = match tool.location {
                        ToolLocation::Standalone(idx) => (idx, None),
                        ToolLocation::BatchChild {
                            batch_timeline_index,
                            child_index,
                        } => (batch_timeline_index, Some(child_index)),
                    };
                    state.append_running_command_output(idx, child, &delta);
                }
            }
            RuntimeEvent::ToolCallFinished { result, output, .. } => {
                let text = tool_output_text(output);
                let cancelled_by_user = result
                    .diagnostic()
                    .is_some_and(|diagnostic| diagnostic.code() == TOOL_CANCELLED_BY_USER_CODE);
                let failed = result.status() == ToolCallResultStatus::Failed;

                if let Some(subagent_call) = self.subagent_calls.remove(result.call_id()) {
                    self.replay_explore_run = None;
                    let diag_body = failed.then(|| failed_tool_body(result.diagnostic(), &text));
                    match subagent_call {
                        SubagentOrchestrationCall::Spawn {
                            crew_timeline_index,
                        } => finish_spawn_subagents(
                            state,
                            crew_timeline_index,
                            &text,
                            failed,
                            cancelled_by_user,
                            diag_body,
                        ),
                        SubagentOrchestrationCall::Wait {
                            crew_timeline_index,
                        } => finish_wait_subagents(
                            state,
                            crew_timeline_index,
                            &text,
                            failed,
                            cancelled_by_user,
                            diag_body,
                        ),
                    }
                    return;
                }

                let tool = self.started_tools.remove(result.call_id());
                let (item, child_status, diagnostic_summary) = build_finished_tool_item(
                    tool.as_ref(),
                    &result,
                    &text,
                    failed,
                    cancelled_by_user,
                );

                match tool {
                    Some(tool) => match tool.location {
                        ToolLocation::BatchChild {
                            batch_timeline_index,
                            child_index,
                        } => finalize_batch_child(
                            state,
                            batch_timeline_index,
                            child_index,
                            item,
                            child_status,
                            diagnostic_summary,
                        ),
                        ToolLocation::Standalone(timeline_index) => {
                            state.replace_timeline_item(timeline_index, item);
                            if self.in_transcript_replay {
                                if child_status == ToolBatchChildStatus::Succeeded
                                    && tool.kind.is_read_only_exploration()
                                {
                                    if let Some(removed) = try_merge_replay_explore(
                                        &mut self.replay_explore_run,
                                        state,
                                        tool.kind,
                                        tool.target,
                                        timeline_index,
                                    ) {
                                        self.adjust_indices_after_remove(removed);
                                    }
                                } else {
                                    // Flush immediately on any failure/denial/cancel or non-read tool.
                                    self.replay_explore_run = None;
                                }
                            }
                        }
                    },
                    None => {
                        if self.in_transcript_replay {
                            self.replay_explore_run = None;
                        }
                        if cancelled_by_user
                            || failed
                            || !matches!(item, TimelineItem::Muted { .. })
                        {
                            state.push_timeline_item(item);
                        }
                    }
                }
            }
            RuntimeEvent::SubagentSpawned {
                agent_id,
                task_id,
                display_name,
                role,
                ..
            } => {
                let crew = (!state.is_descendant_subagent_id(agent_id.as_str()))
                    .then_some(self.active_crew_index)
                    .flatten()
                    .filter(|&idx| {
                        matches!(
                            state.timeline().get(idx),
                            Some(TimelineItem::SubagentCrew(_))
                        )
                    });
                if let Some(crew_index) = crew {
                    attach_agent_to_crew(state, crew_index, agent_id.as_str());
                }
                let mut u = crate::tui::state::SubagentUpdate::new(
                    agent_id.as_str(),
                    task_id.as_str(),
                    crate::tui::subagent_view::SubagentPhase::Starting,
                    "spawned",
                );
                u.display_name = display_name;
                u.role = role;
                u.crew_timeline_index = crew;
                state.upsert_subagent(u);
            }
            RuntimeEvent::SubagentStarted {
                agent_id, task_id, ..
            } => {
                state.upsert_subagent(crate::tui::state::SubagentUpdate::new(
                    agent_id.as_str(),
                    task_id.as_str(),
                    crate::tui::subagent_view::SubagentPhase::Running,
                    "running",
                ));
            }
            RuntimeEvent::SubagentStatusChanged {
                agent_id,
                task_id,
                status,
                ..
            } => {
                let phase: crate::tui::subagent_view::SubagentPhase = status.into();
                state.upsert_subagent(crate::tui::state::SubagentUpdate::new(
                    agent_id.as_str(),
                    task_id.as_str(),
                    phase,
                    phase.label().to_ascii_lowercase(),
                ));
            }
            RuntimeEvent::SubagentCompleted {
                agent_id,
                task_id,
                summary,
                changed_paths,
                ..
            } => {
                let mut u = crate::tui::state::SubagentUpdate::new(
                    agent_id.as_str(),
                    task_id.as_str(),
                    crate::tui::subagent_view::SubagentPhase::Completed,
                    summary,
                );
                u.changed_paths = Some(changed_paths);
                state.upsert_subagent(u);
            }
            RuntimeEvent::SubagentFailed {
                agent_id,
                task_id,
                diagnostic,
                ..
            } => self.finish_subagent_error(
                state,
                agent_id.as_str(),
                task_id.as_str(),
                crate::tui::subagent_view::SubagentPhase::Failed,
                &diagnostic,
            ),
            RuntimeEvent::SubagentCancelled {
                agent_id,
                task_id,
                diagnostic,
                ..
            } => self.finish_subagent_error(
                state,
                agent_id.as_str(),
                task_id.as_str(),
                crate::tui::subagent_view::SubagentPhase::Cancelled,
                &diagnostic,
            ),
            RuntimeEvent::PlanModeChanged { mode, .. } => {
                let previous = state.plan().mode();
                state.plan_mut().set_mode(mode);
                if previous != mode {
                    let detail = match mode {
                        PlanModeState::Pending => "armed (planning begins on next prompt)",
                        PlanModeState::Active => {
                            "active (source edits blocked; plans allowed under .merry/plans/)"
                        }
                        PlanModeState::ExitPending => "exiting after current turn completes",
                        PlanModeState::Inactive => "off (workspace writes enabled)",
                    };
                    state.push_timeline_item(TimelineItem::Muted {
                        title: "Plan Mode".to_owned(),
                        detail: detail.to_owned(),
                    });
                }
            }
            RuntimeEvent::PlanSaved { plan, .. } => {
                let reverted_from_approval_same_revision = state
                    .plan()
                    .plan_by_id(&plan.summary.id)
                    .is_some_and(|existing| {
                        existing.summary.status == PlanDocumentStatus::AwaitingApproval
                            && plan.summary.status == PlanDocumentStatus::Draft
                            && existing.summary.revision == plan.summary.revision
                    });
                let detail = format!(
                    "{} ({}, v{})",
                    plan.summary.title, plan.summary.file_name, plan.summary.revision
                );
                state.plan_mut().upsert_plan(plan.clone());
                state.refresh_open_plan_view(&plan);
                if !reverted_from_approval_same_revision {
                    state.push_timeline_item(TimelineItem::Muted {
                        title: "Plan saved".to_owned(),
                        detail,
                    });
                }
            }
            RuntimeEvent::PlanApprovalRequested { plan, .. } => {
                let plan_id = plan.summary.id.clone();
                let detail = format!(
                    "{} ({}, v{}) — ready for review",
                    plan.summary.title, plan.summary.file_name, plan.summary.revision
                );
                state.plan_mut().mark_approval_requested(plan);
                if !self.has_started_tool("exit_plan_mode") {
                    state.push_timeline_item(TimelineItem::Muted {
                        title: "Plan review".to_owned(),
                        detail,
                    });
                }
                state.open_plan_view(Some(plan_id));
            }
            RuntimeEvent::PlanReviewed {
                plan_id, decision, ..
            } => {
                state.plan_mut().apply_review(&plan_id, &decision);
                let title = match &decision {
                    PlanReviewDecision::Approved { handoff: true, .. } => "Plan approved (handoff)",
                    PlanReviewDecision::Approved { handoff: false, .. } => "Plan approved",
                    PlanReviewDecision::ChangesRequested { .. } => "Plan feedback",
                    PlanReviewDecision::Abandoned => "Plan abandoned",
                };
                let detail = state
                    .plan()
                    .plan_by_id(&plan_id)
                    .map(|doc| doc.summary.title.clone())
                    .unwrap_or_else(|| plan_id.as_str().to_owned());
                state.push_timeline_item(TimelineItem::Muted {
                    title: title.to_owned(),
                    detail,
                });
            }
            RuntimeEvent::TodoListUpdated { items, .. } => {
                state.todo_dock_mut().set_items(items);
            }
            RuntimeEvent::StepCompleted { .. } => {
                state.clear_model_retry();
                state.finish_reasoning();
            }
            RuntimeEvent::RunFailed { diagnostic, .. } => {
                state.clear_model_retry();
                state.record_run_failed(diagnostic.code(), diagnostic.message());
                state.finish_reasoning();
                self.finish_pending_commands(state, "failed");
                self.discard_blank_streaming_assistant(state);
                let body = if cfg!(feature = "chatgpt-siwc")
                    && diagnostic.code() == "model_authentication"
                    && state.current_provider_is_managed_chatgpt()
                {
                    format!(
                        "{}\nRun /providers (or merry auth login chatgpt) to sign in again.",
                        diagnostic.message()
                    )
                } else {
                    diagnostic.message().to_owned()
                };
                let item = TimelineItem::Diagnostic {
                    title: if self.compaction_timeline_index.is_some() {
                        "compaction failed".to_owned()
                    } else {
                        diagnostic.code().to_owned()
                    },
                    body,
                };
                if let Some(index) = self.compaction_timeline_index.take() {
                    state.replace_timeline_item(index, item);
                } else {
                    state.push_timeline_item(item);
                }
            }
            RuntimeEvent::RunCancelled { diagnostic, .. } => {
                state.clear_model_retry();
                state.record_run_cancelled();
                state.finish_reasoning();
                self.finish_pending_commands(state, "cancelled");
                self.discard_blank_streaming_assistant(state);
                let had_compaction = if let Some(index) = self.compaction_timeline_index.take() {
                    state.replace_timeline_item(
                        index,
                        TimelineItem::Muted {
                            title: "Compaction cancelled".to_owned(),
                            detail: diagnostic.message().to_owned(),
                        },
                    );
                    true
                } else {
                    false
                };
                let completed_stop = state.complete_stop_feedback();
                if !had_compaction && !completed_stop {
                    state.push_timeline_item(TimelineItem::Diagnostic {
                        title: diagnostic.code().to_owned(),
                        body: diagnostic.message().to_owned(),
                    });
                }
            }
            RuntimeEvent::Closed => {
                state.clear_model_retry();
                state.finish_reasoning();
                self.finish_pending_commands(state, "interrupted");
                self.discard_blank_streaming_assistant(state);
                state.push_timeline_item(TimelineItem::Muted {
                    title: "closed".to_owned(),
                    detail: "runtime stream closed".to_owned(),
                });
            }
            _ => {}
        }
    }

    fn has_started_tool(&self, name: &str) -> bool {
        self.started_tools
            .values()
            .any(|tool| tool.name.as_str() == name)
    }

    /// Stops running-tool animations when the run ends before individual results arrive.
    fn finish_pending_commands(&mut self, state: &mut TuiState, status: &str) {
        for (_, tool) in self.started_tools.drain() {
            match tool.location {
                ToolLocation::Standalone(timeline_index) => {
                    state.replace_timeline_item(
                        timeline_index,
                        TimelineItem::Muted {
                            title: completed_tool_title(&tool, status),
                            detail: String::new(),
                        },
                    );
                }
                ToolLocation::BatchChild {
                    batch_timeline_index,
                    child_index,
                } => {
                    finish_pending_batch_child(
                        state,
                        batch_timeline_index,
                        child_index,
                        &tool,
                        status,
                    );
                }
            }
        }
        for (_, call) in self.subagent_calls.drain() {
            if let SubagentOrchestrationCall::Spawn {
                crew_timeline_index,
            } = call
            {
                state.mutate_timeline_item(crew_timeline_index, |slot| {
                    let TimelineItem::SubagentCrew(crew) = slot else {
                        return false;
                    };
                    crew.pending_labels.clear();
                    if crew.agent_ids.is_empty() && crew.notice.is_none() {
                        crew.notice = crate::tui::state::SubagentCrewNotice::warning(status);
                    }
                    true
                });
            }
        }
    }

    fn discard_blank_streaming_assistant(&mut self, state: &mut TuiState) {
        if let Some(index) = self.streaming_assistant_index.take()
            && matches!(
                state.timeline().get(index),
                Some(TimelineItem::Assistant { text }) if text.trim().is_empty()
            )
        {
            state.discard_streaming_assistant(index);
        }
    }

    fn start_subagent_orchestration_call(&mut self, call: PendingToolCall, state: &mut TuiState) {
        self.discard_blank_streaming_assistant(state);
        let call_id = call.id().clone();
        match call.name().as_str() {
            "spawn_subagents" => {
                let crew_index = start_spawn_subagents(call.arguments().as_object(), state);
                self.active_crew_index = Some(crew_index);
                self.subagent_calls.insert(
                    call_id,
                    SubagentOrchestrationCall::Spawn {
                        crew_timeline_index: crew_index,
                    },
                );
            }
            "wait_subagents" => {
                self.subagent_calls.insert(
                    call_id,
                    SubagentOrchestrationCall::Wait {
                        crew_timeline_index: self.active_crew_index,
                    },
                );
            }
            _ => self.start_tool(call, state),
        }
    }

    fn finish_subagent_error(
        &mut self,
        state: &mut TuiState,
        agent_id: &str,
        task_id: &str,
        phase: crate::tui::subagent_view::SubagentPhase,
        diagnostic: &merry::events::ErrorInfo,
    ) {
        self.streaming_assistant_index = None;
        let detail = format!("{}: {}", diagnostic.code(), diagnostic.message());
        let mut u =
            crate::tui::state::SubagentUpdate::new(agent_id, task_id, phase, detail.clone());
        u.diagnostic = Some(detail);
        state.upsert_subagent(u);
    }

    fn start_tool(&mut self, call: PendingToolCall, state: &mut TuiState) {
        self.discard_blank_streaming_assistant(state);
        let timeline_index = state.timeline().len();
        let started_at = Instant::now();
        let (call_id, item, started) =
            build_started_tool(call, ToolLocation::Standalone(timeline_index), started_at);
        state.push_timeline_item(item);
        self.started_tools.insert(call_id, started);
    }
}

fn transcript_source() -> merry::events::RuntimeEventSource {
    merry::events::RuntimeEventSource::new(
        merry::events::SessionId::new("resume-transcript")
            .expect("static resume transcript session id is valid"),
        0,
    )
}
