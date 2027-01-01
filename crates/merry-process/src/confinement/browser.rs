//! Dedicated desktop OS sandbox profile for headless Chrome/Chromium.
//!
//! Completely decoupled from [`crate::WorkspaceProcessRunner`]:
//! - Zero workspace access, zero host `$HOME` access, zero Merry `providers/` access.
//! - Read-only access limited to system libraries, fonts, CA bundles, and the
//!   browser installation; read-write access limited to the ephemeral empty
//!   profile directory (`TempDir`), `/tmp`, `/var/tmp`, `/dev/shm`, `/dev`,
//!   and (on Linux) `/proc` so Chromium's own `CLONE_NEWUSER` namespace sandbox
//!   can write `/proc/<pid>/{setgroups,uid_map,gid_map,oom_score_adj}` under
//!   Landlock's mandatory `PR_SET_NO_NEW_PRIVS`.
//! - Allows loopback CDP and outbound HTTP(S) (governed by upper-layer SSRF
//!   and domain admission). On Linux, applies Landlock filesystem confinement
//!   without seccomp (with `/proc` writable) so Chromium's own user-namespace
//!   renderer sandbox stays active. On macOS, applies an outer Seatbelt profile
//!   with scoped `MachPortRendezvousServer` registration, Darwin user temp dir
//!   access, and `--no-sandbox` (since XNU Seatbelt forbids nested
//!   `sandbox_init`).
//! - Spawns private child processes owned exclusively by the browser session
//!   manager, never registering them in the user-visible `BackgroundSupervisor`.

use super::{
    HELPER_ENV, POLICY_ENV, SandboxLaunch, encode_policy, helper_env_name, helper_program,
    path_to_string, paths_overlap, policy_env_name, policy_stdin_sentinel, push_directory,
    push_if_exists, push_path, strings_from_paths,
};
use crate::ProcessEnvIsolation;
use merry_core::host_paths::resolve_path_with_existing_ancestor;
use merry_runtime::ProcessRunnerError;
use std::{
    env,
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::io::AsyncWriteExt;

const BROWSER_READ_ONLY_DIRECTORIES: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/opt",
    "/nix/store",
    "/nix/var/nix/profiles",
    "/run/current-system/sw",
    "/sys",
    "/etc/ld.so.conf.d",
    "/etc/ssl",
    "/etc/ca-certificates",
    "/etc/pki",
    "/etc/alternatives",
    "/etc/fonts",
    "/etc/chromium",
    "/etc/opt/chrome",
    "/etc/opt/chromium",
    "/etc/xdg",
    "/var/cache/fontconfig",
];

const BROWSER_READ_ONLY_FILES: &[&str] = &[
    "/etc/ld.so.cache",
    "/etc/ld.so.conf",
    "/etc/resolv.conf",
    "/etc/hosts",
    "/etc/nsswitch.conf",
    "/etc/protocols",
    "/etc/services",
    "/etc/gai.conf",
    "/etc/mime.types",
    "/etc/passwd",
    "/etc/group",
    "/etc/localtime",
];

const BROWSER_TEMP_READ_WRITE_DIRECTORIES: &[&str] = &["/tmp", "/var/tmp"];
const BROWSER_DEVICE_READ_WRITE_DIRECTORIES: &[&str] = &["/dev", "/dev/shm"];

#[cfg(target_os = "macos")]
const MACOS_BROWSER_READ_ONLY_DIRECTORIES: &[&str] =
    &["/System", "/Library", "/private/etc", "/private/var/select"];

const BROWSER_DEFAULT_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

/// Dedicated OS sandbox profile for launching a session-scoped headless browser
/// under desktop `--sandbox workspace`.
#[derive(Debug, Clone)]
pub struct BrowserSandboxProfile {
    executable: PathBuf,
    profile_dir: PathBuf,
    env_isolation: ProcessEnvIsolation,
    denied_paths: Vec<PathBuf>,
}

impl BrowserSandboxProfile {
    /// Creates a browser sandbox profile for `executable` using an isolated
    /// temporary `profile_dir` (which also serves as the browser's `HOME` and
    /// `TMPDIR`).
    #[must_use]
    pub fn new(executable: impl Into<PathBuf>, profile_dir: impl Into<PathBuf>) -> Self {
        Self {
            executable: executable.into(),
            profile_dir: profile_dir.into(),
            env_isolation: ProcessEnvIsolation::default(),
            denied_paths: Vec::new(),
        }
    }

    /// Overrides the environment isolation policy stripped before launching the
    /// sandboxed browser process.
    #[must_use]
    pub fn with_env_isolation(mut self, env_isolation: ProcessEnvIsolation) -> Self {
        self.env_isolation = env_isolation;
        self
    }

    /// Adds explicit paths that must stay inaccessible to the browser (such as
    /// the workspace root, host `$HOME`, and Merry `providers/`).
    ///
    /// On Linux Landlock these paths are omitted from the allowlist; on macOS
    /// Seatbelt they are also emitted as explicit last-wins `(deny file-*)`
    /// rules.
    #[must_use]
    pub fn with_denied_paths(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        self.denied_paths.extend(paths);
        self
    }

    /// Prepares the low-level [`SandboxLaunch`] applied by Landlock (Linux) or
    /// Seatbelt (macOS).
    pub(crate) fn prepare_launch(
        &self,
        args: &[String],
    ) -> Result<SandboxLaunch, ProcessRunnerError> {
        let resolved_profile = resolve_path_with_existing_ancestor(&self.profile_dir);
        if resolved_profile.as_os_str().is_empty() || !resolved_profile.is_absolute() {
            return Err(ProcessRunnerError::infrastructure(format!(
                "browser sandbox profile_dir `{}` must be an absolute path",
                self.profile_dir.display()
            )));
        }

        let mut deny = Vec::new();
        for path in &self.denied_paths {
            let resolved = resolve_path_with_existing_ancestor(path);
            if !resolved.as_os_str().is_empty() && resolved != resolved_profile {
                push_path(&mut deny, &resolved);
            }
        }
        if let Some(host_home) = env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
        {
            let resolved_home = resolve_path_with_existing_ancestor(&host_home);
            if resolved_home != resolved_profile {
                push_path(&mut deny, &resolved_home);
            }
        }

        let mut read_only = Vec::new();
        for path in BROWSER_READ_ONLY_DIRECTORIES {
            push_if_exists(&mut read_only, Path::new(path));
        }
        #[cfg(target_os = "macos")]
        for path in MACOS_BROWSER_READ_ONLY_DIRECTORIES {
            push_if_exists(&mut read_only, Path::new(path));
        }
        for path in BROWSER_READ_ONLY_FILES {
            push_if_exists(&mut read_only, Path::new(path));
        }

        let mut read_write = Vec::new();
        push_directory(&mut read_write, &resolved_profile);
        // Only grant `/tmp` or `/var/tmp` when no denied tree (such as a
        // workspace or `$HOME` located under `/tmp`) overlaps it, because
        // Linux Landlock is allowlist-only and cannot carve out denied
        // subdirectories from `/tmp`. `TMPDIR` already points to `profile_dir`.
        for path in BROWSER_TEMP_READ_WRITE_DIRECTORIES {
            let candidate = Path::new(path);
            let resolved = resolve_path_with_existing_ancestor(candidate);
            if !overlaps_any(&resolved, &deny) && (candidate.exists() || !cfg!(target_os = "macos"))
            {
                push_directory(&mut read_write, candidate);
            }
        }
        for path in BROWSER_DEVICE_READ_WRITE_DIRECTORIES {
            let candidate = Path::new(path);
            if candidate.exists() || !cfg!(target_os = "macos") {
                push_directory(&mut read_write, candidate);
            }
        }
        // On Linux, Landlock sets `PR_SET_NO_NEW_PRIVS`, which disables Chrome's
        // setuid sandbox helper and requires its unprivileged user-namespace
        // sandbox (`CLONE_NEWUSER`) instead. Setting up that namespace writes
        // `/proc/<pid>/{setgroups,uid_map,gid_map,oom_score_adj}`, which fails
        // with exit code 82 if `/proc` is Landlock read-only.
        #[cfg(target_os = "linux")]
        push_if_exists(&mut read_write, Path::new("/proc"));
        // On macOS, Chrome's `ProcessSingleton` creates its lock socket under
        // `NSTemporaryDirectory()` (`confstr(_CS_DARWIN_USER_TEMP_DIR)` =
        // `/private/var/folders/.../T`), ignoring `$TMPDIR`. Grant that per-user
        // Darwin temp directory when it does not overlap any denied subtree.
        #[cfg(target_os = "macos")]
        if let Some(darwin_temp) = macos_darwin_user_temp_dir() {
            let resolved = resolve_path_with_existing_ancestor(&darwin_temp);
            if !overlaps_any(&resolved, &deny) && resolved.is_dir() {
                push_directory(&mut read_write, &resolved);
            }
        }

        // If the ephemeral `profile_dir` itself sits inside a denied ancestor
        // (for example `TMPDIR=$HOME/tmp`), keep `$HOME` in `deny` and re-allow
        // only the exact `profile_dir` at the end of macOS Seatbelt rules.
        let mut approved_private_read_write = Vec::new();
        if overlaps_any(&resolved_profile, &deny) {
            push_directory(&mut approved_private_read_write, &resolved_profile);
        }

        // Allow the browser executable (and its installation / `.app` bundle
        // root when outside standard system directories), provided it does not
        // fall inside a denied tree such as `$HOME`, workspace, or `providers/`.
        for candidate in executable_read_only_grants(&self.executable) {
            let resolved = resolve_path_with_existing_ancestor(&candidate);
            if !is_covered_by_any(&resolved, &read_only)
                && !is_covered_by_any(&resolved, &read_write)
                && !overlaps_any(&resolved, &deny)
            {
                push_if_exists(&mut read_only, &resolved);
            }
        }

        let mut remove_env = vec![
            HELPER_ENV.to_owned(),
            POLICY_ENV.to_owned(),
            "SSH_AUTH_SOCK".to_owned(),
            "DBUS_SESSION_BUS_ADDRESS".to_owned(),
            "GNUPGHOME".to_owned(),
        ];
        for name in self.env_isolation.resolve_removed_names() {
            if let Some(name) = name.to_str()
                && !name.contains('\0')
                && !remove_env.iter().any(|existing| existing == name)
            {
                remove_env.push(name.to_owned());
            }
        }

        let profile_str = path_to_string(&resolved_profile, "browser sandbox profile_dir")?;
        let env_vars = vec![
            ("PATH".to_owned(), BROWSER_DEFAULT_PATH.to_owned()),
            ("HOME".to_owned(), profile_str.clone()),
            ("TMPDIR".to_owned(), profile_str.clone()),
            (
                "XDG_CONFIG_HOME".to_owned(),
                path_to_string(&resolved_profile.join(".config"), "browser XDG_CONFIG_HOME")?,
            ),
            (
                "XDG_CACHE_HOME".to_owned(),
                path_to_string(&resolved_profile.join(".cache"), "browser XDG_CACHE_HOME")?,
            ),
            (
                "XDG_DATA_HOME".to_owned(),
                path_to_string(
                    &resolved_profile.join(".local/share"),
                    "browser XDG_DATA_HOME",
                )?,
            ),
            (
                "XDG_STATE_HOME".to_owned(),
                path_to_string(
                    &resolved_profile.join(".local/state"),
                    "browser XDG_STATE_HOME",
                )?,
            ),
            ("PWD".to_owned(), profile_str.clone()),
        ];

        let launch_args = browser_launch_args(args);

        Ok(SandboxLaunch {
            program: path_to_string(&self.executable, "browser executable")?,
            args: launch_args,
            cwd: profile_str,
            env: env_vars,
            remove_env,
            // Browser sandbox keeps loopback CDP + HTTP(S) open; SSRF and
            // domain admission enforce network boundaries at the tool layer.
            // On Linux, `network: true` skips seccomp so Chromium's own
            // renderer sandbox stays compatible.
            network: true,
            read_only: strings_from_paths(&read_only)?,
            read_write: strings_from_paths(&read_write)?,
            deny: strings_from_paths(&deny)?,
            read_only_overrides: Vec::new(),
            approved_private_read_only: Vec::new(),
            approved_private_read_write: strings_from_paths(&approved_private_read_write)?,
            required_paths: Vec::new(),
            allow_browser_mach_rendezvous: true,
            gpg_staging: None,
        })
    }

    /// Spawns a private, sandboxed browser child process owned solely by the
    /// caller (never registered in `BackgroundSupervisor`).
    ///
    /// The returned child has `stdin = null`, `stdout = null`, `stderr = piped`,
    /// and `kill_on_drop(true)`.
    pub async fn spawn(
        &self,
        args: &[String],
    ) -> Result<tokio::process::Child, ProcessRunnerError> {
        let profile = self.clone();
        let owned_args = args.to_vec();
        let launch = tokio::task::spawn_blocking(move || profile.prepare_launch(&owned_args))
            .await
            .map_err(|source| {
                ProcessRunnerError::infrastructure(format!(
                    "browser sandbox launch preparation task failed: {source}"
                ))
            })??;

        #[cfg(target_os = "macos")]
        if super::explicit_helper_program().is_none() {
            let mut command = super::seatbelt::build_tokio_command(&launch);
            command
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            return command.spawn().map_err(|source| {
                ProcessRunnerError::infrastructure(format!(
                    "failed spawning sandboxed browser via sandbox-exec: {source}"
                ))
            });
        }

        let helper = helper_program()?;
        let policy_bytes = encode_policy(&launch)?;
        let mut command = tokio::process::Command::new(&helper);
        for name in launch.remove_env() {
            if name != helper_env_name() && name != policy_env_name() {
                command.env_remove(name);
            }
        }
        command
            .env(helper_env_name(), "1")
            .env(policy_env_name(), policy_stdin_sentinel())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = command.spawn().map_err(|source| {
            ProcessRunnerError::infrastructure(format!(
                "failed spawning sandbox helper `{}` for browser: {source}",
                helper.display()
            ))
        })?;
        if let Some(mut stdin) = child.stdin.take() {
            if let Err(source) = stdin.write_all(&policy_bytes).await {
                let _ = child.start_kill();
                return Err(ProcessRunnerError::infrastructure(format!(
                    "failed writing browser sandbox policy to helper stdin: {source}"
                )));
            }
            if let Err(source) = stdin.shutdown().await {
                let _ = child.start_kill();
                return Err(ProcessRunnerError::infrastructure(format!(
                    "failed closing browser sandbox helper stdin: {source}"
                )));
            }
        }
        Ok(child)
    }

    #[cfg(test)]
    pub(crate) fn seatbelt_profile_for_test(
        &self,
        args: &[String],
    ) -> Result<String, ProcessRunnerError> {
        let launch = self.prepare_launch(args)?;
        Ok(super::seatbelt::profile(&launch))
    }
}

fn executable_read_only_grants(executable: &Path) -> Vec<PathBuf> {
    let mut grants = Vec::new();
    for path in [
        executable.to_path_buf(),
        resolve_path_with_existing_ancestor(executable),
    ] {
        if let Some(app_bundle) = enclosing_macos_app_bundle(&path) {
            grants.push(app_bundle);
        } else if let Some(parent) = path.parent()
            && parent != Path::new("/")
            && !parent.as_os_str().is_empty()
        {
            grants.push(parent.to_path_buf());
        } else {
            grants.push(path);
        }
    }
    grants
}

fn enclosing_macos_app_bundle(path: &Path) -> Option<PathBuf> {
    path.ancestors().find_map(|ancestor| {
        ancestor
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
            .then(|| ancestor.to_path_buf())
    })
}

fn is_covered_by_any(target: &Path, grants: &[PathBuf]) -> bool {
    grants
        .iter()
        .any(|grant| target == grant || target.starts_with(grant))
}

fn overlaps_any(target: &Path, denied: &[PathBuf]) -> bool {
    denied.iter().any(|entry| paths_overlap(target, entry))
}

fn browser_launch_args(args: &[String]) -> Vec<String> {
    #[cfg(target_os = "macos")]
    {
        // macOS Seatbelt (`sandbox-exec`) forbids nested `sandbox_init` calls
        // from Chromium helper/renderer processes, causing them to abort with
        // `Operation not permitted`. Merry's outer Seatbelt profile already
        // confines the entire browser process tree (zero workspace, zero
        // `$HOME`, zero `providers/`), while `--sandbox off` runs Chrome
        // directly without `--no-sandbox`.
        let mut launch_args = Vec::with_capacity(args.len() + 1);
        if !args.iter().any(|arg| arg == "--no-sandbox") {
            launch_args.push("--no-sandbox".to_owned());
        }
        launch_args.extend(args.iter().cloned());
        launch_args
    }
    #[cfg(not(target_os = "macos"))]
    {
        args.to_vec()
    }
}

#[cfg(target_os = "macos")]
fn macos_darwin_user_temp_dir() -> Option<PathBuf> {
    let env_tmp = resolve_path_with_existing_ancestor(&env::temp_dir());
    if is_darwin_user_temp_dir(&env_tmp) {
        return Some(env_tmp);
    }
    let output = std::process::Command::new("/usr/bin/getconf")
        .arg("DARWIN_USER_TEMP_DIR")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let trimmed = String::from_utf8(output.stdout).ok()?;
    let trimmed = trimmed.trim();
    if trimmed.is_empty() {
        return None;
    }
    let resolved = resolve_path_with_existing_ancestor(Path::new(trimmed));
    is_darwin_user_temp_dir(&resolved).then_some(resolved)
}

#[cfg(any(test, target_os = "macos"))]
fn is_darwin_user_temp_dir(path: &Path) -> bool {
    use std::{ffi::OsStr, path::Component};

    let mut components = path.components();
    let is_literal = |component: Option<Component<'_>>, expected: &str| matches!(component, Some(Component::Normal(value)) if value == OsStr::new(expected));
    let is_non_empty = |component: Option<Component<'_>>| matches!(component, Some(Component::Normal(value)) if !value.is_empty());
    matches!(components.next(), Some(Component::RootDir))
        && is_literal(components.next(), "private")
        && is_literal(components.next(), "var")
        && is_literal(components.next(), "folders")
        && is_non_empty(components.next())
        && is_non_empty(components.next())
        && is_literal(components.next(), "T")
        && components.next().is_none()
}

#[cfg(test)]
#[path = "browser_tests.rs"]
mod tests;
