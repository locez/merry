//! Intrinsic execution for `exit_plan_mode` approval and plan handoff actions
//! (`action: "approve"` and `action: "approve_and_handoff"`).

use crate::{
    PendingSessionHandoff, PermissionAdmissionReviewSource, RuntimeError, SessionHandoffMode,
    plan::{
        ExitPlanModeAction, ExitPlanModeInput, PlanError, PlanSessionState,
        plan_file_name_from_workspace_path, resolve_plan_title, unix_time_ms,
    },
    session::SessionState,
    tool::ToolExecutionContext,
};
use merry_core::{
    PendingToolCall, PlanDocument, PlanModeState, PlanReviewDecision, RuntimeJournalEvent,
    RuntimeJournalPayload,
};

use super::{
    RuntimeInner,
    handoff_tool_execution::{
        HandoffPermissionOutcome, SessionHandoffReviewParams, review_session_handoff_permission,
    },
    plan_tool_execution::{
        LoadedPlanTarget, check_model_can_finalize_plan, commit_tool_success_locked,
        load_plan_target, plan_error_code, read_workspace_plan_content, serialize_tool_output,
        submit_tool_failure, write_plan_backup_if_needed,
    },
};

pub(super) async fn execute_exit_plan_approve(
    inner: &RuntimeInner,
    pending: &PendingToolCall,
    context: &ToolExecutionContext,
    input: ExitPlanModeInput,
    handoff: bool,
) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
    let action = if handoff {
        ExitPlanModeAction::ApproveAndHandoff
    } else {
        ExitPlanModeAction::Approve
    };
    if let Some(denied) = check_model_can_finalize_plan(inner, pending, action).await? {
        return Ok(denied);
    }

    let target = match load_plan_target(
        inner,
        pending,
        input.file_path.as_deref(),
        input.title.as_deref(),
        true,
    )
    .await?
    {
        Ok(target) => target,
        Err((code, message)) => return submit_tool_failure(inner, pending, code, &message).await,
    };

    if handoff
        && let LoadedPlanTarget::LegacyActive {
            file_name,
            has_content: false,
            ..
        } = &target
    {
        return submit_tool_failure(
            inner,
            pending,
            "plan_empty_content",
            &format!(
                "Cannot hand off legacy plan `{file_name}` because its cached Markdown body is missing or empty. Write the plan to `.merry/plans/` with `apply_patch` first."
            ),
        )
        .await;
    }

    if !handoff && let LoadedPlanTarget::Workspace { rel_path, .. } = &target {
        let submitted = inner
            .session
            .lock()
            .await
            .plan_state()
            .has_submitted_editable_plan_at(rel_path);
        if !submitted {
            return submit_tool_failure(
                inner,
                pending,
                "plan_approval_requires_user_response",
                &format!(
                    "Cannot approve `{rel_path}` because it has not been presented for user review yet. Call `exit_plan_mode` with default `action: \"request_review\"` first."
                ),
            )
            .await;
        }
    }

    let launch_mode = input
        .handoff_mode
        .unwrap_or(SessionHandoffMode::Orchestrate);
    let (approval_note, review_source) = if handoff {
        let plan_previously_reviewed = {
            let session = inner.session.lock().await;
            let plan = session.plan_state();
            match &target {
                LoadedPlanTarget::Workspace { rel_path, .. } => {
                    plan.can_model_approve_plan() && plan.has_submitted_editable_plan_at(rel_path)
                }
                LoadedPlanTarget::LegacyActive { .. } => plan.can_model_approve_plan(),
            }
        };
        let (title, source_file, source_is_workspace_file) = match &target {
            LoadedPlanTarget::Workspace {
                rel_path, title, ..
            } => (title.clone(), rel_path.clone(), true),
            LoadedPlanTarget::LegacyActive {
                title, file_name, ..
            } => (title.clone(), file_name.clone(), false),
        };

        match review_session_handoff_permission(
            inner,
            pending,
            context,
            SessionHandoffReviewParams {
                title,
                source_file,
                source_is_workspace_file,
                launch_mode,
                plan_previously_reviewed,
                reason: input.reason.clone(),
                invalid_input_code: "plan_input_invalid",
                denied_followup_guidance: "Plan Mode is still active — call `exit_plan_mode` with `action: \"approve\"` to implement in the current session, or follow the user's guidance.",
                unavailable_guidance: "Session handoff could not be reviewed under the active permission policy. Call `exit_plan_mode` with `action: \"approve\"` to continue implementing in the current session.",
            },
        )
        .await?
        {
            HandoffPermissionOutcome::Approved { user_note, source } => (user_note, Some(source)),
            HandoffPermissionOutcome::Rejected(events) => return Ok(events),
        }
    } else {
        // Only human-authored review notes may populate `PlanReviewDecision::Approved { note }`.
        (None, None)
    };

    let now_ms = unix_time_ms();
    let (staged, events) = match target {
        LoadedPlanTarget::Workspace {
            workspace_root,
            rel_path,
            mut content,
            ..
        } => {
            if handoff {
                let fresh_content =
                    match read_workspace_plan_content(inner, pending, workspace_root, &rel_path)
                        .await?
                    {
                        Ok(fresh) => fresh,
                        Err((code, message)) => {
                            return submit_tool_failure(inner, pending, code, &message).await;
                        }
                    };
                if fresh_content != content {
                    if review_source == Some(PermissionAdmissionReviewSource::Model) {
                        return submit_tool_failure(
                            inner,
                            pending,
                            "plan_file_changed",
                            &format!(
                                "Plan file `{rel_path}` changed on disk while awaiting AI handoff approval. Re-read the plan and retry `exit_plan_mode`."
                            ),
                        )
                        .await;
                    }
                    content = fresh_content;
                }
            }

            let fallback_file_name = {
                let session = inner.session.lock().await;
                let plan = session.plan_state();
                if !is_workspace_plan_approval_valid(plan, &rel_path, handoff) {
                    drop(session);
                    return submit_plan_mode_changed_failure(inner, pending).await;
                }
                match plan.resolve_fallback_file_name(&rel_path) {
                    Ok(file_name) => file_name,
                    Err(error) => {
                        drop(session);
                        return submit_plan_error_failure(inner, pending, &error).await;
                    }
                }
            };
            let raw_file_name =
                plan_file_name_from_workspace_path(&rel_path).unwrap_or(&fallback_file_name);
            if let Err(error) = resolve_plan_title(input.title.as_deref(), &content, raw_file_name)
            {
                return submit_plan_error_failure(inner, pending, &error).await;
            }

            write_plan_backup_if_needed(inner, pending, context, &fallback_file_name, &content)
                .await?;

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
            if !is_workspace_plan_approval_valid(plan, &rel_path, handoff) || !file_name_matches {
                drop(session);
                return submit_plan_mode_changed_failure(inner, pending).await;
            }
            let (doc, decision, saved_doc) =
                match session.plan_state_mut().approve_workspace_plan_from_tool(
                    rel_path,
                    input.title.as_deref(),
                    content,
                    approval_note.clone(),
                    handoff,
                    now_ms,
                ) {
                    Ok(result) => result,
                    Err(error) => {
                        drop(session);
                        return submit_plan_error_failure(inner, pending, &error).await;
                    }
                };
            commit_approved_plan_locked(
                inner,
                &mut session,
                pending,
                ApprovedPlanCommit {
                    action,
                    handoff,
                    launch_mode,
                    approval_note,
                    doc,
                    decision,
                    saved_doc,
                },
            )?
        }
        LoadedPlanTarget::LegacyActive { plan_id, .. } => {
            let mut session = inner.session.lock().await;
            if context.cancellation_token().is_cancelled() {
                return Err(RuntimeError::ToolExecutionCancelled {
                    session_id: inner.session_id.clone(),
                    call_id: pending.id().clone(),
                });
            }
            let plan = session.plan_state();
            let still_valid = plan.active_plan_id() == Some(&plan_id)
                && if handoff {
                    plan.mode() == PlanModeState::Active
                } else {
                    plan.can_model_approve_plan()
                };
            if !still_valid {
                drop(session);
                return submit_plan_mode_changed_failure(inner, pending).await;
            }
            let (doc, decision) = match session.plan_state_mut().approve_plan(
                &plan_id,
                approval_note.clone(),
                handoff,
                now_ms,
            ) {
                Ok(result) => result,
                Err(error) => {
                    drop(session);
                    return submit_plan_error_failure(inner, pending, &error).await;
                }
            };
            commit_approved_plan_locked(
                inner,
                &mut session,
                pending,
                ApprovedPlanCommit {
                    action,
                    handoff,
                    launch_mode,
                    approval_note,
                    doc,
                    decision,
                    saved_doc: None,
                },
            )?
        }
    };

    if let Some(staged) = staged {
        inner.stage_pending_session_handoff(staged);
    }
    Ok(events)
}

fn is_workspace_plan_approval_valid(
    plan: &PlanSessionState,
    rel_path: &str,
    handoff: bool,
) -> bool {
    if handoff {
        plan.mode() == PlanModeState::Active
    } else {
        plan.can_model_approve_plan() && plan.has_submitted_editable_plan_at(rel_path)
    }
}

async fn submit_plan_mode_changed_failure(
    inner: &RuntimeInner,
    pending: &PendingToolCall,
) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
    submit_tool_failure(
        inner,
        pending,
        "plan_mode_changed",
        "Plan Mode state changed while awaiting confirmation; approval was not committed.",
    )
    .await
}

async fn submit_plan_error_failure(
    inner: &RuntimeInner,
    pending: &PendingToolCall,
    error: &PlanError,
) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
    submit_tool_failure(inner, pending, plan_error_code(error), &error.to_string()).await
}

struct ApprovedPlanCommit {
    action: ExitPlanModeAction,
    handoff: bool,
    launch_mode: SessionHandoffMode,
    approval_note: Option<String>,
    doc: PlanDocument,
    decision: PlanReviewDecision,
    saved_doc: Option<PlanDocument>,
}

fn commit_approved_plan_locked(
    inner: &RuntimeInner,
    session: &mut SessionState,
    pending: &PendingToolCall,
    commit: ApprovedPlanCommit,
) -> Result<(Option<PendingSessionHandoff>, Vec<RuntimeJournalEvent>), RuntimeError> {
    let ApprovedPlanCommit {
        action,
        handoff,
        launch_mode,
        approval_note,
        doc,
        decision,
        saved_doc,
    } = commit;
    let message = if handoff {
        "Plan approved and session handoff staged. Stopping this session cleanly so the host can launch the fresh execution session."
    } else {
        "Plan approved and Plan Mode exited. Workspace source edits and write-capable subagents are now enabled; proceed with implementation."
    };
    let output = serde_json::json!({
        "ok": true,
        "action": action.as_str(),
        "mode": PlanModeState::Inactive,
        "handoff_approved": handoff,
        "plan_id": doc.summary.id,
        "title": doc.summary.title,
        "file_name": doc.summary.file_name,
        "workspace_path": doc.summary.workspace_path,
        "revision": doc.summary.revision,
        "message": message,
    });
    let content = serialize_tool_output(inner, pending, &output)?;
    let mut events = Vec::new();
    if let Some(saved_doc) = saved_doc {
        events.push(session.record_event(RuntimeJournalPayload::PlanSaved { plan: saved_doc }));
    }
    events.push(session.record_event(RuntimeJournalPayload::PlanReviewed {
        plan_id: doc.summary.id.clone(),
        decision,
    }));
    events.push(
        session.record_event(RuntimeJournalPayload::PlanModeChanged {
            mode: PlanModeState::Inactive,
        }),
    );
    let events = commit_tool_success_locked(session, pending, content, events)?;
    let staged = handoff.then(|| {
        let source_is_workspace_file = doc.summary.workspace_path.is_some();
        let source_file = doc
            .summary
            .workspace_path
            .unwrap_or_else(|| doc.summary.file_name.clone());
        PendingSessionHandoff {
            source_session_id: inner.session_id.clone(),
            source_file,
            source_is_workspace_file,
            title: doc.summary.title,
            content: doc.content,
            user_note: approval_note,
            launch_mode,
        }
    });
    Ok((staged, events))
}
