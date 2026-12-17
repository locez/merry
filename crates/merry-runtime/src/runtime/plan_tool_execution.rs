//! Intrinsic execution for Plan Mode (`enter_plan_mode`, `exit_plan_mode`)
//! and checklist (`update_todos`) tools.

use crate::{
    RuntimeError, ToolOutput,
    plan::{
        EnterPlanModeInput, ExitPlanModeAction, ExitPlanModeInput, PlanError, WorkspaceDocScope,
        plan_file_name_from_workspace_path, read_workspace_doc_file_blocking, resolve_plan_title,
        unix_time_ms, validate_plan_mode_doc_path, validate_title,
    },
    session::SessionState,
    tool::{PlanIntrinsicTool, ToolExecutionContext},
};
use merry_core::{
    ErrorInfo, PendingToolCall, PlanModeState, RuntimeJournalEvent, RuntimeJournalPayload,
    ToolCallResultStatus,
};
use serde::{Serialize, de::DeserializeOwned};
use std::path::PathBuf;

use super::{
    RuntimeInner, handoff_tool_execution::execute_handoff_session,
    plan_approval_execution::execute_exit_plan_approve, todo_tool_execution::execute_update_todos,
};

pub(super) async fn execute_plan_or_todo_tool_call(
    inner: &RuntimeInner,
    intrinsic: PlanIntrinsicTool,
    pending: &PendingToolCall,
    context: &ToolExecutionContext,
) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
    match intrinsic {
        PlanIntrinsicTool::EnterPlanMode => execute_enter_plan_mode(inner, pending).await,
        PlanIntrinsicTool::ExitPlanMode => execute_exit_plan_mode(inner, pending, context).await,
        PlanIntrinsicTool::HandoffSession => execute_handoff_session(inner, pending, context).await,
        PlanIntrinsicTool::UpdateTodos => execute_update_todos(inner, pending).await,
    }
}

async fn execute_enter_plan_mode(
    inner: &RuntimeInner,
    pending: &PendingToolCall,
) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
    let _input = match decode_input::<EnterPlanModeInput>(pending) {
        Ok(input) => input,
        Err(message) => {
            return submit_tool_failure(inner, pending, "plan_input_invalid", &message).await;
        }
    };

    inner.ensure_merry_git_excludes().await;

    let (mode_event, mode, snapshot) = {
        let mut session = inner.session.lock().await;
        let changed = session.plan_state_mut().activate_from_tool();
        let mode_event = changed
            .map(|mode| session.record_event(RuntimeJournalPayload::PlanModeChanged { mode }));
        let mode = session.plan_state().mode();
        let snapshot = session.plan_state().snapshot();
        (mode_event, mode, snapshot)
    };

    let workspace_writable = inner.workspace_writable();
    let message = if workspace_writable {
        "Entered Plan Mode. `apply_patch` is allowed only for workspace-relative Markdown docs under `.merry/plans/<YYYYMMDD-HHMMSS>-<slug>.md`, while source edits remain blocked. Explore with `read_file` and `run_process` (normal sandbox and permissions apply; do not mutate workspace source files via shell), author your plan with `apply_patch`, and call `exit_plan_mode` when ready for user review."
    } else {
        "Entered Plan Mode. Note: this workspace is currently read-only (untrusted), so saving files under `.merry/plans/` requires the user to trust the workspace first; until then, explore read-only and present your plan directly in chat."
    };

    let output = serde_json::json!({
        "ok": true,
        "mode": mode,
        "workspace_writable": workspace_writable,
        "active_plan_id": snapshot.active_plan_id,
        "existing_plans": snapshot.plans.len(),
        "message": message,
    });

    let mut events = Vec::new();
    if let Some(event) = mode_event {
        events.push(event);
    }
    submit_tool_success(inner, pending, output, events).await
}

pub(super) enum LoadedPlanTarget {
    Workspace {
        workspace_root: PathBuf,
        rel_path: String,
        title: String,
        content: String,
    },
    LegacyActive {
        plan_id: merry_core::PlanId,
        title: String,
        file_name: String,
        has_content: bool,
    },
}

pub(super) async fn read_workspace_plan_content(
    inner: &RuntimeInner,
    pending: &PendingToolCall,
    workspace_root: PathBuf,
    rel_path: &str,
) -> Result<Result<String, (&'static str, String)>, RuntimeError> {
    let rel_path_for_read = rel_path.to_owned();
    let read_result = tokio::task::spawn_blocking(move || {
        read_workspace_doc_file_blocking(
            &workspace_root,
            &rel_path_for_read,
            WorkspaceDocScope::PlanMode,
            true,
        )
    })
    .await
    .map_err(|error| RuntimeError::ToolExecutionFailed {
        session_id: inner.session_id.clone(),
        call_id: pending.id().clone(),
        message: format!("failed to join workspace plan read task: {error}"),
    })?;
    Ok(read_result.map_err(|error| (error.code(), error.message(rel_path))))
}

pub(super) async fn write_plan_backup_if_needed(
    inner: &RuntimeInner,
    pending: &PendingToolCall,
    context: &ToolExecutionContext,
    file_name: &str,
    content: &str,
) -> Result<(), RuntimeError> {
    if let Some(store) = inner.persistence.store.as_ref() {
        let _ = store
            .write_plan_file(&inner.session_id, file_name, content)
            .await?;
    }
    if context.cancellation_token().is_cancelled() {
        return Err(RuntimeError::ToolExecutionCancelled {
            session_id: inner.session_id.clone(),
            call_id: pending.id().clone(),
        });
    }
    Ok(())
}

pub(super) async fn load_plan_target(
    inner: &RuntimeInner,
    pending: &PendingToolCall,
    explicit_file_path: Option<&str>,
    explicit_title: Option<&str>,
    allow_legacy_active_fallback: bool,
) -> Result<Result<LoadedPlanTarget, (&'static str, String)>, RuntimeError> {
    if let Some(title) = explicit_title
        && let Err(error) = validate_title(title)
    {
        return Ok(Err((plan_error_code(&error), error.to_string())));
    }

    let raw_path = match explicit_file_path {
        Some(path) => Some(path.to_owned()),
        None => {
            let session = inner.session.lock().await;
            if let Some(path) = session.plan_state().resolve_default_submission_path() {
                Some(path.to_owned())
            } else if allow_legacy_active_fallback
                && let Some(active_id) = session.plan_state().active_plan_id().cloned()
                && let Some(summary) = session.plan_state().plan_summary(&active_id)
            {
                let has_content = session
                    .plan_state()
                    .plan_content(&active_id)
                    .is_some_and(|body| !body.trim().is_empty());
                return Ok(Ok(LoadedPlanTarget::LegacyActive {
                    plan_id: active_id,
                    title: summary.title.clone(),
                    file_name: summary.file_name.clone(),
                    has_content,
                }));
            } else {
                None
            }
        }
    };

    let Some(raw_path) = raw_path else {
        return Ok(Err((
            "plan_missing_file",
            "No plan file was written in this session. Write your Markdown plan to `.merry/plans/<YYYYMMDD-HHMMSS>-<slug>.md` with `apply_patch` first, or pass an explicit `file_path` under `.merry/plans/` to `exit_plan_mode`.".to_owned(),
        )));
    };

    let rel_path = match validate_plan_mode_doc_path(&raw_path) {
        Ok(normalized) => normalized,
        Err(reason) => {
            return Ok(Err((
                "plan_invalid_file_path",
                format!("invalid plan file path `{raw_path}`: {reason}"),
            )));
        }
    };

    let Some(workspace_root) = inner.workspace_root().map(PathBuf::from) else {
        return Ok(Err((
            "plan_workspace_unavailable",
            "No workspace root is configured for this runtime; cannot read a workspace plan file."
                .to_owned(),
        )));
    };

    let fallback_file_name = {
        let session = inner.session.lock().await;
        match session.plan_state().resolve_fallback_file_name(&rel_path) {
            Ok(file_name) => file_name,
            Err(error) => return Ok(Err((plan_error_code(&error), error.to_string()))),
        }
    };

    let content =
        match read_workspace_plan_content(inner, pending, workspace_root.clone(), &rel_path).await?
        {
            Ok(content) => content,
            Err(error) => return Ok(Err(error)),
        };

    let raw_file_name = plan_file_name_from_workspace_path(&rel_path)
        .unwrap_or(&fallback_file_name)
        .to_owned();
    let title = match resolve_plan_title(explicit_title, &content, &raw_file_name) {
        Ok(title) => title,
        Err(error) => return Ok(Err((plan_error_code(&error), error.to_string()))),
    };

    Ok(Ok(LoadedPlanTarget::Workspace {
        workspace_root,
        rel_path,
        title,
        content,
    }))
}

pub(super) async fn check_model_can_finalize_plan(
    inner: &RuntimeInner,
    pending: &PendingToolCall,
    action: ExitPlanModeAction,
) -> Result<Option<Vec<RuntimeJournalEvent>>, RuntimeError> {
    let (mode, can_finalize) = {
        let session = inner.session.lock().await;
        let plan = session.plan_state();
        let allowed = match action {
            ExitPlanModeAction::Abandon => plan.can_model_abandon_plan(),
            ExitPlanModeAction::Approve => plan.can_model_approve_plan(),
            // `approve_and_handoff` goes through Merry's unified permission review
            // (`always_approve`, `auto` AI review, `ask`, `deny_all`), so it only
            // requires Plan Mode to be active rather than forcing an extra pause.
            ExitPlanModeAction::ApproveAndHandoff | ExitPlanModeAction::RequestReview => true,
        };
        (plan.mode(), allowed)
    };
    if mode != PlanModeState::Active {
        return Ok(Some(
            submit_tool_failure(
                inner,
                pending,
                "plan_mode_inactive",
                "Plan Mode is not currently active.",
            )
            .await?,
        ));
    }
    if !can_finalize {
        let (code, message) = match action {
            ExitPlanModeAction::Abandon => (
                "plan_abandon_requires_user_response",
                "Cannot abandon Plan Mode before receiving a follow-up user message. Present your plan with `exit_plan_mode` (`action: \"request_review\"`) or ask the user first.",
            ),
            _ => (
                "plan_approval_requires_user_response",
                "Cannot approve a plan before presenting it to the user and receiving their response. Call `exit_plan_mode` with default `action: \"request_review\"` first.",
            ),
        };
        return Ok(Some(
            submit_tool_failure(inner, pending, code, message).await?,
        ));
    }
    Ok(None)
}

async fn execute_exit_plan_mode(
    inner: &RuntimeInner,
    pending: &PendingToolCall,
    context: &ToolExecutionContext,
) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
    let input = match decode_input::<ExitPlanModeInput>(pending) {
        Ok(input) => input,
        Err(message) => {
            return submit_tool_failure(inner, pending, "plan_input_invalid", &message).await;
        }
    };

    match input.action {
        ExitPlanModeAction::RequestReview => {
            execute_exit_plan_request_review(inner, pending, context, input).await
        }
        ExitPlanModeAction::Abandon => execute_exit_plan_abandon(inner, pending).await,
        ExitPlanModeAction::Approve => {
            execute_exit_plan_approve(inner, pending, context, input, false).await
        }
        ExitPlanModeAction::ApproveAndHandoff => {
            execute_exit_plan_approve(inner, pending, context, input, true).await
        }
    }
}

async fn execute_exit_plan_request_review(
    inner: &RuntimeInner,
    pending: &PendingToolCall,
    context: &ToolExecutionContext,
    input: ExitPlanModeInput,
) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
    let target = match load_plan_target(
        inner,
        pending,
        input.file_path.as_deref(),
        input.title.as_deref(),
        false,
    )
    .await?
    {
        Ok(target) => target,
        Err((code, message)) => return submit_tool_failure(inner, pending, code, &message).await,
    };
    let LoadedPlanTarget::Workspace {
        rel_path, content, ..
    } = target
    else {
        unreachable!("request_review never falls back to legacy active plan without path");
    };

    let now_ms = unix_time_ms();
    let (initial_mode, fallback_file_name) = {
        let session = inner.session.lock().await;
        let plan = session.plan_state();
        match plan.resolve_fallback_file_name(&rel_path) {
            Ok(file_name) => (plan.mode(), file_name),
            Err(error) => {
                drop(session);
                return submit_tool_failure(
                    inner,
                    pending,
                    plan_error_code(&error),
                    &error.to_string(),
                )
                .await;
            }
        }
    };

    write_plan_backup_if_needed(inner, pending, context, &fallback_file_name, &content).await?;

    let mut session = inner.session.lock().await;
    if context.cancellation_token().is_cancelled() {
        return Err(RuntimeError::ToolExecutionCancelled {
            session_id: inner.session_id.clone(),
            call_id: pending.id().clone(),
        });
    }
    let plan = session.plan_state();
    let file_name_matches = plan.resolve_fallback_file_name(&rel_path).ok().as_deref()
        == Some(fallback_file_name.as_str());
    if plan.mode() != initial_mode || !file_name_matches {
        drop(session);
        return submit_tool_failure(
            inner,
            pending,
            "plan_mode_changed",
            "Plan Mode state changed while submitting plan; review was not requested.",
        )
        .await;
    }
    let doc = match session.plan_state_mut().submit_workspace_plan_for_approval(
        rel_path,
        input.title.as_deref(),
        content,
        now_ms,
    ) {
        Ok(doc) => doc,
        Err(error) => {
            drop(session);
            return submit_tool_failure(
                inner,
                pending,
                plan_error_code(&error),
                &error.to_string(),
            )
            .await;
        }
    };
    let output = serde_json::json!({
        "ok": true,
        "action": ExitPlanModeAction::RequestReview.as_str(),
        "plan_id": doc.summary.id,
        "title": doc.summary.title,
        "file_name": doc.summary.file_name,
        "workspace_path": doc.summary.workspace_path,
        "revision": doc.summary.revision,
        "has_content": true,
        "message": "Plan submitted for user review. Wait for the user to approve, reply with feedback, or abandon the plan.",
    });
    let serialized = serialize_tool_output(inner, pending, &output)?;
    let event =
        session.record_event(RuntimeJournalPayload::PlanApprovalRequested { plan: doc.clone() });
    commit_tool_success_locked(&mut session, pending, serialized, vec![event])
}

async fn execute_exit_plan_abandon(
    inner: &RuntimeInner,
    pending: &PendingToolCall,
) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
    if let Some(denied) =
        check_model_can_finalize_plan(inner, pending, ExitPlanModeAction::Abandon).await?
    {
        return Ok(denied);
    }

    let now_ms = unix_time_ms();
    let (abandoned, events) = {
        let mut session = inner.session.lock().await;
        let abandoned = session.plan_state_mut().abandon_from_tool(now_ms);
        let mut events = Vec::new();
        if let Some((doc, decision)) = &abandoned {
            events.push(session.record_event(RuntimeJournalPayload::PlanReviewed {
                plan_id: doc.summary.id.clone(),
                decision: decision.clone(),
            }));
        }
        events.push(
            session.record_event(RuntimeJournalPayload::PlanModeChanged {
                mode: PlanModeState::Inactive,
            }),
        );
        (abandoned.map(|(doc, _)| doc), events)
    };

    let output = match abandoned {
        Some(doc) => serde_json::json!({
            "ok": true,
            "action": ExitPlanModeAction::Abandon.as_str(),
            "mode": PlanModeState::Inactive,
            "plan_id": doc.summary.id,
            "title": doc.summary.title,
            "file_name": doc.summary.file_name,
            "revision": doc.summary.revision,
            "message": "Plan abandoned and Plan Mode exited. Workspace edits are now enabled.",
        }),
        None => serde_json::json!({
            "ok": true,
            "action": ExitPlanModeAction::Abandon.as_str(),
            "mode": PlanModeState::Inactive,
            "message": "Plan Mode exited. Workspace edits are now enabled.",
        }),
    };

    submit_tool_success(inner, pending, output, events).await
}

pub(super) fn decode_input<T: DeserializeOwned>(pending: &PendingToolCall) -> Result<T, String> {
    pending
        .arguments()
        .deserialize_as()
        .map_err(|error| format!("could not decode {} input: {error}", pending.name()))
}

pub(super) fn plan_error_code(error: &PlanError) -> &'static str {
    match error {
        PlanError::InvalidTitle { .. } => "plan_invalid_title",
        PlanError::ContentTooLarge { .. } => "plan_content_too_large",
        PlanError::EmptyFeedback => "plan_empty_feedback",
        PlanError::UnknownPlan { .. } => "plan_not_found",
        PlanError::PlanNotEditable { .. } => "plan_not_editable",
        PlanError::TooManyPlans { .. } => "plan_limit_exceeded",
        PlanError::InvalidFileName { .. } => "plan_invalid_file_name",
        PlanError::PlanNotSubmitted { .. } => "plan_approval_requires_user_response",
        PlanError::WorkspaceFileUnavailable { .. } => "plan_file_unavailable",
    }
}

pub(super) fn serialize_tool_output<T: Serialize>(
    inner: &RuntimeInner,
    pending: &PendingToolCall,
    output: &T,
) -> Result<String, RuntimeError> {
    serde_json::to_string(output).map_err(|error| RuntimeError::ToolExecutionFailed {
        session_id: inner.session_id.clone(),
        call_id: pending.id().clone(),
        message: format!("failed to serialize {} output: {error}", pending.name()),
    })
}

pub(super) fn commit_tool_success_locked(
    session: &mut SessionState,
    pending: &PendingToolCall,
    content: String,
    mut extra_events: Vec<RuntimeJournalEvent>,
) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
    let events = session.submit_tool_execution_outcome(
        pending.id(),
        ToolCallResultStatus::Succeeded,
        ToolOutput::json(content),
        None,
        None,
    )?;
    extra_events.extend(events);
    Ok(extra_events)
}

pub(super) async fn submit_tool_success<T: Serialize>(
    inner: &RuntimeInner,
    pending: &PendingToolCall,
    output: T,
    extra_events: Vec<RuntimeJournalEvent>,
) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
    let content = serialize_tool_output(inner, pending, &output)?;
    let mut session = inner.session.lock().await;
    commit_tool_success_locked(&mut session, pending, content, extra_events)
}

pub(super) async fn submit_tool_failure(
    inner: &RuntimeInner,
    pending: &PendingToolCall,
    code: &str,
    message: &str,
) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
    let diagnostic = ErrorInfo::new(code, message).map_err(RuntimeError::from)?;
    let content = serde_json::json!({
        "ok": false,
        "tool": pending.name().as_str(),
        "error": {
            "code": code,
            "message": message,
        }
    });
    let events = {
        let mut session = inner.session.lock().await;
        session.submit_tool_execution_outcome(
            pending.id(),
            ToolCallResultStatus::Failed,
            ToolOutput::json(content.to_string()),
            Some(diagnostic),
            None,
        )?
    };
    Ok(events)
}
