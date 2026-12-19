//! Structured presentation and plain-text formatting for permission reviews.

use crate::coding::SandboxMode;
use merry::permissions::{
    ActionReviewTrigger, HostFallbackReason, PathAccess, PermissionActor, PermissionReviewRequest,
    PermissionReviewRisk, PermissionUserAuthorization, PermissionedAction, RequestedCapability,
};
use merry::process::shell_command_for_argv;

/// Active sandbox mode summary displayed in the permission review UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionSandboxSummary {
    /// Workspace sandbox with read-write workspace access.
    WorkspaceReadWrite,
    /// Workspace sandbox with read-only workspace access.
    WorkspaceReadOnly,
    /// Sandbox disabled (unrestricted host execution).
    OffUnrestricted,
}

impl PermissionSandboxSummary {
    /// Returns the canonical UI badge label for this sandbox state.
    #[must_use]
    pub const fn badge_label(self) -> &'static str {
        match self {
            Self::WorkspaceReadWrite => "Sandbox: workspace (rw)",
            Self::WorkspaceReadOnly => "Sandbox: workspace (ro)",
            Self::OffUnrestricted => "Sandbox: off (unrestricted)",
        }
    }

    /// Maps the active sandbox mode and workspace writability into a badge summary.
    #[must_use]
    pub const fn from_mode(mode: SandboxMode, workspace_writable: bool) -> Self {
        match (mode, workspace_writable) {
            (SandboxMode::Workspace, true) => Self::WorkspaceReadWrite,
            (SandboxMode::Workspace, false) => Self::WorkspaceReadOnly,
            (SandboxMode::Off, _) => Self::OffUnrestricted,
        }
    }
}

/// Host-supplied presentation metadata for one permission review dialog or CLI prompt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PermissionReviewPresentation {
    /// Active sandbox mode badge, when known by the host surface.
    pub sandbox: Option<PermissionSandboxSummary>,
    /// Whether the AI approval reviewer is active for this session (`auto` mode).
    pub ai_reviewer_active: bool,
    /// Whether the host surface can persist eligible grants to `workspace-permissions.json`.
    pub can_persist_workspace: bool,
}

impl PermissionReviewPresentation {
    /// Builds presentation metadata from live sandbox and AI-reviewer state.
    #[must_use]
    pub const fn new(sandbox: Option<PermissionSandboxSummary>, ai_reviewer_active: bool) -> Self {
        Self {
            sandbox,
            ai_reviewer_active,
            can_persist_workspace: false,
        }
    }

    /// Enables or disables the explicit `Allow for workspace` option when the
    /// underlying request is eligible for per-workspace persistence.
    #[must_use]
    pub const fn with_workspace_persistence(mut self, enabled: bool) -> Self {
        self.can_persist_workspace = enabled;
        self
    }
}

/// Concrete decision behind one selectable option in the permission review UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionOptionAction {
    /// Approve this single action only.
    AllowOnce,
    /// Approve and retain eligible capabilities for the remainder of the session.
    AllowSession,
    /// Approve and persist eligible capabilities to `$XDG_DATA_HOME/merry/settings/workspace-permissions.json`.
    AllowWorkspace,
    /// Deny this action and notify the working model.
    Deny,
}

/// One selectable option rendered in the permission review modal or headless CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionOption {
    pub action: PermissionOptionAction,
    pub label: String,
    pub scope_hint: String,
    pub default_selected: bool,
}

/// One requested capability badge shown in the permission review UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionCapabilityBadge {
    Network,
    NetworkDomain(String),
    Path { path: String, access: PathAccess },
    HostIntegration(String),
}

impl PermissionCapabilityBadge {
    /// Concise human-readable description shown in the permission review modal and CLI.
    #[must_use]
    pub fn human_label(&self) -> String {
        match self {
            Self::Network => "+ Network (IP / loopback & outbound)".to_owned(),
            Self::NetworkDomain(host) => format!("+ Network domain: {host}"),
            Self::Path {
                path,
                access: PathAccess::ReadOnly,
            } => format!("+ Read external path: {path}"),
            Self::Path {
                path,
                access: PathAccess::ReadWrite,
            } => format!("+ Write external path: {path}"),
            Self::Path {
                path,
                access: PathAccess::Deny,
            } => format!("- Deny path: {path}"),
            Self::HostIntegration(name) => match name.as_str() {
                "dbus" => "+ Host integration: dbus (session bus)".to_owned(),
                other => format!("+ Host integration: {other}"),
            },
        }
    }
}

/// Human-readable description of one action-review trigger.
#[must_use]
pub fn human_trigger_label(trigger: &ActionReviewTrigger) -> String {
    match trigger {
        ActionReviewTrigger::GitReview { subcommand } => format!("Git review: git {subcommand}"),
        ActionReviewTrigger::GitDestructive { subcommand } => {
            format!("Destructive git operation: git {subcommand}")
        }
        ActionReviewTrigger::RecursiveDelete {
            target: Some(target),
        } => format!("Recursive delete: {target}"),
        ActionReviewTrigger::RecursiveDelete { target: None } => {
            "Recursive or wildcard delete".to_owned()
        }
        ActionReviewTrigger::PrivilegeOrEnvInjection { detail } => {
            format!("Privilege or env change: {detail}")
        }
        ActionReviewTrigger::NestedShell { executable } => {
            format!("Nested shell invocation: {executable}")
        }
        ActionReviewTrigger::UnparseableShell => {
            "Unparseable shell command (fail-closed review)".to_owned()
        }
    }
}

/// Why a permission request was handed to the human reviewer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionFallbackNotice {
    ModelDenied {
        risk: PermissionReviewRisk,
        user_authorization: PermissionUserAuthorization,
        rationale: String,
    },
    ReviewFailed {
        message: String,
    },
    ReviewModelUnavailable,
}

impl PermissionFallbackNotice {
    /// Human-readable headline summarizing why the AI reviewer held or skipped review.
    #[must_use]
    pub const fn headline(&self) -> &'static str {
        match self {
            Self::ModelDenied {
                risk: PermissionReviewRisk::Critical,
                ..
            } => "Blocked by AI reviewer (CRITICAL)",
            Self::ModelDenied {
                risk: PermissionReviewRisk::High,
                ..
            } => "Held by AI reviewer (High risk)",
            Self::ModelDenied {
                risk: PermissionReviewRisk::Medium,
                ..
            } => "Held by AI reviewer (Medium risk)",
            Self::ModelDenied {
                risk: PermissionReviewRisk::Low,
                ..
            } => "Held by AI reviewer (Low risk)",
            Self::ModelDenied {
                risk: PermissionReviewRisk::Unknown,
                ..
            } => "Held by AI reviewer (Unknown risk)",
            Self::ReviewFailed { .. } => "AI reviewer unavailable",
            Self::ReviewModelUnavailable => "AI reviewer unavailable",
        }
    }

    /// Concise detail sentence for this fallback notice.
    #[must_use]
    pub fn detail(&self) -> &str {
        match self {
            Self::ModelDenied { rationale, .. } => rationale,
            Self::ReviewFailed { message } => message,
            Self::ReviewModelUnavailable => "No approval-review model is configured.",
        }
    }
}

/// Compact read-only FIFO preview entry for one queued permission request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionQueueSummary {
    pub label: String,
    pub is_high_risk: bool,
}

impl PermissionQueueSummary {
    /// Builds a compact FIFO preview entry from a pending review request.
    #[must_use]
    pub fn from_request(request: &PermissionReviewRequest) -> Self {
        Self {
            label: compact_queue_label(request.request().action()),
            is_high_risk: request_is_high_risk(request),
        }
    }
}

/// Structured view model for one permission review dialog or CLI prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionReviewView {
    pub approval_id: String,
    pub title: String,
    pub sandbox_badge: Option<String>,
    pub actor_label: Option<String>,
    pub command: String,
    pub is_file_action: bool,
    pub is_session_handoff: bool,
    pub cwd: String,
    pub capabilities: Vec<PermissionCapabilityBadge>,
    pub triggers: Vec<ActionReviewTrigger>,
    pub protected_target: bool,
    pub allows_session_scope: bool,
    pub allows_workspace_persistence: bool,
    pub is_high_risk: bool,
    pub agent_reason: Option<String>,
    pub fallback: Option<PermissionFallbackNotice>,
    pub options: Vec<PermissionOption>,
    pub ai_reviewer_active: bool,
    pub queue_total: usize,
    pub queue_previews: Vec<PermissionQueueSummary>,
    pub plain_body: Option<String>,
}

impl PermissionReviewView {
    /// Builds a structured view model with default presentation metadata.
    #[must_use]
    pub fn from_request(request: &PermissionReviewRequest, queue_total: usize) -> Self {
        let presentation = PermissionReviewPresentation {
            sandbox: None,
            ai_reviewer_active: request.host_fallback_reason().is_some(),
            can_persist_workspace: false,
        };
        Self::from_request_with_presentation(request, queue_total, presentation)
    }

    /// Builds a structured view model enriched with live sandbox and AI-reviewer state.
    #[must_use]
    pub fn from_request_with_presentation(
        request: &PermissionReviewRequest,
        queue_total: usize,
        presentation: PermissionReviewPresentation,
    ) -> Self {
        let permission_request = request.request();
        let is_session_handoff = matches!(
            permission_request.action(),
            PermissionedAction::SessionHandoff { .. }
        );
        let (command, cwd, is_file_action) = match permission_request.action() {
            PermissionedAction::Process(intent) => (
                shell_command_for_argv(intent.argv()),
                intent.cwd().unwrap_or(".").to_owned(),
                false,
            ),
            PermissionedAction::FileRead { path } => {
                (format!("read_file {path}"), ".".to_owned(), true)
            }
            PermissionedAction::FileWrite { paths } => (
                format!("apply_patch {}", paths.join(", ")),
                ".".to_owned(),
                true,
            ),
            PermissionedAction::NetworkUrl { tool, url, .. } => {
                (format!("{tool} {url}"), ".".to_owned(), true)
            }
            PermissionedAction::SessionHandoff { .. } => {
                (permission_request.action().summary(), ".".to_owned(), true)
            }
        };
        let capabilities: Vec<PermissionCapabilityBadge> = permission_request
            .requested()
            .iter()
            .map(capability_badge)
            .collect();
        let triggers = permission_request.triggers().to_vec();
        let protected_target = permission_request.is_protected_target();
        let allows_session_scope = permission_request.allows_session_scope();
        let agent_reason = permission_request
            .reason()
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .map(str::to_owned);
        let fallback = request.host_fallback_reason().map(|reason| match reason {
            HostFallbackReason::ModelDenied(review) => PermissionFallbackNotice::ModelDenied {
                risk: review.risk(),
                user_authorization: review.user_authorization(),
                rationale: review.rationale().to_owned(),
            },
            HostFallbackReason::ReviewFailed { message } => {
                PermissionFallbackNotice::ReviewFailed {
                    message: message.clone(),
                }
            }
            HostFallbackReason::ReviewModelUnavailable => {
                PermissionFallbackNotice::ReviewModelUnavailable
            }
        });
        let is_high_risk = request_is_high_risk(request);
        // Any high-risk request OR any AI-held request defaults to Deny to prevent
        // accidental Enter confirmation on risky or intercepted operations.
        let default_deny =
            is_high_risk || matches!(fallback, Some(PermissionFallbackNotice::ModelDenied { .. }));
        let allows_workspace_persistence = presentation.can_persist_workspace
            && permission_request
                .allows_workspace_persistence_for_fallback(request.host_fallback_reason());
        let title = dynamic_title(
            permission_request.action(),
            &capabilities,
            &triggers,
            protected_target,
            fallback.as_ref(),
        );
        let options = build_permission_options_with_workspace(
            &capabilities,
            allows_session_scope,
            allows_workspace_persistence,
            default_deny,
        );
        let actor_label = format_permission_actor(request.actor());

        Self {
            approval_id: request.approval_id(),
            title,
            sandbox_badge: presentation
                .sandbox
                .map(|summary| summary.badge_label().to_owned()),
            actor_label,
            command,
            is_file_action,
            is_session_handoff,
            cwd,
            capabilities,
            triggers,
            protected_target,
            allows_session_scope,
            allows_workspace_persistence,
            is_high_risk,
            agent_reason,
            fallback,
            options,
            ai_reviewer_active: presentation.ai_reviewer_active,
            queue_total: queue_total.max(1),
            queue_previews: Vec::new(),
            plain_body: None,
        }
    }

    /// Replaces the FIFO queue preview pills and synchronizes `queue_total`.
    #[must_use]
    pub fn with_queue_previews(mut self, queue_previews: Vec<PermissionQueueSummary>) -> Self {
        if !queue_previews.is_empty() {
            self.queue_total = queue_previews.len();
        }
        self.queue_previews = queue_previews;
        self
    }

    /// Returns the index of the option selected by default.
    #[must_use]
    pub fn default_option_index(&self) -> usize {
        self.options
            .iter()
            .position(|option| option.default_selected)
            .or_else(|| {
                self.options
                    .iter()
                    .position(|option| option.action == PermissionOptionAction::Deny)
            })
            .unwrap_or(0)
    }

    /// Returns whether the AI reviewer flagged this request as `Critical`.
    #[must_use]
    pub const fn is_critical(&self) -> bool {
        matches!(
            self.fallback,
            Some(PermissionFallbackNotice::ModelDenied {
                risk: PermissionReviewRisk::Critical,
                ..
            })
        )
    }

    /// Returns the contextual placeholder hint for the optional note input.
    ///
    /// In `Ask` mode (`ai_reviewer_active == false`), Allow options avoid
    /// mentioning AI reviewer guidance because no AI reviewer is active.
    #[must_use]
    pub const fn note_placeholder(&self, selected: PermissionOptionAction) -> &'static str {
        match selected {
            PermissionOptionAction::Deny => "(optional) tell the agent why or what to do instead",
            PermissionOptionAction::AllowWorkspace => {
                if self.ai_reviewer_active {
                    "(optional) also save as a workspace AI reviewer note"
                } else {
                    "(optional) also save as a workspace note"
                }
            }
            PermissionOptionAction::AllowOnce | PermissionOptionAction::AllowSession => {
                if self.is_session_handoff {
                    "(optional) add a note for the new session"
                } else if self.ai_reviewer_active {
                    "(optional) add guidance for the AI reviewer in this session"
                } else {
                    "(optional) add a note"
                }
            }
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn from_plain_text(approval_id: String, body: String) -> Self {
        Self {
            approval_id,
            title: "Permission review".to_owned(),
            sandbox_badge: None,
            actor_label: None,
            command: String::new(),
            is_file_action: false,
            is_session_handoff: false,
            cwd: ".".to_owned(),
            capabilities: Vec::new(),
            triggers: Vec::new(),
            protected_target: false,
            allows_session_scope: false,
            allows_workspace_persistence: false,
            is_high_risk: false,
            agent_reason: None,
            fallback: None,
            options: build_permission_options(&[], false, false),
            ai_reviewer_active: false,
            queue_total: 1,
            queue_previews: Vec::new(),
            plain_body: Some(body),
        }
    }
}

/// Builds the ordered list of selectable options for a permission review view
/// without workspace persistence.
#[must_use]
pub fn build_permission_options(
    capabilities: &[PermissionCapabilityBadge],
    allows_session_scope: bool,
    default_deny: bool,
) -> Vec<PermissionOption> {
    build_permission_options_with_workspace(capabilities, allows_session_scope, false, default_deny)
}

/// Builds the ordered list of selectable options for a permission review view,
/// optionally including `Allow for workspace` when eligible.
#[must_use]
pub fn build_permission_options_with_workspace(
    capabilities: &[PermissionCapabilityBadge],
    allows_session_scope: bool,
    allows_workspace_persistence: bool,
    default_deny: bool,
) -> Vec<PermissionOption> {
    let single_domain = single_network_domain(capabilities);
    let mut options = Vec::with_capacity(
        2 + usize::from(allows_session_scope) + usize::from(allows_workspace_persistence),
    );
    options.push(PermissionOption {
        action: PermissionOptionAction::AllowOnce,
        label: "Allow once".to_owned(),
        scope_hint: if single_domain.is_some() {
            if allows_session_scope {
                "This request only".to_owned()
            } else {
                "This request only (once-only)".to_owned()
            }
        } else if allows_session_scope {
            "This action only".to_owned()
        } else {
            "This action only (once-only)".to_owned()
        },
        default_selected: !default_deny,
    });
    if allows_session_scope {
        let label = match single_domain {
            Some(host) => format!("Allow domain {host} for this session"),
            None => "Allow for session".to_owned(),
        };
        options.push(PermissionOption {
            action: PermissionOptionAction::AllowSession,
            label,
            scope_hint: session_scope_hint(capabilities).to_owned(),
            default_selected: false,
        });
    }
    if allows_workspace_persistence {
        let label = match single_domain {
            Some(host) => format!("Allow domain {host} for workspace"),
            None => "Allow for workspace".to_owned(),
        };
        options.push(PermissionOption {
            action: PermissionOptionAction::AllowWorkspace,
            label,
            scope_hint: workspace_scope_hint(capabilities).to_owned(),
            default_selected: false,
        });
    }
    options.push(PermissionOption {
        action: PermissionOptionAction::Deny,
        label: "Deny".to_owned(),
        scope_hint: "Block and tell agent".to_owned(),
        default_selected: default_deny,
    });
    options
}

fn single_network_domain(capabilities: &[PermissionCapabilityBadge]) -> Option<&str> {
    match capabilities {
        [PermissionCapabilityBadge::NetworkDomain(host)] => Some(host.as_str()),
        _ => None,
    }
}

fn workspace_scope_hint(capabilities: &[PermissionCapabilityBadge]) -> &'static str {
    let has_network = capabilities
        .iter()
        .any(|c| matches!(c, PermissionCapabilityBadge::Network));
    let has_domain = capabilities
        .iter()
        .any(|c| matches!(c, PermissionCapabilityBadge::NetworkDomain(_)));
    let has_path = capabilities
        .iter()
        .any(|c| matches!(c, PermissionCapabilityBadge::Path { .. }));
    match (has_network, has_domain, has_path) {
        (true, false, false) => "Save IP network access for this workspace",
        (false, true, false) => "Save domain for this workspace",
        (false, false, true) => "Save this path access for this workspace",
        _ => "Save these capabilities for this workspace",
    }
}

fn session_scope_hint(capabilities: &[PermissionCapabilityBadge]) -> &'static str {
    let has_network = capabilities
        .iter()
        .any(|c| matches!(c, PermissionCapabilityBadge::Network));
    let has_domain = capabilities
        .iter()
        .any(|c| matches!(c, PermissionCapabilityBadge::NetworkDomain(_)));
    let has_path = capabilities
        .iter()
        .any(|c| matches!(c, PermissionCapabilityBadge::Path { .. }));
    let has_host = capabilities
        .iter()
        .any(|c| matches!(c, PermissionCapabilityBadge::HostIntegration(_)));
    match (has_network, has_domain, has_path, has_host) {
        (true, false, false, false) => "Reuse IP network access in this session",
        (false, true, false, false) => "Reuse for this host in this session",
        (false, false, true, false) => "Reuse this path access in this session",
        (false, false, false, true) => "Reuse this host integration in this session",
        _ => "Reuse these capabilities in this session",
    }
}

fn dynamic_title(
    action: &PermissionedAction,
    capabilities: &[PermissionCapabilityBadge],
    triggers: &[ActionReviewTrigger],
    protected_target: bool,
    fallback: Option<&PermissionFallbackNotice>,
) -> String {
    if matches!(
        fallback,
        Some(PermissionFallbackNotice::ModelDenied {
            risk: PermissionReviewRisk::Critical,
            ..
        })
    ) {
        return "CRITICAL: AI reviewer flagged".to_owned();
    }
    if protected_target {
        return "Protected Merry path".to_owned();
    }
    if triggers.iter().any(ActionReviewTrigger::is_high_risk) {
        return "Destructive action".to_owned();
    }
    let host_integrations: Vec<&str> = capabilities
        .iter()
        .filter_map(|badge| match badge {
            PermissionCapabilityBadge::HostIntegration(name) => Some(name.as_str()),
            _ => None,
        })
        .collect();
    if !host_integrations.is_empty() {
        return format!("Host integration: {}", host_integrations.join(", "));
    }
    if let Some(ActionReviewTrigger::GitReview { subcommand }) = triggers
        .iter()
        .find(|t| matches!(t, ActionReviewTrigger::GitReview { .. }))
    {
        return format!("Git review: {subcommand}");
    }
    match action {
        PermissionedAction::FileRead { .. } => return "External file read".to_owned(),
        PermissionedAction::FileWrite { .. } => return "External file write".to_owned(),
        PermissionedAction::NetworkUrl { host, .. } => {
            return format!("Network domain: {host}");
        }
        PermissionedAction::SessionHandoff { .. } => {
            return "Session handoff approval".to_owned();
        }
        PermissionedAction::Process(_) => {}
    }
    if capabilities.iter().any(|badge| {
        matches!(
            badge,
            PermissionCapabilityBadge::Path {
                access: PathAccess::ReadWrite,
                ..
            }
        )
    }) {
        return "External file write".to_owned();
    }
    if capabilities
        .iter()
        .any(|badge| matches!(badge, PermissionCapabilityBadge::Path { .. }))
    {
        return "External file read".to_owned();
    }
    if let Some(host) = single_network_domain(capabilities) {
        return format!("Network domain: {host}");
    }
    if capabilities.iter().any(|badge| {
        matches!(
            badge,
            PermissionCapabilityBadge::Network | PermissionCapabilityBadge::NetworkDomain(_)
        )
    }) {
        return "Network access".to_owned();
    }
    "Permission review".to_owned()
}

/// Lines shown in the plain-text headless review prompt, without the answer prompt line.
#[must_use]
pub fn permission_review_lines(request: &PermissionReviewRequest) -> Vec<String> {
    let view = PermissionReviewView::from_request(request, 1);
    permission_review_lines_for_view(&view)
}

/// Lines shown in the plain-text headless review prompt for a pre-built view.
#[must_use]
pub fn permission_review_lines_for_view(view: &PermissionReviewView) -> Vec<String> {
    let mut lines = Vec::new();
    match &view.sandbox_badge {
        Some(badge) => lines.push(format!("Request:  {} [{badge}]", view.title)),
        None => lines.push(format!("Request:  {}", view.title)),
    }
    if let Some(actor) = &view.actor_label {
        lines.push(format!("Actor:    {actor}"));
    }
    let mut access_items = Vec::new();
    if view.protected_target {
        access_items.push("Protected Merry path (once-only)".to_owned());
    }
    for cap in &view.capabilities {
        access_items.push(cap.human_label());
    }
    for trigger in &view.triggers {
        access_items.push(human_trigger_label(trigger));
    }
    if !access_items.is_empty() {
        lines.push(format!("Access:   {}", access_items.join("; ")));
    }
    if let Some(fallback) = &view.fallback {
        lines.push(format!(
            "AI hold:  {} — {}",
            fallback.headline(),
            fallback.detail()
        ));
    }
    if view.is_file_action {
        lines.push(format!("Target:   {}", view.command));
    } else {
        lines.push(format!("Command:  {}", view.command));
        lines.push(format!("Cwd:      {}", view.cwd));
    }
    if let Some(reason) = &view.agent_reason {
        lines.push(format!("Reason:   {reason}"));
    }
    lines.push(String::new());
    for (index, option) in view.options.iter().enumerate() {
        let marker = if option.default_selected {
            " (default)"
        } else {
            ""
        };
        lines.push(format!(
            "  {}. {}{} — {}",
            index + 1,
            option.label,
            marker,
            option.scope_hint
        ));
    }
    lines
}

/// Headless prompt for a pre-built view, including the answer hint.
#[must_use]
pub fn format_permission_prompt_for_view(view: &PermissionReviewView) -> String {
    let mut lines = permission_review_lines_for_view(view);
    lines.push(String::new());
    lines.push(headless_choice_prompt(view));
    lines.join("\n")
}

/// Validates a host-entered optional review note against the runtime boundary.
pub fn validate_host_user_note(note: &str) -> Result<Option<String>, &'static str> {
    let trimmed = note.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    match merry::permissions::validate_permission_user_note(trimmed) {
        Ok(validated) => Ok(Some(validated)),
        Err(_) if trimmed.len() > merry::permissions::MAX_PERMISSION_USER_NOTE_BYTES => {
            Err("Note exceeds the 2048-byte limit. ")
        }
        Err(_) => Err("Note must not contain control characters. "),
    }
}

/// Normalizes a TUI-entered optional note so it always satisfies the runtime
/// byte-length and control-character contract without failing review settlement.
#[must_use]
pub fn sanitize_tui_user_note(note: &str) -> Option<String> {
    let cleaned: String = note
        .trim()
        .chars()
        .filter(|&ch| !ch.is_control() || ch == '\t')
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    let max_bytes = merry::permissions::MAX_PERMISSION_USER_NOTE_BYTES;
    if trimmed.len() <= max_bytes {
        return Some(trimmed.to_owned());
    }
    let mut end = max_bytes;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    let bounded = trimmed[..end].trim_end();
    (!bounded.is_empty()).then(|| bounded.to_owned())
}

/// Single-line interactive prompt summarizing valid headless choices.
#[must_use]
pub fn headless_choice_prompt(view: &PermissionReviewView) -> String {
    let choices: Vec<String> = view
        .options
        .iter()
        .enumerate()
        .map(|(index, option)| {
            let short = match option.action {
                PermissionOptionAction::AllowOnce => "once",
                PermissionOptionAction::AllowSession => "session",
                PermissionOptionAction::AllowWorkspace => "workspace",
                PermissionOptionAction::Deny => "deny",
            };
            if option.default_selected {
                format!("{}={short}*", index + 1)
            } else {
                format!("{}={short}", index + 1)
            }
        })
        .collect();
    let note_hint = if view.ai_reviewer_active {
        "optional note after choice, e.g. '1 allow docs' or 'n use local cache'"
    } else {
        "optional note after choice, e.g. 'n use local cache'"
    };
    format!("Choice [{}] ({note_hint}): ", choices.join("/"))
}

fn format_permission_actor(actor: &PermissionActor) -> Option<String> {
    match actor {
        PermissionActor::MainAgent => None,
        PermissionActor::Subagent {
            agent_id,
            display_name,
            role,
        } => {
            let mut label = String::from("subagent ");
            match display_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(name) => label.push_str(name),
                None => label.push_str(agent_id.as_str()),
            }
            if let Some(role) = role.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                label.push_str(" [");
                label.push_str(role);
                label.push(']');
            }
            if display_name
                .as_deref()
                .is_some_and(|n| !n.trim().is_empty())
            {
                label.push_str(" (");
                label.push_str(agent_id.as_str());
                label.push(')');
            }
            Some(label)
        }
    }
}

fn request_is_high_risk(request: &PermissionReviewRequest) -> bool {
    request.request().is_high_risk()
        || matches!(
            request.host_fallback_reason(),
            Some(HostFallbackReason::ModelDenied(r))
                if matches!(r.risk(), PermissionReviewRisk::High | PermissionReviewRisk::Critical)
        )
}

fn compact_queue_label(action: &PermissionedAction) -> String {
    let raw = match action {
        PermissionedAction::Process(intent) => compact_process_label(intent.argv()),
        PermissionedAction::FileRead { .. } => "read",
        PermissionedAction::FileWrite { .. } => "patch",
        PermissionedAction::NetworkUrl { tool, .. } if tool.contains("fetch") => "fetch",
        PermissionedAction::NetworkUrl { tool, .. } => tool.as_str(),
        PermissionedAction::SessionHandoff { .. } => "handoff",
    };
    let label: String = raw.chars().take(12).collect();
    if label.is_empty() {
        "cmd".into()
    } else {
        label
    }
}

fn compact_process_label(argv: &[String]) -> &str {
    let Some(base) = argv.first().and_then(|s| s.rsplit(['/', '\\']).next()) else {
        return "cmd";
    };
    let lower = base.to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(lower.as_str());
    let script = match stem {
        "sh" | "bash" | "zsh" | "dash" | "fish" | "ksh" => argv
            .iter()
            .position(|a| matches!(a.as_str(), "-c" | "-lc" | "-cl"))
            .and_then(|i| argv.get(i + 1)),
        "pwsh" | "powershell" => argv
            .iter()
            .position(|a| a.eq_ignore_ascii_case("-Command") || a.eq_ignore_ascii_case("-c"))
            .and_then(|i| argv.get(i + 1)),
        "cmd" => argv
            .iter()
            .position(|a| a.eq_ignore_ascii_case("/c") || a.eq_ignore_ascii_case("/k"))
            .and_then(|i| argv.get(i + 1)),
        _ => None,
    };
    let tok = script.and_then(|s| {
        s.split_whitespace()
            .map(|t| t.trim_matches(|c| matches!(c, '"' | '\'' | '(' | ';')))
            .find(|t| {
                !t.is_empty()
                    && !t.split_once('=').is_some_and(|(k, _)| {
                        !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    })
            })
    });
    tok.and_then(|t| t.rsplit(['/', '\\']).next())
        .unwrap_or(base)
}

fn capability_badge(capability: &RequestedCapability) -> PermissionCapabilityBadge {
    match capability {
        RequestedCapability::Network => PermissionCapabilityBadge::Network,
        RequestedCapability::NetworkDomain(host) => {
            PermissionCapabilityBadge::NetworkDomain(host.clone())
        }
        RequestedCapability::Path(path) => PermissionCapabilityBadge::Path {
            path: path.path().to_owned(),
            access: path.access(),
        },
        RequestedCapability::HostIntegration(integration) => {
            PermissionCapabilityBadge::HostIntegration(integration.as_str().to_owned())
        }
    }
}

#[cfg(test)]
mod tests;
