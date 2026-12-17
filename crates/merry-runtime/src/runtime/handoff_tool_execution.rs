//! Intrinsic coordinator `handoff_session` tool execution and shared
//! session-handoff permission review helper.

use super::{
    RuntimeInner,
    permission_execution::review_permission_request,
    plan_tool_execution::{
        commit_tool_success_locked, decode_input, serialize_tool_output, submit_tool_failure,
    },
};
use crate::{
    PendingSessionHandoff, PermissionAdmissionError, PermissionAdmissionReviewSource,
    PermissionRequest, RuntimeError, SessionHandoffMode,
    handoff::{distill_handoff_inner, validate_handoff_preconditions},
    plan::HandoffSessionInput,
    tool::ToolExecutionContext,
};
use merry_core::{PendingToolCall, PlanModeState, RuntimeJournalEvent};

const MAX_HANDOFF_FOCUS_BYTES: usize = 2_048;
const MAX_HANDOFF_PERMISSION_TITLE_BYTES: usize = 120;
const GENERATED_HANDOFF_FILE_PLACEHOLDER: &str = ".merry/handoffs/<generated>.md";

const HANDOFF_UNSUPPORTED_MESSAGE: &str = "Session handoff is not supported by this host (non-interactive or headless run). Continue working or approve in-place in the current session.";

pub(super) struct SessionHandoffReviewParams<'a> {
    pub(super) title: String,
    pub(super) source_file: String,
    pub(super) source_is_workspace_file: bool,
    pub(super) launch_mode: SessionHandoffMode,
    pub(super) plan_previously_reviewed: bool,
    pub(super) reason: Option<String>,
    pub(super) invalid_input_code: &'static str,
    pub(super) denied_followup_guidance: &'a str,
    pub(super) unavailable_guidance: &'a str,
}

pub(super) enum HandoffPermissionOutcome {
    Approved {
        user_note: Option<String>,
        source: PermissionAdmissionReviewSource,
    },
    Rejected(Vec<RuntimeJournalEvent>),
}

/// Evaluates a `PermissionedAction::SessionHandoff` request through Merry's
/// unified permission model (`AlwaysApprove`, `Auto` AI review, `Required`,
/// `Ask`, and `DenyAll`), enforcing host support and attaching retained session
/// context so AI approval review can verify user intent and boundaries.
pub(super) async fn review_session_handoff_permission(
    inner: &RuntimeInner,
    pending: &PendingToolCall,
    context: &ToolExecutionContext,
    params: SessionHandoffReviewParams<'_>,
) -> Result<HandoffPermissionOutcome, RuntimeError> {
    if !inner.session_handoff_supported {
        return Ok(HandoffPermissionOutcome::Rejected(
            submit_tool_failure(
                inner,
                pending,
                "handoff_unsupported",
                HANDOFF_UNSUPPORTED_MESSAGE,
            )
            .await?,
        ));
    }

    let request = match PermissionRequest::for_session_handoff(
        pending,
        params.title,
        params.source_file,
        params.source_is_workspace_file,
        params.launch_mode,
        params.plan_previously_reviewed,
        params.reason,
    ) {
        Ok(request) => request,
        Err(error) => {
            return Ok(HandoffPermissionOutcome::Rejected(
                submit_tool_failure(
                    inner,
                    pending,
                    params.invalid_input_code,
                    &error.to_string(),
                )
                .await?,
            ));
        }
    };

    let review_context = inner
        .session
        .lock()
        .await
        .permission_review_context_snapshot()?;
    let request = request.with_review_context(review_context);
    let decision = match review_permission_request(inner, request, context).await {
        Ok(decision) => decision,
        Err(PermissionAdmissionError::Cancelled) => {
            return Err(RuntimeError::ToolExecutionCancelled {
                session_id: inner.session_id.clone(),
                call_id: pending.id().clone(),
            });
        }
        Err(PermissionAdmissionError::ReviewModelUnavailable) => {
            return Ok(HandoffPermissionOutcome::Rejected(
                submit_tool_failure(
                    inner,
                    pending,
                    "handoff_unavailable",
                    params.unavailable_guidance,
                )
                .await?,
            ));
        }
        Err(error) => {
            return Ok(HandoffPermissionOutcome::Rejected(
                submit_tool_failure(
                    inner,
                    pending,
                    "handoff_review_failed",
                    &format!("Session handoff permission review failed: {error}"),
                )
                .await?,
            ));
        }
    };

    if context.cancellation_token().is_cancelled() {
        return Err(RuntimeError::ToolExecutionCancelled {
            session_id: inner.session_id.clone(),
            call_id: pending.id().clone(),
        });
    }

    if !decision.is_approved() {
        let rationale = decision.review().rationale().trim();
        let note_clause = decision
            .user_note()
            .map(str::trim)
            .filter(|note| !note.is_empty())
            .map(|note| format!(" User note: {note}."))
            .unwrap_or_default();
        let rationale_clause = if rationale.is_empty() {
            String::new()
        } else {
            format!(" ({rationale})")
        };
        let denied_followup_guidance = params.denied_followup_guidance;
        return Ok(HandoffPermissionOutcome::Rejected(
            submit_tool_failure(
                inner,
                pending,
                "handoff_denied",
                &format!(
                    "Session handoff was not approved{rationale_clause}.{note_clause} {denied_followup_guidance}"
                ),
            )
            .await?,
        ));
    }

    Ok(HandoffPermissionOutcome::Approved {
        user_note: decision.user_note().map(str::to_owned),
        source: decision.review().source(),
    })
}

/// Records a committed handoff tool result and stages the authoritative
/// [`PendingSessionHandoff`] payload, aborting cleanly inside the session lock
/// if cooperative cancellation raced with slow disk/model work.
async fn commit_and_stage_handoff(
    inner: &RuntimeInner,
    pending: &PendingToolCall,
    context: &ToolExecutionContext,
    output: serde_json::Value,
    extra_events: Vec<RuntimeJournalEvent>,
    staged: PendingSessionHandoff,
) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
    let content = serialize_tool_output(inner, pending, &output)?;
    let result_events = {
        let mut session = inner.session.lock().await;
        if context.cancellation_token().is_cancelled() {
            return Err(RuntimeError::ToolExecutionCancelled {
                session_id: inner.session_id.clone(),
                call_id: pending.id().clone(),
            });
        }
        commit_tool_success_locked(&mut session, pending, content, extra_events)?
    };
    inner.stage_pending_session_handoff(staged);
    Ok(result_events)
}

pub(super) async fn execute_handoff_session(
    inner: &RuntimeInner,
    pending: &PendingToolCall,
    context: &ToolExecutionContext,
) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
    let input = match decode_input::<HandoffSessionInput>(pending) {
        Ok(input) => input,
        Err(message) => {
            return submit_tool_failure(inner, pending, "handoff_input_invalid", &message).await;
        }
    };

    let validated_focus = match validate_handoff_focus(input.focus.as_deref()) {
        Ok(focus) => focus,
        Err(message) => {
            return submit_tool_failure(inner, pending, "handoff_input_invalid", message).await;
        }
    };

    if inner.session.lock().await.plan_state().mode() == PlanModeState::Active {
        return submit_tool_failure(
            inner,
            pending,
            "plan_mode_active",
            "Plan Mode is currently active. Use `exit_plan_mode` with `action: \"approve_and_handoff\"` to approve and hand off the active plan, or exit Plan Mode first.",
        )
        .await;
    }

    if let Err(error) = validate_handoff_preconditions(inner).await {
        return match error {
            RuntimeError::HandoffUnavailable { message } => {
                submit_tool_failure(inner, pending, "handoff_unavailable", &message).await
            }
            other => Err(other),
        };
    }

    let launch_mode = input.launch_mode.unwrap_or(SessionHandoffMode::Orchestrate);
    let title = validated_focus
        .as_deref()
        .map(sanitize_single_line_title)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "Distill & hand off session".to_owned());

    let approval_note = match review_session_handoff_permission(
        inner,
        pending,
        context,
        SessionHandoffReviewParams {
            title,
            source_file: GENERATED_HANDOFF_FILE_PLACEHOLDER.to_owned(),
            source_is_workspace_file: false,
            launch_mode,
            plan_previously_reviewed: false,
            reason: input.reason.clone(),
            invalid_input_code: "handoff_input_invalid",
            denied_followup_guidance: "Continue working in the current session or follow the user's guidance.",
            unavailable_guidance: "Session handoff could not be reviewed under the active permission policy. Continue working in the current session.",
        },
    )
    .await?
    {
        HandoffPermissionOutcome::Approved { user_note, .. } => user_note,
        HandoffPermissionOutcome::Rejected(events) => return Ok(events),
    };

    if inner.session.lock().await.plan_state().mode() == PlanModeState::Active {
        return submit_tool_failure(
            inner,
            pending,
            "plan_mode_changed",
            "Plan Mode became active while awaiting handoff approval; handoff was not committed.",
        )
        .await;
    }

    let outcome =
        match distill_handoff_inner(inner, validated_focus, context.cancellation_token().clone())
            .await
        {
            Ok(outcome) => outcome,
            Err(RuntimeError::HandoffCancelled) => {
                return Err(RuntimeError::ToolExecutionCancelled {
                    session_id: inner.session_id.clone(),
                    call_id: pending.id().clone(),
                });
            }
            Err(RuntimeError::HandoffUnavailable { message }) => {
                return submit_tool_failure(inner, pending, "handoff_unavailable", &message).await;
            }
            Err(RuntimeError::HandoffModelFailed { message }) => {
                return submit_tool_failure(inner, pending, "handoff_distill_failed", &message)
                    .await;
            }
            Err(other) => return Err(other),
        };

    let output = serde_json::json!({
        "ok": true,
        "file_path": outcome.relative_path,
        "title": outcome.title,
        "launch_mode": launch_mode.as_str(),
        "handoff_approved": true,
        "message": "Session distilled into workspace handoff file and staged for launch. Stopping this session cleanly so the host can open the fresh session.",
    });

    commit_and_stage_handoff(
        inner,
        pending,
        context,
        output,
        Vec::new(),
        PendingSessionHandoff {
            source_session_id: outcome.source_session_id,
            source_file: outcome.relative_path,
            source_is_workspace_file: true,
            title: outcome.title,
            content: outcome.content,
            user_note: approval_note,
            launch_mode,
        },
    )
    .await
}

fn validate_handoff_focus(raw: Option<&str>) -> Result<Option<String>, &'static str> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > MAX_HANDOFF_FOCUS_BYTES {
        return Err("handoff focus exceeds the 2048-byte limit");
    }
    if trimmed
        .chars()
        .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
    {
        return Err("handoff focus must not contain control characters");
    }
    Ok(Some(trimmed.to_owned()))
}

fn sanitize_single_line_title(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed[..collapsed.floor_char_boundary(MAX_HANDOFF_PERMISSION_TITLE_BYTES)]
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::{MAX_HANDOFF_FOCUS_BYTES, validate_handoff_focus};

    #[test]
    fn validate_handoff_focus_accepts_normal_text_and_rejects_control_or_oversized() {
        assert_eq!(validate_handoff_focus(None), Ok(None));
        assert_eq!(validate_handoff_focus(Some("   \t\n ")), Ok(None));
        assert_eq!(
            validate_handoff_focus(Some("  focus\tline1\nline2  ")),
            Ok(Some("focus\tline1\nline2".to_owned()))
        );
        assert!(validate_handoff_focus(Some("bad\x1b[31mfocus")).is_err());
        assert!(validate_handoff_focus(Some("bad\x00null")).is_err());
        let max_ok = "x".repeat(MAX_HANDOFF_FOCUS_BYTES);
        assert!(validate_handoff_focus(Some(&max_ok)).is_ok());
        let too_big = "x".repeat(MAX_HANDOFF_FOCUS_BYTES + 1);
        assert!(validate_handoff_focus(Some(&too_big)).is_err());
    }
}
