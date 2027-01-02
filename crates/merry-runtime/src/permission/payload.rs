use super::request_json::permission_request_json;
use super::{
    PermissionAdmissionError, PermissionAdmissionReview, PermissionAdmissionReviewSource,
    PermissionRequest,
};
use crate::{ToolExecutionOutcome, tool::ToolResultContent};
use merry_core::{ErrorInfo, PendingToolCall, ToolOutput};
use serde_json::{Value, json};

pub(crate) fn host_approval_user_note(review: &PermissionAdmissionReview) -> Option<&str> {
    (review.source() == PermissionAdmissionReviewSource::Host)
        .then(|| review.user_note())
        .flatten()
        .map(str::trim)
        .filter(|note| !note.is_empty())
}

pub(crate) fn attach_approval_user_notes(
    content: &mut ToolResultContent,
    notes: impl IntoIterator<Item = impl AsRef<str>>,
) {
    let mut distinct: Vec<String> = Vec::new();
    for note in notes {
        let trimmed = note.as_ref().trim();
        if !trimmed.is_empty() && !distinct.iter().any(|existing| existing == trimmed) {
            distinct.push(trimmed.to_owned());
        }
    }
    if distinct.is_empty() {
        return;
    }
    let base = content.model().unwrap_or_else(|| content.full()).as_str();
    let mut rendered = String::with_capacity(base.len() + 32 * distinct.len());
    if !base.is_empty() {
        rendered.push_str(base);
        rendered.push_str(if base.ends_with('\n') { "\n" } else { "\n\n" });
    }
    for (index, note) in distinct.iter().enumerate() {
        if index > 0 {
            rendered.push('\n');
        }
        rendered.push_str("User note on approval: ");
        rendered.push_str(note);
    }
    content.set_model(ToolOutput::text(rendered));
}

pub(crate) fn permission_denied_outcome(
    pending: &PendingToolCall,
    request: &PermissionRequest,
    review: Option<&PermissionAdmissionReview>,
) -> ToolExecutionOutcome {
    let payload = permission_resolution_payload(
        false,
        "denied",
        pending,
        Some(request),
        review,
        Some(permission_denied_guidance(review)),
    );
    ToolExecutionOutcome::failed_json(
        payload.to_string(),
        ErrorInfo::new(
            "permission_request_denied",
            "permission request was denied by admission review",
        )
        .expect("static diagnostic is valid"),
    )
}

pub(crate) fn permission_blocked_outcome(
    pending: &PendingToolCall,
    message: &str,
    request: Option<&PermissionRequest>,
) -> ToolExecutionOutcome {
    let mut payload = json!({
        "ok": false,
        "kind": "permission_request",
        "status": "blocked",
        "tool_call_id": pending.id().as_str(),
        "error": {
            "code": "permission_request_blocked",
            "message": message,
        },
        "guidance": {
            "kind": "permission_request_unavailable",
            "message": "Do not repeat the same permission request in this runtime. Permissioned execution is unavailable here, so report the blocked capability or choose an already-authorized approach.",
        }
    });
    if let Some(request) = request {
        payload["request"] = permission_request_summary(request);
    }
    ToolExecutionOutcome::failed_json(
        payload.to_string(),
        ErrorInfo::new("permission_request_blocked", message).expect("static diagnostic is valid"),
    )
}

pub(crate) fn permission_review_error_outcome(
    pending: &PendingToolCall,
    request: &PermissionRequest,
    error: &PermissionAdmissionError,
) -> ToolExecutionOutcome {
    let message = error.to_string();
    let payload = json!({
        "ok": false,
        "kind": "permission_request",
        "status": "review_failed",
        "tool_call_id": pending.id().as_str(),
        "error": {
            "code": "permission_review_failed",
            "message": message,
        },
        "request": permission_request_summary(request),
        "review": {
            "source": "model",
            "risk": "unknown",
            "user_authorization": "unknown",
            "rationale": message,
        },
        "guidance": {
            "kind": "permission_review_failed",
            "message": "Do not assume the requested capability was granted. If the action is still necessary, make one narrower permission request with the exact action and minimum capabilities; otherwise report the blocker.",
        },
        "retry": {
            "allowed": true,
            "message": "The approval review did not produce a decision. Try another plan or a narrower exact capability request; this request was not executed."
        }
    });
    ToolExecutionOutcome::failed_json(
        payload.to_string(),
        ErrorInfo::new("permission_review_failed", &message).expect("static diagnostic is valid"),
    )
}

pub(crate) fn permission_request_review_summary(review: &PermissionAdmissionReview) -> Value {
    let mut summary = json!({
        "source": review.source().as_str(),
        "risk": review.risk().as_str(),
        "user_authorization": review.user_authorization().as_str(),
        "rationale": review.rationale(),
    });
    if let Some(note) = review.user_note() {
        summary["user_note"] = json!(note);
    }
    summary
}

impl PermissionAdmissionReviewSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Model => "model",
            Self::ExistingGrant => "existing_grant",
        }
    }
}

fn permission_resolution_payload(
    ok: bool,
    status: &str,
    pending: &PendingToolCall,
    request: Option<&PermissionRequest>,
    review: Option<&PermissionAdmissionReview>,
    guidance: Option<Value>,
) -> Value {
    let mut payload = json!({
        "ok": ok,
        "kind": "permission_request",
        "status": status,
        "tool_call_id": pending.id().as_str(),
    });
    if let Some(review) = review {
        payload["review"] = permission_request_review_summary(review);
    }
    if let Some(request) = request {
        payload["request"] = permission_request_summary(request);
    }
    if let Some(guidance) = guidance {
        payload["guidance"] = guidance;
    }
    payload
}

fn permission_denied_guidance(review: Option<&PermissionAdmissionReview>) -> Value {
    let base = "This denial is the result for the refused action. The turn continues; decide whether another already-authorized approach can finish the task, or end the turn and report the block. Do not repeat the same permission request. The current Plan remains in its existing phase; if it is executing, do not call update_plan with use_current_plan after this denial.";
    let message = match review.and_then(PermissionAdmissionReview::user_note) {
        Some(note) => format!("User note on denial: {note}\n\n{base}"),
        None => base.to_owned(),
    };
    json!({
        "kind": "permission_request_denied",
        "message": message,
    })
}

fn permission_request_summary(request: &PermissionRequest) -> Value {
    let mut summary = permission_request_json(request);
    summary["fingerprint"] = json!(request.fingerprint());
    summary["approval_id"] = json!(request.approval_id());
    summary
}

pub(crate) fn permission_invalid_arguments_outcome(
    tool_name: &str,
    error: PermissionAdmissionError,
) -> ToolExecutionOutcome {
    let message = error.to_string();
    let payload = json!({
        "ok": false,
        "tool": tool_name,
        "error": {
            "code": "permission_request_invalid_arguments",
            "message": message,
        },
        "guidance": {
            "kind": "permission_request_invalid_arguments",
            "message": "Fix the request_permissions arguments before retrying. Include requested and for_action, provide the exact command string and cwd, and request only minimum network/path/host-integration capability. An unmodeled Linux Unix socket may be requested as its exact filesystem path.",
        }
    });
    ToolExecutionOutcome::failed_json(
        payload.to_string(),
        ErrorInfo::new("permission_request_invalid_arguments", &message)
            .expect("static diagnostic is valid"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permission::{
        PermissionReviewRisk, PermissionUserAuthorization, WorkspaceReviewNotes,
    };

    #[test]
    fn approval_note_helpers_filter_deduplicate_and_preserve_full() {
        let mk_review = |source, note: &str| {
            PermissionAdmissionReview::new(
                source,
                PermissionReviewRisk::Low,
                PermissionUserAuthorization::High,
                "ok",
            )
            .with_user_note(Some(note.to_owned()))
        };
        assert_eq!(
            host_approval_user_note(&mk_review(
                PermissionAdmissionReviewSource::Host,
                "  read only  "
            )),
            Some("read only")
        );
        for (source, note) in [
            (PermissionAdmissionReviewSource::Host, "   "),
            (PermissionAdmissionReviewSource::Model, "must not leak"),
            (
                PermissionAdmissionReviewSource::ExistingGrant,
                "must not leak",
            ),
        ] {
            assert_eq!(host_approval_user_note(&mk_review(source, note)), None);
        }

        let mut json_content = ToolResultContent::from(ToolOutput::json(r#"{"ok":true}"#));
        attach_approval_user_notes(&mut json_content, ["", "   "]);
        assert_eq!(json_content.model(), None);

        attach_approval_user_notes(&mut json_content, [" first ", "first", "", "second"]);
        assert_eq!(json_content.full(), &ToolOutput::json(r#"{"ok":true}"#));
        assert_eq!(
            json_content.model(),
            Some(&ToolOutput::text(
                "{\"ok\":true}\n\nUser note on approval: first\nUser note on approval: second"
            ))
        );

        let mut proc_content = ToolResultContent::from(ToolOutput::json(r#"{"ok":true}"#))
            .with_model(ToolOutput::text("exit 0\nstdout:\nok\n"));
        attach_approval_user_notes(&mut proc_content, ["keep fast"]);
        assert_eq!(
            proc_content.model(),
            Some(&ToolOutput::text(
                "exit 0\nstdout:\nok\n\nUser note on approval: keep fast"
            ))
        );

        let ws_notes = WorkspaceReviewNotes::from_notes(vec!["  Allow docs  ".to_owned()]);
        assert!(ws_notes.contains("Allow docs") && ws_notes.contains("  Allow docs \n"));
        assert!(!ws_notes.contains("   ") && !ws_notes.contains("Other"));
    }
}
