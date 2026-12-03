//! Runtime permission admission, human review channels, and path-access rules.

pub use merry_core::{ApprovalScope, CapabilityPolicy};
pub use merry_runtime::{
    ActionReviewTrigger, ActivePermissionGrants, ChannelPermissionAdmissionSource,
    ChildWorkspacePolicyOverride, HostFallbackReason, HostIntegration, LiveNetworkAccessPolicy,
    LivePolicyBaseline, LivePolicyHandle, LiveWorkspaceAccessPolicy,
    MAX_PERMISSION_USER_NOTE_BYTES, MAX_SESSION_REVIEW_GUIDANCE, NetworkAccessDecision,
    NetworkAccessPolicy, PathAccess, PathAccessDecision, PathAccessRule, PathAccessRuleSource,
    PathDenialReason, PathEvaluation, PermissionActor, PermissionAdmissionContext,
    PermissionAdmissionDecision, PermissionAdmissionFuture, PermissionAdmissionSource,
    PermissionRequest, PermissionReviewMode, PermissionReviewRequest, PermissionReviewResponse,
    PermissionReviewResponseError, PermissionReviewRisk, PermissionReviewRules,
    PermissionUserAuthorization, PermissionedAction, RequestedCapability, ReviewGuidanceDecision,
    ReviewGuidanceEntry, ReviewGuidanceId, SessionGrantId, SessionPermissionGrant,
    SessionPermissionGrantKind, SessionReviewGuidance, WorkspaceAccessPolicy, WorkspaceReviewNotes,
    is_explicit_local_network_host, is_git_metadata_path, is_protected_host_path_for_persistence,
    is_protected_in_unrestricted_mode, normalize_network_domain, normalize_path_lexically,
    parse_permission_request, request_permissions_tool, resolve_path_with_existing_ancestor,
    validate_permission_user_note,
};
use std::sync::Arc;
use tokio::sync::mpsc;

/// Bounded review channel pairing a runtime-facing permission admission source
/// with a host-facing receiver of [`PermissionReviewRequest`] items.
pub struct PermissionReviewChannel {
    source: Arc<ChannelPermissionAdmissionSource>,
    requests: mpsc::Receiver<PermissionReviewRequest>,
}

impl PermissionReviewChannel {
    /// Creates a bounded permission review channel with `capacity` buffered
    /// requests.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let (source, requests) = ChannelPermissionAdmissionSource::channel(capacity);
        Self {
            source: Arc::new(source),
            requests,
        }
    }

    /// Returns the admission source to install into a coding permission policy.
    #[must_use]
    pub fn source(&self) -> Arc<dyn PermissionAdmissionSource> {
        Arc::clone(&self.source) as Arc<dyn PermissionAdmissionSource>
    }

    /// Splits the channel into its admission source and request receiver.
    #[must_use]
    pub fn into_parts(
        self,
    ) -> (
        Arc<ChannelPermissionAdmissionSource>,
        mpsc::Receiver<PermissionReviewRequest>,
    ) {
        (self.source, self.requests)
    }
}
