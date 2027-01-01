use std::path::{Path, PathBuf};

use merry_runtime::{
    PathAccess, PathAccessRule, PermissionedAction, RequestedCapability, RequestedPathCapability,
    ToolPermissionRequirement,
};

use crate::{
    errors::{DomainError, ERROR_PATH_DENIED},
    path::ValidatedToolPath,
    state::{WorkspaceToolState, matches_any_scope_path},
};

use super::types::WorkspacePatchFile;

pub(super) fn ensure_not_denied_absolute_path(
    state: &WorkspaceToolState,
    path: &Path,
) -> Result<(), DomainError> {
    if !state.has_runtime_permission_review() && state.is_denied_for_write(path) {
        return Err(DomainError::new(
            ERROR_PATH_DENIED,
            "path is denied by Merry security policy",
        ));
    }
    Ok(())
}

pub(super) fn validate_patch_write_boundary(
    state: &WorkspaceToolState,
    path: &ValidatedToolPath,
) -> Result<(), DomainError> {
    let candidate = Path::new(path.display.as_str());
    if !state.has_runtime_permission_review()
        && candidate.is_absolute()
        && state.is_denied_for_write(candidate)
    {
        return Err(DomainError::new(
            ERROR_PATH_DENIED,
            "path is denied by Merry security policy",
        ));
    }
    // Scope patterns are root-relative, so a target outside the workspace root
    // has no scope spelling and cannot be authorized by a relative pattern.
    // That keeps a child agent inside the scope its parent gave it, which is a
    // deliberate narrowing rather than sandbox policy. An external governed
    // tree lives outside that root and is governed by its own write rules.
    if let Some(policy) = &state.external_tree_policy
        && candidate.is_absolute()
        && policy.governs_path(candidate)
    {
        return Ok(());
    }

    let scope_path = path.relative_spelling();

    if let Some(scope_path) = scope_path
        && matches_any_scope_path(scope_path, &state.forbidden_paths)
    {
        return Err(DomainError::new(
            ERROR_PATH_DENIED,
            "workspace patch path is forbidden by the child workspace scope",
        ));
    }

    let Some(write_scope) = &state.patch_write_scope else {
        return Ok(());
    };
    match scope_path {
        Some(scope_path) if matches_any_scope_path(scope_path, write_scope) => Ok(()),
        _ => {
            let message = if write_scope.is_empty() {
                "workspace patch path is outside the configured write scope; this write scope allows no workspace files"
            } else {
                "workspace patch path is outside the configured write scope"
            };
            Err(DomainError::new(ERROR_PATH_DENIED, message))
        }
    }
}

pub(super) fn collect_patch_write_permission_requirement(
    state: &WorkspaceToolState,
    files: &[WorkspacePatchFile],
    approved_path_grants: &[PathAccessRule],
) -> Result<Option<ToolPermissionRequirement>, DomainError> {
    if !state.has_runtime_permission_review() {
        return Ok(None);
    }
    let (mut missing_paths, mut requested, mut protected_target) = (Vec::new(), Vec::new(), false);
    for raw_path in files.iter().flat_map(WorkspacePatchFile::target_paths) {
        let Ok(relative) = state.validate_path_argument(raw_path) else {
            continue;
        };
        if validate_patch_write_boundary(state, &relative).is_err() {
            continue;
        }
        let candidate = match relative.relative_spelling() {
            Some(rel) => state.root.join(rel),
            None => PathBuf::from(&relative.display),
        };
        let eval = state.evaluate_write_access_policy(&candidate, approved_path_grants);
        match eval.decision {
            merry_runtime::PathAccessDecision::Allow => continue,
            merry_runtime::PathAccessDecision::Deny => {
                let message = match eval.denial_reason {
                    Some(merry_runtime::PathDenialReason::ReadOnlyWorkspace) => format!(
                        "patch target `{}` is blocked because the workspace is currently read-only",
                        candidate.display()
                    ),
                    _ => format!(
                        "patch target `{}` is denied by configured workspace access policy",
                        candidate.display()
                    ),
                };
                return Err(DomainError::new(ERROR_PATH_DENIED, message));
            }
            merry_runtime::PathAccessDecision::RequireReview => {
                protected_target |= eval.protected_target;
            }
        }
        let target = candidate.to_string_lossy().into_owned();
        if !missing_paths.contains(&target) {
            let cap = RequestedPathCapability::new(target.clone(), PathAccess::ReadWrite).map_err(
                |error| {
                    DomainError::new(
                        ERROR_PATH_DENIED,
                        format!(
                            "external patch target `{target}` is outside the active workspace access policy and cannot be requested for approval: {error}"
                        ),
                    )
                },
            )?;
            requested.push(RequestedCapability::Path(cap));
            missing_paths.push(target);
        }
    }
    if missing_paths.is_empty() {
        return Ok(None);
    }
    let reason = if protected_target {
        "apply_patch targeted Merry protected path"
    } else {
        "apply_patch targeted path(s) outside the active workspace access policy"
    };
    let mut requirement = ToolPermissionRequirement::new(
        PermissionedAction::FileWrite {
            paths: missing_paths,
        },
        requested,
        Some(reason.to_owned()),
    );
    if protected_target {
        requirement = requirement.with_protected_target();
    }
    Ok(Some(requirement))
}
