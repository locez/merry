//! Symlink-safe verified Git metadata and linked-worktree `common_dir`
//! resolution.
//!
//! Shared single source of truth for host-side metadata helpers
//! (`workspace_exclude`) and the OS process sandbox (`merry-process`), enforcing
//! all four linked-worktree invariants (gitfile, commondir,
//! `<common_dir>/worktrees/<id>` containment, and `<gitdir>/gitdir` back-pointer).

use crate::plan::path::read_bounded_utf8_regular_file;
use merry_core::host_paths::canonicalize_clean;
use std::{
    fs, io,
    path::{Component, Path, PathBuf},
};

const MAX_GIT_POINTER_FILE_BYTES: usize = 4096;

/// Resolves a workspace's verified Git `common_dir` (normal `.git` dir,
/// bidirectionally verified linked worktree `commondir`, or standalone
/// submodule `.git` file) for host-side metadata helpers such as
/// `workspace_exclude`.
pub(crate) fn resolve_verified_git_common_dir(workspace_root: &Path) -> Option<PathBuf> {
    let (canonical_workspace, dot_git, file_type) = inspect_dot_git(workspace_root)?;
    if file_type.is_dir() {
        return is_valid_git_dir(&dot_git, true).then_some(dot_git);
    }
    if !file_type.is_file() {
        return None;
    }

    let canonical_gitdir = resolve_gitfile_gitdir(&canonical_workspace, &dot_git)?;
    let commondir_path = canonical_gitdir.join("commondir");
    match fs::symlink_metadata(&commondir_path) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.file_type().is_file() => {
            resolve_linked_worktree_from_gitdir(&dot_git, &canonical_gitdir, &commondir_path)
        }
        Ok(_) => None,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // Standalone `.git` file (for example a submodule) must still point
            // to a real Git directory containing an `objects` directory.
            is_valid_git_dir(&canonical_gitdir, true).then_some(canonical_gitdir)
        }
        Err(_) => None,
    }
}

/// Resolves the canonical shared `common_dir` of a bidirectionally verified
/// linked Git worktree (`<common_dir>/worktrees/<id>` whose `gitdir` points
/// back to `<workspace_root>/.git`).
///
/// Returns `None` for normal `.git` directories, non-Git directories,
/// standalone submodules, symlinks, malformed pointers, or forged/unrepaired
/// worktrees.
#[must_use]
pub fn resolve_verified_linked_worktree_common_dir(workspace_root: &Path) -> Option<PathBuf> {
    let (canonical_workspace, dot_git, file_type) = inspect_dot_git(workspace_root)?;
    if !file_type.is_file() {
        return None;
    }
    let canonical_gitdir = resolve_gitfile_gitdir(&canonical_workspace, &dot_git)?;
    resolve_linked_worktree_from_gitdir(
        &dot_git,
        &canonical_gitdir,
        &canonical_gitdir.join("commondir"),
    )
}

fn inspect_dot_git(workspace_root: &Path) -> Option<(PathBuf, PathBuf, fs::FileType)> {
    let canonical_workspace = canonicalize_clean(workspace_root).ok()?;
    let dot_git = canonical_workspace.join(".git");
    let file_type = fs::symlink_metadata(&dot_git).ok()?.file_type();
    if file_type.is_symlink() {
        tracing::debug!(path = %dot_git.display(), "refusing symlinked .git entry");
        return None;
    }
    Some((canonical_workspace, dot_git, file_type))
}

fn resolve_gitfile_gitdir(workspace_root: &Path, dot_git: &Path) -> Option<PathBuf> {
    let line = read_single_line_pointer(dot_git)?;
    let gitdir_raw = line.strip_prefix("gitdir:")?.trim();
    let canonical_gitdir = resolve_non_symlink_git_pointer(workspace_root, gitdir_raw, true)?;
    is_valid_git_dir(&canonical_gitdir, false).then_some(canonical_gitdir)
}

fn resolve_linked_worktree_from_gitdir(
    dot_git: &Path,
    canonical_gitdir: &Path,
    commondir_path: &Path,
) -> Option<PathBuf> {
    let raw_common = read_single_line_pointer(commondir_path)?;
    let canonical_common =
        resolve_non_symlink_git_pointer(canonical_gitdir, raw_common.trim(), true)?;
    if !is_valid_git_dir(&canonical_common, true) {
        return None;
    }
    let worktrees_dir = canonical_common.join("worktrees");
    if !is_real_entry(&worktrees_dir, true)
        || canonical_gitdir.parent() != Some(worktrees_dir.as_path())
    {
        return None;
    }
    let back_pointer_raw = read_single_line_pointer(&canonical_gitdir.join("gitdir"))?;
    let resolved_back_pointer =
        resolve_non_symlink_git_pointer(canonical_gitdir, &back_pointer_raw, false)?;
    (resolved_back_pointer == dot_git).then_some(canonical_common)
}

fn read_single_line_pointer(path: &Path) -> Option<String> {
    let raw = read_bounded_utf8_regular_file(path, MAX_GIT_POINTER_FILE_BYTES).ok()?;
    let line = raw.trim_end_matches(['\r', '\n']);
    (!line.is_empty() && !line.chars().any(char::is_control)).then(|| line.to_owned())
}

fn resolve_non_symlink_git_pointer(base: &Path, raw: &str, expect_dir: bool) -> Option<PathBuf> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return None;
    }
    let normalized = if expect_dir {
        // Strip trailing slashes so POSIX `lstat` cannot follow `symlink/`.
        raw.trim_end_matches(['/', '\\'])
    } else if raw.ends_with(['/', '\\']) {
        return None;
    } else {
        raw
    };
    if normalized.is_empty()
        || normalized == "."
        || normalized.ends_with("/.")
        || normalized.ends_with("\\.")
    {
        return None;
    }

    let pointer = Path::new(normalized);
    if pointer.is_absolute() {
        if pointer
            .components()
            .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
        {
            return None;
        }
        return is_real_entry(pointer, expect_dir)
            .then(|| canonicalize_clean(pointer).ok())
            .flatten();
    }

    // Walk relative pointer components from the canonicalized base so neither
    // intermediate nor leaf components can traverse a symlink.
    let mut current = canonicalize_clean(base).ok()?;
    for component in pointer.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !current.pop() {
                    return None;
                }
            }
            Component::Normal(segment) => {
                current.push(segment);
                if fs::symlink_metadata(&current)
                    .ok()?
                    .file_type()
                    .is_symlink()
                {
                    return None;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    is_real_entry(&current, expect_dir)
        .then(|| canonicalize_clean(&current).ok())
        .flatten()
}

fn is_real_entry(path: &Path, expect_dir: bool) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| {
        !meta.file_type().is_symlink()
            && if expect_dir {
                meta.file_type().is_dir()
            } else {
                meta.file_type().is_file()
            }
    })
}

fn is_valid_git_dir(dir: &Path, require_objects: bool) -> bool {
    if !is_real_entry(dir, true) {
        return false;
    }
    let Some(head_line) = read_single_line_pointer(&dir.join("HEAD")) else {
        return false;
    };
    is_valid_git_head_content(&head_line)
        && (!require_objects || is_real_entry(&dir.join("objects"), true))
}

fn is_valid_git_head_content(line: &str) -> bool {
    if let Some(reference) = line.strip_prefix("ref: ") {
        return !reference.trim().is_empty();
    }
    (line.len() == 40 || line.len() == 64) && line.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::{resolve_verified_git_common_dir, resolve_verified_linked_worktree_common_dir};
    use merry_core::host_paths::canonicalize_clean;
    use std::{
        fs,
        path::{Path, PathBuf},
    };
    use tempfile::tempdir;

    fn init_git_dir(common_dir: &Path, head: &str) {
        fs::create_dir_all(common_dir.join("objects")).expect("objects");
        fs::write(common_dir.join("HEAD"), head).expect("HEAD");
    }

    fn make_worktree(
        root: &Path,
        common_rel: &str,
        wt_name: &str,
        head: &str,
    ) -> (PathBuf, PathBuf, PathBuf) {
        let common_dir = root.join(common_rel);
        init_git_dir(&common_dir, head);
        let wt_gitdir = common_dir.join("worktrees").join(wt_name);
        let worktree = root.join(wt_name);
        fs::create_dir_all(&wt_gitdir).expect("wt gitdir");
        fs::create_dir_all(&worktree).expect("worktree");
        fs::write(wt_gitdir.join("HEAD"), head).expect("wt HEAD");
        fs::write(wt_gitdir.join("commondir"), "../..\n").expect("commondir");
        fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", wt_gitdir.display()),
        )
        .expect(".git");
        fs::write(
            wt_gitdir.join("gitdir"),
            format!("{}\n", worktree.join(".git").display()),
        )
        .expect("bp");
        (common_dir, wt_gitdir, worktree)
    }

    #[test]
    fn resolves_linked_worktrees_across_absolute_relative_bare_and_reftable_layouts() {
        let dir = tempdir().expect("tempdir");

        // 1. Standard linked worktree (absolute pointers).
        let (common_abs, _, wt_abs) =
            make_worktree(dir.path(), "main/.git", "wt-abs", "ref: refs/heads/main\n");
        let expected_abs = canonicalize_clean(&common_abs).expect("canonical");
        assert_eq!(
            resolve_verified_linked_worktree_common_dir(&wt_abs),
            Some(expected_abs.clone())
        );
        assert_eq!(resolve_verified_git_common_dir(&wt_abs), Some(expected_abs));

        // 2. Relative-paths linked worktree (`--relative-paths`).
        let (common_rel, gitdir_rel, wt_rel) = make_worktree(
            dir.path(),
            "rel-main/.git",
            "wt-rel",
            "0123456789abcdef0123456789abcdef01234567\n",
        );
        fs::write(
            wt_rel.join(".git"),
            "gitdir: ../rel-main/.git/worktrees/wt-rel\n",
        )
        .expect("rel .git");
        fs::write(gitdir_rel.join("gitdir"), "../../../../wt-rel/.git\n").expect("rel bp");
        assert_eq!(
            resolve_verified_linked_worktree_common_dir(&wt_rel),
            Some(canonicalize_clean(&common_rel).expect("canonical rel"))
        );

        // 3. Bare repo + reftable symbolic HEAD (`ref: refs/heads/.invalid`).
        let (common_bare, _, wt_bare) = make_worktree(
            dir.path(),
            "repo.git",
            "wt-bare",
            "ref: refs/heads/.invalid\n",
        );
        assert_eq!(
            resolve_verified_linked_worktree_common_dir(&wt_bare),
            Some(canonicalize_clean(&common_bare).expect("canonical bare"))
        );
    }

    #[test]
    fn rejects_non_worktrees_forged_pointers_and_symlinks() {
        let dir = tempdir().expect("tempdir");

        // Normal repo, non-Git dir, and standalone submodule return `None` for linked worktrees.
        let normal = dir.path().join("normal");
        init_git_dir(&normal.join(".git"), "ref: refs/heads/main\n");
        assert_eq!(resolve_verified_linked_worktree_common_dir(&normal), None);
        assert_eq!(
            resolve_verified_git_common_dir(&normal),
            Some(canonicalize_clean(&normal.join(".git")).unwrap())
        );

        let sub_git = dir.path().join("parent/.git/modules/sub");
        init_git_dir(&sub_git, "ref: refs/heads/main\n");
        let submodule = dir.path().join("submodule");
        fs::create_dir_all(&submodule).expect("submodule");
        fs::write(
            submodule.join(".git"),
            format!("gitdir: {}\n", sub_git.display()),
        )
        .expect(".git");
        assert_eq!(
            resolve_verified_linked_worktree_common_dir(&submodule),
            None
        );
        assert_eq!(
            resolve_verified_git_common_dir(&submodule),
            Some(canonicalize_clean(&sub_git).unwrap())
        );

        // Forged `fake-gitdir` + victim `commondir` fails containment; hijacking victim's
        // `worktrees/<id>` fails back-pointer verification for both entrypoints.
        let (victim_common, victim_gitdir, _) = make_worktree(
            dir.path(),
            "victim/.git",
            "victim-wt",
            "ref: refs/heads/main\n",
        );
        let (forged_ws, fake_gitdir) = (dir.path().join("forged"), dir.path().join("fake-gitdir"));
        fs::create_dir_all(&forged_ws).expect("forged_ws");
        fs::create_dir_all(&fake_gitdir).expect("fake_gitdir");
        fs::write(fake_gitdir.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
        fs::write(
            fake_gitdir.join("commondir"),
            format!("{}\n", victim_common.display()),
        )
        .expect("commondir");
        fs::write(
            forged_ws.join(".git"),
            format!("gitdir: {}\n", fake_gitdir.display()),
        )
        .expect(".git");
        fs::write(
            fake_gitdir.join("gitdir"),
            format!("{}\n", forged_ws.join(".git").display()),
        )
        .expect("bp");
        assert_eq!(
            resolve_verified_linked_worktree_common_dir(&forged_ws),
            None
        );
        assert_eq!(resolve_verified_git_common_dir(&forged_ws), None);

        let hijack_ws = dir.path().join("hijack-other-wt");
        fs::create_dir_all(&hijack_ws).expect("hijack_ws");
        fs::write(
            hijack_ws.join(".git"),
            format!("gitdir: {}\n", victim_gitdir.display()),
        )
        .expect(".git");
        assert_eq!(
            resolve_verified_linked_worktree_common_dir(&hijack_ws),
            None
        );
        assert_eq!(resolve_verified_git_common_dir(&hijack_ws), None);

        // Multi-line `.git` and trailing `/` on file back-pointer rejected.
        let (_, bad_gd, bad_wt) = make_worktree(
            dir.path(),
            "t-main/.git",
            "wt-trail",
            "ref: refs/heads/main\n",
        );
        fs::write(
            bad_wt.join(".git"),
            format!("gitdir: {}\nextra\n", bad_gd.display()),
        )
        .expect("multiline .git");
        assert_eq!(resolve_verified_linked_worktree_common_dir(&bad_wt), None);
        fs::write(
            bad_wt.join(".git"),
            format!("gitdir: {}\n", bad_gd.display()),
        )
        .expect(".git");
        fs::write(
            bad_gd.join("gitdir"),
            format!("{}/\n", bad_wt.join(".git").display()),
        )
        .expect("bp");
        assert_eq!(resolve_verified_linked_worktree_common_dir(&bad_wt), None);

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let ws_sym = dir.path().join("ws-sym");
            fs::create_dir_all(&ws_sym).expect("ws_sym");
            symlink(&victim_gitdir, ws_sym.join(".git")).expect("symlink .git");
            assert_eq!(resolve_verified_linked_worktree_common_dir(&ws_sym), None);

            let ws_sym_gd = dir.path().join("ws-sym-gd");
            let sym_gd = dir.path().join("sym-gd");
            fs::create_dir_all(&ws_sym_gd).expect("ws_sym_gd");
            symlink(&victim_gitdir, &sym_gd).expect("symlink gitdir");
            fs::write(
                ws_sym_gd.join(".git"),
                format!("gitdir: {}/\n", sym_gd.display()),
            )
            .expect(".git");
            assert_eq!(
                resolve_verified_linked_worktree_common_dir(&ws_sym_gd),
                None
            );

            // Symlinked `<gitdir>/gitdir` back-pointer rejected.
            let (_, bp_gd, bp_wt) = make_worktree(
                dir.path(),
                "bp-main/.git",
                "wt-bp",
                "ref: refs/heads/main\n",
            );
            let real_bp = dir.path().join("real-bp");
            fs::write(&real_bp, format!("{}\n", bp_wt.join(".git").display())).expect("real bp");
            fs::remove_file(bp_gd.join("gitdir")).expect("rm bp");
            symlink(&real_bp, bp_gd.join("gitdir")).expect("symlink bp");
            assert_eq!(resolve_verified_linked_worktree_common_dir(&bp_wt), None);

            // Symlinked `<common>/worktrees` directory rejected.
            let swt_common = dir.path().join("swt-main/.git");
            init_git_dir(&swt_common, "ref: refs/heads/main\n");
            let real_wts = dir.path().join("real-worktrees");
            let real_gd = real_wts.join("wt-swt");
            let swt_ws = dir.path().join("wt-swt");
            fs::create_dir_all(&real_gd).expect("real_gd");
            fs::create_dir_all(&swt_ws).expect("swt_ws");
            fs::write(real_gd.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
            fs::write(
                real_gd.join("commondir"),
                format!("{}\n", swt_common.display()),
            )
            .expect("commondir");
            fs::write(
                swt_ws.join(".git"),
                format!("gitdir: {}\n", real_gd.display()),
            )
            .expect(".git");
            fs::write(
                real_gd.join("gitdir"),
                format!("{}\n", swt_ws.join(".git").display()),
            )
            .expect("bp");
            symlink(&real_wts, swt_common.join("worktrees")).expect("symlink worktrees");
            assert_eq!(resolve_verified_linked_worktree_common_dir(&swt_ws), None);
        }
    }
}
