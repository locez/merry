//! Structured presentation and plain-text formatting for permission reviews.

use merry::permissions::{
    ActionReviewTrigger, HostFallbackReason, PathAccess, PermissionActor, PermissionReviewRequest,
    PermissionReviewRisk, PermissionUserAuthorization, PermissionedAction, RequestedCapability,
};
use merry::process::shell_command_for_argv;

/// One requested capability badge shown in the permission review UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionCapabilityBadge {
    Network,
    Path { path: String, access: PathAccess },
    HostIntegration(String),
}

impl PermissionCapabilityBadge {
    pub fn chip_label(&self) -> String {
        match self {
            Self::Network => "network".to_owned(),
            Self::Path { path, access } => format!("{} {path}", access.as_str()),
            Self::HostIntegration(name) => name.clone(),
        }
    }

    pub fn plain_label(&self) -> String {
        match self {
            Self::Network => "network".to_owned(),
            Self::Path { path, access } => format!("path {path} ({})", access.as_str()),
            Self::HostIntegration(name) => format!("host integration {name}"),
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

/// Structured view model for one permission review dialog or CLI prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionReviewView {
    pub approval_id: String,
    pub actor_label: Option<String>,
    pub command: String,
    pub cwd: String,
    pub capabilities: Vec<PermissionCapabilityBadge>,
    pub triggers: Vec<ActionReviewTrigger>,
    pub allows_session_scope: bool,
    pub is_high_risk: bool,
    pub review_only: bool,
    pub agent_reason: Option<String>,
    pub fallback: Option<PermissionFallbackNotice>,
    pub queue_total: usize,
    pub plain_body: Option<String>,
}

impl PermissionReviewView {
    pub fn from_request(request: &PermissionReviewRequest, queue_total: usize) -> Self {
        let permission_request = request.request();
        let (command, cwd) = match permission_request.action() {
            PermissionedAction::Process(intent) => (
                shell_command_for_argv(intent.argv()),
                intent.cwd().unwrap_or(".").to_owned(),
            ),
            PermissionedAction::FileRead { path } => (format!("read_file {path}"), ".".to_owned()),
            PermissionedAction::FileWrite { paths } => {
                (format!("apply_patch {}", paths.join(", ")), ".".to_owned())
            }
        };
        let capabilities = permission_request
            .requested()
            .iter()
            .map(capability_badge)
            .collect();
        let triggers = permission_request.triggers().to_vec();
        let allows_session_scope = permission_request.allows_session_scope();
        let review_only = permission_request.is_action_review();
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
        let is_high_risk = permission_request.is_high_risk()
            || matches!(
                fallback,
                Some(PermissionFallbackNotice::ModelDenied {
                    risk: PermissionReviewRisk::High | PermissionReviewRisk::Critical,
                    ..
                })
            );

        let actor_label = format_permission_actor(request.actor());

        Self {
            approval_id: request.approval_id(),
            actor_label,
            command,
            cwd,
            capabilities,
            triggers,
            allows_session_scope,
            is_high_risk,
            review_only,
            agent_reason,
            fallback,
            queue_total: queue_total.max(1),
            plain_body: None,
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn from_plain_text(approval_id: String, body: String) -> Self {
        Self {
            approval_id,
            actor_label: None,
            command: String::new(),
            cwd: ".".to_owned(),
            capabilities: Vec::new(),
            triggers: Vec::new(),
            allows_session_scope: false,
            is_high_risk: false,
            review_only: false,
            agent_reason: None,
            fallback: None,
            queue_total: 1,
            plain_body: Some(body),
        }
    }
}

/// Lines shown in the plain-text headless review prompt, without the yes/no line.
pub fn permission_review_lines(request: &PermissionReviewRequest) -> Vec<String> {
    let view = PermissionReviewView::from_request(request, 1);
    let mut lines = Vec::new();
    if let Some(actor) = &view.actor_label {
        lines.push(format!("Actor:    {actor}"));
    }
    lines.push(format!("Command:  {}", view.command));
    lines.push(format!("Cwd:      {}", view.cwd));
    if !view.capabilities.is_empty() {
        let joined = view
            .capabilities
            .iter()
            .map(PermissionCapabilityBadge::plain_label)
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("Access:   {joined}"));
    } else if view.review_only {
        lines.push("Access:   action review (no extra capabilities)".to_owned());
    }
    if !view.triggers.is_empty() {
        let joined = view
            .triggers
            .iter()
            .map(ActionReviewTrigger::summary)
            .collect::<Vec<_>>()
            .join("; ");
        lines.push(format!("Triggers: {joined}"));
    }
    if let Some(fallback) = &view.fallback {
        lines.push(String::new());
        match fallback {
            PermissionFallbackNotice::ModelDenied {
                risk,
                user_authorization,
                rationale,
            } => {
                lines.push(format!(
                    "AI review: held (risk: {}, auth: {}) — {rationale}",
                    risk.as_str(),
                    user_authorization.as_str()
                ));
            }
            PermissionFallbackNotice::ReviewFailed { message } => {
                lines.push(format!("AI review unavailable: {message}"));
            }
            PermissionFallbackNotice::ReviewModelUnavailable => {
                lines.push(
                    "AI review unavailable: no approval-review model is configured".to_owned(),
                );
            }
        }
    }
    if let Some(reason) = &view.agent_reason {
        lines.push(String::new());
        lines.push(format!("Reason:   {reason}"));
    }
    lines
}

/// Headless prompt, including the answer hint.
pub fn format_permission_prompt(request: &PermissionReviewRequest) -> String {
    let mut lines = permission_review_lines(request);
    lines.push(String::new());
    lines.push("Allow? [y/N] ".to_owned());
    lines.join("\n")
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

fn capability_badge(capability: &RequestedCapability) -> PermissionCapabilityBadge {
    match capability {
        RequestedCapability::Network => PermissionCapabilityBadge::Network,
        RequestedCapability::Path(path) => PermissionCapabilityBadge::Path {
            path: path.path().to_owned(),
            access: path.access(),
        },
        RequestedCapability::HostIntegration(integration) => {
            PermissionCapabilityBadge::HostIntegration(integration.as_str().to_owned())
        }
    }
}
