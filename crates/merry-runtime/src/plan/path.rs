//! Shared Plan Mode workspace document path allowlist and safe disk reader.

use super::tracker::{MAX_PLAN_CONTENT_BYTES, PlanError};
use std::{
    fs::{self, File},
    io::{self, Read},
    path::{Component, Path},
};

const MAX_PLAN_PATH_BYTES: usize = 4096;
const MAX_PLAN_TITLE_BYTES: usize = 200;

/// Directory allowlist scope for safe workspace Markdown document reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkspaceDocScope {
    /// Plan Mode documents: `.merry/plans/**`.
    PlanMode,
    /// Plan Mode documents plus `.merry/handoffs/**`.
    PlanOrHandoff,
}

/// Typed errors returned when safely reading a workspace plan file from disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlanDiskReadError {
    InvalidPath(&'static str),
    WorkspaceUnavailable(String),
    SymlinkEscape,
    NotFound,
    NotRegularFile,
    TooLarge { actual: usize, maximum: usize },
    InvalidUtf8,
    EmptyContent,
    Io(String),
}

impl PlanDiskReadError {
    pub(crate) const fn code(&self) -> &'static str {
        match self {
            Self::InvalidPath(_) => "plan_invalid_file_path",
            Self::WorkspaceUnavailable(_) => "plan_workspace_unavailable",
            Self::SymlinkEscape => "plan_symlink_escape",
            Self::NotFound => "plan_file_not_found",
            Self::NotRegularFile => "plan_not_regular_file",
            Self::TooLarge { .. } => "plan_content_too_large",
            Self::InvalidUtf8 => "plan_invalid_utf8",
            Self::EmptyContent => "plan_empty_content",
            Self::Io(_) => "plan_read_failed",
        }
    }

    pub(crate) fn message(&self, rel_path: &str) -> String {
        match self {
            Self::InvalidPath(r) => format!("invalid plan file path `{rel_path}`: {r}"),
            Self::WorkspaceUnavailable(r) => {
                format!("workspace root is unavailable for reading `{rel_path}`: {r}")
            }
            Self::SymlinkEscape => format!(
                "refused to read `{rel_path}`: target resolves outside allowed workspace planning directories"
            ),
            Self::NotFound => format!(
                "plan file `{rel_path}` does not exist on disk; create it with `apply_patch` before calling `exit_plan_mode`"
            ),
            Self::NotRegularFile => format!("plan path `{rel_path}` is not a regular file"),
            Self::TooLarge { actual, maximum } => format!(
                "plan file `{rel_path}` exceeds maximum size of {maximum} bytes (got {actual})"
            ),
            Self::InvalidUtf8 => format!("plan file `{rel_path}` is not valid UTF-8"),
            Self::EmptyContent => format!(
                "plan file `{rel_path}` is empty; write your Markdown plan before calling `exit_plan_mode`"
            ),
            Self::Io(r) => format!("failed to read plan file `{rel_path}`: {r}"),
        }
    }
}

fn split_strict_workspace_relative(raw: &str) -> Result<Vec<&str>, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed != raw {
        return Err("path must not be blank or have surrounding whitespace");
    }
    if raw.len() > MAX_PLAN_PATH_BYTES {
        return Err("path exceeds maximum length");
    }
    if raw.chars().any(char::is_control) {
        return Err("path must not contain control characters");
    }
    if raw.contains('\\') {
        return Err("path must use `/` separators");
    }
    if Path::new(raw).is_absolute() || raw.starts_with('/') {
        return Err("path must be workspace-relative");
    }
    let candidate = raw.strip_prefix("./").unwrap_or(raw);
    if candidate.is_empty() {
        return Err("path must not be empty");
    }

    let mut parts = Vec::new();
    for segment in candidate.split('/') {
        match segment {
            "" => return Err("path must not contain empty segments"),
            ".." => return Err("path must not contain `..` traversal"),
            "." => return Err("path must not contain `.` segments"),
            _ => parts.push(segment),
        }
    }
    if matches!(
        Path::new(candidate).components().next(),
        Some(Component::RootDir | Component::Prefix(_))
    ) {
        return Err("path must be workspace-relative");
    }
    Ok(parts)
}

/// Validates a strictly workspace-relative Markdown document path under the
/// allowed directories for `scope`.
///
/// Rejects absolute paths, traversal (`..`), dot segments, backslashes,
/// control characters, non-`.md` files, and non-doc paths such as `AGENTS.md`,
/// `.merry/roles/**`, `.merry/prompts/**`, `.merry/config.toml`, `.env`, or
/// source code.
pub(crate) fn validate_workspace_doc_path(
    raw: &str,
    scope: WorkspaceDocScope,
) -> Result<String, &'static str> {
    let parts = split_strict_workspace_relative(raw)?;
    let file_name = match parts.as_slice() {
        [".merry", "plans", .., last] => *last,
        [".merry", "handoffs", .., last] if scope == WorkspaceDocScope::PlanOrHandoff => *last,
        _ => {
            return Err(match scope {
                WorkspaceDocScope::PlanMode => "path must live under `.merry/plans/`",
                WorkspaceDocScope::PlanOrHandoff => {
                    "path must live under `.merry/plans/` or `.merry/handoffs/`"
                }
            });
        }
    };
    if validate_plan_file_name(file_name).is_err() {
        return Err("path must end with a valid `.md` file name");
    }
    Ok(parts.join("/"))
}

/// Validates a strictly workspace-relative Markdown planning document path under
/// `.merry/plans/**/*.md`.
pub(crate) fn validate_plan_mode_doc_path(raw: &str) -> Result<String, &'static str> {
    validate_workspace_doc_path(raw, WorkspaceDocScope::PlanMode)
}

/// Returns whether `raw` is a workspace-relative Markdown document allowed for
/// `apply_patch` and `exit_plan_mode` during Plan Mode (`.merry/plans/**/*.md`).
pub(crate) fn is_plan_mode_allowed_doc_path(raw: &str) -> bool {
    validate_plan_mode_doc_path(raw).is_ok()
}

/// Returns whether `raw` is a strictly workspace-relative path under `.merry/plans/**`.
pub(crate) fn is_merry_plans_path(raw: &str) -> bool {
    matches!(
        split_strict_workspace_relative(raw).as_deref(),
        Ok([".merry", "plans", rest @ ..]) if !rest.is_empty()
    )
}

/// Extracts the basename from a validated `/`-separated workspace-relative path.
pub(crate) fn plan_file_name_from_workspace_path(rel_path: &str) -> Option<&str> {
    rel_path.rsplit('/').next().filter(|name| !name.is_empty())
}

/// Extracts the first Markdown level-1 heading (`# Title`) outside fenced code blocks,
/// truncated cleanly on a UTF-8 boundary to `max_bytes`.
pub(crate) fn extract_markdown_h1_title(content: &str, max_bytes: usize) -> Option<&str> {
    let mut in_fence = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("# ") {
            let heading = rest.trim().trim_end_matches('#').trim();
            if !heading.is_empty() && !heading.chars().any(char::is_control) {
                let bounded = heading[..heading.floor_char_boundary(max_bytes)].trim();
                if !bounded.is_empty() {
                    return Some(bounded);
                }
            }
        }
    }
    None
}

pub(crate) fn validate_title(title: &str) -> Result<String, PlanError> {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return Err(PlanError::InvalidTitle {
            reason: "must not be blank",
        });
    }
    if trimmed.len() > MAX_PLAN_TITLE_BYTES {
        return Err(PlanError::InvalidTitle {
            reason: "exceeds maximum length of 200 UTF-8 bytes",
        });
    }
    if trimmed.chars().any(char::is_control) {
        return Err(PlanError::InvalidTitle {
            reason: "must not contain control characters",
        });
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn resolve_plan_title(
    explicit_title: Option<&str>,
    content: &str,
    file_name: &str,
) -> Result<String, PlanError> {
    if let Some(title) = explicit_title {
        return validate_title(title);
    }
    if let Some(heading) = extract_markdown_h1_title(content, MAX_PLAN_TITLE_BYTES) {
        return Ok(heading.to_owned());
    }
    let stem = file_name.strip_suffix(".md").unwrap_or(file_name).trim();
    let bounded_stem = stem[..stem.floor_char_boundary(MAX_PLAN_TITLE_BYTES)].trim();
    validate_title(bounded_stem).or_else(|_| Ok("Untitled Plan".to_owned()))
}

/// Validates a plan file name stored directly under `<session_dir>/plans/`.
pub(crate) fn validate_plan_file_name(file_name: &str) -> Result<(), PlanError> {
    if file_name.is_empty()
        || file_name == ".md"
        || !file_name.ends_with(".md")
        || file_name.contains('/')
        || file_name.contains('\\')
        || file_name.contains("..")
        || file_name.chars().any(char::is_control)
    {
        return Err(PlanError::InvalidFileName {
            file_name: file_name.to_owned(),
        });
    }
    Ok(())
}

fn map_fs_err<T>(result: io::Result<T>) -> Result<T, PlanDiskReadError> {
    result.map_err(|error| {
        #[cfg(unix)]
        if error.raw_os_error() == Some(libc::ELOOP) {
            return PlanDiskReadError::SymlinkEscape;
        }
        if error.kind() == io::ErrorKind::NotFound {
            PlanDiskReadError::NotFound
        } else {
            PlanDiskReadError::Io(error.to_string())
        }
    })
}

fn check_max_size(len: u64, maximum: usize) -> Result<(), PlanDiskReadError> {
    if len > maximum as u64 {
        return Err(PlanDiskReadError::TooLarge {
            actual: usize::try_from(len).unwrap_or(usize::MAX),
            maximum,
        });
    }
    Ok(())
}

#[cfg(unix)]
fn open_regular_file_for_read(path: &Path) -> Result<File, PlanDiskReadError> {
    use std::os::unix::fs::OpenOptionsExt as _;

    map_fs_err(
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path),
    )
}

#[cfg(not(unix))]
fn open_regular_file_for_read(path: &Path) -> Result<File, PlanDiskReadError> {
    let meta = map_fs_err(fs::symlink_metadata(path))?;
    if meta.file_type().is_symlink() {
        return Err(PlanDiskReadError::SymlinkEscape);
    }
    if !meta.file_type().is_file() {
        return Err(PlanDiskReadError::NotRegularFile);
    }
    map_fs_err(File::open(path))
}

/// Opens `path` without following a leaf symlink or blocking on FIFOs (using
/// `O_NOFOLLOW | O_NONBLOCK` on Unix), verifies the opened descriptor is a
/// regular file, and reads at most `max_bytes` of valid UTF-8.
pub(crate) fn read_bounded_utf8_regular_file(
    path: &Path,
    max_bytes: usize,
) -> Result<String, PlanDiskReadError> {
    let file = open_regular_file_for_read(path)?;
    let metadata = file
        .metadata()
        .map_err(|error| PlanDiskReadError::Io(error.to_string()))?;
    if !metadata.is_file() {
        return Err(PlanDiskReadError::NotRegularFile);
    }
    check_max_size(metadata.len(), max_bytes)?;

    let mut bytes = Vec::new();
    file.take((max_bytes + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| PlanDiskReadError::Io(error.to_string()))?;
    check_max_size(bytes.len() as u64, max_bytes)?;

    String::from_utf8(bytes).map_err(|_| PlanDiskReadError::InvalidUtf8)
}

/// Safely reads a workspace Markdown plan or handoff document on a blocking thread.
///
/// Enforces:
/// - `rel_path` passes [`validate_workspace_doc_path`] for `scope`;
/// - no path segment (intermediate directory or leaf) is a symlink;
/// - canonical target stays within canonical `workspace_root` and the same
///   allowed `scope` directories;
/// - opens with `O_NOFOLLOW | O_NONBLOCK` on Unix and validates the opened
///   descriptor is a regular file with bounded size (`MAX_PLAN_CONTENT_BYTES`);
/// - content is valid UTF-8 (and non-empty trimmed when `require_non_empty`).
pub(crate) fn read_workspace_doc_file_blocking(
    workspace_root: &Path,
    rel_path: &str,
    scope: WorkspaceDocScope,
    require_non_empty: bool,
) -> Result<String, PlanDiskReadError> {
    let normalized =
        validate_workspace_doc_path(rel_path, scope).map_err(PlanDiskReadError::InvalidPath)?;
    let canonical_root = fs::canonicalize(workspace_root)
        .map_err(|error| PlanDiskReadError::WorkspaceUnavailable(error.to_string()))?;

    // Reject symlinks on every path segment before canonicalizing and opening.
    let mut cursor = canonical_root.clone();
    for segment in normalized.split('/') {
        cursor.push(segment);
        let meta = map_fs_err(fs::symlink_metadata(&cursor))?;
        if meta.file_type().is_symlink() {
            return Err(PlanDiskReadError::SymlinkEscape);
        }
    }

    let canonical_target = map_fs_err(fs::canonicalize(&cursor))?;
    let canonical_rel = canonical_target
        .strip_prefix(&canonical_root)
        .ok()
        .and_then(|rel| {
            rel.components()
                .map(|component| match component {
                    Component::Normal(part) => part.to_str(),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()
        })
        .map(|parts| parts.join("/"));
    if canonical_rel
        .as_deref()
        .is_none_or(|rel| validate_workspace_doc_path(rel, scope).is_err())
    {
        return Err(PlanDiskReadError::SymlinkEscape);
    }

    let content = read_bounded_utf8_regular_file(&cursor, MAX_PLAN_CONTENT_BYTES)?;
    if require_non_empty && content.trim().is_empty() {
        return Err(PlanDiskReadError::EmptyContent);
    }
    Ok(content)
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_PLAN_CONTENT_BYTES, PlanDiskReadError, WorkspaceDocScope,
        read_workspace_doc_file_blocking,
    };
    use std::{fs, path::Path};
    use tempfile::tempdir;

    #[test]
    fn disk_reader_enforces_scope_size_directories_symlinks_and_unix_fifos() {
        let read = |root: &Path, rel: &str, scope| {
            read_workspace_doc_file_blocking(root, rel, scope, true)
        };
        let workspace = tempdir().expect("workspace tempdir");
        let plans_dir = workspace.path().join(".merry/plans");
        let handoffs_dir = workspace.path().join(".merry/handoffs");
        fs::create_dir_all(plans_dir.join("dir.md")).expect("directory named dir.md");
        fs::create_dir_all(&handoffs_dir).expect("handoffs dir");

        // Scope boundary: `.merry/handoffs/` allowed only under `PlanOrHandoff`;
        // repository `docs/` and `local_docs/` are rejected in both scopes.
        fs::create_dir_all(workspace.path().join("docs")).expect("docs dir");
        fs::create_dir_all(workspace.path().join("local_docs")).expect("local_docs dir");
        fs::write(workspace.path().join("docs/design.md"), "# Doc").expect("write doc");
        fs::write(workspace.path().join("local_docs/note.md"), "# Note").expect("write note");
        for rejected in ["docs/design.md", "local_docs/note.md"] {
            for scope in [
                WorkspaceDocScope::PlanMode,
                WorkspaceDocScope::PlanOrHandoff,
            ] {
                assert!(matches!(
                    read(workspace.path(), rejected, scope),
                    Err(PlanDiskReadError::InvalidPath(_))
                ));
            }
        }
        fs::write(handoffs_dir.join("ok.md"), "# Handoff\nBody").expect("write handoff");
        assert!(matches!(
            read(
                workspace.path(),
                ".merry/handoffs/ok.md",
                WorkspaceDocScope::PlanMode
            ),
            Err(PlanDiskReadError::InvalidPath(_))
        ));
        assert_eq!(
            read(
                workspace.path(),
                ".merry/handoffs/ok.md",
                WorkspaceDocScope::PlanOrHandoff
            ),
            Ok("# Handoff\nBody".to_owned())
        );

        // Directories and oversized (> 256 KiB) files are rejected in both scopes.
        let huge = "x".repeat(MAX_PLAN_CONTENT_BYTES + 16);
        fs::write(plans_dir.join("oversized.md"), &huge).expect("oversized plan");
        fs::write(handoffs_dir.join("oversized.md"), &huge).expect("oversized handoff");
        for (dir_name, scope) in [
            ("plans", WorkspaceDocScope::PlanMode),
            ("handoffs", WorkspaceDocScope::PlanOrHandoff),
        ] {
            assert_eq!(
                read(workspace.path(), ".merry/plans/dir.md", scope),
                Err(PlanDiskReadError::NotRegularFile)
            );
            assert_eq!(
                read(
                    workspace.path(),
                    &format!(".merry/{dir_name}/oversized.md"),
                    scope
                ),
                Err(PlanDiskReadError::TooLarge {
                    actual: MAX_PLAN_CONTENT_BYTES + 16,
                    maximum: MAX_PLAN_CONTENT_BYTES,
                })
            );
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let outside = tempdir().expect("outside tempdir");
            let secret = outside.path().join("secret.md");
            fs::write(&secret, "# Outside secret").expect("write secret");
            for (dir, dir_name, scope) in [
                (&plans_dir, "plans", WorkspaceDocScope::PlanMode),
                (&handoffs_dir, "handoffs", WorkspaceDocScope::PlanOrHandoff),
            ] {
                // Leaf symlink escaping workspace.
                symlink(&secret, dir.join("escape.md")).expect("leaf symlink");
                assert_eq!(
                    read(
                        workspace.path(),
                        &format!(".merry/{dir_name}/escape.md"),
                        scope
                    ),
                    Err(PlanDiskReadError::SymlinkEscape)
                );

                // Symlinked directory escaping workspace.
                let ws_sym = tempdir().expect("ws_sym");
                fs::create_dir_all(ws_sym.path().join(".merry")).expect(".merry");
                symlink(outside.path(), ws_sym.path().join(".merry").join(dir_name))
                    .expect("dir symlink");
                assert_eq!(
                    read(
                        ws_sym.path(),
                        &format!(".merry/{dir_name}/secret.md"),
                        scope
                    ),
                    Err(PlanDiskReadError::SymlinkEscape)
                );

                // Unix FIFO rejected immediately without blocking on open.
                let fifo_path = dir.join("pipe.md");
                let status = std::process::Command::new("mkfifo")
                    .arg(&fifo_path)
                    .status()
                    .expect("mkfifo executes");
                assert!(status.success(), "mkfifo should create test FIFO");
                assert_eq!(
                    read(
                        workspace.path(),
                        &format!(".merry/{dir_name}/pipe.md"),
                        scope
                    ),
                    Err(PlanDiskReadError::NotRegularFile)
                );
            }
        }
    }
}
