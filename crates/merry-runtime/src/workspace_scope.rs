use std::path::{Component, Path, PathBuf};

pub(crate) const WORKSPACE_ROOT_SCOPE: &str = ".";

/// Joins two workspace-relative scope paths using POSIX `/` separators so
/// composed scopes remain valid cross-platform (including on Windows, where
/// `Path::join` inserts `\` which [`is_valid_workspace_scope`] rejects).
pub(crate) fn join_workspace_scope(parent: &Path, child: &Path) -> PathBuf {
    match (parent.to_str(), child.to_str()) {
        (Some(p), Some(c)) if !p.is_empty() && !c.is_empty() => PathBuf::from(format!(
            "{}/{}",
            p.trim_end_matches('/'),
            c.trim_start_matches('/')
        )),
        _ => parent.join(child),
    }
}

pub(crate) fn is_valid_workspace_scope(path: &Path) -> bool {
    let Some(text) = path.to_str() else {
        return false;
    };
    if text == WORKSPACE_ROOT_SCOPE {
        return true;
    }
    if text.is_empty()
        || path.is_absolute()
        || text.contains('\\')
        || text.chars().any(char::is_control)
        || text
            .split('/')
            .any(|segment| matches!(segment, "" | "." | ".."))
    {
        return false;
    }
    path.components()
        .all(|component| matches!(component, Component::Normal(_)))
}

pub(crate) fn workspace_scopes_overlap(left: &Path, right: &Path) -> bool {
    left == Path::new(WORKSPACE_ROOT_SCOPE)
        || right == Path::new(WORKSPACE_ROOT_SCOPE)
        || left == right
        || left.starts_with(right)
        || right.starts_with(left)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_root_is_valid_and_overlaps_every_concrete_scope() {
        let root = Path::new(".");
        let crate_path = Path::new("crates/merry-runtime");

        assert!(is_valid_workspace_scope(root));
        assert!(workspace_scopes_overlap(root, crate_path));
    }

    #[test]
    fn traversal_and_embedded_current_segments_remain_invalid() {
        for path in ["..", "../outside", "crates/./runtime", "/tmp", "a//b"] {
            assert!(!is_valid_workspace_scope(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn join_workspace_scope_preserves_posix_separators() {
        let joined = join_workspace_scope(Path::new("crates/foo"), Path::new("sub"));
        assert_eq!(joined.to_str(), Some("crates/foo/sub"));
        assert!(is_valid_workspace_scope(&joined));
    }
}
