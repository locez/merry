//! Unified filesystem access policy shared by in-process workspace tools and
//! host-process sandbox backends.
//!
//! This module is pure Rust with zero process spawning (`fork`/`exec`), so it
//! works identically across desktop CLI, headless SDKs, Windows, and Apple App
//! Sandbox targets (`rootshell` on iOS / Mac Catalyst / visionOS).

use crate::{PathAccess, PathAccessRule, PathAccessRuleSource, ProcessSessionPermissionView};
use std::{
    fs,
    path::{Component, Path, PathBuf},
    sync::{Arc, RwLock},
};

/// Shared live view of the active workspace filesystem access policy.
///
/// Holds `Some(WorkspaceAccessPolicy)` when a workspace sandbox is active
/// (`--sandbox workspace`), or `None` when running in unrestricted host mode
/// (`--sandbox off`). Swapping the sandbox mode in a live process backend
/// updates this handle atomically so in-process file tools (`read_file`,
/// `apply_patch`) immediately follow the active sandbox mode without
/// rebuilding the tool registry.
#[derive(Debug, Clone)]
pub struct LiveWorkspaceAccessPolicy {
    state: Arc<RwLock<Option<WorkspaceAccessPolicy>>>,
}

impl LiveWorkspaceAccessPolicy {
    /// Creates a live handle initialized with `policy`.
    #[must_use]
    pub fn new(policy: Option<WorkspaceAccessPolicy>) -> Self {
        Self {
            state: Arc::new(RwLock::new(policy)),
        }
    }

    /// Returns a point-in-time snapshot of the active policy, or `None` in
    /// unrestricted host mode.
    #[must_use]
    pub fn snapshot(&self) -> Option<WorkspaceAccessPolicy> {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Returns whether workspace sandbox restrictions are currently active.
    #[must_use]
    pub fn is_restricted(&self) -> bool {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// Atomically replaces the active policy.
    pub fn replace(&self, policy: Option<WorkspaceAccessPolicy>) {
        *self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = policy;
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
    /// `ReadOnly` write ceiling, or read-only workspace) and cannot be
    /// escalated by runtime approval.
    Deny,
}

/// Single-source-of-truth filesystem allowlist evaluated by in-process file
/// tools (`read_file`, `apply_patch`) and mirrored into OS sandbox backends.
///
/// The workspace root, configured trusted paths, built-in development baseline,
/// Merry product roots, and live session-approved grants all flow through this
/// policy. Hard-denied secret directories (such as Merry's `providers/`
/// credentials) stay enforced by [`merry_core::HostPathPolicy`].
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

    /// Returns the workspace root path.
    #[must_use]
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Evaluates read access for `path` under the current policy, live session
    /// grants, and optional single-action `once_grants`.
    #[must_use]
    pub fn evaluate_read(&self, path: &Path, once_grants: &[PathAccessRule]) -> PathAccessDecision {
        self.evaluate(path, PathAccess::ReadOnly, once_grants)
    }

    /// Evaluates write access for `path` under the current policy, live session
    /// grants, and optional single-action `once_grants`.
    #[must_use]
    pub fn evaluate_write(
        &self,
        path: &Path,
        once_grants: &[PathAccessRule],
    ) -> PathAccessDecision {
        self.evaluate(path, PathAccess::ReadWrite, once_grants)
    }

    fn evaluate(
        &self,
        path: &Path,
        requested: PathAccess,
        once_grants: &[PathAccessRule],
    ) -> PathAccessDecision {
        if requested == PathAccess::Deny {
            return PathAccessDecision::Deny;
        }
        let lexical = normalize_path_lexically(path);
        let resolved = resolve_path_with_existing_ancestor(&lexical);
        let in_workspace = self.is_in_workspace(&resolved);

        // User-configured hard ceilings (`TrustedGlobalConfig` `Deny` or
        // `ReadOnly` write ceilings) always return `Deny` so callers fail
        // closed without prompting or attempting escalation.
        if self.has_user_hard_ceiling(&resolved, requested, in_workspace) {
            return PathAccessDecision::Deny;
        }

        // Merry built-in product protections (`ProductPrivate` credentials and
        // `ProductReadOnly` config/state writes) never hard-deny: they require
        // an explicit single-action approval (`once_grants`) so the user always
        // retains final control while preventing accidental or broad-grant access.
        if self.requires_built_in_product_review(&resolved, requested) {
            return if rules_cover_path(once_grants.iter(), &resolved, requested) {
                PathAccessDecision::Allow
            } else {
                PathAccessDecision::RequireReview
            };
        }

        // Only the resolved canonical target determines workspace membership:
        // a symlink placed inside the workspace pointing outside must never
        // inherit workspace access.
        if in_workspace {
            return match requested {
                PathAccess::ReadOnly => PathAccessDecision::Allow,
                PathAccess::ReadWrite if self.workspace_writable => PathAccessDecision::Allow,
                PathAccess::ReadWrite | PathAccess::Deny => PathAccessDecision::Deny,
            };
        }

        let session_snapshot = self
            .session_permissions
            .as_ref()
            .and_then(|view| view.snapshot().ok());
        let session_rules = session_snapshot
            .as_ref()
            .map(crate::ProcessSessionPermissionSnapshot::path_rules)
            .unwrap_or(&[]);

        let combined_rules = self
            .static_rules
            .iter()
            .chain(once_grants.iter())
            .chain(session_rules.iter());
        if rules_cover_path(combined_rules, &resolved, requested) {
            PathAccessDecision::Allow
        } else {
            PathAccessDecision::RequireReview
        }
    }

    fn has_user_hard_ceiling(
        &self,
        resolved: &Path,
        requested: PathAccess,
        in_workspace: bool,
    ) -> bool {
        // Explicit user-configured `Deny` blocks `resolved` unless a strictly
        // deeper `ProductReadOnly` rule explicitly allows read access (matching
        // `merry-process::effective_deny_rule`).
        let deepest_user_deny_depth = self
            .static_rules
            .iter()
            .filter(|rule| {
                rule.access() == PathAccess::Deny
                    && rule.source() == PathAccessRuleSource::TrustedGlobalConfig
            })
            .filter_map(|rule| {
                let rule_resolved = resolve_rule_path(rule.path());
                path_within(resolved, &rule_resolved).then(|| rule_resolved.components().count())
            })
            .max();
        if let Some(deny_depth) = deepest_user_deny_depth {
            let deeper_product_ro = requested == PathAccess::ReadOnly
                && self.static_rules.iter().any(|rule| {
                    rule.access() == PathAccess::ReadOnly
                        && rule.source() == PathAccessRuleSource::ProductReadOnly
                        && {
                            let rule_resolved = resolve_rule_path(rule.path());
                            path_within(resolved, &rule_resolved)
                                && rule_resolved.components().count() > deny_depth
                        }
                });
            if !deeper_product_ro {
                return true;
            }
        }

        // Trusted global `ReadOnly` rules act as a hard write ceiling that
        // session/once grants cannot escalate, unless a strictly deeper
        // writable workspace or trusted global `ReadWrite` rule overrides it.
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
                    return true;
                }
            }
        }

        false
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
                let deeper_writable = self.static_rules.iter().any(|rule| {
                    rule.access() == PathAccess::ReadWrite
                        && matches!(
                            rule.source(),
                            PathAccessRuleSource::TrustedGlobalConfig
                                | PathAccessRuleSource::ProductConfig
                                | PathAccessRuleSource::DurableMemory
                        )
                        && {
                            let rule_resolved = resolve_rule_path(rule.path());
                            path_within(resolved, &rule_resolved)
                                && rule_resolved.components().count() > ro_depth
                        }
                });
                if !deeper_writable {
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

fn resolve_path_with_existing_ancestor(path: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        return merry_core::host_paths::simplify_verbatim_path(&canonical);
    }
    let mut suffix = Vec::new();
    let mut current = path;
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
    path.to_path_buf()
}

fn normalize_path_lexically(path: &Path) -> PathBuf {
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
}
