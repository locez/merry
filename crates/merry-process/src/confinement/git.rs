//! Git-specific sandbox filesystem grants: user Git config files and
//! verified linked-worktree `common_dir` mounts.

use super::{blocked_by_policy, push_if_exists, push_path};
use merry_core::host_paths::{BroadDirChecker, paths_overlap, resolve_path_with_existing_ancestor};
use merry_runtime::{PathAccess, PathAccessRule, PathAccessRuleSource};
use std::path::{Path, PathBuf};

pub(super) fn push_git_user_files(
    read_only: &mut Vec<PathBuf>,
    home: &Path,
    xdg_config_home: Option<&Path>,
    rules: &[PathAccessRule],
) {
    for path in git_user_file_candidates(home, absolute_xdg_config_home(xdg_config_home)) {
        if !blocked_by_policy(&path, rules) {
            push_if_exists(read_only, &path);
        }
    }
}

/// Grants a verified linked Git worktree's shared `common_dir` inside the
/// sandbox, subject to overly-broad directory guards and explicit policy
/// ceilings (`Deny` skips to avoid allow-list conflicts; `ReadOnly` ceilings
/// downgrade to `read_only`).
pub(super) fn push_worktree_git_common_dir(
    read_only: &mut Vec<PathBuf>,
    read_write: &mut Vec<PathBuf>,
    resolved_workspace: &Path,
    home: &Path,
    path_rules: &[PathAccessRule],
    workspace_writable: bool,
) {
    let Some(common_dir) =
        merry_runtime::resolve_verified_linked_worktree_common_dir(resolved_workspace)
    else {
        return;
    };
    push_verified_worktree_common_dir(
        read_only,
        read_write,
        resolved_workspace,
        &common_dir,
        home,
        path_rules,
        workspace_writable,
    );
}

fn push_verified_worktree_common_dir(
    read_only: &mut Vec<PathBuf>,
    read_write: &mut Vec<PathBuf>,
    resolved_workspace: &Path,
    common_dir: &Path,
    home: &Path,
    path_rules: &[PathAccessRule],
    workspace_writable: bool,
) {
    // Skip only when `common_dir` is already inside the workspace; bare-repo
    // layouts with worktrees nested under `common_dir` remain allowed subject
    // to the broad-directory and policy ceiling checks below.
    if common_dir.starts_with(resolved_workspace)
        || BroadDirChecker::from_env_with_home(Some(home)).is_overly_broad(common_dir)
    {
        return;
    }

    let mut blocked_for_write = !workspace_writable;
    for rule in path_rules {
        let resolved_rule = resolve_path_with_existing_ancestor(rule.path());
        if !paths_overlap(common_dir, &resolved_rule) {
            continue;
        }
        if rule.access() == PathAccess::Deny {
            return;
        }
        if rule.access() == PathAccess::ReadOnly
            && matches!(
                rule.source(),
                PathAccessRuleSource::ProductReadOnly | PathAccessRuleSource::TrustedGlobalConfig
            )
        {
            blocked_for_write = true;
        }
    }

    push_path(
        if blocked_for_write {
            read_only
        } else {
            read_write
        },
        common_dir,
    );
}

/// Git's default user files. A custom `core.excludesFile` is not followed.
///
/// `~/.git-credentials` and `git/credentials` stay off this list. Shell startup
/// files stay off it too: home remains traverse-only.
fn git_user_file_candidates(home: &Path, xdg_config_home: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = vec![home.join(".gitconfig")];
    for root in [
        Some(home.join(".config")),
        xdg_config_home.map(Path::to_path_buf),
    ]
    .into_iter()
    .flatten()
    {
        let git = root.join("git");
        for name in ["config", "ignore", "attributes"] {
            paths.push(git.join(name));
        }
    }
    paths
}

fn absolute_xdg_config_home(value: Option<&Path>) -> Option<&Path> {
    value.filter(|path| path.is_absolute())
}

#[cfg(test)]
mod tests {
    use super::{
        absolute_xdg_config_home, git_user_file_candidates, push_verified_worktree_common_dir,
    };
    use merry_core::host_paths::canonicalize_clean;
    use merry_runtime::{PathAccess, PathAccessRule, PathAccessRuleSource};
    use std::{
        fs,
        path::{Path, PathBuf},
    };
    use tempfile::tempdir;

    #[test]
    fn git_user_files_include_the_xdg_trio_and_skip_credentials() {
        let (home, xdg) = (Path::new("/home/alice"), Path::new("/srv/xdg"));
        let paths = git_user_file_candidates(home, Some(xdg));
        assert!(paths.iter().any(|path| path == &home.join(".gitconfig")));
        for name in ["config", "ignore", "attributes"] {
            assert!(
                paths
                    .iter()
                    .any(|path| path == &home.join(".config/git").join(name))
            );
            assert!(paths.iter().any(|path| path == &xdg.join("git").join(name)));
        }
        assert!(
            paths
                .iter()
                .all(|path| !path.ends_with("git-credentials") && !path.ends_with("credentials"))
        );
    }

    #[test]
    fn relative_xdg_config_home_is_not_a_git_grant() {
        assert!(absolute_xdg_config_home(Some(Path::new("relative"))).is_none());
        assert!(absolute_xdg_config_home(None).is_none());
    }

    fn run_grant(
        workspace: &Path,
        common_dir: &Path,
        home: &Path,
        rules: &[PathAccessRule],
        writable: bool,
    ) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let (mut ro, mut rw) = (Vec::new(), Vec::new());
        push_verified_worktree_common_dir(
            &mut ro, &mut rw, workspace, common_dir, home, rules, writable,
        );
        (ro, rw)
    }

    #[test]
    fn worktree_common_dir_respects_writability_broad_guard_and_policy_ceilings() {
        let dir = tempdir().expect("tempdir");
        let root = canonicalize_clean(dir.path()).expect("canonical tempdir");
        let (home, main_repo, worktree) = (root.join("home"), root.join("main"), root.join("wt"));
        let (common_dir, nested_common) = (main_repo.join(".git"), worktree.join(".git-inside"));
        for path in [&home, &common_dir, &worktree, &nested_common] {
            fs::create_dir_all(path).expect("mkdir");
        }

        assert_eq!(
            run_grant(&worktree, &common_dir, &home, &[], true),
            (vec![], vec![common_dir.clone()])
        );
        assert_eq!(
            run_grant(&worktree, &common_dir, &home, &[], false),
            (vec![common_dir.clone()], vec![])
        );
        assert_eq!(
            run_grant(&worktree, &nested_common, &home, &[], true),
            (vec![], vec![])
        );

        for (path, src) in [
            (main_repo.clone(), PathAccessRuleSource::TrustedGlobalConfig),
            (
                common_dir.join("hooks"),
                PathAccessRuleSource::TrustedGlobalConfig,
            ),
            (common_dir.clone(), PathAccessRuleSource::ProductPrivate),
        ] {
            let rules = [PathAccessRule::new(path, PathAccess::Deny, src)];
            assert_eq!(
                run_grant(&worktree, &common_dir, &home, &rules, true),
                (vec![], vec![])
            );
        }

        for (path, src) in [
            (main_repo.clone(), PathAccessRuleSource::TrustedGlobalConfig),
            (
                common_dir.join("hooks"),
                PathAccessRuleSource::TrustedGlobalConfig,
            ),
            (main_repo.clone(), PathAccessRuleSource::ProductReadOnly),
        ] {
            let rules = [PathAccessRule::new(path, PathAccess::ReadOnly, src)];
            assert_eq!(
                run_grant(&worktree, &common_dir, &home, &rules, true),
                (vec![common_dir.clone()], vec![])
            );
        }

        for broad in [home.as_path(), Path::new("/")] {
            assert_eq!(
                run_grant(&worktree, broad, &home, &[], true),
                (vec![], vec![])
            );
        }
    }

    #[test]
    fn linked_worktree_wires_into_prepare_launch_seatbelt_and_rule_checks() {
        use super::super::{SandboxWorkspace, check_sandbox_rules, prepare_launch, seatbelt};
        use crate::process_runner::{WorkspaceProcessEnvironment, tests::fixture_root};
        use merry_runtime::{ProcessActionIntent, ProcessEnvPolicy};

        let root = tempfile::tempdir_in(fixture_root()).expect("fixture dir");
        let root_path = canonicalize_clean(root.path()).expect("canonical fixture dir");
        let (home, main_repo, worktree) = (
            root_path.join("home"),
            root_path.join("main"),
            root_path.join("wt"),
        );
        let common_dir = main_repo.join(".git");
        let wt_gitdir = common_dir.join("worktrees/wt");
        for path in [&home, &common_dir.join("objects"), &wt_gitdir, &worktree] {
            fs::create_dir_all(path).expect("mkdir");
        }
        fs::write(common_dir.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
        fs::write(wt_gitdir.join("HEAD"), "ref: refs/heads/wt\n").expect("wt HEAD");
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

        let env = WorkspaceProcessEnvironment::new("/usr/bin", &home, "/tmp").expect("env");
        let intent = ProcessActionIntent::new(
            vec!["pwd".to_owned()],
            None,
            ProcessEnvPolicy::empty(),
            None,
            1024,
            1024,
        )
        .expect("intent");
        let common = common_dir.to_str().expect("utf-8 common_dir");
        let has = |list: &[String], target: &str| list.iter().any(|p| p == target);

        let rw = prepare_launch(
            &intent,
            SandboxWorkspace::root(&worktree),
            &env,
            false,
            &[],
            &[],
            true,
        )
        .expect("rw");
        assert!(has(rw.read_write(), common) && !has(rw.read_only(), common));
        let rw_sb = seatbelt::profile(&rw);
        assert!(rw_sb.contains(&format!("(allow file-write* (subpath \"{common}\"))")));
        assert!(rw_sb.contains(&format!(
            "(allow network-bind (local unix-socket (subpath \"{common}\")))"
        )));

        let ro = prepare_launch(
            &intent,
            SandboxWorkspace::root(&worktree),
            &env,
            false,
            &[],
            &[],
            false,
        )
        .expect("ro");
        assert!(has(ro.read_only(), common) && !has(ro.read_write(), common));
        let ro_sb = seatbelt::profile(&ro);
        assert!(ro_sb.contains(&format!("(allow file-read* (subpath \"{common}\"))")));
        assert!(!ro_sb.contains(&format!("(allow file-write* (subpath \"{common}\"))")));

        let deny = [PathAccessRule::new(
            common_dir.join("hooks"),
            PathAccess::Deny,
            PathAccessRuleSource::TrustedGlobalConfig,
        )];
        check_sandbox_rules(&worktree, &env, &deny, &[], true)
            .expect("deny skips auto-grant cleanly");
    }
}
