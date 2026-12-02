//! Session-scoped user review guidance collected from interactive permission decisions.
//!
//! Kept independent from the rolling `RecordedPermissionDecision` ring buffer so
//! user-authored `Allow + note` and `Deny + note` guidance persists across busy
//! sessions (up to [`MAX_SESSION_REVIEW_GUIDANCE`] entries) and can be shared
//! live between a parent runtime and its managed subagents.

use super::{
    PermissionAdmissionDecision, PermissionAdmissionReviewSource, PermissionRequest,
    PermissionedAction, request_json,
};
use std::{
    collections::VecDeque,
    sync::{Arc, RwLock},
};

/// Maximum number of rolling recorded permission decisions retained per session.
pub(crate) const MAX_RECORDED_PERMISSION_DECISIONS: usize = 16;

/// Maximum number of user-authored review guidance entries retained per session.
pub const MAX_SESSION_REVIEW_GUIDANCE: usize = 32;

/// Harness-recorded summary of one prior permission review outcome in this session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecordedPermissionDecision {
    source: PermissionAdmissionReviewSource,
    approved: bool,
    tool_name: String,
    command: String,
    requested_json: String,
    user_note: Option<String>,
}

impl RecordedPermissionDecision {
    pub(crate) fn from_request_and_decision(
        request: &PermissionRequest,
        decision: &PermissionAdmissionDecision,
    ) -> Self {
        Self {
            source: decision.review().source(),
            approved: decision.is_approved(),
            tool_name: request.tool_name().as_str().to_owned(),
            command: action_command_summary(request.action()),
            requested_json: request_json::requested_capabilities_json(request.requested())
                .to_string(),
            user_note: decision
                .user_note()
                .map(str::trim)
                .filter(|note| !note.is_empty())
                .map(str::to_owned),
        }
    }

    pub(crate) fn render_json_line(&self) -> String {
        let mut entry = serde_json::json!({
            "source": self.source.as_str(),
            "decision": if self.approved { "approved" } else { "denied" },
            "tool": sanitize_recorded_field(&self.tool_name),
            "command": sanitize_recorded_field(&self.command),
            "requested": sanitize_recorded_field(&self.requested_json),
        });
        if let Some(note) = self.user_note.as_deref() {
            entry["user_note"] = serde_json::json!(sanitize_recorded_field(note));
        }
        entry.to_string()
    }
}

fn action_command_summary(action: &PermissionedAction) -> String {
    match action {
        PermissionedAction::Process(intent) => crate::shell_command_for_argv(intent.argv()),
        PermissionedAction::FileRead { path } => format!("read_file {path}"),
        PermissionedAction::FileWrite { paths } => format!("apply_patch {}", paths.join(", ")),
    }
}

pub(crate) fn sanitize_recorded_field(text: &str) -> String {
    const MAX_LEN: usize = 320;
    let flattened: String = text
        .chars()
        .map(|ch| {
            if matches!(
                ch,
                '\r' | '\n' | '\u{0085}' | '\u{000B}' | '\u{000C}' | '\u{2028}' | '\u{2029}'
            ) {
                ' '
            } else {
                ch
            }
        })
        .collect();
    crate::compaction::bounded_excerpt(&flattened, MAX_LEN)
}

/// Whether a human review guidance note accompanied an approval or a denial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewGuidanceDecision {
    /// Human approved the action and left session guidance for the AI reviewer.
    Allow,
    /// Human denied the action and left a binding boundary note.
    Deny,
}

impl ReviewGuidanceDecision {
    /// Returns the wire/prompt label for this guidance decision.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
        }
    }
}

/// One user-authored review note recorded during this session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewGuidanceEntry {
    decision: ReviewGuidanceDecision,
    user_note: String,
    tool_name: String,
    command: String,
    requested_json: String,
}

impl ReviewGuidanceEntry {
    pub(crate) fn from_request_and_decision(
        request: &PermissionRequest,
        decision: &PermissionAdmissionDecision,
        user_note: &str,
    ) -> Self {
        Self {
            decision: if decision.is_approved() {
                ReviewGuidanceDecision::Allow
            } else {
                ReviewGuidanceDecision::Deny
            },
            user_note: user_note.trim().to_owned(),
            tool_name: request.tool_name().as_str().to_owned(),
            command: action_command_summary(request.action()),
            requested_json: request_json::requested_capabilities_json(request.requested())
                .to_string(),
        }
    }

    /// Returns whether the user allowed or denied the action when leaving this note.
    #[must_use]
    pub const fn decision(&self) -> ReviewGuidanceDecision {
        self.decision
    }

    /// Returns the human-authored guidance note.
    #[must_use]
    pub fn user_note(&self) -> &str {
        &self.user_note
    }

    /// Returns the tool name associated with the reviewed request.
    #[must_use]
    pub fn tool_name(&self) -> &str {
        &self.tool_name
    }

    /// Returns the command or file target summary for the reviewed request.
    #[must_use]
    pub fn command(&self) -> &str {
        &self.command
    }

    pub(crate) fn render_json_line(&self) -> String {
        serde_json::json!({
            "decision": self.decision.as_str(),
            "user_note": sanitize_recorded_field(&self.user_note),
            "tool": sanitize_recorded_field(&self.tool_name),
            "command": sanitize_recorded_field(&self.command),
            "requested": sanitize_recorded_field(&self.requested_json),
        })
        .to_string()
    }
}

/// Thread-safe, cloneable handle to session-scoped human review guidance.
///
/// Cloning shares the underlying store so parent and child subagent runtimes
/// observe user guidance notes live across the session.
#[derive(Debug, Clone, Default)]
pub struct SessionReviewGuidance {
    entries: Arc<RwLock<VecDeque<ReviewGuidanceEntry>>>,
}

impl SessionReviewGuidance {
    /// Creates an empty shared session guidance store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a human-supplied note from a settled permission decision.
    ///
    /// Model decisions, existing-grant reuses, and decisions without a non-blank
    /// `user_note` are ignored so only explicit human guidance occupies the
    /// bounded 32-entry table.
    pub(crate) fn record_decision(
        &self,
        request: &PermissionRequest,
        decision: &PermissionAdmissionDecision,
    ) {
        if decision.review().source() != PermissionAdmissionReviewSource::Host {
            return;
        }
        let Some(note) = decision
            .user_note()
            .map(str::trim)
            .filter(|n| !n.is_empty())
        else {
            return;
        };
        let entry = ReviewGuidanceEntry::from_request_and_decision(request, decision, note);
        let mut entries = self
            .entries
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if entries.len() >= MAX_SESSION_REVIEW_GUIDANCE {
            entries.pop_front();
        }
        entries.push_back(entry);
    }

    /// Returns a point-in-time snapshot of retained user guidance entries.
    #[must_use]
    pub fn snapshot(&self) -> Vec<ReviewGuidanceEntry> {
        let entries = self
            .entries
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entries.iter().cloned().collect()
    }

    /// Returns the number of retained guidance entries.
    #[must_use]
    pub fn len(&self) -> usize {
        let entries = self
            .entries
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entries.len()
    }

    /// Returns whether no guidance entries have been recorded yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
