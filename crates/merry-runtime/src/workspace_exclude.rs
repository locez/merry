//! Safe, atomic, idempotent `.git/info/exclude` management for workspace-local
//! Merry directories (`.merry/plans/`, `.merry/handoffs/`, `.merry/worktrees/`).

use crate::plan::path::read_bounded_utf8_regular_file;
use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

const MERRY_GIT_EXCLUDE_ENTRIES: [&str; 3] =
    [".merry/plans/", ".merry/handoffs/", ".merry/worktrees/"];
const MAX_GIT_POINTER_FILE_BYTES: usize = 4096;
const MAX_EXCLUDE_FILE_BYTES: usize = 1024 * 1024;
static TEMP_FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub(crate) struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Allocates a collision-free temporary file in `dir`, writes and fsyncs
/// `bytes`, and returns an auto-cleaning [`TempFileGuard`].
pub(crate) fn write_synced_temp_file(
    dir: &Path,
    prefix: &str,
    bytes: &[u8],
) -> io::Result<TempFileGuard> {
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = TEMP_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!("{prefix}-{pid}-{seq}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                let res = file.write_all(bytes).and_then(|()| file.sync_all());
                drop(file);
                let guard = TempFileGuard {
                    path: candidate,
                    armed: true,
                };
                res?;
                return Ok(guard);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate unique temporary file",
    ))
}

/// Ensures `.merry/plans/`, `.merry/handoffs/`, and `.merry/worktrees/` are
/// listed in the workspace's Git `info/exclude` file without blocking async
/// workers.
pub(crate) async fn ensure_workspace_merry_git_excludes_async(
    workspace_root: PathBuf,
    workspace_writable: bool,
) {
    if !workspace_writable {
        return;
    }
    let _ = tokio::task::spawn_blocking(move || {
        ensure_workspace_merry_git_excludes(&workspace_root, workspace_writable);
    })
    .await;
}

/// Ensures `.merry/plans/`, `.merry/handoffs/`, and `.merry/worktrees/` are
/// present in `<git_dir>/info/exclude` for a trusted, verified Git workspace.
///
/// Silently skips untrusted workspaces (`!workspace_writable`), non-Git
/// directories, symlink escapes, or malformed Git metadata without failing or
/// blocking normal operations.
fn ensure_workspace_merry_git_excludes(workspace_root: &Path, workspace_writable: bool) {
    if !workspace_writable {
        return;
    }
    let Some(target_git_dir) = resolve_verified_git_dir(workspace_root) else {
        return;
    };
    if let Err(error) = update_git_info_exclude(&target_git_dir) {
        tracing::debug!(
            git_dir = %target_git_dir.display(),
            error = %error,
            "skipped updating git info/exclude for merry workspace directories"
        );
    }
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.file_type().is_dir())
}

fn verify_optional_entry(
    path: &Path,
    expect_dir: bool,
    invalid_msg: &'static str,
) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            let ft = meta.file_type();
            let ok = !ft.is_symlink()
                && if expect_dir {
                    ft.is_dir()
                } else {
                    ft.is_file()
                };
            if !ok {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, invalid_msg));
            }
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn resolve_verified_git_dir(workspace_root: &Path) -> Option<PathBuf> {
    let dot_git = workspace_root.join(".git");
    let meta = fs::symlink_metadata(&dot_git).ok()?;
    if meta.file_type().is_symlink() {
        tracing::debug!(path = %dot_git.display(), "refusing symlinked .git entry");
        return None;
    }

    if meta.file_type().is_dir() {
        let canonical = fs::canonicalize(&dot_git).ok()?;
        return is_valid_git_dir(&canonical, true).then_some(canonical);
    }

    if !meta.file_type().is_file() {
        return None;
    }

    let raw = read_bounded_regular_file(&dot_git, MAX_GIT_POINTER_FILE_BYTES)?;
    let line = raw.trim_end_matches(['\r', '\n']);
    let gitdir_raw = line.strip_prefix("gitdir:")?.trim();
    let canonical_gitdir = resolve_non_symlink_git_pointer(workspace_root, gitdir_raw)?;
    if !is_valid_git_dir(&canonical_gitdir, false) {
        return None;
    }

    let commondir_path = canonical_gitdir.join("commondir");
    if verify_optional_entry(&commondir_path, false, "invalid commondir").ok()? {
        let raw_common = read_bounded_regular_file(&commondir_path, MAX_GIT_POINTER_FILE_BYTES)?;
        let common_rel = raw_common.trim_end_matches(['\r', '\n']).trim();
        let canonical_common = resolve_non_symlink_git_pointer(&canonical_gitdir, common_rel)?;
        is_valid_git_dir(&canonical_common, true).then_some(canonical_common)
    } else {
        // Standalone `.git` file (for example a submodule) must still point
        // to a real Git directory containing an `objects` directory.
        is_valid_git_dir(&canonical_gitdir, true).then_some(canonical_gitdir)
    }
}

fn resolve_non_symlink_git_pointer(base: &Path, raw: &str) -> Option<PathBuf> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return None;
    }
    // Strip trailing slashes and reject empty/root-only paths or trailing `.`
    // leaf components (`/.`) so POSIX `lstat` cannot silently follow a symlink.
    let stripped = raw.trim_end_matches(['/', '\\']);
    if stripped.is_empty()
        || stripped == "."
        || stripped.ends_with("/.")
        || stripped.ends_with("\\.")
    {
        return None;
    }

    let pointer = Path::new(stripped);
    if pointer.is_absolute() {
        if pointer.components().any(|component| {
            matches!(
                component,
                std::path::Component::CurDir | std::path::Component::ParentDir
            )
        }) {
            return None;
        }
        return is_real_dir(pointer)
            .then(|| fs::canonicalize(pointer).ok())
            .flatten();
    }

    // Walk relative pointer components from the canonicalized base so neither
    // intermediate nor leaf components can traverse a symlink.
    let mut current = fs::canonicalize(base).ok()?;
    for component in pointer.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !current.pop() {
                    return None;
                }
            }
            std::path::Component::Normal(segment) => {
                current.push(segment);
                if fs::symlink_metadata(&current)
                    .ok()?
                    .file_type()
                    .is_symlink()
                {
                    return None;
                }
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => return None,
        }
    }
    is_real_dir(&current)
        .then(|| fs::canonicalize(&current).ok())
        .flatten()
}

fn is_valid_git_dir(dir: &Path, require_objects: bool) -> bool {
    if !is_real_dir(dir) {
        return false;
    }
    let Some(head_raw) = read_bounded_regular_file(&dir.join("HEAD"), MAX_GIT_POINTER_FILE_BYTES)
    else {
        return false;
    };
    is_valid_git_head_content(&head_raw) && (!require_objects || is_real_dir(&dir.join("objects")))
}

fn is_valid_git_head_content(raw: &str) -> bool {
    let line = raw.trim_end_matches(['\r', '\n']);
    if line.is_empty() || line.chars().any(char::is_control) {
        return false;
    }
    if let Some(reference) = line.strip_prefix("ref: ") {
        return !reference.trim().is_empty() && !reference.chars().any(char::is_control);
    }
    (line.len() == 40 || line.len() == 64) && line.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn read_bounded_regular_file(path: &Path, max_bytes: usize) -> Option<String> {
    read_bounded_utf8_regular_file(path, max_bytes).ok()
}

fn update_git_info_exclude(target_git_dir: &Path) -> io::Result<()> {
    let info_dir = target_git_dir.join("info");
    let info_exists = verify_optional_entry(
        &info_dir,
        true,
        "git info path is a symlink or non-directory",
    )?;

    let exclude_path = info_dir.join("exclude");
    let existing = if info_exists
        && verify_optional_entry(
            &exclude_path,
            false,
            "git info/exclude is a symlink or non-regular file",
        )? {
        read_bounded_regular_file(&exclude_path, MAX_EXCLUDE_FILE_BYTES).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "git info/exclude could not be safely read",
            )
        })?
    } else {
        String::new()
    };

    let existing_lines: HashSet<&str> = existing.lines().map(str::trim).collect();
    let missing: Vec<&str> = MERRY_GIT_EXCLUDE_ENTRIES
        .iter()
        .copied()
        .filter(|entry| !existing_lines.contains(entry))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }

    if !info_exists {
        match fs::create_dir(&info_dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        if !is_real_dir(&info_dir) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "git info directory became invalid before write",
            ));
        }
    }

    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    for entry in missing {
        updated.push_str(entry);
        updated.push('\n');
    }

    let mut tmp = write_synced_temp_file(&info_dir, ".exclude.merry", updated.as_bytes())?;
    verify_optional_entry(
        &exclude_path,
        false,
        "git info/exclude became a symlink before rename",
    )?;
    fs::rename(tmp.path(), &exclude_path)?;
    tmp.disarm();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{MERRY_GIT_EXCLUDE_ENTRIES, ensure_workspace_merry_git_excludes};
    use std::fs;
    use tempfile::tempdir;

    fn init_fake_git_repo(root: &std::path::Path) -> std::path::PathBuf {
        let git_dir = root.join(".git");
        fs::create_dir_all(git_dir.join("objects")).expect("objects dir");
        fs::create_dir_all(git_dir.join("info")).expect("info dir");
        fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD file");
        git_dir
    }

    #[test]
    fn normal_git_repo_adds_merry_entries_idempotently_and_preserves_existing() {
        let dir = tempdir().expect("tempdir");
        let git_dir = init_fake_git_repo(dir.path());
        let exclude = git_dir.join("info").join("exclude");
        fs::write(&exclude, "# custom\n*.local\n.merry/plans/").expect("seed exclude");

        ensure_workspace_merry_git_excludes(dir.path(), true);
        let first = fs::read_to_string(&exclude).expect("read exclude");
        assert!(first.starts_with("# custom\n*.local\n.merry/plans/\n"));
        for entry in MERRY_GIT_EXCLUDE_ENTRIES {
            assert_eq!(
                first.lines().filter(|line| line.trim() == entry).count(),
                1,
                "expected exactly one {entry} entry in:\n{first}"
            );
        }

        // Second call must be a no-op (idempotent, exact content preserved).
        ensure_workspace_merry_git_excludes(dir.path(), true);
        let second = fs::read_to_string(&exclude).expect("re-read exclude");
        assert_eq!(second, first);
    }

    #[test]
    fn git_worktree_updates_commondir_info_exclude() {
        let dir = tempdir().expect("tempdir");
        let main_repo = dir.path().join("main");
        let main_git = init_fake_git_repo(&main_repo);
        let wt_gitdir = main_git.join("worktrees").join("wt1");
        fs::create_dir_all(&wt_gitdir).expect("worktree gitdir");
        fs::write(
            wt_gitdir.join("HEAD"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .expect("detached HEAD");
        fs::write(wt_gitdir.join("commondir"), "../..\n").expect("commondir");

        let worktree = dir.path().join("wt1");
        fs::create_dir_all(&worktree).expect("worktree root");
        fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", wt_gitdir.display()),
        )
        .expect(".git pointer");

        ensure_workspace_merry_git_excludes(&worktree, true);
        let exclude = main_git.join("info").join("exclude");
        let content = fs::read_to_string(&exclude).expect("commondir exclude written");
        for entry in MERRY_GIT_EXCLUDE_ENTRIES {
            assert!(content.lines().any(|line| line.trim() == entry));
        }
        assert!(
            !wt_gitdir.join("info").join("exclude").exists(),
            "must write to commondir, not per-worktree gitdir"
        );
    }

    #[test]
    fn malicious_git_file_and_symlinks_are_rejected_without_writing() {
        let dir = tempdir().expect("tempdir");

        // 1. Malicious .git file pointing to non-git dir (no HEAD, no objects)
        let evil_target = dir.path().join("evil-non-git");
        fs::create_dir_all(&evil_target).expect("evil target");
        let ws1 = dir.path().join("ws1");
        fs::create_dir_all(&ws1).expect("ws1");
        fs::write(
            ws1.join(".git"),
            format!("gitdir: {}\n", evil_target.display()),
        )
        .expect(".git");
        ensure_workspace_merry_git_excludes(&ws1, true);
        assert!(!evil_target.join("info").exists());

        // 2. Malicious .git file pointing to dir with HEAD but missing objects and commondir
        let fake_head_only = dir.path().join("fake-head-only");
        fs::create_dir_all(&fake_head_only).expect("fake head only");
        fs::write(fake_head_only.join("HEAD"), "ref: refs/heads/main\n").expect("fake HEAD");
        let ws2 = dir.path().join("ws2");
        fs::create_dir_all(&ws2).expect("ws2");
        fs::write(
            ws2.join(".git"),
            format!("gitdir: {}\n", fake_head_only.display()),
        )
        .expect(".git");
        ensure_workspace_merry_git_excludes(&ws2, true);
        assert!(!fake_head_only.join("info").exists());

        // 3. Malicious .git file whose commondir points to non-git dir
        let bad_common = dir.path().join("bad-common");
        fs::create_dir_all(&bad_common).expect("bad common");
        let wt_bad = dir.path().join("wt-bad-gitdir");
        fs::create_dir_all(&wt_bad).expect("wt bad");
        fs::write(wt_bad.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
        fs::write(wt_bad.join("commondir"), "../bad-common\n").expect("commondir");
        let ws3 = dir.path().join("ws3");
        fs::create_dir_all(&ws3).expect("ws3");
        fs::write(ws3.join(".git"), format!("gitdir: {}\n", wt_bad.display())).expect(".git");
        ensure_workspace_merry_git_excludes(&ws3, true);
        assert!(!bad_common.join("info").exists());
        assert!(!wt_bad.join("info").exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            // 4. Symlinked `.git` must be rejected
            let real_repo = dir.path().join("real-repo");
            let real_git = init_fake_git_repo(&real_repo);
            let ws4 = dir.path().join("ws4");
            fs::create_dir_all(&ws4).expect("ws4");
            symlink(&real_git, ws4.join(".git")).expect("symlink .git");
            ensure_workspace_merry_git_excludes(&ws4, true);
            assert!(!real_git.join("info").join("exclude").exists());

            // 5. Symlinked `info/exclude` must be rejected without mutating target
            let ws5 = dir.path().join("ws5");
            let ws5_git = init_fake_git_repo(&ws5);
            let outside_secret = dir.path().join("outside-file.txt");
            fs::write(&outside_secret, "untouched\n").expect("outside file");
            symlink(&outside_secret, ws5_git.join("info").join("exclude"))
                .expect("symlink exclude");
            ensure_workspace_merry_git_excludes(&ws5, true);
            assert_eq!(
                fs::read_to_string(&outside_secret).expect("outside still readable"),
                "untouched\n"
            );

            // 6. Trailing `/` and `/.` on symlinked `gitdir:` or `commondir` must not bypass lstat
            let target_repo = dir.path().join("trailing-slash-repo");
            let target_git = init_fake_git_repo(&target_repo);
            let symlink_git = dir.path().join("symlink-git");
            symlink(&target_git, &symlink_git).expect("symlink git dir");

            for (name, pointer) in [
                (
                    "ws-gitdir-slash",
                    format!("gitdir: {}/\n", symlink_git.display()),
                ),
                (
                    "ws-gitdir-dot",
                    format!("gitdir: {}/.\n", symlink_git.display()),
                ),
            ] {
                let ws = dir.path().join(name);
                fs::create_dir_all(&ws).expect("ws");
                fs::write(ws.join(".git"), pointer).expect(".git");
                ensure_workspace_merry_git_excludes(&ws, true);
                assert!(
                    !target_git.join("info").join("exclude").exists(),
                    "{name} must not follow symlinked gitdir with trailing slash/dot"
                );
            }

            // 7. Relative intermediate symlink in `gitdir:` and trailing `/` on symlinked `commondir`
            let ws_rel = dir.path().join("ws-rel-symlink");
            fs::create_dir_all(&ws_rel).expect("ws_rel");
            symlink(&target_repo, ws_rel.join("link-parent")).expect("symlink parent");
            fs::write(ws_rel.join(".git"), "gitdir: ./link-parent/.git\n").expect(".git");
            ensure_workspace_merry_git_excludes(&ws_rel, true);
            assert!(!target_git.join("info").join("exclude").exists());

            let wt_common_sym = dir.path().join("wt-common-symlink");
            fs::create_dir_all(&wt_common_sym).expect("wt_common_sym");
            fs::write(wt_common_sym.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
            fs::write(
                wt_common_sym.join("commondir"),
                format!("{}/\n", symlink_git.display()),
            )
            .expect("commondir");
            let ws_common = dir.path().join("ws-commondir-slash");
            fs::create_dir_all(&ws_common).expect("ws_common");
            fs::write(
                ws_common.join(".git"),
                format!("gitdir: {}\n", wt_common_sym.display()),
            )
            .expect(".git");
            ensure_workspace_merry_git_excludes(&ws_common, true);
            assert!(
                !target_git.join("info").join("exclude").exists(),
                "commondir pointing to symlink with trailing slash must be rejected"
            );
        }
    }

    #[test]
    fn non_git_directory_and_untrusted_workspace_are_silently_skipped() {
        let dir = tempdir().expect("tempdir");

        // Non-git directory
        let plain = dir.path().join("plain");
        fs::create_dir_all(&plain).expect("plain dir");
        ensure_workspace_merry_git_excludes(&plain, true);
        assert!(!plain.join(".git").exists());

        // Real git repo with workspace_writable == false
        let untrusted = dir.path().join("untrusted");
        let untrusted_git = init_fake_git_repo(&untrusted);
        ensure_workspace_merry_git_excludes(&untrusted, false);
        assert!(
            !untrusted_git.join("info").join("exclude").exists(),
            "untrusted workspace must never be modified"
        );
    }
}
