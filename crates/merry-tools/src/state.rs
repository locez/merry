use std::{
    collections::BTreeSet,
    fs,
    path::{Component, PathBuf},
    sync::Arc,
};

use merry_core::HostPathPolicy;
use merry_runtime::{
    LivePolicyHandle, PathAccess, PathAccessDecision, PathAccessRule, PathEvaluation,
    PermissionedAction, RequestedCapability, RequestedPathCapability, ToolPermissionRequirement,
    normalize_path_lexically, once_grants_cover_path, resolve_path_with_existing_ancestor,
};

use crate::{
    config::{WorkspaceToolConfigError, WorkspaceToolLimits, WorkspaceToolsConfig},
    errors::{DomainError, ERROR_PATH_DENIED},
    external_tree::ExternalTreePolicy,
    path::ValidatedToolPath,
};

#[derive(Debug)]
pub(crate) struct WorkspaceToolState {
    pub(crate) root: PathBuf,
    pub(crate) default_working_dir: Option<Vec<String>>,
    pub(crate) readonly_resource_roots: Vec<PathBuf>,
    pub(crate) readonly_resource_roots_lexical: Vec<(PathBuf, PathBuf)>,
    pub(crate) readonly_resource_symlink_targets: Vec<PathBuf>,
    pub(crate) limits: WorkspaceToolLimits,
    pub(crate) read_scope: Option<Vec<String>>,
    pub(crate) patch_write_scope: Option<Vec<String>>,
    pub(crate) read_forbidden_paths: Vec<String>,
    pub(crate) forbidden_paths: Vec<String>,
    pub(crate) host_path_policy: HostPathPolicy,
    pub(crate) access_policy: Option<LivePolicyHandle>,
    pub(crate) external_tree_policy: Option<Arc<dyn ExternalTreePolicy>>,
}

/// Outcome returned when `read_file` checks [`LivePolicyHandle`].
pub(crate) enum ReadAccessPolicyError {
    /// Hard-denied by a static policy ceiling or non-requestable path.
    Denied(DomainError),
    /// Outside current grants; runtime must review before retrying.
    PermissionRequired(Box<ToolPermissionRequirement>),
}

impl WorkspaceToolState {
    pub(crate) fn new(config: WorkspaceToolsConfig) -> Result<Self, WorkspaceToolConfigError> {
        validate_limits(&config.limits)?;

        let root = canonical_root(config.root)?;
        let default_working_dir = config
            .default_working_dir
            .map(|dir| validate_default_working_dir(&root, dir))
            .transpose()?
            .flatten();
        let mut readonly_resource_roots = Vec::with_capacity(config.readonly_resource_roots.len());
        let mut readonly_resource_roots_lexical = Vec::new();
        let mut push_lexical_alias = |alias: PathBuf, canonical: &PathBuf| {
            if alias != *canonical
                && !readonly_resource_roots_lexical
                    .iter()
                    .any(|(existing, _)| existing == &alias)
            {
                readonly_resource_roots_lexical.push((alias, canonical.clone()));
            }
        };
        for resource_root in config.readonly_resource_roots {
            if let Some(canonical) = canonical_optional_root(resource_root.clone())?
                && canonical != root
            {
                if !readonly_resource_roots.contains(&canonical) {
                    readonly_resource_roots.push(canonical.clone());
                }
                if resource_root.is_absolute() {
                    push_lexical_alias(normalize_path_lexically(&resource_root), &canonical);
                    if let (Some(parent), Some(name)) =
                        (resource_root.parent(), resource_root.file_name())
                        && let Ok(canonical_parent) = fs::canonicalize(parent)
                    {
                        push_lexical_alias(canonical_parent.join(name), &canonical);
                    }
                }
            }
        }

        let read_scope = match config.read_scope {
            Some(paths) => Some(normalize_scope_paths(paths)?),
            None => None,
        };
        let patch_write_scope = match config.patch_write_scope {
            Some(paths) => Some(normalize_scope_paths(paths)?),
            None => None,
        };
        let read_forbidden_paths = normalize_scope_paths(config.forbidden_paths)?;
        let mut forbidden_paths = read_forbidden_paths.clone();
        for path in normalize_scope_paths(config.write_forbidden_paths)? {
            if !forbidden_paths.iter().any(|existing| existing == &path) {
                forbidden_paths.push(path);
            }
        }
        let writable_product_roots = config
            .host_path_policy
            .product_writable_config()
            .iter()
            .cloned()
            .chain(
                config
                    .host_path_policy
                    .durable_memory_root()
                    .map(PathBuf::from),
            )
            .chain(
                config
                    .external_tree_policy
                    .as_ref()
                    .map(|policy| policy.root().to_path_buf()),
            );
        let host_path_policy = HostPathPolicy::new()
            .with_denied(normalize_host_paths(
                config.host_path_policy.denied().iter().cloned(),
            ))
            .with_product_readonly(normalize_host_paths(
                config.host_path_policy.product_readonly().iter().cloned(),
            ))
            .with_product_writable_config(normalize_host_paths(writable_product_roots));

        // Drop targets that are denied or fall inside `root` so opening a
        // user's own skills repo as the workspace preserves child `read_scope`
        // and `read_forbidden_paths`.
        let mut readonly_resource_symlink_targets = Vec::new();
        for target in config.readonly_resource_symlink_targets {
            let Ok(canonical) = fs::canonicalize(&target) else {
                continue;
            };
            if canonical.starts_with(&root) || host_path_policy.is_denied_for_read(&canonical) {
                continue;
            }
            if !readonly_resource_symlink_targets.contains(&canonical) {
                readonly_resource_symlink_targets.push(canonical);
            }
        }

        Ok(Self {
            root,
            default_working_dir,
            readonly_resource_roots,
            readonly_resource_roots_lexical,
            readonly_resource_symlink_targets,
            limits: config.limits,
            read_scope,
            patch_write_scope,
            read_forbidden_paths,
            forbidden_paths,
            host_path_policy,
            access_policy: config.access_policy,
            external_tree_policy: config.external_tree_policy,
        })
    }

    pub(crate) fn validate_path_argument(
        &self,
        raw_path: &str,
    ) -> Result<ValidatedToolPath, crate::errors::PathValidationError> {
        crate::path::validate_workspace_path_argument(
            raw_path,
            &self.root,
            self.default_working_dir.as_deref(),
        )
    }

    /// Returns whether `path` is denied for reads by Merry's host path policy.
    ///
    /// Checks both lexical and existing-ancestor canonical forms against the
    /// pre-normalized `host_path_policy` built in [`Self::new`], avoiding
    /// per-read policy cloning or repeated prefix canonicalization.
    pub(crate) fn is_denied_for_read(&self, path: &std::path::Path) -> bool {
        if self.host_path_policy.denied().is_empty() {
            return false;
        }
        let lexical = normalize_path_lexically(path);
        if self.host_path_policy.is_denied_for_read(&lexical) {
            return true;
        }
        let resolved = resolve_path_with_existing_ancestor(&lexical);
        resolved != lexical && self.host_path_policy.is_denied_for_read(&resolved)
    }

    /// Returns whether Merry's `product_readonly` protection (`config.toml`,
    /// `state/`) is active.
    ///
    /// Active when running under a workspace sandbox (or standalone tools
    /// without a live access policy), and relaxed in unrestricted `--sandbox
    /// off` mode so users can edit `config.toml` directly while `providers/`
    /// secrets remain hard-denied.
    fn enforce_product_readonly(&self) -> bool {
        self.access_policy
            .as_ref()
            .is_none_or(LivePolicyHandle::is_restricted)
    }

    /// Returns whether `path` is denied for writes by Merry's host path policy.
    ///
    /// Denied secret paths (`providers/`, `MERRY_API_KEY_FILE`) are always
    /// non-writable; read-only product paths (`config.toml`, `state/`) are
    /// non-writable while workspace sandbox restrictions are active.
    pub(crate) fn is_denied_for_write(&self, path: &std::path::Path) -> bool {
        if !self.enforce_product_readonly() {
            return self.is_denied_for_read(path);
        }
        if self.host_path_policy.denied().is_empty()
            && self.host_path_policy.product_readonly().is_empty()
        {
            return false;
        }
        let lexical = normalize_path_lexically(path);
        let resolved = resolve_path_with_existing_ancestor(&lexical);
        self.host_path_policy.is_denied_for_write(&lexical)
            || self.host_path_policy.is_denied_for_write(&resolved)
    }

    /// Returns whether `path` falls inside an effective Merry-owned read-only
    /// product tree (such as `$XDG_STATE_HOME/merry`).
    pub(crate) fn is_readonly_product_path(&self, path: &std::path::Path) -> bool {
        if !self.enforce_product_readonly() || self.host_path_policy.product_readonly().is_empty() {
            return false;
        }
        let lexical = normalize_path_lexically(path);
        let resolved = resolve_path_with_existing_ancestor(&lexical);
        self.host_path_policy.is_product_readonly(&lexical)
            && self.host_path_policy.is_product_readonly(&resolved)
    }

    /// Returns whether `resolved` belongs to a configured read-only resource
    /// root or a startup-snapshotted external skill symlink target.
    pub(crate) fn is_readonly_resource_path(&self, resolved: &std::path::Path) -> bool {
        self.readonly_resource_roots
            .iter()
            .chain(self.readonly_resource_symlink_targets.iter())
            .any(|root| crate::path::strip_path_prefix(resolved, root).is_some())
    }

    /// Returns whether this tool state is wired to a runtime permission review
    /// flow (versus standalone `WorkspaceTools` unit usage).
    pub(crate) fn has_runtime_permission_review(&self) -> bool {
        self.access_policy.is_some()
    }

    /// Returns whether any single-action grant in `once_grants` directly covers
    /// `path` with at least `requested` access.
    pub(crate) fn once_grants_cover(
        &self,
        once_grants: &[PathAccessRule],
        path: &std::path::Path,
        requested: PathAccess,
    ) -> bool {
        once_grants_cover_path(once_grants, path, requested)
    }

    /// Returns whether `path` is hard-denied for reads before touching the
    /// filesystem (avoiding existence probing on denied external paths).
    pub(crate) fn is_hard_denied_for_read(
        &self,
        path: &std::path::Path,
        once_grants: &[PathAccessRule],
    ) -> bool {
        if !self.has_runtime_permission_review() {
            return self.is_denied_for_read(path);
        }
        let Some(live) = self.access_policy.as_ref() else {
            return false;
        };
        live.evaluate_read(path, once_grants).decision == PathAccessDecision::Deny
    }

    /// Evaluates whether `resolved` is authorized for read access under the
    /// unified [`LivePolicyHandle`], returning either a hard denial or
    /// a [`ToolPermissionRequirement`] for runtime review.
    ///
    /// Hard user ceilings (`Deny`) are evaluated first so `HostPathPolicy`
    /// never shadows an explicit user `TrustedGlobalConfig` deny ceiling.
    pub(crate) fn authorize_read_access_policy(
        &self,
        resolved: &std::path::Path,
        once_grants: &[PathAccessRule],
    ) -> Result<(), ReadAccessPolicyError> {
        let Some(live) = self.access_policy.as_ref() else {
            return Ok(());
        };
        let eval = live.evaluate_read(resolved, once_grants);
        if eval.decision == PathAccessDecision::Deny {
            return Err(ReadAccessPolicyError::Denied(DomainError::new(
                ERROR_PATH_DENIED,
                "path is denied by configured workspace access policy",
            )));
        }
        if eval.protected_target || self.is_denied_for_read(resolved) {
            if eval.decision == PathAccessDecision::Allow
                && self.once_grants_cover(once_grants, resolved, PathAccess::ReadOnly)
            {
                return Ok(());
            }
            if !eval.protected_target
                && self.once_grants_cover(once_grants, resolved, PathAccess::ReadOnly)
            {
                return Ok(());
            }
            return Err(build_read_permission_requirement(
                resolved,
                "read_file targeted Merry protected credentials path",
                true,
            ));
        }
        if eval.decision == PathAccessDecision::Allow {
            return Ok(());
        }
        if self.is_readonly_product_path(resolved)
            || self.is_readonly_resource_path(resolved)
            || self
                .external_tree_policy
                .as_ref()
                .is_some_and(|tree| tree.governs_path(resolved))
        {
            return Ok(());
        }
        Err(build_read_permission_requirement(
            resolved,
            "read_file targeted a path outside the active workspace access policy",
            false,
        ))
    }

    /// Evaluates whether `resolved` is authorized for write access under the
    /// unified [`LivePolicyHandle`].
    ///
    /// Hard user ceilings (`Deny`) and read-only workspace boundaries are
    /// evaluated first, followed by built-in protected paths (`protected_target`),
    /// then governed external trees and writable product config roots.
    pub(crate) fn evaluate_write_access_policy(
        &self,
        resolved: &std::path::Path,
        once_grants: &[PathAccessRule],
    ) -> PathEvaluation {
        let Some(live) = self.access_policy.as_ref() else {
            return PathEvaluation {
                decision: PathAccessDecision::Allow,
                protected_target: false,
                git_metadata: merry_runtime::is_git_metadata_path(resolved),
                denial_reason: None,
            };
        };
        let eval = live.evaluate_write(resolved, once_grants);
        if eval.decision == PathAccessDecision::Deny {
            return eval;
        }
        if eval.protected_target || self.is_denied_for_write(resolved) {
            let allowed = self.once_grants_cover(once_grants, resolved, PathAccess::ReadWrite);
            return PathEvaluation {
                decision: if allowed {
                    PathAccessDecision::Allow
                } else {
                    PathAccessDecision::RequireReview
                },
                protected_target: true,
                git_metadata: eval.git_metadata,
                denial_reason: None,
            };
        }
        if eval.decision == PathAccessDecision::Allow {
            return eval;
        }
        if self
            .external_tree_policy
            .as_ref()
            .is_some_and(|tree| tree.governs_path(resolved))
            || self
                .host_path_policy
                .product_writable_config()
                .iter()
                .any(|root| resolved.starts_with(root))
        {
            return PathEvaluation {
                decision: PathAccessDecision::Allow,
                protected_target: false,
                git_metadata: eval.git_metadata,
                denial_reason: None,
            };
        }
        eval
    }

    /// Validates that a resolved path is permitted by read security boundaries.
    pub(crate) fn validate_read_boundary(
        &self,
        path: &ValidatedToolPath,
        resolved: &std::path::Path,
        scope_override: Option<&str>,
    ) -> Result<(), DomainError> {
        if !self.has_runtime_permission_review() && self.is_denied_for_read(resolved) {
            return Err(DomainError::new(
                ERROR_PATH_DENIED,
                "path is denied by Merry security policy",
            ));
        }
        if self.is_readonly_product_path(resolved) {
            return Ok(());
        }
        if self.is_readonly_resource_path(resolved) {
            return Ok(());
        }
        if let Some(policy) = &self.external_tree_policy
            && policy.governs_path(resolved)
        {
            return Ok(());
        }

        let scope_path = scope_override.or_else(|| path.relative_spelling());
        if let Some(scope_path) = scope_path
            && matches_any_scope_path(scope_path, &self.read_forbidden_paths)
        {
            return Err(DomainError::new(
                ERROR_PATH_DENIED,
                "workspace read path is forbidden by the child workspace scope",
            ));
        }

        let Some(read_scope) = &self.read_scope else {
            return Ok(());
        };
        match scope_path {
            Some(scope_path) if matches_any_scope_path(scope_path, read_scope) => Ok(()),
            _ => {
                let message = if read_scope.is_empty() {
                    "workspace read path is outside the configured read scope; this read scope allows no workspace files"
                } else {
                    "workspace read path is outside the configured read scope"
                };
                Err(DomainError::new(ERROR_PATH_DENIED, message))
            }
        }
    }
}

/// Canonicalizes a required workspace root.
fn canonical_root(root: PathBuf) -> Result<PathBuf, WorkspaceToolConfigError> {
    if !root.exists() {
        return Err(WorkspaceToolConfigError::RootNotFound { root });
    }

    let canonical =
        fs::canonicalize(&root).map_err(|source| WorkspaceToolConfigError::RootCanonicalize {
            root: root.clone(),
            source,
        })?;

    if !canonical.is_dir() {
        return Err(WorkspaceToolConfigError::RootNotDirectory { root });
    }

    Ok(canonical)
}

/// Validates an optional workspace-relative `default_working_dir` against the
/// canonical workspace root via the shared `merry-core` validator.
fn validate_default_working_dir(
    canonical_root: &std::path::Path,
    working_dir: PathBuf,
) -> Result<Option<Vec<String>>, WorkspaceToolConfigError> {
    merry_core::host_paths::validate_workspace_relative_working_dir(canonical_root, &working_dir)
        .map_err(
            |reason| WorkspaceToolConfigError::InvalidDefaultWorkingDir {
                path: working_dir,
                reason,
            },
        )
}

/// Canonicalizes an optional read-only resource root.
///
/// Resource roots are optional configuration, so a missing or non-directory
/// entry is skipped instead of failing the whole tool set. A root that exists
/// but cannot be canonicalized is still an error.
fn canonical_optional_root(root: PathBuf) -> Result<Option<PathBuf>, WorkspaceToolConfigError> {
    match canonical_root(root) {
        Ok(canonical) => Ok(Some(canonical)),
        Err(WorkspaceToolConfigError::RootNotFound { .. })
        | Err(WorkspaceToolConfigError::RootNotDirectory { .. }) => Ok(None),
        Err(error) => Err(error),
    }
}

fn normalize_scope_paths(paths: Vec<PathBuf>) -> Result<Vec<String>, WorkspaceToolConfigError> {
    let paths = paths
        .into_iter()
        .map(normalize_scope_path)
        .collect::<Result<BTreeSet<_>, _>>()?;
    Ok(paths.into_iter().collect())
}

fn normalize_scope_path(path: PathBuf) -> Result<String, WorkspaceToolConfigError> {
    let Some(path_text) = path.to_str() else {
        return Err(WorkspaceToolConfigError::InvalidScopePath { path });
    };

    if path_text == "." {
        return Ok(String::new());
    }

    if path_text.is_empty()
        || path.is_absolute()
        || path_text.contains('\\')
        || path_text.chars().any(char::is_control)
        || path_text
            .split('/')
            .any(|segment| matches!(segment, "" | "." | ".."))
    {
        return Err(WorkspaceToolConfigError::InvalidScopePath { path });
    }

    let mut components = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(value) => {
                let Some(value) = value.to_str() else {
                    return Err(WorkspaceToolConfigError::InvalidScopePath { path });
                };
                components.push(value.to_owned());
            }
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => {
                return Err(WorkspaceToolConfigError::InvalidScopePath { path });
            }
        }
    }

    if components.is_empty() {
        return Err(WorkspaceToolConfigError::InvalidScopePath { path });
    }

    Ok(components.join("/"))
}

pub(crate) fn matches_any_scope_path(relative: &str, scope_paths: &[String]) -> bool {
    scope_paths
        .iter()
        .any(|scope_path| matches_scope_path(relative, scope_path))
}

fn matches_scope_path(relative: &str, scope_path: &str) -> bool {
    scope_path.is_empty()
        || relative == scope_path
        || relative
            .strip_prefix(scope_path)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

fn validate_limits(limits: &WorkspaceToolLimits) -> Result<(), WorkspaceToolConfigError> {
    for (name, value) in [
        ("max_read_bytes", limits.max_read_bytes),
        ("max_read_lines", limits.max_read_lines),
        ("max_write_bytes", limits.max_write_bytes),
        ("max_patch_bytes", limits.max_patch_bytes),
    ] {
        if value == 0 {
            return Err(WorkspaceToolConfigError::InvalidLimit { name });
        }
    }

    Ok(())
}

fn normalize_host_paths(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut normalized = BTreeSet::new();
    for path in paths {
        if !path.is_absolute() {
            continue;
        }
        let lexical = normalize_path_lexically(&path);
        let resolved = resolve_path_with_existing_ancestor(&lexical);
        normalized.insert(lexical);
        normalized.insert(resolved);
    }
    normalized.into_iter().collect()
}

fn build_read_permission_requirement(
    resolved: &std::path::Path,
    reason: &str,
    protected_target: bool,
) -> ReadAccessPolicyError {
    let target = resolved.to_string_lossy().into_owned();
    let capability = match RequestedPathCapability::new(target.clone(), PathAccess::ReadOnly) {
        Ok(cap) => RequestedCapability::Path(cap),
        Err(error) => {
            return ReadAccessPolicyError::Denied(DomainError::new(
                ERROR_PATH_DENIED,
                format!(
                    "external read target `{target}` is outside the active workspace access policy and cannot be requested for approval: {error}"
                ),
            ));
        }
    };
    let mut requirement = ToolPermissionRequirement::new(
        PermissionedAction::FileRead { path: target },
        vec![capability],
        Some(reason.to_owned()),
    );
    if protected_target {
        requirement = requirement.with_protected_target();
    }
    ReadAccessPolicyError::PermissionRequired(Box::new(requirement))
}
