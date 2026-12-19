//! Per-command workspace confinement.
//!
//! Linux applies Landlock to the filesystem and, when that command was not
//! granted network, a seccomp filter that rejects IPv4 and IPv6 sockets.
//! macOS applies a Seatbelt profile through `sandbox-exec`. The Merry process
//! stays unrestricted; only the helper that execs the command is confined.
//!
//! Landlock is an allow list. A deny or review path that sits inside an
//! allowed directory cannot be subtracted. That conflict is checked when the
//! sandbox backend is created and again for each launch, instead of exposing
//! the path.

use merry_runtime::{
    HostIntegration, PathAccess, PathAccessRule, PathAccessRuleSource, ProcessActionIntent,
    ProcessRunnerError,
};
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::process_runner::{WorkspaceProcessEnvironment, process_current_dir};
use merry_core::host_paths::{paths_overlap, resolve_path_with_existing_ancestor};

mod browser;
mod os_baseline;
mod seatbelt;

pub use browser::BrowserSandboxProfile;
#[cfg(target_os = "linux")]
pub(crate) use linux::safe_existing_parent_for_landlock;
#[cfg(target_os = "macos")]
use os_baseline::MACOS_READ_ONLY_DIRECTORIES;
pub(crate) use os_baseline::is_os_baseline_path;
use os_baseline::{READ_ONLY_DIRECTORIES, READ_ONLY_FILES, READ_WRITE_DIRECTORIES};

pub(crate) async fn spawn_sandboxed_browser(
    executable: &Path,
    args: &[String],
    profile_dir: &Path,
    denied_paths: &[PathBuf],
    env_isolation: &crate::ProcessEnvIsolation,
) -> Result<tokio::process::Child, ProcessRunnerError> {
    BrowserSandboxProfile::new(executable, profile_dir)
        .with_env_isolation(env_isolation.clone())
        .with_denied_paths(denied_paths.iter().cloned())
        .spawn(args)
        .await
}

const HELPER_ENV: &str = "MERRY_SANDBOX_HELPER";
const POLICY_ENV: &str = "MERRY_SANDBOX_POLICY";
const STDIN_POLICY_SENTINEL: &str = "stdin";
const SETUP_EXIT_CODE: i32 = 126;

static SELF_EXEC_HELPER_REGISTERED: AtomicBool = AtomicBool::new(false);

/// One command plus the confinement the helper applies before `exec`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SandboxLaunch {
    program: String,
    args: Vec<String>,
    cwd: String,
    env: Vec<(String, String)>,
    remove_env: Vec<String>,
    network: bool,
    read_only: Vec<String>,
    read_write: Vec<String>,
    #[serde(default)]
    deny: Vec<String>,
    #[serde(default)]
    read_only_overrides: Vec<String>,
    #[serde(default)]
    approved_private_read_only: Vec<String>,
    #[serde(default)]
    approved_private_read_write: Vec<String>,
    #[serde(default)]
    required_paths: Vec<String>,
    #[serde(default)]
    allow_browser_mach_rendezvous: bool,
}

impl SandboxLaunch {
    pub(crate) fn network(&self) -> bool {
        self.network
    }

    #[cfg(test)]
    pub(crate) fn cwd(&self) -> &str {
        &self.cwd
    }

    #[cfg(test)]
    pub(crate) fn read_only(&self) -> &[String] {
        &self.read_only
    }

    #[cfg(test)]
    pub(crate) fn read_write(&self) -> &[String] {
        &self.read_write
    }

    #[cfg(test)]
    pub(crate) fn env(&self) -> &[(String, String)] {
        &self.env
    }

    pub(crate) fn remove_env(&self) -> &[String] {
        &self.remove_env
    }
}

/// Reports whether this process was spawned as the sandbox helper.
///
/// Calling this at startup in `main` also marks the current executable as
/// supporting self-exec sandbox helper fallback. Executables that never call
/// this entrypoint (such as Cargo `libtest` binaries or host SDK runtimes)
/// fail closed instead of recursively re-executing themselves.
#[must_use]
pub fn sandbox_helper_requested() -> bool {
    SELF_EXEC_HELPER_REGISTERED.store(true, Ordering::Release);
    env::var_os(HELPER_ENV).is_some() && env::var_os(POLICY_ENV).is_some()
}

/// Applies the policy named by [`POLICY_ENV`](Self) and executes the command.
///
/// On success this function does not return. Setup failures print a
/// `merry-sandbox:` line and exit [`SETUP_EXIT_CODE`].
pub fn sandbox_helper_main() -> ! {
    if let Err(error) = apply_and_exec() {
        eprintln!("merry-sandbox: {error}");
        std::process::exit(SETUP_EXIT_CODE);
    }
    unreachable!("sandbox helper exec returns only on failure");
}

/// Checks that the kernel sandbox used for workspace mode can be created.
///
/// This does not confine the calling process.
pub fn probe_workspace_sandbox() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        linux::probe()
    }
    #[cfg(target_os = "macos")]
    {
        seatbelt::probe()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Err(format!(
            "workspace sandbox is unavailable on {}",
            std::env::consts::OS
        ))
    }
}

pub(crate) struct SandboxWorkspace<'a> {
    pub(crate) root: &'a Path,
    pub(crate) default_working_dir: Option<&'a Path>,
}

#[cfg(test)]
impl<'a> SandboxWorkspace<'a> {
    pub(crate) const fn root(root: &'a Path) -> Self {
        Self {
            root,
            default_working_dir: None,
        }
    }
}

pub(crate) fn prepare_launch(
    intent: &ProcessActionIntent,
    workspace: SandboxWorkspace<'_>,
    environment: &WorkspaceProcessEnvironment,
    network_allowed: bool,
    path_rules: &[PathAccessRule],
    required_rules: &[PathAccessRule],
    workspace_writable: bool,
) -> Result<SandboxLaunch, ProcessRunnerError> {
    let cwd_root = workspace.root;
    let Some((program, args)) = intent.argv().split_first() else {
        return Err(ProcessRunnerError::infrastructure(
            "validated process argv was unexpectedly empty",
        ));
    };
    let default_cwd_base = match workspace.default_working_dir {
        Some(rel) => cwd_root.join(rel),
        None => cwd_root.to_path_buf(),
    };
    let cwd = process_current_dir(Some(&default_cwd_base), intent);
    let resolved_root = resolve_path_with_existing_ancestor(cwd_root);
    let resolved_cwd = resolve_path_with_existing_ancestor(&cwd);
    if resolved_cwd != resolved_root && !resolved_cwd.starts_with(&resolved_root) {
        return Err(ProcessRunnerError::infrastructure(format!(
            "process cwd `{}` resolves outside the workspace root `{}`",
            cwd.display(),
            resolved_root.display()
        )));
    }
    let (read_only, read_write) =
        filesystem_grants(cwd_root, environment, path_rules, workspace_writable);
    ensure_exclusions_are_enforceable(
        cwd_root,
        environment.temporary_directory(),
        &read_only,
        &read_write,
        path_rules,
        workspace_writable,
    )?;

    let mut remove_env = vec![HELPER_ENV.to_owned(), POLICY_ENV.to_owned()];
    for name in environment.env_isolation().resolve_removed_names() {
        if let Some(name) = name.to_str()
            && !name.contains('\0')
            && !remove_env.iter().any(|existing| existing == name)
        {
            remove_env.push(name.to_owned());
        }
    }
    let mut env = vec![
        (
            "PATH".to_owned(),
            os_to_string(environment.path_value(), "PATH")?,
        ),
        (
            "HOME".to_owned(),
            path_to_string(environment.home_path(), "HOME")?,
        ),
        (
            "TMPDIR".to_owned(),
            path_to_string(environment.temporary_directory(), "TMPDIR")?,
        ),
        (
            "PWD".to_owned(),
            path_to_string(&resolved_cwd, "process cwd")?,
        ),
    ];
    for (name, value) in environment.environment_overrides() {
        let name = os_to_string(name, "sandbox process environment name")?;
        let value = os_to_string(value, "sandbox process environment value")?;
        env.retain(|(existing, _)| existing != &name);
        if !environment
            .env_isolation()
            .is_explicitly_removed(std::ffi::OsStr::new(&name))
        {
            remove_env.retain(|existing| existing != &name);
        }
        env.push((name, value));
    }
    append_host_integration_env(environment, &mut env, &mut remove_env)?;

    let deny = denied_paths(path_rules);
    let read_only_overrides = product_read_only_paths(path_rules);
    let (approved_private_read_only, approved_private_read_write) =
        approved_product_private_paths(path_rules, &resolved_root, workspace_writable);
    let required_paths = required_permission_review_paths(required_rules, &read_only, &read_write);
    Ok(SandboxLaunch {
        program: program.clone(),
        args: args.to_vec(),
        cwd: path_to_string(&resolved_cwd, "process cwd")?,
        env,
        remove_env,
        network: network_allowed,
        read_only: strings_from_paths(&read_only)?,
        read_write: strings_from_paths(&read_write)?,
        deny: strings_from_paths(&deny)?,
        read_only_overrides: strings_from_paths(&read_only_overrides)?,
        approved_private_read_only: strings_from_paths(&approved_private_read_only)?,
        approved_private_read_write: strings_from_paths(&approved_private_read_write)?,
        required_paths: strings_from_paths(&required_paths)?,
        allow_browser_mach_rendezvous: false,
    })
}

pub(crate) fn helper_program() -> Result<PathBuf, ProcessRunnerError> {
    let explicit = explicit_helper_program();
    let current = env::current_exe().ok();
    let self_exec_registered = SELF_EXEC_HELPER_REGISTERED.load(Ordering::Acquire);
    #[cfg(target_os = "linux")]
    let proc_self_exe_exists = Path::new("/proc/self/exe").exists();
    #[cfg(not(target_os = "linux"))]
    let proc_self_exe_exists = false;

    resolve_helper_program(
        explicit,
        current.as_deref(),
        self_exec_registered,
        proc_self_exe_exists,
    )
}

fn resolve_helper_program(
    explicit: Option<PathBuf>,
    current_exe: Option<&Path>,
    self_exec_registered: bool,
    proc_self_exe_exists: bool,
) -> Result<PathBuf, ProcessRunnerError> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    if let Some(current) = current_exe
        && let Some(profile_dir) = cargo_test_profile_dir(current)
    {
        let helper = profile_dir.join("merry-sandbox-helper");
        if helper.is_file() {
            return Ok(helper);
        }
        return Err(ProcessRunnerError::infrastructure(format!(
            "sandbox helper binary `{}` was not found; build it first with `cargo build -p merry-process --bin merry-sandbox-helper` or set {HELPER_ENV} (refusing to re-exec test binary `{}`)",
            helper.display(),
            current.display()
        )));
    }
    if !self_exec_registered {
        return Err(ProcessRunnerError::infrastructure(format!(
            "workspace sandbox helper is unavailable: current executable did not register `merry_process::sandbox_helper_requested()` at startup; build `merry-sandbox-helper` or set {HELPER_ENV} to a helper binary path"
        )));
    }
    // On Linux, `env::current_exe()` reads `/proc/self/exe` into a path string
    // that becomes `... (deleted)` once the running binary is replaced or
    // unlinked during an in-place upgrade, causing `ENOENT` on spawn. Spawning
    // `/proc/self/exe` directly executes the kernel's live open inode for this
    // process, avoiding both `ENOENT` and policy-schema skew against a newer
    // binary installed at the old path.
    if cfg!(target_os = "linux") && proc_self_exe_exists {
        return Ok(PathBuf::from("/proc/self/exe"));
    }
    if let Some(current) = current_exe {
        return Ok(current.to_path_buf());
    }
    Err(ProcessRunnerError::infrastructure(
        "could not resolve current executable for workspace sandbox helper",
    ))
}

pub(crate) fn explicit_helper_program() -> Option<PathBuf> {
    env::var_os(HELPER_ENV)
        .filter(|value| Path::new(value).is_file())
        .map(PathBuf::from)
}

#[cfg(target_os = "macos")]
pub(crate) fn direct_seatbelt_command(launch: &SandboxLaunch) -> tokio::process::Command {
    seatbelt::build_tokio_command(launch)
}

pub(crate) fn encode_policy(launch: &SandboxLaunch) -> Result<Vec<u8>, ProcessRunnerError> {
    serde_json::to_vec(launch).map_err(|source| {
        ProcessRunnerError::infrastructure(format!("failed to encode sandbox policy: {source}"))
    })
}

pub(crate) fn policy_env_name() -> &'static str {
    POLICY_ENV
}

pub(crate) fn policy_stdin_sentinel() -> &'static str {
    STDIN_POLICY_SENTINEL
}

pub(crate) fn helper_env_name() -> &'static str {
    HELPER_ENV
}

pub(crate) fn setup_failure(stderr: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stderr);
    text.lines()
        .find(|line| line.starts_with("merry-sandbox:"))
        .map(|line| line.trim().to_owned())
}

fn apply_and_exec() -> Result<(), String> {
    let policy_source =
        env::var(POLICY_ENV).map_err(|_| "sandbox helper was started without a policy")?;
    if policy_source != STDIN_POLICY_SENTINEL {
        return Err("sandbox helper only accepts policies streamed over stdin".to_owned());
    }
    let mut bytes = Vec::new();
    std::io::stdin()
        .read_to_end(&mut bytes)
        .map_err(|source| format!("failed to read sandbox policy from stdin: {source}"))?;
    redirect_stdin_to_dev_null()?;
    let launch: SandboxLaunch = serde_json::from_slice(&bytes)
        .map_err(|source| format!("sandbox policy is invalid: {source}"))?;
    apply_confinement(&launch)?;
    let mut command = Command::new(&launch.program);
    command.args(&launch.args).current_dir(&launch.cwd);
    for (name, value) in &launch.env {
        command.env(name, value);
    }
    for name in &launch.remove_env {
        command.env_remove(name);
    }
    command.env_remove(HELPER_ENV);
    command.env_remove(POLICY_ENV);
    let error = command.exec_error();
    Err(format!("failed to execute `{}`: {error}", launch.program))
}

fn redirect_stdin_to_dev_null() -> Result<(), String> {
    let dev_null = fs::File::open("/dev/null")
        .map_err(|source| format!("failed to open /dev/null for sandbox stdin: {source}"))?;
    rustix::stdio::dup2_stdin(&dev_null)
        .map_err(|source| format!("failed to redirect sandbox stdin to /dev/null: {source}"))?;
    Ok(())
}

fn apply_confinement(launch: &SandboxLaunch) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        linux::apply(launch)
    }
    #[cfg(target_os = "macos")]
    {
        seatbelt::apply(launch)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = launch;
        Err(format!(
            "workspace sandbox is unavailable on {}",
            std::env::consts::OS
        ))
    }
}

/// Checks configured and built-in grants before a session accepts commands.
///
/// The command cwd is the workspace root. A later launch repeats the check
/// with that command's cwd and any paths approved during the session.
pub(crate) fn check_sandbox_rules(
    cwd_root: &Path,
    environment: &WorkspaceProcessEnvironment,
    path_rules: &[PathAccessRule],
    required_rules: &[PathAccessRule],
    workspace_writable: bool,
) -> Result<(), ProcessRunnerError> {
    let (read_only, read_write) =
        filesystem_grants(cwd_root, environment, path_rules, workspace_writable);
    ensure_exclusions_are_enforceable(
        cwd_root,
        environment.temporary_directory(),
        &read_only,
        &read_write,
        path_rules,
        workspace_writable,
    )?;
    #[cfg(target_os = "linux")]
    linux::ensure_required_paths_exist(
        cwd_root,
        environment,
        path_rules,
        required_rules,
        &read_only,
        &read_write,
        workspace_writable,
    )?;
    #[cfg(not(target_os = "linux"))]
    let _ = required_rules;
    Ok(())
}

fn filesystem_grants(
    cwd_root: &Path,
    environment: &WorkspaceProcessEnvironment,
    path_rules: &[PathAccessRule],
    workspace_writable: bool,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut read_write = Vec::new();
    let mut read_only = Vec::new();
    let resolved_workspace = resolve_path_with_existing_ancestor(cwd_root);
    if workspace_writable {
        push_path(&mut read_write, &resolved_workspace);
    } else {
        push_path(&mut read_only, &resolved_workspace);
    }
    for path in READ_WRITE_DIRECTORIES {
        let path = Path::new(path);
        if path.exists() || !cfg!(target_os = "macos") {
            push_directory(&mut read_write, path);
        }
    }
    push_directory(&mut read_write, environment.temporary_directory());
    for path in READ_ONLY_DIRECTORIES {
        push_if_exists(&mut read_only, Path::new(path));
    }
    #[cfg(target_os = "macos")]
    for path in MACOS_READ_ONLY_DIRECTORIES {
        push_if_exists(&mut read_only, Path::new(path));
    }
    for path in READ_ONLY_FILES {
        push_if_exists(&mut read_only, Path::new(path));
    }
    let xdg_config_home = env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    push_git_user_files(
        &mut read_only,
        environment.home_path(),
        xdg_config_home.as_deref(),
        path_rules,
    );

    for rule in path_rules {
        if rule.access() == PathAccess::Deny {
            continue;
        }
        let path = resolve_path_with_existing_ancestor(rule.path());
        if matches!(
            rule.source(),
            PathAccessRuleSource::DefaultDevelopmentBaseline
                | PathAccessRuleSource::WorkspacePermissions
        ) && !path.exists()
        {
            continue;
        }
        match rule.access() {
            PathAccess::ReadWrite => {
                if !workspace_writable && paths_overlap(&path, &resolved_workspace) {
                    continue;
                }
                push_path(&mut read_write, &path);
            }
            PathAccess::ReadOnly
                if rule.source() == PathAccessRuleSource::ProductConfig
                    && read_only
                        .iter()
                        .chain(&read_write)
                        .any(|base| path.starts_with(base)) => {}
            PathAccess::ReadOnly => push_path(&mut read_only, &path),
            PathAccess::Deny => {}
        }
    }
    for path in environment.sandbox_socket_paths() {
        let path = resolve_path_with_existing_ancestor(&path);
        if !blocked_by_policy(&path, path_rules) {
            push_path(&mut read_write, &path);
        }
    }
    for path in environment.ssh_known_hosts_paths() {
        if !blocked_by_policy(&path, path_rules) {
            push_if_exists(&mut read_only, &path);
        }
    }
    for path in environment.gpg_public_keyrings() {
        if !blocked_by_policy(&path, path_rules) {
            push_if_exists(&mut read_only, &path);
        }
    }
    (read_only, read_write)
}

fn blocked_by_policy(path: &Path, rules: &[PathAccessRule]) -> bool {
    let path = resolve_path_with_existing_ancestor(path);
    rules.iter().any(|rule| {
        if rule.access() != PathAccess::Deny {
            return false;
        }
        let rule_path = resolve_path_with_existing_ancestor(rule.path());
        path == rule_path || path.starts_with(&rule_path)
    })
}

fn denied_paths(rules: &[PathAccessRule]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for rule in rules {
        if rule.access() == PathAccess::Deny {
            push_path(
                &mut paths,
                &resolve_path_with_existing_ancestor(rule.path()),
            );
        }
    }
    paths
}

fn product_read_only_paths(rules: &[PathAccessRule]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for rule in rules {
        if rule.access() == PathAccess::ReadOnly
            && rule.source() == PathAccessRuleSource::ProductReadOnly
        {
            push_path(
                &mut paths,
                &resolve_path_with_existing_ancestor(rule.path()),
            );
        }
    }
    paths
}

fn approved_product_private_paths(
    rules: &[PathAccessRule],
    resolved_workspace: &Path,
    workspace_writable: bool,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut ro = Vec::new();
    let mut rw = Vec::new();
    let private_denies = rules
        .iter()
        .filter(|rule| {
            rule.access() == PathAccess::Deny
                && rule.source() == PathAccessRuleSource::ProductPrivate
        })
        .map(|rule| resolve_path_with_existing_ancestor(rule.path()))
        .collect::<Vec<_>>();
    if private_denies.is_empty() {
        return (ro, rw);
    }
    let user_denies = rules
        .iter()
        .filter(|rule| {
            rule.access() == PathAccess::Deny
                && rule.source() != PathAccessRuleSource::ProductPrivate
        })
        .map(|rule| resolve_path_with_existing_ancestor(rule.path()))
        .collect::<Vec<_>>();
    for rule in rules {
        if rule.source() != PathAccessRuleSource::PermissionReview
            || rule.access() == PathAccess::Deny
        {
            continue;
        }
        let path = resolve_path_with_existing_ancestor(rule.path());
        if user_denies
            .iter()
            .any(|denied| path == *denied || path.starts_with(denied))
        {
            continue;
        }
        if private_denies
            .iter()
            .any(|denied| path == *denied || path.starts_with(denied))
        {
            match rule.access() {
                PathAccess::ReadOnly => push_path(&mut ro, &path),
                PathAccess::ReadWrite
                    if workspace_writable || !paths_overlap(&path, resolved_workspace) =>
                {
                    push_path(&mut rw, &path);
                }
                PathAccess::ReadWrite | PathAccess::Deny => {}
            }
        }
    }
    (ro, rw)
}

fn ensure_exclusions_are_enforceable(
    workspace: &Path,
    temporary_directory: &Path,
    read_only: &[PathBuf],
    read_write: &[PathBuf],
    rules: &[PathAccessRule],
    workspace_writable: bool,
) -> Result<(), ProcessRunnerError> {
    let mut conflicts = Vec::new();
    for rule in rules {
        if rule.access() != PathAccess::Deny {
            continue;
        }
        let path = resolve_path_with_existing_ancestor(rule.path());
        let covered = read_write
            .iter()
            .chain(read_only.iter())
            .find(|grant| path == **grant || path.starts_with(grant));
        if let Some(grant) = covered {
            // Respect user-requested broad grants (such as `~/.local/share` or
            // `~`) instead of refusing to start: macOS Seatbelt still denies
            // `ProductPrivate` subtrees via last-match rules, while Linux
            // Landlock cannot subtract a subdirectory from an allowed parent.
            if rule.source() == PathAccessRuleSource::ProductPrivate {
                tracing::warn!(
                    private_path = %path.display(),
                    allowed_path = %grant.display(),
                    "allowed sandbox directory covers Merry private directory; continuing per user grant (Linux Landlock cannot exclude subdirectories from an allowed parent)"
                );
                continue;
            }
            conflicts.push(sandbox_rule_conflict(
                &path,
                grant,
                workspace,
                temporary_directory,
                rules,
                workspace_writable,
            ));
        }
    }
    if conflicts.is_empty() {
        Ok(())
    } else {
        Err(ProcessRunnerError::infrastructure(conflicts.join(" ")))
    }
}

fn sandbox_rule_conflict(
    path: &Path,
    grant: &Path,
    workspace: &Path,
    temporary_directory: &Path,
    rules: &[PathAccessRule],
    workspace_writable: bool,
) -> String {
    format!(
        "conflicting sandbox rules: {} is inside {}. {}",
        blocked_rule_label(path),
        allowed_directory_label(
            grant,
            workspace,
            temporary_directory,
            rules,
            workspace_writable
        ),
        conflict_fix(path, grant, workspace, workspace_writable)
    )
}

fn blocked_rule_label(path: &Path) -> String {
    format!("denied path `{}`", path.display())
}

fn allowed_directory_label(
    grant: &Path,
    workspace: &Path,
    temporary_directory: &Path,
    rules: &[PathAccessRule],
    workspace_writable: bool,
) -> String {
    if grant == resolve_path_with_existing_ancestor(workspace) {
        return if workspace_writable {
            format!("the writable workspace `{}`", grant.display())
        } else {
            format!("the read-only workspace `{}`", grant.display())
        };
    }
    if READ_WRITE_DIRECTORIES.iter().any(|directory| {
        let directory = Path::new(directory);
        directory == grant || resolve_path_with_existing_ancestor(directory) == grant
    }) {
        return format!(
            "`{}`, which every sandboxed command can write",
            grant.display()
        );
    }
    if let Some(rule) = rules.iter().find(|rule| {
        rule.access() != PathAccess::Deny
            && resolve_path_with_existing_ancestor(rule.path()) == grant
    }) {
        return match (rule.source(), rule.access()) {
            (PathAccessRuleSource::TrustedGlobalConfig, PathAccess::ReadWrite) => {
                format!("readwrite_paths entry `{}`", grant.display())
            }
            (PathAccessRuleSource::TrustedGlobalConfig, PathAccess::ReadOnly) => {
                format!("readonly_paths entry `{}`", grant.display())
            }
            (PathAccessRuleSource::DefaultDevelopmentBaseline, PathAccess::ReadWrite) => {
                format!("the writable build directory `{}`", grant.display())
            }
            (PathAccessRuleSource::DefaultDevelopmentBaseline, PathAccess::ReadOnly) => {
                format!("the readable toolchain directory `{}`", grant.display())
            }
            (PathAccessRuleSource::PermissionReview, PathAccess::ReadWrite) => {
                format!("the approved writable path `{}`", grant.display())
            }
            (PathAccessRuleSource::PermissionReview, PathAccess::ReadOnly) => {
                format!("the approved readable path `{}`", grant.display())
            }
            (PathAccessRuleSource::WorkspacePermissions, PathAccess::ReadWrite) => {
                format!("saved workspace writable path `{}`", grant.display())
            }
            (PathAccessRuleSource::WorkspacePermissions, PathAccess::ReadOnly) => {
                format!("saved workspace readable path `{}`", grant.display())
            }
            (PathAccessRuleSource::DurableMemory, PathAccess::ReadWrite) => {
                format!("the writable memory directory `{}`", grant.display())
            }
            (PathAccessRuleSource::ProductConfig, PathAccess::ReadWrite) => {
                format!(
                    "Merry's writable config/skills directory `{}`",
                    grant.display()
                )
            }
            (PathAccessRuleSource::ProductReadOnly, PathAccess::ReadOnly) => {
                format!(
                    "Merry's read-only config/state directory `{}`",
                    grant.display()
                )
            }
            _ => format!("allowed directory `{}`", grant.display()),
        };
    }
    if grant == resolve_path_with_existing_ancestor(temporary_directory) {
        return format!(
            "TMPDIR `{}`, which every sandboxed command can write",
            grant.display()
        );
    }
    format!("allowed directory `{}`", grant.display())
}

fn conflict_fix(path: &Path, grant: &Path, workspace: &Path, workspace_writable: bool) -> String {
    if grant == resolve_path_with_existing_ancestor(workspace) {
        let reason = if workspace_writable {
            "The workspace stays writable, so a path inside it cannot be blocked."
        } else {
            "The workspace is granted read-only, so a path inside it cannot be blocked."
        };
        return format!(
            "Keep `{}` outside the workspace or adjust the sandbox rules. {reason}",
            path.display()
        );
    }
    format!(
        "Denied path `{}` must stay outside `{}`.",
        path.display(),
        grant.display()
    )
}

fn required_permission_review_paths(
    rules: &[PathAccessRule],
    read_only: &[PathBuf],
    read_write: &[PathBuf],
) -> Vec<PathBuf> {
    let mut required = Vec::new();
    for rule in rules {
        if rule.source() != PathAccessRuleSource::PermissionReview
            || rule.access() == PathAccess::Deny
        {
            continue;
        }
        let path = resolve_path_with_existing_ancestor(rule.path());
        let covered_by_strict_parent = match rule.access() {
            PathAccess::ReadWrite => read_write
                .iter()
                .any(|grant| *grant != path && path.starts_with(grant)),
            PathAccess::ReadOnly => read_write
                .iter()
                .chain(read_only.iter())
                .any(|grant| *grant != path && path.starts_with(grant)),
            PathAccess::Deny => false,
        };
        if !covered_by_strict_parent {
            push_path(&mut required, &path);
        }
    }
    required
}

fn append_host_integration_env(
    environment: &WorkspaceProcessEnvironment,
    env: &mut Vec<(String, String)>,
    remove_env: &mut Vec<String>,
) -> Result<(), ProcessRunnerError> {
    if !environment.integration_enabled(HostIntegration::SshAgent) {
        remove_env.push("SSH_AUTH_SOCK".to_owned());
    }
    if !environment.integration_enabled(HostIntegration::SessionBus) {
        remove_env.push("DBUS_SESSION_BUS_ADDRESS".to_owned());
    }
    if !environment.integration_enabled(HostIntegration::GpgAgent) {
        remove_env.push("GNUPGHOME".to_owned());
    }
    for (name, value) in environment.integration_environment() {
        env.retain(|(existing, _)| existing != &name);
        remove_env.retain(|existing| existing != &name);
        env.push((name, value));
    }
    Ok(())
}

fn push_git_user_files(
    read_only: &mut Vec<PathBuf>,
    home: &Path,
    xdg_config_home: Option<&Path>,
    rules: &[PathAccessRule],
) {
    for path in git_user_file_candidates(home, absolute_xdg_config_home(xdg_config_home)) {
        if blocked_by_policy(&path, rules) {
            continue;
        }
        push_if_exists(read_only, &path);
    }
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

fn push_directory(paths: &mut Vec<PathBuf>, path: &Path) {
    push_path(paths, &resolve_path_with_existing_ancestor(path));
}

fn push_if_exists(paths: &mut Vec<PathBuf>, path: &Path) {
    if path.exists() {
        push_path(paths, &resolve_path_with_existing_ancestor(path));
    }
}

fn push_path(paths: &mut Vec<PathBuf>, path: &Path) {
    if path.as_os_str().is_empty() || paths.iter().any(|existing| existing == path) {
        return;
    }
    paths.push(path.to_path_buf());
}

fn strings_from_paths(paths: &[PathBuf]) -> Result<Vec<String>, ProcessRunnerError> {
    paths
        .iter()
        .map(|path| path_to_string(path, "sandbox path"))
        .collect()
}

fn path_to_string(path: &Path, label: &str) -> Result<String, ProcessRunnerError> {
    path.to_str()
        .filter(|value| !value.chars().any(char::is_control))
        .map(ToOwned::to_owned)
        .ok_or_else(|| {
            ProcessRunnerError::infrastructure(format!(
                "{label} `{}` must be valid UTF-8 without control characters",
                path.display()
            ))
        })
}

fn os_to_string(value: &std::ffi::OsStr, label: &str) -> Result<String, ProcessRunnerError> {
    value
        .to_str()
        .filter(|text| !text.contains('\0'))
        .map(ToOwned::to_owned)
        .ok_or_else(|| ProcessRunnerError::infrastructure(format!("{label} must be valid UTF-8")))
}

fn cargo_test_profile_dir(current: &Path) -> Option<&Path> {
    let parent = current.parent()?;
    if parent.file_name()? == "deps" {
        parent.parent()
    } else if parent.file_name()? == "out" {
        // Cargo 1.100+ places test binaries at `<profile>/build/<pkg>/<hash>/out/<bin>`.
        let build_dir = parent.parent()?.parent()?.parent()?;
        if build_dir.file_name()? != "build" {
            return None;
        }
        build_dir.parent()
    } else {
        None
    }
}

trait CommandExec {
    fn exec_error(&mut self) -> std::io::Error;
}

impl CommandExec for Command {
    fn exec_error(&mut self) -> std::io::Error {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            self.exec()
        }
        #[cfg(not(unix))]
        {
            std::io::Error::other("workspace sandbox helper requires a Unix host")
        }
    }
}

#[cfg(target_os = "linux")]
mod linux;

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests;
