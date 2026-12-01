//! Git subcommand parsing, read-only inspection, and metadata-write classification.

#[cfg(windows)]
use super::windows_shell::analyze_powershell_script;
use super::{
    is_positive_decimal, is_read_only_direct_process_argv, is_workspace_relative_file_argument,
    shell::{ShellKind, executable_name, parse_bash_security_analysis},
    strip_shell_command_prefixes,
};

const FORBIDDEN_GIT_SUBCOMMANDS: &[&str] = &[
    "add",
    "apply",
    "cherry-pick",
    "clean",
    "commit",
    "merge",
    "mv",
    "pull",
    "push",
    "rebase",
    "reset",
    "restore",
    "rm",
    "stash",
    "switch",
];

pub(super) fn is_read_only_git_command(subcommand: &str, args: &[String]) -> bool {
    match subcommand {
        "status" => {
            let mut short = false;
            let mut branch = false;
            for argument in args {
                match argument.as_str() {
                    "--short" if !short => short = true,
                    "--branch" if !branch => branch = true,
                    _ => return false,
                }
            }
            true
        }
        "branch" => matches!(args, [arg] if arg.as_str() == "--show-current"),
        "log" => args
            .iter()
            .all(|arg| arg.as_str() == "--oneline" || is_git_count_arg(arg)),
        "diff" => is_read_only_git_diff_args(args),
        "show" => is_read_only_git_show_args(args),
        _ => false,
    }
}

fn is_git_count_arg(argument: &str) -> bool {
    let Some(count) = argument.strip_prefix('-') else {
        return false;
    };
    is_positive_decimal(count)
}

fn is_read_only_git_diff_args(args: &[String]) -> bool {
    match args {
        [] => true,
        [separator, path] if separator.as_str() == "--" => {
            is_workspace_relative_file_argument(path)
        }
        _ => false,
    }
}

fn is_read_only_git_show_args(args: &[String]) -> bool {
    match args {
        [arg] => !arg.starts_with('-') && !arg.contains(':'),
        [stat, rev] if stat.as_str() == "--stat" => !rev.starts_with('-') && !rev.contains(':'),
        _ => false,
    }
}

pub(super) fn git_invocation_is_forbidden(argv: &[String]) -> bool {
    let Some((subcommand, sub_args)) = git_subcommand_and_args(argv) else {
        return false;
    };
    if subcommand == "stash" && is_read_only_git_stash_args(sub_args) {
        return false;
    }
    FORBIDDEN_GIT_SUBCOMMANDS.contains(&subcommand)
}

/// Returns the git subcommand and its trailing arguments, skipping recognized
/// global git options before the subcommand.
fn git_subcommand_and_args(argv: &[String]) -> Option<(&str, &[String])> {
    let mut index = 1;
    while let Some(arg) = argv.get(index) {
        if matches!(
            arg.as_str(),
            "-C" | "-c"
                | "--git-dir"
                | "--work-tree"
                | "--namespace"
                | "--super-prefix"
                | "--exec-path"
                | "--config-env"
        ) {
            index += 2;
            continue;
        }
        if arg.starts_with('-') {
            index += 1;
            continue;
        }
        return Some((arg.as_str(), &argv[index + 1..]));
    }
    None
}

pub(super) fn shell_script_contains_git_metadata_write(kind: ShellKind, script: &str) -> bool {
    match kind {
        ShellKind::Bash => {
            let Some(analysis) = parse_bash_security_analysis(script) else {
                return true;
            };
            analysis
                .commands
                .iter()
                .map(Vec::as_slice)
                .any(is_git_metadata_write_argv)
        }
        #[cfg(windows)]
        ShellKind::PowerShell => {
            let Some(analysis) = analyze_powershell_script(script) else {
                return true;
            };
            analysis
                .commands
                .iter()
                .map(Vec::as_slice)
                .any(is_git_metadata_write_argv)
        }
        #[cfg(windows)]
        ShellKind::Cmd => true,
    }
}

pub(super) fn is_git_metadata_write_argv(argv: &[String]) -> bool {
    let argv = strip_shell_command_prefixes(argv);
    let Some(executable) = argv.first() else {
        return false;
    };
    executable_name(executable) == "git" && !is_read_only_git_argv_for_host_review(argv)
}

/// Fail-closed read-only git detector used by host-mode path/metadata review.
///
/// Kept separate from the narrow SP3-A `Informational` lane so read-only git
/// inspection (`git diff --cached`, `git status -sb`, `git rev-parse HEAD`,
/// `git log -n 5`, `git branch -a`, `git remote -v`, `git stash list`, etc.)
/// does not trigger unnecessary host-mode permission reviews while mutating
/// subcommands and config/path overrides stay reviewed.
fn is_read_only_git_argv_for_host_review(argv: &[String]) -> bool {
    if is_read_only_direct_process_argv(argv) {
        return true;
    }
    if argv.len() == 2 && matches!(argv[1].as_str(), "--version" | "-v" | "--help" | "-h") {
        return true;
    }

    // Reject global git options that inject config, override repository paths,
    // or execute external helpers before the subcommand.
    let mut index = 1;
    let subcommand = loop {
        let Some(arg) = argv.get(index) else {
            return false;
        };
        if matches!(
            arg.as_str(),
            "-c" | "--config-env"
                | "--git-dir"
                | "--work-tree"
                | "--exec-path"
                | "--namespace"
                | "--super-prefix"
                | "--bare"
        ) || arg.starts_with("--git-dir=")
            || arg.starts_with("--work-tree=")
            || arg.starts_with("--exec-path=")
            || arg.starts_with("--config-env=")
            || arg.starts_with("-c")
        {
            return false;
        }
        if arg == "-C" {
            let Some(dir) = argv.get(index + 1) else {
                return false;
            };
            if !is_workspace_relative_file_argument(dir) {
                return false;
            }
            index += 2;
            continue;
        }
        if matches!(arg.as_str(), "--no-pager" | "-p" | "--paginate") {
            index += 1;
            continue;
        }
        if arg.starts_with('-') {
            return false;
        }
        break arg.as_str();
    };
    let args = &argv[index + 1..];

    // Reject output-writing or external-command options on query subcommands.
    let has_unsafe_query_flag = args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "-o" | "--output" | "--ext-diff" | "--textconv"
        ) || arg.starts_with("--output=")
    });
    if has_unsafe_query_flag {
        return false;
    }

    match subcommand {
        "status" | "diff" | "log" | "show" | "blame" | "shortlog" | "describe" | "rev-parse"
        | "rev-list" | "ls-files" | "ls-tree" | "cat-file" | "merge-base" | "name-rev" | "grep"
        | "whatchanged" => true,
        "branch" => is_read_only_git_branch_args(args),
        "tag" => is_read_only_git_tag_args(args),
        "remote" => is_read_only_git_remote_args(args),
        "stash" => is_read_only_git_stash_args(args),
        "worktree" => matches!(args.first().map(String::as_str), Some("list")),
        "config" => is_read_only_git_config_args(args),
        _ => false,
    }
}

fn is_read_only_git_branch_args(args: &[String]) -> bool {
    if args.is_empty() {
        return true;
    }
    let mut index = 0;
    let mut saw_list_flag = false;
    while let Some(arg) = args.get(index) {
        match arg.as_str() {
            "--show-current" | "-a" | "--all" | "-r" | "--remotes" | "-l" | "--list" | "-v"
            | "-vv" | "--verbose" | "--merged" | "--no-merged" => {
                saw_list_flag = true;
                index += 1;
            }
            "--contains" | "--points-at" | "--sort" | "--format" => {
                if args.get(index + 1).is_none() {
                    return false;
                }
                saw_list_flag = true;
                index += 2;
            }
            _ if arg.starts_with("--sort=")
                || arg.starts_with("--format=")
                || arg.starts_with("--contains=")
                || arg.starts_with("--points-at=") =>
            {
                saw_list_flag = true;
                index += 1;
            }
            _ => return false,
        }
    }
    saw_list_flag
}

fn is_read_only_git_tag_args(args: &[String]) -> bool {
    if args.is_empty() {
        return true;
    }
    let mut index = 0;
    let mut saw_list_flag = false;
    while let Some(arg) = args.get(index) {
        match arg.as_str() {
            "-l" | "--list" | "-n" => {
                saw_list_flag = true;
                index += 1;
            }
            "--contains" | "--points-at" | "--sort" | "--format" => {
                if args.get(index + 1).is_none() {
                    return false;
                }
                saw_list_flag = true;
                index += 2;
            }
            _ if arg.starts_with("--sort=")
                || arg.starts_with("--format=")
                || arg.starts_with("--contains=")
                || arg.starts_with("--points-at=") =>
            {
                saw_list_flag = true;
                index += 1;
            }
            _ => return false,
        }
    }
    saw_list_flag
}

fn is_read_only_git_remote_args(args: &[String]) -> bool {
    match args {
        [] => true,
        [flag] if matches!(flag.as_str(), "-v" | "--verbose") => true,
        [sub, ..] if matches!(sub.as_str(), "show" | "get-url") => true,
        _ => false,
    }
}

fn is_read_only_git_stash_args(args: &[String]) -> bool {
    matches!(args.first().map(String::as_str), Some("list" | "show"))
}

fn is_read_only_git_config_args(args: &[String]) -> bool {
    let mut saw_read_flag = false;
    for arg in args {
        if matches!(
            arg.as_str(),
            "--unset"
                | "--unset-all"
                | "--replace-all"
                | "--add"
                | "--rename-section"
                | "--remove-section"
                | "--edit"
                | "-e"
                | "--file"
                | "-f"
        ) || arg.starts_with("--file=")
        {
            return false;
        }
        if matches!(
            arg.as_str(),
            "--get" | "--get-all" | "--get-regexp" | "--list" | "-l" | "--show-origin"
        ) {
            saw_read_flag = true;
        }
    }
    saw_read_flag
}
