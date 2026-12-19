//! Resolution and opening of a validated tool path.
//!
//! Everything here touches the filesystem. A relative argument is walked below
//! each candidate root in order and a symlink component is refused, while an
//! absolute argument is used exactly as the caller named it. On Unix every open
//! also passes `O_NOFOLLOW`, so a symlink swapped into the leaf between
//! resolution and open cannot redirect the operation.

use std::{
    fs, io,
    path::{Component, Path, PathBuf},
};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

use crate::{
    errors::{
        DomainError, ERROR_FILE_ALREADY_EXISTS, ERROR_NOT_DIRECTORY, ERROR_PATH_DENIED,
        ERROR_READ_FAILED, ERROR_WRITE_FAILED,
    },
    state::WorkspaceToolState,
};

use super::validate::ValidatedToolPath;

/// Canonical filesystem path resolved for `read_file`, plus an optional
/// workspace-relative scope spelling when a skill symlink resolves back inside
/// the workspace root.
#[derive(Debug)]
pub(crate) struct ResolvedReadPath {
    pub(crate) canonical: PathBuf,
    pub(crate) workspace_scope_override: Option<String>,
}

/// Resolves a validated tool path to the file it names, when that file exists.
///
/// `roots` are the anchors a relative argument may resolve under, in order. An
/// absolute argument names exactly one path, so it is resolved as the caller
/// wrote it and can never land below a different, same-named anchor.
///
/// Every component below an anchor is walked with `symlink_metadata`, so a
/// path inside the workspace cannot be silently redirected through a link. An
/// absolute path is resolved by the operating system, and the leaf stays
/// protected because every open in this crate uses `O_NOFOLLOW`.
pub(crate) fn resolve_existing_path<'a>(
    path: &'a ValidatedToolPath,
    roots: impl IntoIterator<Item = &'a PathBuf>,
) -> Result<Option<PathBuf>, DomainError> {
    for (anchor, components) in path.anchors(roots) {
        if let Some(resolved) = walk_existing_path(&anchor, components, path.denies_symlinks())? {
            return Ok(Some(resolved));
        }
    }

    Ok(None)
}

/// Walks `components` below `anchor` and returns the path when it exists.
fn walk_existing_path(
    anchor: &Path,
    components: &[String],
    deny_symlinks: bool,
) -> Result<Option<PathBuf>, DomainError> {
    let mut current = anchor.to_path_buf();
    for component in components {
        current.push(component);
        let metadata = match fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => {
                return Err(DomainError::new(
                    ERROR_READ_FAILED,
                    "could not inspect workspace path",
                ));
            }
        };

        if deny_symlinks && metadata.file_type().is_symlink() {
            return Err(DomainError::new(
                ERROR_PATH_DENIED,
                "workspace path uses a symlink",
            ));
        }
    }

    Ok(Some(current))
}

/// Resolves a relative path below configured read-only resource roots,
/// following symlinks only when they land inside an authorized startup-snapshotted
/// skill target, a configured resource root, or the workspace root (with
/// workspace-relative scope enforcement preserved).
pub(crate) fn resolve_readonly_resource_relative(
    state: &WorkspaceToolState,
    path: &ValidatedToolPath,
) -> Result<Option<ResolvedReadPath>, DomainError> {
    let tail: PathBuf = path.components.iter().collect();
    for resource_root in &state.readonly_resource_roots {
        if let Some(resolved) = walk_readonly_resource_path(state, resource_root, &tail)? {
            return Ok(Some(resolved));
        }
    }
    Ok(None)
}

/// Resolves an absolute path when it falls under a configured read-only
/// resource root (lexical or canonical) or a startup-snapshotted external skill
/// symlink target.
///
/// Returns `Ok(None)` when `abs_path` is not anchored under any configured
/// resource root or symlink target, `Ok(Some(None))` when anchored but missing,
/// and `Ok(Some(Some(found)))` when resolved and authorized.
pub(crate) fn resolve_readonly_resource_absolute(
    state: &WorkspaceToolState,
    abs_path: &Path,
) -> Result<Option<Option<ResolvedReadPath>>, DomainError> {
    if state.readonly_resource_roots.is_empty()
        && state.readonly_resource_symlink_targets.is_empty()
    {
        return Ok(None);
    }
    let lexical_match = state
        .readonly_resource_roots
        .iter()
        .chain(&state.readonly_resource_symlink_targets)
        .map(|root| (root.as_path(), root.as_path()))
        .chain(
            state
                .readonly_resource_roots_lexical
                .iter()
                .map(|(lex, canon)| (lex.as_path(), canon.as_path())),
        )
        .filter_map(|(prefix, canon)| {
            abs_path
                .strip_prefix(prefix)
                .ok()
                .map(|tail| (prefix.components().count(), canon, tail.to_path_buf()))
        })
        .max_by_key(|(depth, _, _)| *depth)
        .map(|(_, canon, tail)| (canon, tail));
    let Some((anchor, tail)) =
        lexical_match.or_else(|| find_canonical_resource_anchor(state, abs_path))
    else {
        return Ok(None);
    };
    walk_readonly_resource_path(state, anchor, &tail).map(Some)
}

fn find_canonical_resource_anchor<'a>(
    state: &'a WorkspaceToolState,
    abs_path: &Path,
) -> Option<(&'a Path, PathBuf)> {
    let mut prefix = PathBuf::new();
    let mut iter = abs_path.components();
    while let Some(comp) = iter.next() {
        prefix.push(comp);
        if !matches!(comp, Component::Normal(_)) {
            continue;
        }
        let Ok(canon) = fs::canonicalize(&prefix) else {
            return None;
        };
        let mut anchors = state
            .readonly_resource_roots
            .iter()
            .chain(&state.readonly_resource_symlink_targets);
        if let Some(anchor) = anchors.find(|anchor| anchor.as_path() == canon.as_path()) {
            return Some((anchor.as_path(), iter.as_path().to_path_buf()));
        }
        let could_match_deeper = state
            .readonly_resource_roots
            .iter()
            .chain(&state.readonly_resource_symlink_targets)
            .any(|anchor| anchor.starts_with(&canon));
        if !could_match_deeper {
            return None;
        }
    }
    None
}

fn canonicalize_optional(path: &Path) -> Result<Option<PathBuf>, DomainError> {
    match fs::canonicalize(path) {
        Ok(canonical) => Ok(Some(canonical)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(DomainError::new(
            ERROR_READ_FAILED,
            "could not inspect workspace path",
        )),
    }
}

fn walk_readonly_resource_path(
    state: &WorkspaceToolState,
    anchor: &Path,
    tail: &Path,
) -> Result<Option<ResolvedReadPath>, DomainError> {
    let mut current = anchor.to_path_buf();
    let mut saw_symlink = false;
    let mut walked_any = false;
    for component in tail.components() {
        let part = match component {
            Component::Normal(part) => part,
            Component::CurDir => continue,
            _ => {
                return Err(DomainError::new(
                    ERROR_PATH_DENIED,
                    "workspace path uses a disallowed path segment",
                ));
            }
        };
        walked_any = true;
        current.push(part);
        if !saw_symlink {
            match fs::symlink_metadata(&current) {
                Ok(meta) => saw_symlink = meta.file_type().is_symlink(),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(_) => {
                    return Err(DomainError::new(
                        ERROR_READ_FAILED,
                        "could not inspect workspace path",
                    ));
                }
            }
        }
    }
    if !saw_symlink {
        if !walked_any {
            return canonicalize_optional(&current)?
                .map(|c| authorize_skill_canonical_target(state, c))
                .transpose();
        }
        return Ok(Some(ResolvedReadPath {
            canonical: current,
            workspace_scope_override: None,
        }));
    }
    match canonicalize_optional(&current)? {
        Some(canonical) => authorize_skill_canonical_target(state, canonical).map(Some),
        None => {
            let ancestor = merry_core::host_paths::resolve_path_with_existing_ancestor(&current);
            authorize_skill_canonical_target(state, ancestor)?;
            Ok(None)
        }
    }
}

fn authorize_skill_canonical_target(
    state: &WorkspaceToolState,
    canonical: PathBuf,
) -> Result<ResolvedReadPath, DomainError> {
    if state.is_denied_for_read(&canonical) {
        return Err(DomainError::new(
            ERROR_PATH_DENIED,
            "path is denied by Merry security policy",
        ));
    }
    if let Ok(rel) = canonical.strip_prefix(&state.root) {
        let rel_str = rel
            .to_str()
            .ok_or_else(|| DomainError::new(ERROR_PATH_DENIED, "workspace path must be UTF-8"))?;
        let workspace_scope_override = Some(if rel_str.is_empty() {
            ".".to_owned()
        } else {
            rel_str.replace('\\', "/")
        });
        return Ok(ResolvedReadPath {
            canonical,
            workspace_scope_override,
        });
    }
    if state.is_readonly_resource_path(&canonical) {
        return Ok(ResolvedReadPath {
            canonical,
            workspace_scope_override: None,
        });
    }
    Err(DomainError::new(
        ERROR_PATH_DENIED,
        "workspace path uses an unauthorized symlink",
    ))
}

#[derive(Debug)]
pub(crate) enum NewWorkspacePath {
    /// The target path is free; parent directories may still need creating.
    Missing(PathBuf),
    /// The target path already exists, so creation must not proceed.
    Existing,
}

/// Resolves the file a validated tool path would create.
///
/// `roots` are the anchors a relative argument may resolve under, in order. An
/// absolute argument names exactly one path. A path that exists already reports
/// [`NewWorkspacePath::Existing`], and a path whose parent directories are
/// still missing reports [`NewWorkspacePath::Missing`] because the caller
/// creates those parents when it writes.
pub(crate) fn resolve_new_file_path<'a>(
    path: &'a ValidatedToolPath,
    roots: impl IntoIterator<Item = &'a PathBuf>,
) -> Result<NewWorkspacePath, DomainError> {
    for (anchor, components) in path.anchors(roots) {
        if let Some(outcome) = walk_new_path(&anchor, components, path.denies_symlinks())? {
            return Ok(outcome);
        }
    }

    Err(DomainError::new(
        ERROR_READ_FAILED,
        "could not resolve workspace file path",
    ))
}

/// Walks `components` below `anchor` to find whether a new file can be created.
fn walk_new_path(
    anchor: &Path,
    components: &[String],
    deny_symlinks: bool,
) -> Result<Option<NewWorkspacePath>, DomainError> {
    let last_index = components.len().saturating_sub(1);
    // A missing component does not change the target: the file to create is
    // still the last component, and the caller creates the missing parent
    // directories when it writes.
    let target = components
        .iter()
        .fold(anchor.to_path_buf(), |mut path, component| {
            path.push(component);
            path
        });
    let mut current = anchor.to_path_buf();

    for (index, component) in components.iter().enumerate() {
        current.push(component);
        let metadata = match fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Some(NewWorkspacePath::Missing(target)));
            }
            Err(_) => {
                return Err(DomainError::new(
                    ERROR_READ_FAILED,
                    "could not inspect workspace path",
                ));
            }
        };

        if deny_symlinks && metadata.file_type().is_symlink() {
            return Err(DomainError::new(
                ERROR_PATH_DENIED,
                "workspace path uses a symlink",
            ));
        }
        if index < last_index && !metadata.is_dir() {
            return Err(DomainError::new(
                ERROR_NOT_DIRECTORY,
                "workspace path parent is not a directory",
            ));
        }
        if index == last_index {
            return Ok(Some(NewWorkspacePath::Existing));
        }
    }

    Ok(None)
}

/// Opens an existing file for reading.
pub(crate) fn open_file_for_read(path: &Path) -> Result<fs::File, DomainError> {
    open_file_for_read_impl(path).map_err(|error| {
        if is_symlink_open_error(&error) {
            DomainError::new(ERROR_PATH_DENIED, "workspace path uses a symlink")
        } else {
            DomainError::new(ERROR_READ_FAILED, "could not open workspace file")
        }
    })
}

/// Opens an existing file for an in-place patch.
pub(crate) fn open_file_for_patch(path: &Path) -> Result<fs::File, DomainError> {
    open_file_for_patch_impl(path).map_err(|error| {
        if is_symlink_open_error(&error) {
            DomainError::new(ERROR_PATH_DENIED, "workspace path uses a symlink")
        } else {
            DomainError::new(
                ERROR_WRITE_FAILED,
                "could not open workspace file for patching",
            )
        }
    })
}

/// Creates a patch target, creating its missing parent directories first.
pub(crate) fn open_file_for_patch_create_new(path: &Path) -> Result<fs::File, DomainError> {
    create_patch_parent_directories(path)?;
    open_file_for_patch_create_new_impl(path).map_err(|error| {
        if is_symlink_open_error(&error) {
            DomainError::new(ERROR_PATH_DENIED, "workspace path uses a symlink")
        } else if error.kind() == io::ErrorKind::AlreadyExists {
            DomainError::new(ERROR_FILE_ALREADY_EXISTS, "workspace file already exists")
        } else {
            DomainError::new(ERROR_WRITE_FAILED, "could not create workspace file")
        }
    })
}

/// Creates the parent directories of a patch target, one component at a time.
///
/// Each component is created explicitly and inspected before the next one, so a
/// symlink cannot be used to make `create_new` write outside the intended
/// directory tree.
fn create_patch_parent_directories(path: &Path) -> Result<(), DomainError> {
    let parent = path.parent().ok_or_else(|| {
        DomainError::new(
            ERROR_WRITE_FAILED,
            "could not determine workspace file parent directory",
        )
    })?;
    let mut current = PathBuf::new();

    for component in parent.components() {
        current.push(component);
        if matches!(
            component,
            std::path::Component::Prefix(_) | std::path::Component::RootDir
        ) {
            continue;
        }
        match fs::symlink_metadata(&current) {
            Ok(metadata) => validate_patch_parent_metadata(&metadata)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match fs::create_dir(&current) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        let metadata = fs::symlink_metadata(&current).map_err(|_| {
                            DomainError::new(
                                ERROR_WRITE_FAILED,
                                "could not inspect workspace file parent directory",
                            )
                        })?;
                        validate_patch_parent_metadata(&metadata)?;
                    }
                    Err(_) => {
                        return Err(DomainError::new(
                            ERROR_WRITE_FAILED,
                            "could not create workspace file parent directories",
                        ));
                    }
                }
            }
            Err(_) => {
                return Err(DomainError::new(
                    ERROR_WRITE_FAILED,
                    "could not inspect workspace file parent directory",
                ));
            }
        }
    }

    Ok(())
}

fn validate_patch_parent_metadata(metadata: &fs::Metadata) -> Result<(), DomainError> {
    if metadata.file_type().is_symlink() {
        return Err(DomainError::new(
            ERROR_PATH_DENIED,
            "workspace path uses a symlink",
        ));
    }
    if !metadata.is_dir() {
        return Err(DomainError::new(
            ERROR_NOT_DIRECTORY,
            "workspace file parent is not a directory",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn open_file_for_read_impl(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    options.open(path)
}

#[cfg(not(unix))]
fn open_file_for_read_impl(path: &Path) -> io::Result<fs::File> {
    fs::File::open(path)
}

#[cfg(unix)]
fn open_file_for_patch_impl(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(false)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW);
    options.open(path)
}

#[cfg(not(unix))]
fn open_file_for_patch_impl(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(false)
        .truncate(false)
        .open(path)
}

#[cfg(unix)]
fn open_file_for_patch_create_new_impl(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW);
    options.open(path)
}

#[cfg(not(unix))]
fn open_file_for_patch_create_new_impl(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
}

#[cfg(unix)]
fn is_symlink_open_error(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::ELOOP)
}

#[cfg(not(unix))]
fn is_symlink_open_error(_: &io::Error) -> bool {
    false
}
