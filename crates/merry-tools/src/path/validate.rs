//! Validation and lexical normalization of a tool path argument.
//!
//! Validation stays lexical on the common path; when an absolute argument misses
//! `workspace_root` lexically, existing ancestor prefixes are canonicalized up
//! to `workspace_root` without following symlinks inside the workspace.

use std::{
    borrow::Cow,
    path::{Component, Path, PathBuf},
};

use crate::errors::{ERROR_PATH_DENIED, PathValidationError};

/// A tool path argument after validation and lexical normalization.
#[derive(Debug, Clone)]
pub(crate) struct ValidatedToolPath {
    /// Absolute directory an absolute argument is anchored at, or `None` when
    /// the argument is relative and a configured root supplies the anchor.
    ///
    /// An absolute path that lies inside the workspace root keeps the relative
    /// form instead, so it is reported the same way as the equivalent relative
    /// path and the same scope rules apply to it.
    anchored: Option<PathBuf>,
    pub(crate) components: Vec<String>,
    /// Normalized form reported in results and diagnostics.
    pub(crate) display: String,
    model_display: Option<String>,
    pub(crate) duplicate_working_dir_prefix: Option<(String, String)>,
}

impl ValidatedToolPath {
    /// Returns the anchors and components this argument resolves under, in order.
    ///
    /// An absolute argument names exactly one path, so it has one anchor and it
    /// does not matter which roots the caller passes. A relative argument names
    /// one path per root, which is what lets a skill's own relative `SKILL.md`
    /// path resolve below a read-only resource root.
    pub(super) fn anchors<'a>(
        &'a self,
        roots: impl IntoIterator<Item = &'a PathBuf>,
    ) -> Vec<(PathBuf, &'a [String])> {
        match self.anchored.as_ref() {
            Some(anchor) => vec![(anchor.clone(), self.components.as_slice())],
            None => roots
                .into_iter()
                .map(|root| (root.clone(), self.components.as_slice()))
                .collect(),
        }
    }

    /// Returns whether the tools walk this argument themselves below a root.
    ///
    /// A relative argument is walked without following symlinks, so a path
    /// inside the workspace cannot be redirected through a link. An absolute
    /// argument is resolved by the operating system as the caller named it,
    /// which is what lets a sandbox-exposed location such as a platform `/tmp`
    /// link work; the leaf stays protected because every open in this crate
    /// uses `O_NOFOLLOW`.
    #[must_use]
    pub(crate) fn denies_symlinks(&self) -> bool {
        self.anchored.is_none()
    }

    /// Returns the workspace-relative spelling this argument resolved to.
    ///
    /// Child workspace scope patterns and forbidden paths are root-relative, so
    /// only an argument that resolved below the workspace root has a spelling
    /// they can match. An absolute argument outside the root is `None`, which no
    /// relative pattern authorizes.
    #[must_use]
    pub(crate) fn relative_spelling(&self) -> Option<&str> {
        self.anchored.is_none().then_some(self.display.as_str())
    }

    pub(crate) fn model_display(&self) -> &str {
        self.model_display.as_deref().unwrap_or(&self.display)
    }
}

/// Validates a tool path and normalizes its components.
///
/// Every spelling a caller may reasonably produce is accepted: a path relative
/// to the workspace root, an absolute path inside it, an absolute path outside
/// it, a path that climbs above the root with `..`, and a path whose components
/// start with a dot such as `.github/workflows`. Shape is not policy here. The
/// tools are not the sandbox: the sandbox, accepted process profile, and trusted
/// path rules decide which paths exist and which of them are writable, and
/// re-deciding that inside the tool would only hide their answer.
///
/// An absolute path below the workspace root is rewritten to its relative
/// spelling, because that is the same file, it keeps tool results free of host
/// paths, and it lets root-relative scope rules match. Every other absolute
/// path is kept as the caller wrote it instead of being matched against any
/// root, so naming one file can never resolve to a different same-named file.
///
/// Normalization stays lexical so a result is reproducible without touching the
/// filesystem: `.` is dropped, `..` pops the component before it, and an
/// absolute argument clamps at its filesystem anchor. A relative argument that
/// climbs past its root keeps the leading `..`, which is what makes the escape
/// visible in the reported path instead of being silently rewritten.
///
/// Child workspace scope is unaffected, because that is a deliberate narrowing
/// of one child agent rather than sandbox policy: its patterns are root-relative,
/// so a path outside the workspace root has no scope spelling to authorize it.
pub(crate) fn validate_workspace_path_argument(
    raw_path: &str,
    workspace_root: &Path,
    default_working_dir: Option<&[String]>,
) -> Result<ValidatedToolPath, PathValidationError> {
    if raw_path.is_empty() {
        return Err(PathValidationError::new(
            ERROR_PATH_DENIED,
            "workspace path must not be empty",
            None,
        ));
    }

    if raw_path.chars().any(char::is_control) {
        return Err(PathValidationError::new(
            ERROR_PATH_DENIED,
            "workspace path must not contain control characters",
            None,
        ));
    }

    let expanded_tilde = merry_core::host_paths::expand_home_tilde_path(raw_path);
    let requested = expanded_tilde
        .as_deref()
        .unwrap_or_else(|| Path::new(raw_path));
    let (anchored, relative_text, clamp, mut components) = if requested.is_absolute() {
        match strip_workspace_root(requested, workspace_root)? {
            Some(stripped) => (None, Cow::Owned(stripped), false, Vec::new()),
            None => {
                let (anchor, remainder) = split_filesystem_root(requested)?;
                (Some(anchor), Cow::Owned(remainder), true, Vec::new())
            }
        }
    } else {
        (
            None,
            Cow::Borrowed(raw_path),
            false,
            default_working_dir.map_or_else(Vec::new, <[String]>::to_vec),
        )
    };
    let mut in_wd = !requested.is_absolute() && default_working_dir.is_some_and(|d| !d.is_empty());
    for component in Path::new(relative_text.as_ref()).components() {
        match component {
            Component::Normal(value) => {
                let Some(value) = value.to_str() else {
                    return Err(PathValidationError::new(
                        ERROR_PATH_DENIED,
                        "workspace path component must be UTF-8",
                        None,
                    ));
                };
                components.push(value.to_owned());
            }
            // A `.` segment is redundant spelling for the same path, so it is
            // dropped. `..` is resolved here, before any filesystem access. An
            // absolute argument clamps at its anchor, so `/..` names `/`. A
            // relative argument keeps a `..` that has nothing left to pop, so
            // the reported path still shows that it left the root.
            Component::CurDir => {}
            Component::ParentDir => match components.last() {
                Some(last) if last == ".." => components.push("..".to_owned()),
                Some(_) => {
                    components.pop();
                    in_wd &= default_working_dir.is_none_or(|d| components.len() >= d.len());
                }
                // `clamp` marks an absolute argument anchored at the filesystem
                // root, where `..` above the anchor still names the anchor.
                None if clamp => {}
                None => components.push("..".to_owned()),
            },
            Component::RootDir | Component::Prefix(_) => {
                return Err(PathValidationError::new(
                    ERROR_PATH_DENIED,
                    "workspace path must be relative to a workspace root or absolute",
                    None,
                ));
            }
        }
    }

    // Keep the filesystem anchor and native separators for outside absolute paths.
    let display = match anchored.as_ref() {
        Some(anchor) => components
            .iter()
            .fold(anchor.clone(), |mut path, part| {
                path.push(part);
                path
            })
            .to_str()
            .map_or_else(|| components.join("/"), str::to_owned),
        None if components.is_empty() => ".".to_owned(),
        None => components.join("/"),
    };
    let (model_display, duplicate_working_dir_prefix) = match default_working_dir {
        Some(d) if !d.is_empty() && anchored.is_none() && components.starts_with(d) => {
            let tail = &components[d.len()..];
            let md = tail.join("/");
            let md = if md.is_empty() { ".".into() } else { md };
            let dup = (in_wd && tail.len() > d.len() && tail.starts_with(d))
                .then(|| (d.join("/"), tail[d.len()..].join("/")));
            (Some(md), dup)
        }
        _ => (None, None),
    };
    Ok(ValidatedToolPath {
        anchored,
        components,
        display,
        model_display,
        duplicate_working_dir_prefix,
    })
}

/// Strips `root` from `path`, normalizing Windows verbatim (`\\?\`) prefixes
/// and matching Windows path components ASCII case-insensitively.
pub(crate) fn strip_path_prefix(path: &Path, root: &Path) -> Option<PathBuf> {
    if let Ok(stripped) = path.strip_prefix(root) {
        return Some(stripped.to_path_buf());
    }
    let path = merry_core::host_paths::simplify_verbatim_path(path);
    let root = merry_core::host_paths::simplify_verbatim_path(root);
    if let Ok(stripped) = path.strip_prefix(&root) {
        return Some(stripped.to_path_buf());
    }
    #[cfg(windows)]
    {
        strip_prefix_case_insensitive(&path, &root)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Returns whether `lhs` and `rhs` name the same normalized path.
pub(super) fn same_normalized_path(lhs: &Path, rhs: &Path) -> bool {
    strip_path_prefix(lhs, rhs).is_some_and(|rest| rest.as_os_str().is_empty())
}

/// Walks existing prefixes of an absolute `path` from root downward and returns
/// the first `(matched, tail)` whose canonicalized prefix matches `match_root`,
/// stopping at the matched root so symlinks below it are never followed.
pub(super) fn match_canonical_ancestor_prefix<T>(
    path: &Path,
    mut match_root: impl FnMut(&Path) -> Option<T>,
) -> Option<(T, PathBuf)> {
    let mut prefix = PathBuf::new();
    let mut iter = path.components();
    while let Some(comp) = iter.next() {
        prefix.push(comp);
        if !matches!(comp, Component::Normal(_)) {
            continue;
        }
        let Ok(canon) = std::fs::canonicalize(&prefix) else {
            return None;
        };
        if let Some(matched) = match_root(&canon) {
            return Some((matched, iter.as_path().to_path_buf()));
        }
    }
    None
}

/// Converts an absolute argument inside a workspace root into a relative path,
/// falling back to canonicalizing existing ancestor prefixes up to
/// `workspace_root` for Windows 8.3 short paths and symlinked root aliases.
fn strip_workspace_root(
    requested: &Path,
    workspace_root: &Path,
) -> Result<Option<String>, PathValidationError> {
    let normalized = merry_core::host_paths::normalize_path_lexically(requested);
    let stripped = strip_path_prefix(&normalized, workspace_root).or_else(|| {
        let canonical_root = std::fs::canonicalize(workspace_root).ok()?;
        match_canonical_ancestor_prefix(&normalized, |canon| {
            same_normalized_path(canon, &canonical_root).then_some(())
        })
        .map(|((), tail)| tail)
    });

    let Some(stripped) = stripped else {
        return Ok(None);
    };
    let Some(stripped) = stripped.to_str() else {
        return Err(PathValidationError::new(
            ERROR_PATH_DENIED,
            "workspace path must be UTF-8",
            None,
        ));
    };
    if stripped.is_empty() {
        return Err(PathValidationError::new(
            ERROR_PATH_DENIED,
            "workspace path must name a file inside the workspace root, not the root itself",
            None,
        ));
    }
    Ok(Some(stripped.to_owned()))
}

#[cfg(windows)]
fn strip_prefix_case_insensitive(path: &Path, root: &Path) -> Option<PathBuf> {
    let mut path_components = path.components();
    for root_component in root.components() {
        let candidate = path_components.next()?;
        let same = match (candidate, root_component) {
            (Component::RootDir, Component::RootDir) => true,
            (Component::Prefix(a), Component::Prefix(b)) => a
                .as_os_str()
                .to_str()
                .zip(b.as_os_str().to_str())
                .is_some_and(|(lhs, rhs)| windows_prefixes_eq(lhs, rhs)),
            (Component::Normal(a), Component::Normal(b)) => a
                .to_str()
                .zip(b.to_str())
                .is_some_and(|(lhs, rhs)| lhs.eq_ignore_ascii_case(rhs)),
            _ => candidate == root_component,
        };
        if !same {
            return None;
        }
    }
    let mut remainder = PathBuf::new();
    for component in path_components {
        remainder.push(component.as_os_str());
    }
    Some(remainder)
}

#[cfg(any(windows, test))]
pub(crate) fn windows_prefixes_eq(lhs: &str, rhs: &str) -> bool {
    fn norm(p: &str) -> Cow<'_, str> {
        match p.split_at_checked(8) {
            Some((h, rest)) if h.eq_ignore_ascii_case(r"\\?\UNC\") => {
                Cow::Owned(format!(r"\\{rest}"))
            }
            _ => Cow::Borrowed(p.strip_prefix(r"\\?\").unwrap_or(p)),
        }
    }
    norm(lhs).eq_ignore_ascii_case(&norm(rhs))
}

/// Splits an absolute path into its filesystem anchor and the text below it.
///
/// The anchor is the root or volume prefix, which is what an absolute argument
/// outside the workspace root is relative to. `..` is resolved here: a `..`
/// at the anchor names the anchor itself, so popping an empty remainder keeps
/// the anchor instead of failing.
fn split_filesystem_root(requested: &Path) -> Result<(PathBuf, String), PathValidationError> {
    let mut anchor = PathBuf::new();
    let mut remainder = Vec::new();

    for component in requested.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => anchor.push(component.as_os_str()),
            Component::Normal(value) => {
                let Some(value) = value.to_str() else {
                    return Err(PathValidationError::new(
                        ERROR_PATH_DENIED,
                        "workspace path component must be UTF-8",
                        None,
                    ));
                };
                remainder.push(value.to_owned());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                remainder.pop();
            }
        }
    }

    if remainder.is_empty() {
        return Err(PathValidationError::new(
            ERROR_PATH_DENIED,
            "workspace path must name a file, not a filesystem root",
            None,
        ));
    }

    Ok((anchor, remainder.join("/")))
}
