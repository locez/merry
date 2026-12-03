//! Atomic single-lock live policy baseline and per-session projection handles.
//!
//! `LivePolicyHandle` replaces the previously separate `RwLock`s for workspace
//! filesystem access, network/domain admission, sandbox mode, and protected
//! product paths with a single atomic `Arc<LivePolicyBaseline>` swap.
//!
//! Child subagent sessions derive from their parent handle via
//! [`LivePolicyHandle::for_child`]: they share the parent's live baseline lock
//! (tracking sandbox/config/workspace-permission reloads automatically) while
//! evaluating session-scoped grants strictly against their own
//! [`ProcessSessionPermissionView`] and optional worktree/read-only overrides.

use crate::{
    LiveNetworkAccessPolicy, LiveWorkspaceAccessPolicy, NetworkAccessDecision, NetworkAccessPolicy,
    PathAccess, PathAccessRule, PathEvaluation, ProcessSessionPermissionSnapshot,
    ProcessSessionPermissionView, WorkspaceAccessPolicy, is_protected_in_unrestricted_mode,
};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

/// Immutable point-in-time policy baseline shared atomically across file tools,
/// web/browser tools, host-process backends, and child sessions.
#[derive(Debug, Clone)]
pub struct LivePolicyBaseline {
    restricted: bool,
    workspace_access: Option<WorkspaceAccessPolicy>,
    product_private_paths: Vec<PathBuf>,
    network_access: NetworkAccessPolicy,
}

impl LivePolicyBaseline {
    /// Constructs a new immutable policy baseline.
    #[must_use]
    pub fn new(
        restricted: bool,
        workspace_access: Option<WorkspaceAccessPolicy>,
        product_private_paths: Vec<PathBuf>,
        network_access: NetworkAccessPolicy,
    ) -> Self {
        Self {
            restricted,
            workspace_access,
            product_private_paths,
            network_access,
        }
    }

    /// Returns whether workspace sandbox restrictions are active (`--sandbox workspace`).
    #[must_use]
    pub const fn is_restricted(&self) -> bool {
        self.restricted
    }

    /// Returns the workspace access policy active under `--sandbox workspace`,
    /// or `None` under `--sandbox off`.
    #[must_use]
    pub fn workspace_access(&self) -> Option<&WorkspaceAccessPolicy> {
        self.workspace_access.as_ref()
    }

    /// Returns built-in Merry protected credential paths (`providers/`,
    /// `MERRY_API_KEY_FILE`) guarded by approval even in `--sandbox off`.
    #[must_use]
    pub fn product_private_paths(&self) -> &[PathBuf] {
        &self.product_private_paths
    }

    /// Returns the outbound network and domain policy baseline.
    #[must_use]
    pub fn network_access(&self) -> &NetworkAccessPolicy {
        &self.network_access
    }
}

/// Child-session workspace overrides layered purely on top of the parent's
/// live baseline without disconnecting live reload propagation.
#[derive(Debug, Clone)]
pub struct ChildWorkspacePolicyOverride {
    workspace_root: Option<PathBuf>,
    workspace_writable: bool,
    extra_path_rules: Vec<PathAccessRule>,
}

impl ChildWorkspacePolicyOverride {
    /// Creates a child override intersecting `workspace_writable`.
    #[must_use]
    pub fn new(workspace_writable: bool) -> Self {
        Self {
            workspace_root: None,
            workspace_writable,
            extra_path_rules: Vec::new(),
        }
    }

    /// Overrides the effective workspace root (used by worktree-isolated subagents).
    #[must_use]
    pub fn with_workspace_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.workspace_root = Some(root.into());
        self
    }

    /// Appends child-specific static path rules (such as worktree `.git` baseline rules).
    #[must_use]
    pub fn with_extra_path_rules(
        mut self,
        rules: impl IntoIterator<Item = PathAccessRule>,
    ) -> Self {
        self.extra_path_rules = rules.into_iter().collect();
        self
    }

    /// Returns the optional child workspace root override.
    #[must_use]
    pub fn workspace_root(&self) -> Option<&Path> {
        self.workspace_root.as_deref()
    }

    /// Returns whether the child session is permitted to write to its workspace.
    #[must_use]
    pub const fn workspace_writable(&self) -> bool {
        self.workspace_writable
    }

    /// Returns extra static path rules scoped to this child session.
    #[must_use]
    pub fn extra_path_rules(&self) -> &[PathAccessRule] {
        &self.extra_path_rules
    }
}

/// Single-lock live policy handle coordinating filesystem, network, sandbox
/// mode, and protected-path evaluation across parent and child sessions.
#[derive(Debug, Clone)]
pub struct LivePolicyHandle {
    baseline: Arc<RwLock<Arc<LivePolicyBaseline>>>,
    session_permissions: Option<ProcessSessionPermissionView>,
    child_override: Option<Arc<ChildWorkspacePolicyOverride>>,
}

impl LivePolicyHandle {
    /// Creates a live handle initialized with `baseline`.
    #[must_use]
    pub fn new(baseline: LivePolicyBaseline) -> Self {
        Self {
            baseline: Arc::new(RwLock::new(Arc::new(baseline))),
            session_permissions: None,
            child_override: None,
        }
    }

    /// Attaches a live read-only view of session-scoped permission grants.
    #[must_use]
    pub fn with_session_permissions(mut self, view: ProcessSessionPermissionView) -> Self {
        self.session_permissions = Some(view);
        self
    }

    /// Derives a child handle sharing the same atomic baseline lock while
    /// binding session grant evaluation strictly to the child's own
    /// `session_permissions` and optional workspace/worktree overrides.
    #[must_use]
    pub fn for_child(
        &self,
        session_permissions: Option<ProcessSessionPermissionView>,
        child_override: Option<ChildWorkspacePolicyOverride>,
    ) -> Self {
        Self {
            baseline: Arc::clone(&self.baseline),
            session_permissions,
            child_override: child_override.map(Arc::new),
        }
    }

    /// Returns a point-in-time `Arc` snapshot of the shared policy baseline.
    #[must_use]
    pub fn baseline_snapshot(&self) -> Arc<LivePolicyBaseline> {
        Arc::clone(
            &self
                .baseline
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Atomically replaces the shared policy baseline under a single lock.
    pub fn replace_baseline(&self, next: LivePolicyBaseline) {
        *self
            .baseline
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(next);
    }

    /// Returns whether workspace sandbox restrictions are currently active.
    #[must_use]
    pub fn is_restricted(&self) -> bool {
        self.baseline_snapshot().restricted
    }

    /// Returns whether writes inside the workspace are currently allowed.
    #[must_use]
    pub fn workspace_writable(&self) -> bool {
        let baseline = self.baseline_snapshot();
        if !baseline.restricted {
            return self
                .child_override
                .as_ref()
                .is_none_or(|override_cfg| override_cfg.workspace_writable);
        }
        let parent_writable = baseline
            .workspace_access
            .as_ref()
            .is_none_or(WorkspaceAccessPolicy::workspace_writable);
        match &self.child_override {
            Some(override_cfg) => parent_writable && override_cfg.workspace_writable,
            None => parent_writable,
        }
    }

    /// Returns the currently active `ProductPrivate` protected credential paths.
    #[must_use]
    pub fn product_private_paths(&self) -> Vec<PathBuf> {
        self.baseline_snapshot().product_private_paths.clone()
    }

    /// Returns the effective [`WorkspaceAccessPolicy`] snapshot (with any child
    /// overrides and attached session permissions applied), or `None` when
    /// running in unrestricted `--sandbox off` mode.
    #[must_use]
    pub fn workspace_access_snapshot(&self) -> Option<WorkspaceAccessPolicy> {
        let baseline = self.baseline_snapshot();
        if !baseline.restricted {
            return None;
        }
        let mut policy = baseline.workspace_access.as_ref()?.clone();
        if let Some(override_cfg) = &self.child_override {
            policy = policy.with_child_override(override_cfg);
        }
        if let Some(view) = &self.session_permissions {
            policy = policy.with_session_permissions(view.clone());
        }
        Some(policy)
    }

    /// Returns the effective [`NetworkAccessPolicy`] snapshot (with this
    /// handle's session permissions attached).
    #[must_use]
    pub fn network_access_snapshot(&self) -> NetworkAccessPolicy {
        let baseline = self.baseline_snapshot();
        let mut policy = baseline.network_access.clone();
        if let Some(view) = &self.session_permissions {
            policy = policy.with_session_permissions(view.clone());
        }
        policy
    }

    /// Projects a [`LiveWorkspaceAccessPolicy`] backed by this same single lock.
    #[must_use]
    pub fn workspace_policy(&self) -> LiveWorkspaceAccessPolicy {
        LiveWorkspaceAccessPolicy::from_live_handle(self.clone())
    }

    /// Projects a [`LiveNetworkAccessPolicy`] backed by this same single lock.
    #[must_use]
    pub fn network_policy(&self) -> LiveNetworkAccessPolicy {
        LiveNetworkAccessPolicy::from_live_handle(self.clone())
    }

    /// Evaluates filesystem read access for `path` against the active baseline,
    /// this session's grants, and optional single-action `once_grants`.
    #[must_use]
    pub fn evaluate_read(&self, path: &Path, once_grants: &[PathAccessRule]) -> PathEvaluation {
        self.evaluate_path(path, PathAccess::ReadOnly, once_grants)
    }

    /// Evaluates filesystem write access for `path` against the active baseline,
    /// this session's grants, and optional single-action `once_grants`.
    #[must_use]
    pub fn evaluate_write(&self, path: &Path, once_grants: &[PathAccessRule]) -> PathEvaluation {
        self.evaluate_path(path, PathAccess::ReadWrite, once_grants)
    }

    /// Evaluates filesystem access for `path` in either `--sandbox workspace`
    /// or `--sandbox off` mode using a single authoritative evaluation pass.
    #[must_use]
    pub fn evaluate_path(
        &self,
        path: &Path,
        requested: PathAccess,
        once_grants: &[PathAccessRule],
    ) -> PathEvaluation {
        let baseline = self.baseline_snapshot();
        if !baseline.restricted {
            let git_metadata = crate::is_git_metadata_path(path);
            if is_protected_in_unrestricted_mode(&baseline.product_private_paths, path) {
                let decision =
                    if crate::access_policy::once_grants_cover_path(once_grants, path, requested) {
                        crate::PathAccessDecision::Allow
                    } else {
                        crate::PathAccessDecision::RequireReview
                    };
                return PathEvaluation {
                    decision,
                    protected_target: true,
                    git_metadata,
                    denial_reason: None,
                };
            }
            if requested == PathAccess::ReadWrite
                && self
                    .child_override
                    .as_ref()
                    .is_some_and(|override_cfg| !override_cfg.workspace_writable)
            {
                return PathEvaluation {
                    decision: crate::PathAccessDecision::Deny,
                    protected_target: false,
                    git_metadata,
                    denial_reason: Some(crate::PathDenialReason::ReadOnlyWorkspace),
                };
            }
            return PathEvaluation {
                decision: crate::PathAccessDecision::Allow,
                protected_target: false,
                git_metadata,
                denial_reason: None,
            };
        }

        let Some(base_policy) = baseline.workspace_access.as_ref() else {
            return PathEvaluation {
                decision: crate::PathAccessDecision::Allow,
                protected_target: false,
                git_metadata: crate::is_git_metadata_path(path),
                denial_reason: None,
            };
        };
        let policy = match &self.child_override {
            Some(override_cfg) => {
                std::borrow::Cow::Owned(base_policy.with_child_override(override_cfg))
            }
            None => std::borrow::Cow::Borrowed(base_policy),
        };
        let session = self.session_snapshot();
        policy.evaluate_path(path, requested, session.as_ref(), once_grants)
    }

    /// Evaluates outbound HTTP(S) access to `host` against the active baseline,
    /// this session's grants, and optional single-action `once_domains`.
    #[must_use]
    pub fn evaluate_network_host(
        &self,
        host: &str,
        once_domains: &[String],
    ) -> NetworkAccessDecision {
        let baseline = self.baseline_snapshot();
        let session = self.session_snapshot();
        baseline
            .network_access
            .evaluate_host_with_session(host, session.as_ref(), once_domains)
    }

    /// Evaluates access to a browser `data:` document against the active baseline.
    #[must_use]
    pub fn evaluate_data_url(&self) -> NetworkAccessDecision {
        self.baseline_snapshot().network_access.evaluate_data_url()
    }

    fn session_snapshot(&self) -> Option<ProcessSessionPermissionSnapshot> {
        self.session_permissions
            .as_ref()
            .and_then(|view| view.snapshot().ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PathAccessDecision, PathAccessRuleSource, ProcessSessionPermissions};
    use merry_core::CapabilityPolicy;

    #[test]
    fn child_handle_tracks_live_baseline_while_isolating_session_grants() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        let external = temp.path().join("external.txt");
        let secret_dir = temp.path().join("providers");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::create_dir_all(&secret_dir).expect("secret dir");
        std::fs::write(&external, "hello").expect("external");

        let parent_session = ProcessSessionPermissions::new();
        let child_session = ProcessSessionPermissions::new();

        let initial = LivePolicyBaseline::new(
            true,
            Some(WorkspaceAccessPolicy::new(&workspace, true)),
            vec![secret_dir.clone()],
            NetworkAccessPolicy::new(CapabilityPolicy::Ask, true),
        );
        let parent = LivePolicyHandle::new(initial).with_session_permissions(parent_session.view());
        let child = parent.for_child(
            Some(child_session.view()),
            Some(ChildWorkspacePolicyOverride::new(false)),
        );

        // Child approves a session domain grant; parent does NOT inherit it.
        child_session
            .retain_domain_grants(["docs.rs".to_owned()])
            .expect("retain domain");
        assert_eq!(
            child.evaluate_network_host("docs.rs", &[]),
            NetworkAccessDecision::Allow
        );
        assert_eq!(
            parent.evaluate_network_host("docs.rs", &[]),
            NetworkAccessDecision::RequireReview
        );

        // Child is read-only inside workspace even when parent is writable.
        let ws_file = workspace.join("src.rs");
        assert_eq!(
            parent.evaluate_write(&ws_file, &[]).decision,
            PathAccessDecision::Allow
        );
        assert_eq!(
            child.evaluate_write(&ws_file, &[]).decision,
            PathAccessDecision::Deny
        );

        // Parent flips baseline to unrestricted (`--sandbox off`) + `network = deny`.
        parent.replace_baseline(LivePolicyBaseline::new(
            false,
            None,
            vec![secret_dir.clone()],
            NetworkAccessPolicy::new(CapabilityPolicy::Deny, true),
        ));
        assert!(!child.is_restricted());
        assert_eq!(
            child.evaluate_read(&external, &[]).decision,
            PathAccessDecision::Allow
        );
        assert_eq!(
            child.evaluate_network_host("docs.rs", &[]),
            NetworkAccessDecision::Deny
        );
        // Built-in ProductPrivate remains approval-gated with protected_target=true in off mode.
        let secret_eval = child.evaluate_read(&secret_dir.join("key.json"), &[]);
        assert_eq!(secret_eval.decision, PathAccessDecision::RequireReview);
        assert!(secret_eval.protected_target);

        // Adding a saved workspace path rule under workspace mode flows immediately to child.
        parent.replace_baseline(LivePolicyBaseline::new(
            true,
            Some(
                WorkspaceAccessPolicy::new(&workspace, true).with_static_rules([
                    PathAccessRule::new(
                        &external,
                        PathAccess::ReadOnly,
                        PathAccessRuleSource::WorkspacePermissions,
                    ),
                ]),
            ),
            vec![secret_dir],
            NetworkAccessPolicy::new(CapabilityPolicy::Ask, true),
        ));
        assert!(child.is_restricted());
        assert_eq!(
            child.evaluate_read(&external, &[]).decision,
            PathAccessDecision::Allow
        );
    }
}
