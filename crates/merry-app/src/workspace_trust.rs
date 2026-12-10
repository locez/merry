//! First-open choice for whether a workspace sandbox may write a directory.
//!
//! The prompt runs only on a product surface, and only when that directory has
//! no saved choice. It is a centered dialog: read-write, read-only, a separate
//! "don't ask again" toggle, and exit. The highlight starts on read-only and
//! the toggle starts at no, so confirming applies only to this launch. Turning
//! the toggle on saves that choice. Exit closes without opening and does not
//! write the store. A Git checkout is remembered at the repository root.
//! `--sandbox off` does not ask and does not read the saved choice.

use crate::cli_error::{CliError, unexpected};
use crate::coding::SandboxMode;
use crate::config::{XdgPaths, secret_file};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

const TRUST_FILE_NAME: &str = "workspace-trust.json";

/// Command-line choice for the workspace sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustWorkspace {
    /// The directory is readable and writable.
    Yes,
    /// The directory is read-only. The sandbox stays on.
    No,
}

impl TrustWorkspace {
    const fn writable(self) -> bool {
        matches!(self, Self::Yes)
    }

    const fn access(self) -> TrustAccess {
        match self {
            Self::Yes => TrustAccess::ReadWrite,
            Self::No => TrustAccess::ReadOnly,
        }
    }
}

/// Directory the session and the sandbox use, plus whether it is writable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedWorkspace {
    pub root: PathBuf,
    pub writable: bool,
}

/// Saved choice, or a dialog the caller still has to show.
#[derive(Debug)]
pub enum WorkspaceLaunch {
    Ready(ResolvedWorkspace),
    Ask(PendingWorkspaceTrust),
}

/// A directory that still needs the centered trust dialog.
#[derive(Debug)]
pub struct PendingWorkspaceTrust {
    root: PathBuf,
    store_path: PathBuf,
}

impl PendingWorkspaceTrust {
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn complete(self, choice: PromptedChoice) -> Result<Option<ResolvedWorkspace>, CliError> {
        match choice {
            PromptedChoice::Exit => Ok(None),
            PromptedChoice::Open {
                writable,
                remember: save,
            } => {
                if save {
                    let choice = if writable {
                        TrustWorkspace::Yes
                    } else {
                        TrustWorkspace::No
                    };
                    remember(&self.store_path, &self.root, choice)?;
                }
                Ok(Some(ResolvedWorkspace {
                    root: self.root,
                    writable,
                }))
            }
        }
    }
}

/// Looks up the current directory without drawing.
///
/// [`WorkspaceLaunch::Ask`] means the caller shows the dialog. There is no
/// prompt when the process has no terminal; that failure happens when the
/// dialog opens.
pub fn prepare_product_workspace(
    sandbox: SandboxMode,
    explicit: Option<TrustWorkspace>,
    paths: &XdgPaths,
) -> Result<WorkspaceLaunch, CliError> {
    prepare_product_workspace_at(None, sandbox, explicit, paths)
}

/// Resolves the workspace directory (either an explicit `--cwd` path or the
/// current working directory) and looks up its saved trust choice without
/// drawing.
pub fn prepare_product_workspace_at(
    explicit_dir: Option<&Path>,
    sandbox: SandboxMode,
    explicit: Option<TrustWorkspace>,
    paths: &XdgPaths,
) -> Result<WorkspaceLaunch, CliError> {
    let cwd = match explicit_dir {
        Some(dir) => {
            if !dir.is_dir() {
                return Err(crate::cli_error::usage_error(format!(
                    "--cwd path `{}` does not exist or is not a directory",
                    dir.display()
                )));
            }
            dir.canonicalize().map_err(|error| {
                unexpected(format!(
                    "could not resolve --cwd directory `{}`: {error}",
                    dir.display()
                ))
            })?
        }
        None => std::env::current_dir().map_err(unexpected)?,
    };
    prepare_workspace(cwd, sandbox, explicit, &paths.settings_dir())
}

fn prepare_workspace(
    cwd: PathBuf,
    sandbox: SandboxMode,
    explicit: Option<TrustWorkspace>,
    state_dir: &Path,
) -> Result<WorkspaceLaunch, CliError> {
    if !sandbox.uses_action_sandbox() {
        return Ok(WorkspaceLaunch::Ready(ResolvedWorkspace {
            root: cwd,
            writable: true,
        }));
    }
    let root = trust_root(&cwd)?;
    let store_path = state_dir.join(TRUST_FILE_NAME);
    if let Some(choice) = explicit {
        remember(&store_path, &root, choice)?;
        return Ok(WorkspaceLaunch::Ready(ResolvedWorkspace {
            root,
            writable: choice.writable(),
        }));
    }
    let stored = load_store(&store_path)?;
    if let Some(choice) = stored_choice(&stored, &root) {
        return Ok(WorkspaceLaunch::Ready(ResolvedWorkspace {
            root,
            writable: choice.writable(),
        }));
    }
    Ok(WorkspaceLaunch::Ask(PendingWorkspaceTrust {
        root,
        store_path,
    }))
}

/// Resolves the canonical Git repository root for `cwd`, or canonical `cwd`
/// when outside a Git checkout. Shared by `workspace-trust.json` and
/// `workspace-permissions.json` so subdirectory launches share one key.
pub fn canonical_workspace_root(cwd: &Path) -> Result<PathBuf, CliError> {
    trust_root(cwd)
}

/// Asynchronously looks up any saved [`TrustWorkspace`] choice for `cwd`
/// inside `state_dir/workspace-trust.json`, offloading blocking filesystem IO
/// to Tokio's blocking pool.
pub async fn lookup_stored_trust_async(
    cwd: PathBuf,
    state_dir: PathBuf,
) -> Result<(PathBuf, Option<TrustWorkspace>), CliError> {
    tokio::task::spawn_blocking(move || {
        let root = trust_root(&cwd)?;
        let store_path = state_dir.join(TRUST_FILE_NAME);
        let stored = load_store(&store_path)?;
        let choice = stored_choice(&stored, &root);
        Ok((root, choice))
    })
    .await
    .map_err(unexpected)?
}

/// Asynchronously saves a [`TrustWorkspace`] choice for `cwd` (indexed by
/// canonical repository root) inside `state_dir/workspace-trust.json`,
/// offloading blocking filesystem IO to Tokio's blocking pool.
pub async fn remember_trust_async(
    cwd: PathBuf,
    state_dir: PathBuf,
    choice: TrustWorkspace,
) -> Result<PathBuf, CliError> {
    tokio::task::spawn_blocking(move || {
        let root = trust_root(&cwd)?;
        let store_path = state_dir.join(TRUST_FILE_NAME);
        remember(&store_path, &root, choice)?;
        Ok(root)
    })
    .await
    .map_err(unexpected)?
}

fn trust_root(cwd: &Path) -> Result<PathBuf, CliError> {
    let start = cwd.canonicalize().map_err(|error| {
        unexpected(format!(
            "could not resolve the workspace directory {}: {error}",
            cwd.display()
        ))
    })?;
    let mut current = start.clone();
    loop {
        let git = current.join(".git");
        if git.is_dir() || git.is_file() {
            return Ok(current);
        }
        if !current.pop() {
            return Ok(start);
        }
    }
}

/// Answer from the first-open dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptedChoice {
    /// Open the directory. `remember` writes the trust file.
    Open { writable: bool, remember: bool },
    /// Leave without opening it.
    Exit,
}

pub fn prompt_unavailable(root: &Path) -> CliError {
    unexpected(format!(
        "no saved choice for `{}` and no terminal to ask. Pass --trust-workspace yes or --trust-workspace no. Choices are saved in $XDG_DATA_HOME/merry/settings/{TRUST_FILE_NAME}.",
        root.display()
    ))
}

fn stored_choice(file: &TrustFile, root: &Path) -> Option<TrustWorkspace> {
    file.directories.iter().find_map(|entry| {
        (entry.path == root).then_some(match entry.access {
            TrustAccess::ReadWrite => TrustWorkspace::Yes,
            TrustAccess::ReadOnly => TrustWorkspace::No,
        })
    })
}

fn acquire_store_lock(store_path: &Path) -> Result<fs::File, CliError> {
    let lock_path = store_path.with_extension("json.lock");
    let lock_file = secret_file::open_private_lock_file_sync(&lock_path).map_err(|error| {
        unexpected(format!(
            "could not open workspace trust lock file {}: {error}",
            lock_path.display()
        ))
    })?;
    lock_file.lock().map_err(|error| {
        unexpected(format!(
            "could not lock workspace trust file {}: {error}",
            lock_path.display()
        ))
    })?;
    Ok(lock_file)
}

fn remember(path: &Path, root: &Path, choice: TrustWorkspace) -> Result<(), CliError> {
    let _lock = acquire_store_lock(path)?;
    let mut file = load_store(path)?;
    if let Some(entry) = file.directories.iter_mut().find(|entry| entry.path == root) {
        if entry.access == choice.access() {
            return Ok(());
        }
        entry.access = choice.access();
    } else {
        file.directories.push(TrustEntry {
            path: root.to_path_buf(),
            access: choice.access(),
        });
    }
    write_store(path, &file)
}

fn load_store(path: &Path) -> Result<TrustFile, CliError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(TrustFile {
                directories: Vec::new(),
            });
        }
        Err(error) => {
            return Err(unexpected(format!(
                "could not read the workspace trust file {}: {error}",
                path.display()
            )));
        }
    };
    serde_json::from_slice(&bytes).map_err(|error| {
        unexpected(format!(
            "could not read the workspace trust file {}: {error}. Fix that file or remove it.",
            path.display()
        ))
    })
}

fn write_store(path: &Path, file: &TrustFile) -> Result<(), CliError> {
    let mut bytes = serde_json::to_vec_pretty(file).map_err(|error| {
        unexpected(format!(
            "could not encode the workspace trust file: {error}"
        ))
    })?;
    bytes.push(b'\n');
    secret_file::atomic_replace_private_file_sync(path, TRUST_FILE_NAME, &bytes).map_err(|error| {
        unexpected(format!(
            "could not save the workspace trust file {}: {error}",
            path.display()
        ))
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TrustFile {
    directories: Vec<TrustEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TrustEntry {
    path: PathBuf,
    access: TrustAccess,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum TrustAccess {
    ReadWrite,
    ReadOnly,
}

#[cfg(test)]
mod tests {
    use super::{
        PromptedChoice, ResolvedWorkspace, TrustWorkspace, WorkspaceLaunch, prepare_workspace,
        prompt_unavailable,
    };
    use crate::cli_error::{CliError, unexpected};
    use crate::coding::SandboxMode;
    use std::fs;
    use std::path::{Path, PathBuf};

    fn resolve_workspace(
        cwd: PathBuf,
        sandbox: SandboxMode,
        explicit: Option<TrustWorkspace>,
        state_dir: &Path,
        mut prompt: impl FnMut(&Path) -> Result<PromptedChoice, CliError>,
    ) -> Result<ResolvedWorkspace, CliError> {
        match prepare_workspace(cwd, sandbox, explicit, state_dir)? {
            WorkspaceLaunch::Ready(workspace) => Ok(workspace),
            WorkspaceLaunch::Ask(pending) => {
                let choice = prompt(pending.root())?;
                pending
                    .complete(choice)?
                    .ok_or_else(|| unexpected("workspace trust prompt cancelled"))
            }
        }
    }

    #[test]
    fn missing_terminal_names_the_flag_and_the_saved_file() {
        let CliError::Unexpected(message) = prompt_unavailable(Path::new("/work/repo")) else {
            panic!("missing terminal is an unexpected error");
        };
        assert!(message.contains("--trust-workspace yes"));
        assert!(message.contains("--trust-workspace no"));
        assert!(message.contains("workspace-trust.json"));
        assert!(message.contains("/work/repo"));
    }

    #[test]
    fn sandbox_off_keeps_the_launch_directory_and_skips_the_store() {
        let temp = tempfile::tempdir().expect("tempdir");
        let cwd = temp.path().join("project");
        fs::create_dir_all(&cwd).expect("mkdir");
        let state = temp.path().join("state");
        let resolved = resolve_workspace(
            cwd.clone(),
            SandboxMode::Off,
            Some(TrustWorkspace::No),
            &state,
            |_| panic!("sandbox off does not prompt"),
        )
        .expect("resolve");
        assert_eq!(resolved.root, cwd);
        assert!(resolved.writable);
        assert!(!state.join("workspace-trust.json").exists());
    }

    #[test]
    fn explicit_yes_remembers_the_git_root_not_the_subdirectory() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = temp.path().join("repo");
        let sub = repo.join("crates").join("merry-cli");
        fs::create_dir_all(repo.join(".git")).expect("git dir");
        fs::create_dir_all(&sub).expect("subdir");
        let state = temp.path().join("state");
        let resolved = resolve_workspace(
            sub,
            SandboxMode::Workspace,
            Some(TrustWorkspace::Yes),
            &state,
            |_| panic!("an explicit choice does not prompt"),
        )
        .expect("resolve");
        let repo = repo.canonicalize().expect("canonical repo");
        assert_eq!(resolved.root, repo);
        assert!(resolved.writable);

        let mut prompted = false;
        let again = resolve_workspace(
            temp.path().join("repo").join("crates"),
            SandboxMode::Workspace,
            None,
            &state,
            |_| {
                prompted = true;
                Ok(PromptedChoice::Open {
                    writable: false,
                    remember: true,
                })
            },
        )
        .expect("saved choice");
        assert!(!prompted);
        assert_eq!(again.root, repo);
        assert!(again.writable);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(state.join("workspace-trust.json"))
                .expect("trust file")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn a_prompted_no_is_remembered_as_read_only() {
        let temp = tempfile::tempdir().expect("tempdir");
        let cwd = temp.path().join("loose");
        fs::create_dir_all(&cwd).expect("mkdir");
        let state = temp.path().join("state");
        let resolved = resolve_workspace(cwd, SandboxMode::Workspace, None, &state, |_| {
            Ok(PromptedChoice::Open {
                writable: false,
                remember: true,
            })
        })
        .expect("prompt");
        assert!(!resolved.writable);
        let again = resolve_workspace(
            temp.path().join("loose"),
            SandboxMode::Workspace,
            None,
            &state,
            |_| panic!("the saved no is reused"),
        )
        .expect("saved");
        assert_eq!(again.root, resolved.root);
        assert!(!again.writable);
    }

    #[test]
    fn enter_keeps_the_directory_read_only_and_asks_again() {
        let temp = tempfile::tempdir().expect("tempdir");
        let cwd = temp.path().join("loose");
        fs::create_dir_all(&cwd).expect("mkdir");
        let state = temp.path().join("state");
        let resolved = resolve_workspace(cwd, SandboxMode::Workspace, None, &state, |_| {
            Ok(PromptedChoice::Open {
                writable: false,
                remember: false,
            })
        })
        .expect("prompt");
        assert!(!resolved.writable);
        assert!(!state.join("workspace-trust.json").exists());

        let mut prompted = false;
        let again = resolve_workspace(
            temp.path().join("loose"),
            SandboxMode::Workspace,
            None,
            &state,
            |_| {
                prompted = true;
                Ok(PromptedChoice::Open {
                    writable: false,
                    remember: false,
                })
            },
        )
        .expect("prompt again");
        assert!(prompted);
        assert!(!again.writable);
        assert!(!state.join("workspace-trust.json").exists());
    }

    #[test]
    fn a_broken_trust_file_is_not_replaced() {
        let temp = tempfile::tempdir().expect("tempdir");
        let cwd = temp.path().join("project");
        fs::create_dir_all(&cwd).expect("mkdir");
        let state = temp.path().join("state");
        fs::create_dir_all(&state).expect("state");
        fs::write(state.join("workspace-trust.json"), b"{").expect("corrupt");
        let error = resolve_workspace(
            cwd,
            SandboxMode::Workspace,
            Some(TrustWorkspace::Yes),
            &state,
            |_| panic!("a corrupt file fails before the prompt"),
        )
        .expect_err("corrupt store");
        let CliError::Unexpected(message) = error else {
            panic!("corrupt store is unexpected");
        };
        assert!(message.contains("workspace-trust.json"), "{message}");
        assert_eq!(fs::read(state.join("workspace-trust.json")).unwrap(), b"{");
    }

    #[test]
    fn concurrent_remember_preserves_every_workspace_and_0600_mode() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store_path = temp.path().join("settings/workspace-trust.json");
        let repos: Vec<PathBuf> = (0..8)
            .map(|i| {
                let dir = temp.path().join(format!("repo-{i}"));
                fs::create_dir_all(&dir).unwrap();
                dir.canonicalize().unwrap()
            })
            .collect();

        let mut handles = Vec::new();
        for (i, repo) in repos.iter().enumerate() {
            let store = store_path.clone();
            let repo = repo.clone();
            let choice = if i % 2 == 0 {
                TrustWorkspace::Yes
            } else {
                TrustWorkspace::No
            };
            handles.push(std::thread::spawn(move || {
                super::remember(&store, &repo, choice)
            }));
        }
        // Concurrent duplicate writes on the same repo exercise lock + no-op short-circuit.
        for _ in 0..4 {
            let store = store_path.clone();
            let repo = repos[0].clone();
            handles.push(std::thread::spawn(move || {
                super::remember(&store, &repo, TrustWorkspace::Yes)
            }));
        }
        for handle in handles {
            handle.join().unwrap().expect("concurrent remember");
        }

        let stored = super::load_store(&store_path).expect("valid json after concurrent writes");
        for (i, repo) in repos.iter().enumerate() {
            let expected = if i % 2 == 0 {
                TrustWorkspace::Yes
            } else {
                TrustWorkspace::No
            };
            assert_eq!(super::stored_choice(&stored, repo), Some(expected));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&store_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}
