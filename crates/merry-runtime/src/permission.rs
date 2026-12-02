//! Runtime-owned permission request and approval review primitives.
//!
//! Permission requests wrap an exact planned action and its minimum capabilities.
//! A process may declare known capabilities before execution; a failed sandboxed
//! action may instead request capabilities discovered from its durable result.
//! Runtime owns admission and executes the exact process action after approval.

use crate::{ActionReviewTrigger, PathAccess, ProcessActionIntent};
use merry_core::{ApprovalScope, CoreError, PendingToolCall, ToolName};
use merry_llm::FinishReason;
use serde::{Deserialize, Serialize};
use std::{future::Future, pin::Pin};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

const REQUEST_PERMISSIONS_TOOL_NAME: &str = "request_permissions";
const MAX_PERMISSION_REASON_BYTES: usize = 2048;
/// Maximum UTF-8 byte length accepted for a human-supplied permission review note.
pub const MAX_PERMISSION_USER_NOTE_BYTES: usize = 2048;
const MAX_REVIEW_RULES_PER_CATEGORY: usize = 64;
const MAX_REVIEW_RULE_BYTES: usize = 512;
const DEFAULT_PERMISSION_STDOUT_LIMIT_BYTES: usize = 64 * 1024;
const DEFAULT_PERMISSION_STDERR_LIMIT_BYTES: usize = 64 * 1024;
mod channel;
pub(crate) mod environment;
mod guidance;
mod input;
mod payload;
mod request_json;
mod review;

pub use channel::{
    ChannelPermissionAdmissionSource, PermissionReviewRequest, PermissionReviewResponse,
    PermissionReviewResponseError,
};
pub(crate) use environment::{PermissionReviewEnvironmentMetadata, probe_environment_metadata};
pub(crate) use guidance::{
    MAX_RECORDED_PERMISSION_DECISIONS, RecordedPermissionDecision,
    render_workspace_review_note_json_line,
};
pub use guidance::{
    MAX_SESSION_REVIEW_GUIDANCE, ReviewGuidanceDecision, ReviewGuidanceEntry, ReviewGuidanceId,
    SessionReviewGuidance, WorkspaceReviewNotes,
};
pub(crate) use input::{
    RequestedCapabilitiesInput, normalize_requested_capabilities, normalize_requested_path,
    permission_reason_schema_for_schemars, permission_request_from_call,
    permission_request_from_process_call, process_cwd_schema_for_schemars,
    requested_capabilities_schema_for_schemars, validate_optional_reason,
    validate_optional_user_note,
};
pub use input::{parse_permission_request, request_permissions_tool};
pub(crate) use payload::{
    permission_blocked_outcome, permission_denied_outcome, permission_invalid_arguments_outcome,
    permission_review_error_outcome,
};
pub(crate) use request_json::permission_request_fingerprint_json;
pub(crate) use review::ModelBackedPermissionAdmissionSource;

/// Point-in-time snapshot of all active session-scoped permission grants and
/// user-authored review guidance retained by a runtime session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActivePermissionGrants {
    grants: Vec<crate::SessionPermissionGrant>,
    review_guidance: Vec<ReviewGuidanceEntry>,
}

impl ActivePermissionGrants {
    /// Creates an active permission snapshot from session grants and review notes.
    #[must_use]
    pub fn new(
        grants: Vec<crate::SessionPermissionGrant>,
        review_guidance: Vec<ReviewGuidanceEntry>,
    ) -> Self {
        Self {
            grants,
            review_guidance,
        }
    }

    /// Returns all active revocable session capability grants.
    #[must_use]
    pub fn grants(&self) -> &[crate::SessionPermissionGrant] {
        &self.grants
    }

    /// Returns all active revocable session review guidance entries.
    #[must_use]
    pub fn review_guidance(&self) -> &[ReviewGuidanceEntry] {
        &self.review_guidance
    }

    /// Returns whether outbound network access is actively granted in this session.
    #[must_use]
    pub fn has_elevated_network(&self) -> bool {
        self.grants
            .iter()
            .any(|grant| matches!(grant.kind(), crate::SessionPermissionGrantKind::Network))
    }

    /// Returns whether any host integration is actively granted in this session.
    #[must_use]
    pub fn has_elevated_host_integrations(&self) -> bool {
        self.grants.iter().any(|grant| {
            matches!(
                grant.kind(),
                crate::SessionPermissionGrantKind::HostIntegration(_)
            )
        })
    }

    /// Returns whether no session grants or session review notes are active.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.grants.is_empty() && self.review_guidance.is_empty()
    }
}

/// User-trusted custom rules and environment notes for AI permission review.
///
/// Sourced exclusively from trusted global configuration (never project-local
/// hidden files) so a repository cannot silently relax its own review rules.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PermissionReviewRules {
    environment: Vec<String>,
    allow: Vec<String>,
    soft_deny: Vec<String>,
    hard_deny: Vec<String>,
}

impl PermissionReviewRules {
    /// Constructs validated reviewer rules from global configuration lists.
    pub fn new(
        environment: Vec<String>,
        allow: Vec<String>,
        soft_deny: Vec<String>,
        hard_deny: Vec<String>,
    ) -> Result<Self, PermissionAdmissionError> {
        Ok(Self {
            environment: validate_review_rule_list("environment", environment)?,
            allow: validate_review_rule_list("allow", allow)?,
            soft_deny: validate_review_rule_list("soft_deny", soft_deny)?,
            hard_deny: validate_review_rule_list("hard_deny", hard_deny)?,
        })
    }

    /// Returns whether all four rule lists are empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.environment.is_empty()
            && self.allow.is_empty()
            && self.soft_deny.is_empty()
            && self.hard_deny.is_empty()
    }

    /// Returns trusted environment context entries.
    #[must_use]
    pub fn environment(&self) -> &[String] {
        &self.environment
    }

    /// Returns custom routine-allow carve-outs (never override hard-deny).
    #[must_use]
    pub fn allow(&self) -> &[String] {
        &self.allow
    }

    /// Returns custom soft-deny rules (clearable by explicit user authorization).
    #[must_use]
    pub fn soft_deny(&self) -> &[String] {
        &self.soft_deny
    }

    /// Returns custom hard-deny rules (critical; never auto-approved).
    #[must_use]
    pub fn hard_deny(&self) -> &[String] {
        &self.hard_deny
    }
}

fn validate_review_rule_list(
    category: &str,
    entries: Vec<String>,
) -> Result<Vec<String>, PermissionAdmissionError> {
    if entries.len() > MAX_REVIEW_RULES_PER_CATEGORY {
        return Err(PermissionAdmissionError::InvalidArguments {
            message: format!(
                "permissions.review.{category} may contain at most {MAX_REVIEW_RULES_PER_CATEGORY} entries"
            ),
        });
    }
    let mut normalized = Vec::with_capacity(entries.len());
    for entry in entries {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return Err(PermissionAdmissionError::InvalidArguments {
                message: format!("permissions.review.{category} entries must not be blank"),
            });
        }
        if trimmed.len() > MAX_REVIEW_RULE_BYTES {
            return Err(PermissionAdmissionError::InvalidArguments {
                message: format!(
                    "permissions.review.{category} entry exceeds {MAX_REVIEW_RULE_BYTES} bytes"
                ),
            });
        }
        if trimmed.chars().any(char::is_control) {
            return Err(PermissionAdmissionError::InvalidArguments {
                message: format!(
                    "permissions.review.{category} entries must not contain control characters"
                ),
            });
        }
        normalized.push(trimmed.to_owned());
    }
    Ok(normalized)
}

/// How much runtime should trust the host/runtime owner for permission gates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeTrustLevel {
    /// Agentic/coding-agent runtime. Permissioned actions require review.
    Agent,
    /// Trusted SDK or host app runtime. The host may explicitly disable review.
    TrustedSdk,
}

/// Review mode for explicit permission requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionReviewMode {
    /// Runtime chooses the conservative default for the trust level.
    DefaultForTrust,
    /// Always route permission requests through a review source.
    Required,
    /// Allow an injected non-model admission source to decide without model review.
    HostDecisionOnly,
    /// Try AI review first, then wait on an injected host source when the AI
    /// review denies the request or cannot produce a decision.
    ModelThenHostFallback,
    /// Explicit SDK/host mode that admits configured registered tools without
    /// an AI or human approval round.
    FullyTrusted,
    /// Deny every permission request and action review without consulting a
    /// reviewer. Actions that need no approval still run.
    DenyAll,
}

impl PermissionReviewMode {
    /// Returns whether the caller explicitly disabled permission review.
    pub(crate) const fn is_fully_trusted(self) -> bool {
        matches!(self, Self::FullyTrusted)
    }

    /// Returns whether every permission request is rejected without review.
    pub(crate) const fn is_deny_all(self) -> bool {
        matches!(self, Self::DenyAll)
    }

    pub(crate) fn requires_model_review(self, trust_level: RuntimeTrustLevel) -> bool {
        match self {
            Self::DefaultForTrust => trust_level == RuntimeTrustLevel::Agent,
            Self::Required => true,
            Self::HostDecisionOnly => false,
            Self::ModelThenHostFallback => true,
            Self::FullyTrusted | Self::DenyAll => false,
        }
    }
}

/// Extra capability requested for a permissioned action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestedCapability {
    /// Allow network access in the selected permissioned backend/profile.
    Network,
    /// Allow filesystem access to one path in the selected backend/profile.
    Path(RequestedPathCapability),
    /// Allow one explicitly configured host integration in the selected
    /// permissioned backend/profile.
    HostIntegration(HostIntegration),
}

/// Host integration and supporting client files exposed to inner process actions.
/// Trusted global configuration is the capability ceiling and preauthorizes the
/// inner action sandbox; an integration the configuration did not enable can
/// still be requested for one permissioned action when the backend supports it
/// and its endpoint is visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HostIntegration {
    /// The user's SSH authentication agent socket and read-only known-hosts files.
    SshAgent,
    /// The user's D-Bus session bus socket, commonly used by keyring clients.
    SessionBus,
    /// The native GnuPG agent and read-only public-key client integration, separate from SSH.
    GpgAgent,
}

impl HostIntegration {
    /// Returns the stable model/configuration name for this integration.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SshAgent => "ssh-agent",
            Self::SessionBus => "dbus",
            Self::GpgAgent => "gpg-agent",
        }
    }
}

/// Requested filesystem capability for one path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestedPathCapability {
    path: String,
    access: PathAccess,
}

impl RequestedPathCapability {
    pub fn new(path: String, access: PathAccess) -> Result<Self, PermissionAdmissionError> {
        let path = normalize_requested_path(&path)?;
        Ok(Self { path, access })
    }

    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    #[must_use]
    pub const fn access(&self) -> PathAccess {
        self.access
    }
}

/// Exact action covered by a permission request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionedAction {
    /// Execute one validated process intent.
    Process(ProcessActionIntent),
    /// Read a file outside the current workspace access policy via an in-process tool.
    FileRead { path: String },
    /// Create, update, or delete file(s) outside the current workspace access policy via an in-process tool.
    FileWrite { paths: Vec<String> },
}

impl PermissionedAction {
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Process(_) => "process",
            Self::FileRead { .. } => "file_read",
            Self::FileWrite { .. } => "file_write",
        }
    }

    #[must_use]
    pub fn summary(&self) -> String {
        match self {
            Self::Process(intent) => intent.summary().to_owned(),
            Self::FileRead { path } => format!("read {path}"),
            Self::FileWrite { paths } => format!("write {}", paths.join(", ")),
        }
    }
}

/// Runtime-owned normalized permission request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionRequest {
    tool_call_id: merry_core::ToolCallId,
    tool_name: ToolName,
    reason: Option<String>,
    requested: Vec<RequestedCapability>,
    action: PermissionedAction,
    review_context: Vec<PermissionReviewContextEntry>,
    review_only: bool,
    protected_target: bool,
    triggers: Vec<ActionReviewTrigger>,
}

impl PermissionRequest {
    pub(crate) fn new(
        call: &PendingToolCall,
        reason: Option<String>,
        requested: Vec<RequestedCapability>,
        action: PermissionedAction,
        review_context: Vec<PermissionReviewContextEntry>,
    ) -> Result<Self, PermissionAdmissionError> {
        if requested.is_empty() {
            return Err(PermissionAdmissionError::InvalidArguments {
                message: "request_permissions requires at least one requested capability"
                    .to_owned(),
            });
        }
        if let Some(reason) = reason.as_deref() {
            validate_optional_reason(reason)?;
        }

        let requested = normalize_requested_capabilities(requested)?;
        let triggers = match &action {
            PermissionedAction::Process(intent) => {
                crate::process::classify_process_action_review_triggers(intent)
            }
            PermissionedAction::FileRead { .. } | PermissionedAction::FileWrite { .. } => {
                Vec::new()
            }
        };

        Ok(Self {
            tool_call_id: call.id().clone(),
            tool_name: call.name().clone(),
            reason,
            requested,
            action,
            review_context,
            review_only: false,
            protected_target: false,
            triggers,
        })
    }

    /// Marks this request as targeting a built-in Merry protected path so
    /// approvals remain single-action (`Once`) and default to `Deny` in UIs.
    #[must_use]
    pub(crate) const fn with_protected_target(mut self) -> Self {
        self.protected_target = true;
        self
    }

    /// Creates a review-only request for a high-risk action with structured triggers.
    ///
    /// Unlike a capability request, this does not grant a filesystem or network
    /// capability. It reuses the same admission source to review the exact
    /// action before a separately configured runner executes it.
    pub(crate) fn for_action_review(
        call: &PendingToolCall,
        reason: impl Into<String>,
        action: PermissionedAction,
        review_context: Vec<PermissionReviewContextEntry>,
        triggers: Vec<ActionReviewTrigger>,
    ) -> Self {
        Self {
            tool_call_id: call.id().clone(),
            tool_name: call.name().clone(),
            reason: Some(reason.into()),
            requested: Vec::new(),
            action,
            review_context,
            review_only: true,
            protected_target: false,
            triggers,
        }
    }

    #[must_use]
    pub fn tool_call_id(&self) -> &merry_core::ToolCallId {
        &self.tool_call_id
    }

    #[must_use]
    pub fn tool_name(&self) -> &ToolName {
        &self.tool_name
    }

    #[must_use]
    pub fn reason(&self) -> Option<&str> {
        self.reason.as_deref()
    }

    #[must_use]
    pub fn requested(&self) -> &[RequestedCapability] {
        &self.requested
    }

    /// Returns structured action-review triggers associated with this request.
    #[must_use]
    pub fn triggers(&self) -> &[ActionReviewTrigger] {
        &self.triggers
    }

    /// Returns whether this request is eligible for [`ApprovalScope::Session`]
    /// retention under Merry's hard security rules.
    ///
    /// Destructive, remote-git, privilege, nested-shell, and unparseable
    /// triggers are strictly once-only. Requests that touch `.git` metadata
    /// paths are also once-only.
    #[must_use]
    pub fn allows_session_scope(&self) -> bool {
        if self.protected_target {
            return false;
        }
        if self
            .triggers
            .iter()
            .any(|trigger| !trigger.is_session_grantable())
        {
            return false;
        }
        if self.requested.iter().any(|capability| {
            matches!(
                capability,
                RequestedCapability::Path(path) if is_git_metadata_path_str(path.path())
            )
        }) {
            return false;
        }
        !self.requested.is_empty() || !self.triggers.is_empty()
    }

    /// Returns whether this request is eligible for explicit per-workspace
    /// persistence in `$XDG_STATE_HOME/merry/workspace-permissions.json`.
    ///
    /// Protected targets (`providers/`, `MERRY_API_KEY_FILE`, sandboxed
    /// `config.toml`/`state/`), `.git` metadata, action-review triggers, and
    /// host integrations are never eligible for per-workspace persistence.
    #[must_use]
    pub fn allows_workspace_persistence(&self) -> bool {
        if !self.allows_session_scope()
            || self.review_only
            || !self.triggers.is_empty()
            || self.requested.is_empty()
        {
            return false;
        }
        self.requested.iter().all(|capability| match capability {
            RequestedCapability::Network => true,
            RequestedCapability::Path(path) => {
                path.access() != PathAccess::Deny && !is_git_metadata_path_str(path.path())
            }
            RequestedCapability::HostIntegration(_) => false,
        })
    }

    /// Returns whether this request is classified as high-risk (and should
    /// default to `Deny` in interactive review UIs).
    #[must_use]
    pub fn is_high_risk(&self) -> bool {
        self.protected_target
            || self.triggers.iter().any(ActionReviewTrigger::is_high_risk)
            || self.requested.iter().any(|capability| {
                matches!(capability, RequestedCapability::HostIntegration(_))
                    || matches!(
                        capability,
                        RequestedCapability::Path(path) if is_git_metadata_path_str(path.path())
                    )
            })
    }

    /// Returns whether this request asks for network capability.
    #[must_use]
    pub fn requests_network(&self) -> bool {
        self.requested
            .iter()
            .any(|capability| matches!(capability, RequestedCapability::Network))
    }

    /// Returns whether this request targets a built-in Merry protected path
    /// (such as `providers/`, `MERRY_API_KEY_FILE`, or sandboxed `config.toml` / `state/`).
    #[must_use]
    pub const fn is_protected_target(&self) -> bool {
        self.protected_target
    }

    /// Returns whether this request reviews an action without granting a
    /// capability.
    #[must_use]
    pub fn is_action_review(&self) -> bool {
        self.review_only
    }

    #[must_use]
    pub fn action(&self) -> &PermissionedAction {
        &self.action
    }

    #[must_use]
    pub(crate) fn review_context(&self) -> &[PermissionReviewContextEntry] {
        &self.review_context
    }

    /// Returns the stable fingerprint for the exact action and capability set.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        crate::process::stable_process_input_fingerprint(
            permission_request_fingerprint_json(self)
                .to_string()
                .as_bytes(),
        )
    }

    /// Returns the stable identifier used to correlate a host response.
    #[must_use]
    pub fn approval_id(&self) -> String {
        format!("{}:{}", self.tool_call_id(), self.fingerprint())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PermissionReviewContextEntry {
    role: &'static str,
    text: String,
}

impl PermissionReviewContextEntry {
    pub(crate) fn new(role: &'static str, text: String) -> Self {
        Self { role, text }
    }

    fn role(&self) -> &'static str {
        self.role
    }

    fn text(&self) -> &str {
        &self.text
    }
}

/// Result returned by a permission admission gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionAdmissionDecision {
    /// The requested exact action may run through the configured permissioned runner.
    Approved(PermissionAdmissionReview),
    /// The requested action must not run.
    Denied(PermissionAdmissionReview),
}

impl PermissionAdmissionDecision {
    #[must_use]
    pub fn approved(rationale: impl Into<String>) -> Self {
        Self::approved_with_scope(ApprovalScope::Once, rationale)
    }

    #[must_use]
    pub fn approved_with_scope(scope: ApprovalScope, rationale: impl Into<String>) -> Self {
        Self::approved_with_scope_and_note(scope, rationale, None)
    }

    /// Creates a host approval decision with an explicit scope and optional user guidance note.
    #[must_use]
    pub fn approved_with_scope_and_note(
        scope: ApprovalScope,
        rationale: impl Into<String>,
        user_note: Option<String>,
    ) -> Self {
        Self::Approved(
            PermissionAdmissionReview::new(
                PermissionAdmissionReviewSource::Host,
                PermissionReviewRisk::Unknown,
                PermissionUserAuthorization::Unknown,
                rationale,
            )
            .with_approval_scope(scope)
            .with_user_note(user_note),
        )
    }

    pub(crate) fn approved_existing_grant() -> Self {
        Self::Approved(PermissionAdmissionReview::new(
            PermissionAdmissionReviewSource::ExistingGrant,
            PermissionReviewRisk::Low,
            PermissionUserAuthorization::High,
            "requested capabilities are already authorized by the current process session",
        ))
    }

    #[must_use]
    pub fn denied(rationale: impl Into<String>) -> Self {
        Self::denied_with_note(rationale, None)
    }

    /// Creates a host denial decision with an optional user note to guide the agent and reviewer.
    #[must_use]
    pub fn denied_with_note(rationale: impl Into<String>, user_note: Option<String>) -> Self {
        Self::Denied(
            PermissionAdmissionReview::new(
                PermissionAdmissionReviewSource::Host,
                PermissionReviewRisk::Unknown,
                PermissionUserAuthorization::Unknown,
                rationale,
            )
            .with_user_note(user_note),
        )
    }

    pub(crate) fn is_approved(&self) -> bool {
        matches!(self, Self::Approved(_))
    }

    pub(crate) fn review(&self) -> &PermissionAdmissionReview {
        match self {
            Self::Approved(review) | Self::Denied(review) => review,
        }
    }

    pub(crate) fn approval_scope(&self) -> ApprovalScope {
        match self {
            Self::Approved(review) => review.approval_scope(),
            Self::Denied(_) => ApprovalScope::Once,
        }
    }

    /// Returns the optional user-supplied note attached to this decision.
    #[must_use]
    pub fn user_note(&self) -> Option<&str> {
        self.review().user_note()
    }
}

/// Metadata for one admission decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionAdmissionReview {
    source: PermissionAdmissionReviewSource,
    risk: PermissionReviewRisk,
    user_authorization: PermissionUserAuthorization,
    rationale: String,
    approval_scope: ApprovalScope,
    user_note: Option<String>,
}

impl PermissionAdmissionReview {
    fn new(
        source: PermissionAdmissionReviewSource,
        risk: PermissionReviewRisk,
        user_authorization: PermissionUserAuthorization,
        rationale: impl Into<String>,
    ) -> Self {
        Self {
            source,
            risk,
            user_authorization,
            rationale: rationale.into(),
            approval_scope: ApprovalScope::Once,
            user_note: None,
        }
    }

    #[must_use]
    pub(crate) const fn with_approval_scope(mut self, scope: ApprovalScope) -> Self {
        self.approval_scope = scope;
        self
    }

    #[must_use]
    pub(crate) fn with_user_note(mut self, user_note: Option<String>) -> Self {
        self.user_note = user_note
            .map(|note| note.trim().to_owned())
            .filter(|note| !note.is_empty());
        self
    }

    /// Returns the requested/effective lifetime scope for this approval.
    #[must_use]
    pub const fn approval_scope(&self) -> ApprovalScope {
        self.approval_scope
    }

    /// Returns the optional user-authored note supplied during human review.
    #[must_use]
    pub fn user_note(&self) -> Option<&str> {
        self.user_note.as_deref()
    }

    #[must_use]
    pub fn rationale(&self) -> &str {
        &self.rationale
    }

    /// Returns the source that produced this review metadata.
    #[must_use]
    pub const fn source(&self) -> PermissionAdmissionReviewSource {
        self.source
    }

    /// Returns the reviewer's risk assessment.
    #[must_use]
    pub const fn risk(&self) -> PermissionReviewRisk {
        self.risk
    }

    /// Returns the reviewer's user-authorization assessment.
    #[must_use]
    pub const fn user_authorization(&self) -> PermissionUserAuthorization {
        self.user_authorization
    }

    /// Returns whether a model approval is internally consistent with Merry's
    /// admission thresholds.
    ///
    /// - `Low` and `Medium` risk actions may auto-approve when grounded in the
    ///   user's current task (`Medium` or `High` authorization).
    /// - `High` risk clearable actions may auto-approve only under explicit
    ///   user direction (`High` authorization).
    /// - `Critical` (hard-deny) and `Unknown` risk actions never auto-approve.
    fn can_auto_approve(&self) -> bool {
        matches!(
            (self.risk, self.user_authorization),
            (
                PermissionReviewRisk::Low | PermissionReviewRisk::Medium,
                PermissionUserAuthorization::Medium | PermissionUserAuthorization::High,
            ) | (
                PermissionReviewRisk::High,
                PermissionUserAuthorization::High
            )
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionAdmissionReviewSource {
    Host,
    Model,
    ExistingGrant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionReviewRisk {
    Low,
    Medium,
    High,
    Critical,
    Unknown,
}

impl PermissionReviewRisk {
    fn from_model(value: &str) -> Result<Self, PermissionAdmissionError> {
        match value {
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "critical" => Ok(Self::Critical),
            "unknown" => Ok(Self::Unknown),
            actual => Err(PermissionAdmissionError::InvalidReviewOutput {
                message: format!("risk must be low|medium|high|critical|unknown, got {actual:?}"),
            }),
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Critical => "critical",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionUserAuthorization {
    Unknown,
    Low,
    Medium,
    High,
}

impl PermissionUserAuthorization {
    fn from_model(value: &str) -> Result<Self, PermissionAdmissionError> {
        match value {
            "unknown" => Ok(Self::Unknown),
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            actual => Err(PermissionAdmissionError::InvalidReviewOutput {
                message: format!(
                    "user_authorization must be unknown|low|medium|high, got {actual:?}"
                ),
            }),
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

/// Boxed admission review future.
pub type PermissionAdmissionFuture<'a> =
    Pin<Box<dyn Future<Output = PermissionAdmissionResult> + Send + 'a>>;

/// Admission gate result.
pub type PermissionAdmissionResult = Result<PermissionAdmissionDecision, PermissionAdmissionError>;

/// Object-safe permission admission boundary.
pub trait PermissionAdmissionSource: Send + Sync {
    fn review<'a>(
        &'a self,
        request: PermissionRequest,
        context: PermissionAdmissionContext,
    ) -> PermissionAdmissionFuture<'a>;
}

/// Why a permission request reached the host after AI review was attempted.
///
/// Under [`PermissionReviewMode::ModelThenHostFallback`] the host is asked
/// only after the AI review step; this records what that step produced so a
/// host prompt can distinguish an AI denial from AI review being unavailable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostFallbackReason {
    /// The AI reviewer denied the request, or approved it without enough
    /// confidence to admit it. The original review metadata is retained.
    ModelDenied(PermissionAdmissionReview),
    /// AI review ran but could not produce a decision.
    ReviewFailed { message: String },
    /// No approval-review model is configured, so AI review was skipped.
    ReviewModelUnavailable,
}

impl HostFallbackReason {
    /// Returns the AI review behind a [`HostFallbackReason::ModelDenied`].
    #[must_use]
    pub const fn model_review(&self) -> Option<&PermissionAdmissionReview> {
        match self {
            Self::ModelDenied(review) => Some(review),
            Self::ReviewFailed { .. } | Self::ReviewModelUnavailable => None,
        }
    }
}

impl std::fmt::Display for HostFallbackReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ModelDenied(review) => {
                write!(formatter, "AI review denied: {}", review.rationale())
            }
            Self::ReviewFailed { message } => {
                write!(formatter, "AI review unavailable: {message}")
            }
            Self::ReviewModelUnavailable => {
                formatter.write_str("AI review unavailable: no approval-review model is configured")
            }
        }
    }
}

/// Identifies whether a permission review request originated from the main
/// session or a managed subagent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum PermissionActor {
    /// Request originated directly from the primary/main agent session.
    #[default]
    MainAgent,
    /// Request originated from a managed child subagent.
    Subagent {
        /// Stable runtime-assigned subagent identifier.
        agent_id: merry_core::SubagentId,
        /// Optional human-friendly display name assigned to the child task.
        display_name: Option<String>,
        /// Optional resolved role name (e.g. `coder`, `review`, `explore`).
        role: Option<String>,
    },
}

/// Cancellation-aware permission admission context.
#[derive(Debug, Clone)]
pub struct PermissionAdmissionContext {
    cancellation_token: CancellationToken,
    host_fallback_reason: Option<HostFallbackReason>,
    actor: PermissionActor,
}

impl PermissionAdmissionContext {
    #[must_use]
    pub fn new(cancellation_token: CancellationToken) -> Self {
        Self {
            cancellation_token,
            host_fallback_reason: None,
            actor: PermissionActor::MainAgent,
        }
    }

    #[must_use]
    pub fn cancellation_token(&self) -> &CancellationToken {
        &self.cancellation_token
    }

    /// Records why AI review handed this request to the host.
    #[must_use]
    pub fn with_host_fallback_reason(mut self, reason: HostFallbackReason) -> Self {
        self.host_fallback_reason = Some(reason);
        self
    }

    /// Returns why AI review handed this request to the host, if it did.
    #[must_use]
    pub const fn host_fallback_reason(&self) -> Option<&HostFallbackReason> {
        self.host_fallback_reason.as_ref()
    }

    /// Attaches the actor identity that originated this permission request.
    #[must_use]
    pub fn with_actor(mut self, actor: PermissionActor) -> Self {
        self.actor = actor;
        self
    }

    /// Returns the actor identity that originated this permission request.
    #[must_use]
    pub const fn actor(&self) -> &PermissionActor {
        &self.actor
    }
}

/// Errors raised by permission request parsing or admission.
#[derive(Debug, Error)]
pub enum PermissionAdmissionError {
    /// Tool arguments were invalid and should be returned to the model.
    #[error("invalid permission request arguments: {message}")]
    InvalidArguments { message: String },
    /// No reviewer/model was configured for a required permission gate.
    #[error("permission review is required but no review model is configured")]
    ReviewModelUnavailable,
    /// Model-backed review failed before producing a decision.
    #[error("permission review failed: {message}")]
    ReviewFailed { message: String },
    /// Model-backed review returned output that violates the review contract.
    #[error("permission review output is invalid: {message}")]
    InvalidReviewOutput { message: String },
    /// The reviewer ran out of output tokens before it could answer.
    ///
    /// This is an output-budget failure rather than a contract violation: the
    /// reviewer never reached the review contract, so runtime policy may retry
    /// it with a larger budget or hand the decision to the host instead of
    /// recording the reviewer as non-compliant.
    #[error(
        "permission review ran out of output tokens before answering: reviewer finished with {finish_reason:?} instead of stop"
    )]
    ReviewOutputTruncated {
        /// Finish reason reported by the provider.
        finish_reason: FinishReason,
    },
    /// The optional human fallback could not accept or await a response.
    #[error("human permission review is unavailable: {message}")]
    HumanReviewUnavailable { message: String },
    /// A response did not match the currently pending request identity.
    #[error("stale permission review response: expected {expected}, got {actual}")]
    StaleReviewResponse { expected: String, actual: String },
    /// Permission admission observed cooperative cancellation.
    #[error("permission admission cancelled")]
    Cancelled,
    /// Core protocol value rejected the tool definition.
    #[error(transparent)]
    Core {
        /// Source core validation error.
        #[from]
        source: CoreError,
    },
}

fn is_git_metadata_path_str(path: &str) -> bool {
    std::path::Path::new(path)
        .components()
        .any(|component| matches!(component, std::path::Component::Normal(name) if name == ".git"))
}

#[cfg(test)]
mod tests;
