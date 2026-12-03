//! Unified filesystem access policy shared by in-process workspace tools and
//! host-process sandbox backends.
//!
//! This module is pure Rust with zero process spawning (`fork`/`exec`), so it
//! works identically across desktop CLI, headless SDKs, Windows, and Apple App
//! Sandbox targets (`rootshell` on iOS / Mac Catalyst / visionOS).

use crate::{
    ChildWorkspacePolicyOverride, LivePolicyBaseline, LivePolicyHandle, NetworkAccessPolicy,
    PathAccess, PathAccessRule, PathAccessRuleSource, ProcessSessionPermissionSnapshot,
    ProcessSessionPermissionView,
};
use merry_core::HostPathPolicy;
use std::{
    fs,
    path::{Component, Path, PathBuf},
};

/// Shared live view of the active workspace filesystem access policy.
///
/// Backed directly by [`LivePolicyHandle`] (zero separate lock), so updates to
/// sandbox mode, workspace path rules, protected credential paths, and network
/// policy take effect together in one atomic baseline swap.
#[derive(Debug, Clone)]
pub struct LiveWorkspaceAccessPolicy {
    handle: LivePolicyHandle,
}

impl LiveWorkspaceAccessPolicy {
    /// Creates a live projection backed by a shared [`LivePolicyHandle`].
    #[must_use]
    pub fn from_live_handle(handle: LivePolicyHandle) -> Self {
        Self { handle }
    }

    /// Creates a standalone live handle initialized with `policy` (primarily
    /// for standalone tools and unit tests).
    #[must_use]
    pub fn new(policy: Option<WorkspaceAccessPolicy>) -> Self {
        let product_private_paths = policy
            .as_ref()
            .map(WorkspaceAccessPolicy::product_private_paths)
            .unwrap_or_default();
        let baseline = LivePolicyBaseline::new(
            policy.is_some(),
            policy,
            product_private_paths,
            NetworkAccessPolicy::default(),
        );
        Self {
            handle: LivePolicyHandle::new(baseline),
        }
    }

    /// Returns a point-in-time snapshot of the active policy, or `None` in
    /// unrestricted host mode (`--sandbox off`).
    #[must_use]
    pub fn snapshot(&self) -> Option<WorkspaceAccessPolicy> {
        self.handle.workspace_access_snapshot()
    }

    /// Returns whether workspace sandbox restrictions are currently active.
    #[must_use]
    pub fn is_restricted(&self) -> bool {
        self.handle.is_restricted()
    }

    /// Returns whether writes inside the workspace are currently allowed.
    #[must_use]
    pub fn workspace_writable(&self) -> bool {
        self.handle.workspace_writable()
    }

    /// Evaluates read access for `path` in either `--sandbox workspace` or
    /// `--sandbox off` mode using the single authoritative evaluator.
    #[must_use]
    pub fn evaluate_read(&self, path: &Path, once_grants: &[PathAccessRule]) -> PathEvaluation {
        self.handle.evaluate_read(path, once_grants)
    }

    /// Evaluates write access for `path` in either `--sandbox workspace` or
    /// `--sandbox off` mode using the single authoritative evaluator.
    #[must_use]
    pub fn evaluate_write(&self, path: &Path, once_grants: &[PathAccessRule]) -> PathEvaluation {
        self.handle.evaluate_write(path, once_grants)
    }

    /// Atomically replaces the active workspace access policy while preserving
    /// the current network baseline.
    pub fn replace(&self, policy: Option<WorkspaceAccessPolicy>) {
        let current = self.handle.baseline_snapshot();
        let product_private_paths = policy
            .as_ref()
            .map(WorkspaceAccessPolicy::product_private_paths)
            .unwrap_or_else(|| current.product_private_paths().to_vec());
        let next = LivePolicyBaseline::new(
            policy.is_some(),
            policy,
            product_private_paths,
            current.network_access().clone(),
        );
        self.handle.replace_baseline(next);
    }
}

/// Three-state decision produced by [`WorkspaceAccessPolicy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathAccessDecision {
    /// Path is authorized by workspace, static rules, session grants, or once grants.
    Allow,
    /// Path is outside current grants and requires permission admission review.
    RequireReview,
    /// Path is blocked by a hard policy ceiling (`Deny`, trusted global
    /// `ReadOnly` write ceiling, read-only workspace, or descendant coverage
    /// of a protected path) and cannot be escalated by runtime approval.
    Deny,
}

/// Specific reason a path evaluation returned [`PathAccessDecision::Deny`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathDenialReason {
    /// Blocked by a user-configured or non-`ProductPrivate` hard `Deny` rule.
    UserHardDeny,
    /// Write blocked by a `TrustedGlobalConfig` `ReadOnly` hard write ceiling.
    UserReadOnlyCeiling,
    /// Write blocked because the active workspace is read-only.
    ReadOnlyWorkspace,
    /// Directory grant covers a strictly nested denied path.
    CoversDeniedDescendant,
    /// Writable directory grant covers a strictly nested Merry `ProductReadOnly` path.
    CoversProtectedReadOnlyDescendant,
    /// Requested `PathAccess::Deny` is never an executable grant.
    InvalidAccess,
}

/// Structured result of evaluating a path against Merry's single authoritative
/// filesystem access policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathEvaluation {
    /// Final three-state admission decision.
    pub decision: PathAccessDecision,
    /// Whether the target hits a built-in Merry protected path (`ProductPrivate`
    /// or `ProductReadOnly` write) that must remain `Once`-only and default-`Deny`.
    pub protected_target: bool,
    /// Whether the lexical or canonical target touches `.git` metadata.
    pub git_metadata: bool,
    /// Specific reason when `decision == PathAccessDecision::Deny`.
    pub denial_reason: Option<PathDenialReason>,
}

/// Single-source-of-truth filesystem allowlist evaluated by in-process file
/// tools (`read_file`, `apply_patch`), host-process sandboxes (`merry-process`),
/// and persistence guards (`merry-app`).
///
/// The workspace root, configured trusted paths, built-in development baseline,
/// Merry product roots, and live session-approved grants all flow through this
/// evaluator.
#[derive(Debug, Clone)]
pub struct WorkspaceAccessPolicy {
    workspace_root: PathBuf,
    workspace_root_canonical: PathBuf,
    workspace_writable: bool,
    static_rules: Vec<PathAccessRule>,
    session_permissions: Option<ProcessSessionPermissionView>,
}

impl WorkspaceAccessPolicy {
    /// Creates an access policy rooted at `workspace_root`.
    #[must_use]
    pub fn new(workspace_root: impl Into<PathBuf>, workspace_writable: bool) -> Self {
        let workspace_root = normalize_path_lexically(&workspace_root.into());
        let workspace_root_canonical = resolve_path_with_existing_ancestor(&workspace_root);
        Self {
            workspace_root,
            workspace_root_canonical,
            workspace_writable,
            static_rules: Vec::new(),
            session_permissions: None,
        }
    }

    /// Installs static baseline, trusted-config, and product path rules.
    #[must_use]
    pub fn with_static_rules(mut self, rules: impl IntoIterator<Item = PathAccessRule>) -> Self {
        self.static_rules = rules.into_iter().collect();
        self
    }

    /// Attaches a live read-only view of session-approved capability grants.
    #[must_use]
    pub fn with_session_permissions(mut self, view: ProcessSessionPermissionView) -> Self {
        self.session_permissions = Some(view);
        self
    }

    /// Applies a child session override (worktree root, intersected writability,
    /// and extra worktree rules) to produce a derived child policy.
    #[must_use]
    pub fn with_child_override(&self, child: &ChildWorkspacePolicyOverride) -> Self {
        let mut derived = if let Some(root) = child.workspace_root() {
            let workspace_root = normalize_path_lexically(root);
            let workspace_root_canonical = resolve_path_with_existing_ancestor(&workspace_root);
            Self {
                workspace_root,
                workspace_root_canonical,
                workspace_writable: self.workspace_writable && child.workspace_writable(),
                static_rules: self.static_rules.clone(),
                session_permissions: self.session_permissions.clone(),
            }
        } else {
            let mut copy = self.clone();
            copy.workspace_writable = self.workspace_writable && child.workspace_writable();
            copy
        };
        if !child.extra_path_rules().is_empty() {
            derived
                .static_rules
                .extend(child.extra_path_rules().iter().cloned());
        }
        derived
    }

    /// Returns the workspace root path.
    #[must_use]
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Returns whether writes inside the workspace are permitted.
    #[must_use]
    pub const fn workspace_writable(&self) -> bool {
        self.workspace_writable
    }

    /// Returns the static path rules installed on this policy.
    #[must_use]
    pub fn static_rules(&self) -> &[PathAccessRule] {
        &self.static_rules
    }

    /// Extracts canonicalized `ProductPrivate` paths from static rules.
    #[must_use]
    pub fn product_private_paths(&self) -> Vec<PathBuf> {
        self.static_rules
            .iter()
            .filter(|rule| {
                rule.access() == PathAccess::Deny
                    && rule.source() == PathAccessRuleSource::ProductPrivate
            })
            .map(|rule| resolve_rule_path(rule.path()))
            .collect()
    }

    /// Evaluates read access for `path` under the current policy, attached
    /// session grants, and optional single-action `once_grants`.
    #[must_use]
    pub fn evaluate_read(&self, path: &Path, once_grants: &[PathAccessRule]) -> PathAccessDecision {
        let snapshot = self
            .session_permissions
            .as_ref()
            .and_then(|view| view.snapshot().ok());
        self.evaluate_path(path, PathAccess::ReadOnly, snapshot.as_ref(), once_grants)
            .decision
    }

    /// Evaluates write access for `path` under the current policy, attached
    /// session grants, and optional single-action `once_grants`.
    #[must_use]
    pub fn evaluate_write(
        &self,
        path: &Path,
        once_grants: &[PathAccessRule],
    ) -> PathAccessDecision {
        let snapshot = self
            .session_permissions
            .as_ref()
            .and_then(|view| view.snapshot().ok());
        self.evaluate_path(path, PathAccess::ReadWrite, snapshot.as_ref(), once_grants)
            .decision
    }

    /// Pure single-path evaluation returning structured decision, protected
    /// target flag, `.git` flag, and denial reason.
    #[must_use]
    pub fn evaluate_path(
        &self,
        path: &Path,
        requested: PathAccess,
        session: Option<&ProcessSessionPermissionSnapshot>,
        once_grants: &[PathAccessRule],
    ) -> PathEvaluation {
        self.evaluate_inner(path, requested, session, once_grants, false)
    }

    /// Pure directory-grant evaluation (used by process sandboxes) that also
    /// rejects grants covering strictly nested denied or `ProductReadOnly` paths.
    #[must_use]
    pub fn evaluate_directory_grant(
        &self,
        path: &Path,
        requested: PathAccess,
        session: Option<&ProcessSessionPermissionSnapshot>,
        once_grants: &[PathAccessRule],
    ) -> PathEvaluation {
        self.evaluate_inner(path, requested, session, once_grants, true)
    }

    /// Returns whether `path` is already covered at `requested` access by
    /// configured static rules or retained session grants (independent of
    /// implicit workspace membership), and not blocked by any ceiling or
    /// descendant constraint.
    #[must_use]
    pub fn explicit_rules_cover(
        &self,
        path: &Path,
        requested: PathAccess,
        session: Option<&ProcessSessionPermissionSnapshot>,
    ) -> bool {
        let eval = self.evaluate_directory_grant(path, requested, session, &[]);
        if eval.decision != PathAccessDecision::Allow {
            return false;
        }
        let lexical = normalize_path_lexically(path);
        let resolved = resolve_path_with_existing_ancestor(&lexical);
        let session_rules = session
            .map(ProcessSessionPermissionSnapshot::path_rules)
            .unwrap_or(&[]);
        rules_cover_path(
            self.static_rules.iter().chain(session_rules.iter()),
            &resolved,
            requested,
        )
    }

    /// Returns whether `path` targets a built-in Merry protected path
    /// (`ProductPrivate` or `ProductReadOnly` write).
    #[must_use]
    pub fn is_protected_target(&self, path: &Path, requested: PathAccess) -> bool {
        let lexical = normalize_path_lexically(path);
        let resolved = resolve_path_with_existing_ancestor(&lexical);
        self.requires_built_in_product_review(&resolved, requested)
    }

    /// Returns the blocking rule path when a directory grant is rejected by a
    /// hard deny or descendant coverage rule, for actionable error messages.
    #[must_use]
    pub fn blocking_rule_path(&self, path: &Path, requested: PathAccess) -> Option<PathBuf> {
        let lexical = normalize_path_lexically(path);
        let resolved = resolve_path_with_existing_ancestor(&lexical);
        if let Some(rule_path) = self.effective_user_hard_deny_path(&resolved) {
            return Some(rule_path);
        }
        if let Some(child_path) = self.covered_denied_descendant_path(&resolved) {
            return Some(child_path);
        }
        if requested == PathAccess::ReadWrite
            && let Some(child_path) = self.covered_protected_readonly_descendant_path(&resolved)
        {
            return Some(child_path);
        }
        None
    }

    fn evaluate_inner(
        &self,
        path: &Path,
        requested: PathAccess,
        session: Option<&ProcessSessionPermissionSnapshot>,
        once_grants: &[PathAccessRule],
        check_descendants: bool,
    ) -> PathEvaluation {
        let lexical = normalize_path_lexically(path);
        let resolved = resolve_path_with_existing_ancestor(&lexical);
        let git_metadata = is_git_metadata_path_parts(&lexical, &resolved);

        if requested == PathAccess::Deny {
            return PathEvaluation {
                decision: PathAccessDecision::Deny,
                protected_target: false,
                git_metadata,
                denial_reason: Some(PathDenialReason::InvalidAccess),
            };
        }

        let in_workspace = self.is_in_workspace(&resolved);

        // 1. User-configured hard ceilings (`Deny` from non-ProductPrivate
        //    sources, or `TrustedGlobalConfig` `ReadOnly` write ceilings)
        //    always win over built-in product review and runtime approvals.
        if let Some(reason) = self.user_hard_ceiling_reason(&resolved, requested, in_workspace) {
            return PathEvaluation {
                decision: PathAccessDecision::Deny,
                protected_target: false,
                git_metadata,
                denial_reason: Some(reason),
            };
        }

        // 2. Directory grants (process sandbox) must not cover strictly nested
        //    denied or protected read-only paths.
        if check_descendants {
            if self.covered_denied_descendant_path(&resolved).is_some() {
                return PathEvaluation {
                    decision: PathAccessDecision::Deny,
                    protected_target: false,
                    git_metadata,
                    denial_reason: Some(PathDenialReason::CoversDeniedDescendant),
                };
            }
            if requested == PathAccess::ReadWrite
                && self
                    .covered_protected_readonly_descendant_path(&resolved)
                    .is_some()
            {
                return PathEvaluation {
                    decision: PathAccessDecision::Deny,
                    protected_target: false,
                    git_metadata,
                    denial_reason: Some(PathDenialReason::CoversProtectedReadOnlyDescendant),
                };
            }
        }

        // 3. Merry built-in product protections (`ProductPrivate` credentials
        //    and `ProductReadOnly` config/state writes) never hard-deny: they
        //    require explicit single-action approval (`once_grants`).
        if self.requires_built_in_product_review(&resolved, requested) {
            let decision = if rules_cover_path(once_grants.iter(), &resolved, requested) {
                PathAccessDecision::Allow
            } else {
                PathAccessDecision::RequireReview
            };
            return PathEvaluation {
                decision,
                protected_target: true,
                git_metadata,
                denial_reason: None,
            };
        }

        // 4. Only the resolved canonical target determines workspace membership:
        //    a symlink placed inside the workspace pointing outside never
        //    inherits workspace access. `.git` metadata writes inside a
        //    workspace are excluded from automatic workspace writability so
        //    explicit rules (e.g. worktree metadata) or single-action review
        //    govern them consistently.
        if in_workspace && !(requested == PathAccess::ReadWrite && git_metadata) {
            return match requested {
                PathAccess::ReadOnly => PathEvaluation {
                    decision: PathAccessDecision::Allow,
                    protected_target: false,
                    git_metadata,
                    denial_reason: None,
                },
                PathAccess::ReadWrite if self.workspace_writable => PathEvaluation {
                    decision: PathAccessDecision::Allow,
                    protected_target: false,
                    git_metadata,
                    denial_reason: None,
                },
                PathAccess::ReadWrite | PathAccess::Deny => PathEvaluation {
                    decision: PathAccessDecision::Deny,
                    protected_target: false,
                    git_metadata,
                    denial_reason: Some(PathDenialReason::ReadOnlyWorkspace),
                },
            };
        }

        let session_rules = session
            .map(ProcessSessionPermissionSnapshot::path_rules)
            .unwrap_or(&[]);

        let combined_rules = self
            .static_rules
            .iter()
            .chain(once_grants.iter())
            .chain(session_rules.iter());
        let decision = if rules_cover_path(combined_rules, &resolved, requested) {
            PathAccessDecision::Allow
        } else {
            PathAccessDecision::RequireReview
        };
        PathEvaluation {
            decision,
            protected_target: false,
            git_metadata,
            denial_reason: None,
        }
    }

    fn effective_user_hard_deny_path(&self, resolved: &Path) -> Option<PathBuf> {
        self.static_rules
            .iter()
            .filter(|rule| {
                rule.access() == PathAccess::Deny
                    && rule.source() != PathAccessRuleSource::ProductPrivate
            })
            .filter_map(|rule| {
                let rule_resolved = resolve_rule_path(rule.path());
                path_within(resolved, &rule_resolved)
                    .then(|| (rule_resolved.components().count(), rule_resolved))
            })
            .max_by_key(|(depth, _)| *depth)
            .map(|(_, path)| path)
    }

    fn user_hard_ceiling_reason(
        &self,
        resolved: &Path,
        requested: PathAccess,
        in_workspace: bool,
    ) -> Option<PathDenialReason> {
        if self.effective_user_hard_deny_path(resolved).is_some() {
            return Some(PathDenialReason::UserHardDeny);
        }

        // Trusted global `ReadOnly` rules act as a hard write ceiling that
        // session/once grants cannot escalate, unless a strictly deeper
        // writable workspace or strictly deeper trusted global `ReadWrite`
        // rule overrides it.
        if requested == PathAccess::ReadWrite {
            let deepest_trusted_ro_depth = self
                .static_rules
                .iter()
                .filter(|rule| {
                    rule.access() == PathAccess::ReadOnly
                        && rule.source() == PathAccessRuleSource::TrustedGlobalConfig
                })
                .filter_map(|rule| {
                    let rule_resolved = resolve_rule_path(rule.path());
                    path_within(resolved, &rule_resolved)
                        .then(|| rule_resolved.components().count())
                })
                .max();
            if let Some(ro_depth) = deepest_trusted_ro_depth {
                let deeper_writable_workspace = in_workspace
                    && self.workspace_writable
                    && self.workspace_root_canonical.components().count() > ro_depth;
                let deeper_trusted_rw = self.static_rules.iter().any(|rule| {
                    rule.access() == PathAccess::ReadWrite
                        && rule.source() == PathAccessRuleSource::TrustedGlobalConfig
                        && {
                            let rule_resolved = resolve_rule_path(rule.path());
                            path_within(resolved, &rule_resolved)
                                && rule_resolved.components().count() > ro_depth
                        }
                });
                if !deeper_writable_workspace && !deeper_trusted_rw {
                    return Some(PathDenialReason::UserReadOnlyCeiling);
                }
            }
        }

        None
    }

    fn covered_denied_descendant_path(&self, resolved: &Path) -> Option<PathBuf> {
        self.static_rules
            .iter()
            .filter(|rule| rule.access() == PathAccess::Deny)
            .find_map(|rule| {
                let rule_resolved = resolve_rule_path(rule.path());
                (rule_resolved != resolved && rule_resolved.starts_with(resolved))
                    .then_some(rule_resolved)
            })
    }

    fn covered_protected_readonly_descendant_path(&self, resolved: &Path) -> Option<PathBuf> {
        self.static_rules
            .iter()
            .filter(|rule| {
                rule.access() == PathAccess::ReadOnly
                    && rule.source() == PathAccessRuleSource::ProductReadOnly
            })
            .find_map(|rule| {
                let rule_resolved = resolve_rule_path(rule.path());
                let covered = rule_resolved != resolved && rule_resolved.starts_with(resolved);
                if !covered {
                    return None;
                }
                let explicitly_writable = self.static_rules.iter().any(|other| {
                    other.access() == PathAccess::ReadWrite
                        && other.source() == PathAccessRuleSource::TrustedGlobalConfig
                        && path_within(&rule_resolved, &resolve_rule_path(other.path()))
                });
                (!explicitly_writable).then_some(rule_resolved)
            })
    }

    fn requires_built_in_product_review(&self, resolved: &Path, requested: PathAccess) -> bool {
        let deepest_private_depth = self
            .static_rules
            .iter()
            .filter(|rule| {
                rule.access() == PathAccess::Deny
                    && rule.source() == PathAccessRuleSource::ProductPrivate
            })
            .filter_map(|rule| {
                let rule_resolved = resolve_rule_path(rule.path());
                path_within(resolved, &rule_resolved).then(|| rule_resolved.components().count())
            })
            .max();
        if let Some(private_depth) = deepest_private_depth {
            let deeper_product_ro = requested == PathAccess::ReadOnly
                && self.static_rules.iter().any(|rule| {
                    rule.access() == PathAccess::ReadOnly
                        && rule.source() == PathAccessRuleSource::ProductReadOnly
                        && {
                            let rule_resolved = resolve_rule_path(rule.path());
                            path_within(resolved, &rule_resolved)
                                && rule_resolved.components().count() > private_depth
                        }
                });
            if !deeper_product_ro {
                return true;
            }
        }

        if requested == PathAccess::ReadWrite {
            let deepest_product_ro_depth = self
                .static_rules
                .iter()
                .filter(|rule| {
                    rule.access() == PathAccess::ReadOnly
                        && rule.source() == PathAccessRuleSource::ProductReadOnly
                })
                .filter_map(|rule| {
                    let rule_resolved = resolve_rule_path(rule.path());
                    path_within(resolved, &rule_resolved)
                        .then(|| rule_resolved.components().count())
                })
                .max();
            if let Some(ro_depth) = deepest_product_ro_depth {
                let writable_beats_ro = self.static_rules.iter().any(|rule| {
                    if rule.access() != PathAccess::ReadWrite {
                        return false;
                    }
                    let rule_resolved = resolve_rule_path(rule.path());
                    if !path_within(resolved, &rule_resolved) {
                        return false;
                    }
                    let depth = rule_resolved.components().count();
                    match rule.source() {
                        PathAccessRuleSource::TrustedGlobalConfig => depth >= ro_depth,
                        PathAccessRuleSource::ProductConfig
                        | PathAccessRuleSource::DurableMemory => depth > ro_depth,
                        _ => false,
                    }
                });
                if !writable_beats_ro {
                    return true;
                }
            }
        }

        false
    }

    fn is_in_workspace(&self, resolved_candidate: &Path) -> bool {
        resolved_candidate == self.workspace_root_canonical
            || resolved_candidate.starts_with(&self.workspace_root_canonical)
    }
}

/// Checks whether single-action `once_grants` cover `path` at `requested` access.
#[must_use]
pub fn once_grants_cover_path(
    once_grants: &[PathAccessRule],
    path: &Path,
    requested: PathAccess,
) -> bool {
    let lexical = normalize_path_lexically(path);
    let resolved = resolve_path_with_existing_ancestor(&lexical);
    rules_cover_path(once_grants.iter(), &resolved, requested)
}

/// Returns whether `path` hits or overlaps (as descendant OR ancestor) any
/// built-in Merry `ProductPrivate` path in unrestricted (`--sandbox off`) mode.
#[must_use]
pub fn is_protected_in_unrestricted_mode(product_private_paths: &[PathBuf], path: &Path) -> bool {
    let lexical = normalize_path_lexically(path);
    let resolved = resolve_path_with_existing_ancestor(&lexical);
    product_private_paths.iter().any(|private| {
        let resolved_private = resolve_rule_path(private);
        path_overlaps(&resolved, &resolved_private) || path_overlaps(&lexical, &resolved_private)
    })
}

/// Returns whether `path` is a protected Merry host path (or covers one as an
/// ancestor) and therefore must never be persisted to `workspace-permissions.json`.
#[must_use]
pub fn is_protected_host_path_for_persistence(
    path: &Path,
    access: PathAccess,
    policy: &HostPathPolicy,
) -> bool {
    let lexical = normalize_path_lexically(path);
    let resolved = resolve_path_with_existing_ancestor(&lexical);
    for denied in policy.denied() {
        let resolved_denied = resolve_rule_path(denied);
        if path_overlaps(&resolved, &resolved_denied) || path_overlaps(&lexical, &resolved_denied) {
            return true;
        }
    }
    if access == PathAccess::ReadWrite {
        for ro in policy.product_readonly() {
            let resolved_ro = resolve_rule_path(ro);
            if !(path_overlaps(&resolved, &resolved_ro) || path_overlaps(&lexical, &resolved_ro)) {
                continue;
            }
            let ro_depth = resolved_ro.components().count();
            let deeper_writable = policy
                .product_writable_config()
                .iter()
                .map(PathBuf::as_path)
                .chain(policy.durable_memory_root())
                .any(|writable| {
                    let resolved_writable = resolve_rule_path(writable);
                    path_within(&resolved, &resolved_writable)
                        && resolved_writable.components().count() > ro_depth
                });
            if !deeper_writable {
                return true;
            }
        }
    }
    false
}

/// Returns whether `path` (either lexically or after resolving symlinks on its
/// existing ancestor) targets `.git` metadata.
#[must_use]
pub fn is_git_metadata_path(path: &Path) -> bool {
    let lexical = normalize_path_lexically(path);
    let resolved = resolve_path_with_existing_ancestor(&lexical);
    is_git_metadata_path_parts(&lexical, &resolved)
}

fn is_git_metadata_path_parts(lexical: &Path, resolved: &Path) -> bool {
    has_git_component(lexical) || has_git_component(resolved)
}

fn has_git_component(path: &Path) -> bool {
    path.components()
        .any(|component| matches!(component, Component::Normal(name) if name == ".git"))
}

fn rules_cover_path<'a>(
    rules: impl IntoIterator<Item = &'a PathAccessRule>,
    resolved: &Path,
    requested: PathAccess,
) -> bool {
    let mut best_match: Option<(usize, PathAccess, PathAccessRuleSource)> = None;
    for rule in rules {
        let rule_resolved = resolve_rule_path(rule.path());
        if !path_within(resolved, &rule_resolved) {
            continue;
        }
        let depth = rule_resolved.components().count();
        match best_match {
            None => best_match = Some((depth, rule.access(), rule.source())),
            Some((best_depth, best_access, best_source)) => {
                let should_replace = depth > best_depth
                    || (depth == best_depth
                        && precedence(rule.access(), rule.source())
                            > precedence(best_access, best_source));
                if should_replace {
                    best_match = Some((depth, rule.access(), rule.source()));
                }
            }
        }
    }
    best_match.is_some_and(|(_, access, _)| access.covers(requested))
}

fn resolve_rule_path(path: &Path) -> PathBuf {
    resolve_path_with_existing_ancestor(&normalize_path_lexically(path))
}

fn precedence(access: PathAccess, source: PathAccessRuleSource) -> u8 {
    if access == PathAccess::Deny {
        return 4;
    }
    if access == PathAccess::ReadOnly && source == PathAccessRuleSource::TrustedGlobalConfig {
        return 3;
    }
    if access == PathAccess::ReadWrite {
        return 2;
    }
    1
}

fn path_within(target: &Path, root: &Path) -> bool {
    target == root || target.starts_with(root)
}

fn path_overlaps(left: &Path, right: &Path) -> bool {
    left == right || left.starts_with(right) || right.starts_with(left)
}

/// Canonicalizes `path`, or canonicalizes its deepest existing ancestor and
/// appends the remaining lexical components, simplifying Windows verbatim prefixes.
#[must_use]
pub fn resolve_path_with_existing_ancestor(path: &Path) -> PathBuf {
    let lexical = normalize_path_lexically(path);
    if let Ok(canonical) = fs::canonicalize(&lexical) {
        return merry_core::host_paths::simplify_verbatim_path(&canonical);
    }
    let mut suffix = Vec::new();
    let mut current = lexical.as_path();
    while let Some(parent) = current.parent() {
        if let Some(name) = current.file_name() {
            suffix.push(name.to_os_string());
        }
        if let Ok(canonical_parent) = fs::canonicalize(parent) {
            let mut resolved = merry_core::host_paths::simplify_verbatim_path(&canonical_parent);
            for part in suffix.into_iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
        current = parent;
    }
    lexical
}

/// Lexically normalizes `.` and `..` components without touching the filesystem.
#[must_use]
pub fn normalize_path_lexically(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    let is_absolute = path.is_absolute();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() && !is_absolute {
                    normalized.push("..");
                }
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    normalized
}

#[cfg(test)]
mod tests {
    use super::{PathAccessDecision, WorkspaceAccessPolicy};
    use crate::{
        PathAccess, PathAccessRule, PathAccessRuleSource, ProcessPathGrant,
        ProcessPathGrantConstraint, ProcessSessionPermissions,
    };
    use std::path::PathBuf;

    #[test]
    fn workspace_access_policy_enforces_workspace_baseline_session_and_once_grants() {
        let workspace = tempfile::tempdir().expect("workspace");
        let outside = tempfile::tempdir().expect("outside");
        let session = ProcessSessionPermissions::new();

        let policy = WorkspaceAccessPolicy::new(workspace.path(), true)
            .with_static_rules([PathAccessRule::new(
                outside.path().join("readonly"),
                PathAccess::ReadOnly,
                PathAccessRuleSource::TrustedGlobalConfig,
            )])
            .with_session_permissions(session.view());

        assert_eq!(
            policy.evaluate_read(&workspace.path().join("src/lib.rs"), &[]),
            PathAccessDecision::Allow
        );
        assert_eq!(
            policy.evaluate_write(&workspace.path().join("src/lib.rs"), &[]),
            PathAccessDecision::Allow
        );

        let ro_file = outside.path().join("readonly/doc.txt");
        assert_eq!(
            policy.evaluate_read(&ro_file, &[]),
            PathAccessDecision::Allow
        );
        assert_eq!(
            policy.evaluate_write(&ro_file, &[]),
            PathAccessDecision::Deny
        );

        let secret = outside.path().join("secret/id_rsa");
        assert_eq!(
            policy.evaluate_read(&secret, &[]),
            PathAccessDecision::RequireReview
        );
        assert_eq!(
            policy.evaluate_write(&secret, &[]),
            PathAccessDecision::RequireReview
        );

        let once = [PathAccessRule::new(
            &secret,
            PathAccess::ReadOnly,
            PathAccessRuleSource::PermissionReview,
        )];
        assert_eq!(
            policy.evaluate_read(&secret, &once),
            PathAccessDecision::Allow
        );
        assert_eq!(
            policy.evaluate_write(&secret, &once),
            PathAccessDecision::RequireReview
        );
        assert_eq!(
            policy.evaluate_read(&secret, &[]),
            PathAccessDecision::RequireReview
        );

        let session_dir = outside.path().join("shared");
        session
            .retain_path_grants(vec![ProcessPathGrant::new(
                PathAccessRule::new(
                    &session_dir,
                    PathAccess::ReadWrite,
                    PathAccessRuleSource::PermissionReview,
                ),
                ProcessPathGrantConstraint::Ordinary,
            )])
            .expect("retain session path");
        assert_eq!(
            policy.evaluate_read(&session_dir.join("a.txt"), &[]),
            PathAccessDecision::Allow
        );
        assert_eq!(
            policy.evaluate_write(&session_dir.join("a.txt"), &[]),
            PathAccessDecision::Allow
        );

        session.clear().expect("clear session");
        assert_eq!(
            policy.evaluate_read(&session_dir.join("a.txt"), &[]),
            PathAccessDecision::RequireReview
        );
    }

    #[test]
    fn read_only_workspace_denies_workspace_writes() {
        let workspace = tempfile::tempdir().expect("workspace");
        let policy = WorkspaceAccessPolicy::new(workspace.path(), false);
        assert_eq!(
            policy.evaluate_read(&workspace.path().join("README.md"), &[]),
            PathAccessDecision::Allow
        );
        assert_eq!(
            policy.evaluate_write(&workspace.path().join("README.md"), &[]),
            PathAccessDecision::Deny
        );
        assert_eq!(
            policy.workspace_root(),
            PathBuf::from(workspace.path()).as_path()
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_inside_workspace_or_allowed_dir_cannot_escape_policy() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().expect("root");
        let workspace = root.path().join("workspace");
        let allowed = root.path().join("allowed");
        let secret_dir = root.path().join("secret");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::create_dir_all(&allowed).expect("allowed");
        std::fs::create_dir_all(&secret_dir).expect("secret");
        let secret_file = secret_dir.join("id_rsa");
        std::fs::write(&secret_file, "private").expect("seed secret");

        let ws_escape = workspace.join("escape");
        symlink(&secret_file, &ws_escape).expect("workspace symlink");
        let allowed_escape = allowed.join("escape");
        symlink(&secret_file, &allowed_escape).expect("allowed symlink");

        let policy =
            WorkspaceAccessPolicy::new(&workspace, true).with_static_rules([PathAccessRule::new(
                &allowed,
                PathAccess::ReadWrite,
                PathAccessRuleSource::TrustedGlobalConfig,
            )]);

        assert_eq!(
            policy.evaluate_read(&ws_escape, &[]),
            PathAccessDecision::RequireReview,
            "symlink inside workspace pointing outside must not inherit workspace access"
        );
        assert_eq!(
            policy.evaluate_write(&ws_escape, &[]),
            PathAccessDecision::RequireReview,
            "symlink inside workspace pointing outside must not inherit workspace write access"
        );
        assert_eq!(
            policy.evaluate_read(&allowed_escape, &[]),
            PathAccessDecision::RequireReview,
            "symlink inside allowed rule pointing outside must not inherit rule access"
        );
    }

    #[test]
    fn static_deny_and_trusted_readonly_ceilings_return_deny_while_allowing_deeper_overrides() {
        let root = tempfile::tempdir().expect("root");
        let parent = root.path().join("parent");
        let workspace = parent.join("workspace");
        let external = root.path().join("external");
        let secret = external.join("providers/api.key");
        let ro_dir = external.join("readonly");
        let deeper_rw = ro_dir.join("writable");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::create_dir_all(secret.parent().expect("parent")).expect("providers");
        std::fs::create_dir_all(&deeper_rw).expect("deeper rw");
        std::fs::write(&secret, "secret").expect("secret");
        let ro_file = ro_dir.join("config.txt");
        std::fs::write(&ro_file, "readonly").expect("ro file");
        let rw_file = deeper_rw.join("output.txt");
        std::fs::write(&rw_file, "writable").expect("rw file");

        let session = ProcessSessionPermissions::new();
        session
            .retain_path_grants(vec![ProcessPathGrant::new(
                PathAccessRule::new(
                    &external,
                    PathAccess::ReadWrite,
                    PathAccessRuleSource::PermissionReview,
                ),
                ProcessPathGrantConstraint::Ordinary,
            )])
            .expect("retain broad external session grant");

        let policy = WorkspaceAccessPolicy::new(&workspace, true)
            .with_static_rules([
                PathAccessRule::new(
                    &parent,
                    PathAccess::ReadOnly,
                    PathAccessRuleSource::TrustedGlobalConfig,
                ),
                PathAccessRule::new(
                    external.join("providers"),
                    PathAccess::Deny,
                    PathAccessRuleSource::ProductPrivate,
                ),
                PathAccessRule::new(
                    external.join("user-denied"),
                    PathAccess::Deny,
                    PathAccessRuleSource::TrustedGlobalConfig,
                ),
                PathAccessRule::new(
                    &ro_dir,
                    PathAccess::ReadOnly,
                    PathAccessRuleSource::TrustedGlobalConfig,
                ),
                PathAccessRule::new(
                    &deeper_rw,
                    PathAccess::ReadWrite,
                    PathAccessRuleSource::TrustedGlobalConfig,
                ),
            ])
            .with_session_permissions(session.view());

        // Built-in ProductPrivate never hard-denies: it requires explicit
        // single-action review (session grants on a broad parent cannot open
        // it, while a direct `once_grant` allows that single call).
        assert_eq!(
            policy.evaluate_read(&secret, &[]),
            PathAccessDecision::RequireReview,
            "ProductPrivate must require review even when a broad session grant exists"
        );
        let once_secret = [PathAccessRule::new(
            &secret,
            PathAccess::ReadWrite,
            PathAccessRuleSource::PermissionReview,
        )];
        assert_eq!(
            policy.evaluate_read(&secret, &once_secret),
            PathAccessDecision::Allow,
            "ProductPrivate must allow access when the user explicitly grants once"
        );
        assert_eq!(
            policy.evaluate_write(&secret, &once_secret),
            PathAccessDecision::Allow,
            "ProductPrivate must allow write when the user explicitly grants once"
        );

        // User-configured TrustedGlobalConfig Deny always hard-denies even with once/session grants.
        let user_denied_file = external.join("user-denied/file.txt");
        let once_user_denied = [PathAccessRule::new(
            &user_denied_file,
            PathAccess::ReadWrite,
            PathAccessRuleSource::PermissionReview,
        )];
        assert_eq!(
            policy.evaluate_read(&user_denied_file, &once_user_denied),
            PathAccessDecision::Deny,
            "user-configured Deny must fail closed even with once/session grants"
        );

        let once_ro = [PathAccessRule::new(
            &ro_file,
            PathAccess::ReadWrite,
            PathAccessRuleSource::PermissionReview,
        )];
        assert_eq!(
            policy.evaluate_read(&ro_file, &[]),
            PathAccessDecision::Allow
        );
        assert_eq!(
            policy.evaluate_write(&ro_file, &once_ro),
            PathAccessDecision::Deny,
            "TrustedGlobalConfig ReadOnly ceiling must hard-deny write escalation via session or once grants"
        );

        // Strictly deeper writable workspace and deeper readwrite_paths override
        // a broader TrustedGlobalConfig ReadOnly ancestor.
        assert_eq!(
            policy.evaluate_write(&workspace.join("src/lib.rs"), &[]),
            PathAccessDecision::Allow
        );
        assert_eq!(
            policy.evaluate_write(&rw_file, &[]),
            PathAccessDecision::Allow
        );
    }

    #[test]
    fn unified_path_precedence_eliminates_all_four_legacy_drifts_and_note_redlines() {
        let root = tempfile::tempdir().expect("tempdir");
        let workspace = root.path().join("workspace");
        let cfg_ro = root.path().join("cfg-ro");
        let cfg_rw_child = cfg_ro.join("writable");
        let denied_root = root.path().join("denied-root");
        let product_ro_under_denied = denied_root.join("config-merry");
        let shared_equal_depth = root.path().join("shared-equal");
        let product_private = root.path().join("providers");
        let ws_equal_depth = root.path().join("ws-equal");
        for dir in [
            &workspace,
            &cfg_rw_child,
            &product_ro_under_denied,
            &shared_equal_depth,
            &ws_equal_depth,
            &product_private,
        ] {
            std::fs::create_dir_all(dir).expect("create dir");
        }

        let policy = WorkspaceAccessPolicy::new(&workspace, true).with_static_rules([
            PathAccessRule::new(
                &cfg_ro,
                PathAccess::ReadOnly,
                PathAccessRuleSource::TrustedGlobalConfig,
            ),
            PathAccessRule::new(
                &cfg_rw_child,
                PathAccess::ReadWrite,
                PathAccessRuleSource::TrustedGlobalConfig,
            ),
            PathAccessRule::new(
                &denied_root,
                PathAccess::Deny,
                PathAccessRuleSource::TrustedGlobalConfig,
            ),
            PathAccessRule::new(
                &product_ro_under_denied,
                PathAccess::ReadOnly,
                PathAccessRuleSource::ProductReadOnly,
            ),
            PathAccessRule::new(
                &shared_equal_depth,
                PathAccess::ReadWrite,
                PathAccessRuleSource::TrustedGlobalConfig,
            ),
            PathAccessRule::new(
                &shared_equal_depth,
                PathAccess::ReadOnly,
                PathAccessRuleSource::ProductReadOnly,
            ),
            PathAccessRule::new(
                &ws_equal_depth,
                PathAccess::ReadWrite,
                PathAccessRuleSource::WorkspacePermissions,
            ),
            PathAccessRule::new(
                &ws_equal_depth,
                PathAccess::ReadOnly,
                PathAccessRuleSource::ProductReadOnly,
            ),
            PathAccessRule::new(
                &product_private,
                PathAccess::Deny,
                PathAccessRuleSource::TrustedGlobalConfig,
            ),
            PathAccessRule::new(
                &product_private,
                PathAccess::Deny,
                PathAccessRuleSource::ProductPrivate,
            ),
        ]);

        // Drift 1: TrustedGlobalConfig RO ancestor + deeper TrustedGlobalConfig RW -> Allow write.
        assert_eq!(
            policy.evaluate_write(&cfg_rw_child.join("out.txt"), &[]),
            PathAccessDecision::Allow
        );

        // Drift 2: ProductReadOnly under TrustedGlobalConfig Deny -> Deny on BOTH read and write.
        assert_eq!(
            policy.evaluate_read(&product_ro_under_denied.join("config.toml"), &[]),
            PathAccessDecision::Deny
        );
        assert_eq!(
            policy.evaluate_write(&product_ro_under_denied.join("config.toml"), &[]),
            PathAccessDecision::Deny
        );

        // Drift 3: Equal-depth TrustedGlobalConfig RW overrides default ProductReadOnly,
        // while equal-depth WorkspacePermissions RW cannot override ProductReadOnly.
        let trusted_equal = policy.evaluate_path(
            &shared_equal_depth.join("file.txt"),
            PathAccess::ReadWrite,
            None,
            &[],
        );
        assert_eq!(trusted_equal.decision, PathAccessDecision::Allow);
        assert!(!trusted_equal.protected_target);

        let ws_equal = policy.evaluate_path(
            &ws_equal_depth.join("file.txt"),
            PathAccess::ReadWrite,
            None,
            &[],
        );
        assert_eq!(ws_equal.decision, PathAccessDecision::RequireReview);
        assert!(ws_equal.protected_target);

        // Drift 4: User TrustedGlobalConfig Deny vs ProductPrivate -> hard Deny even with once grant.
        let once_private = [PathAccessRule::new(
            &product_private,
            PathAccess::ReadOnly,
            PathAccessRuleSource::PermissionReview,
        )];
        assert_eq!(
            policy.evaluate_read(&product_private.join("secret.key"), &once_private),
            PathAccessDecision::Deny
        );

        // Unified user_note validation accepts multiline/tab notes and rejects control chars.
        assert_eq!(
            crate::validate_permission_user_note("  line 1\n\tline 2  ").expect("multiline note"),
            "line 1\n\tline 2"
        );
        assert!(crate::validate_permission_user_note("bad\u{0000}note").is_err());
    }
}
