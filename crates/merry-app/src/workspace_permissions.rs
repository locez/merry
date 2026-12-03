//! Per-workspace persisted permission store (`$XDG_STATE_HOME/merry/workspace-permissions.json`).
//!
//! Indexed by canonical Git repository root (or canonical workspace directory
//! when outside a Git checkout) so subdirectory launches share one consistent
//! permission entry, matching [`crate::workspace_trust`]. Never writes any
//! file inside a project repository.
//!
//! Security invariants:
//! - Strict schema deserialization (`#[serde(deny_unknown_fields)]`) with
//!   explicit version checks.
//! - Corrupt or unrecognized files fail closed and are never silently
//!   overwritten or truncated.
//! - Atomic write-temp + `sync_all` + `rename` with `0o600` permissions on Unix.
//! - Built-in protected targets (`providers/`, `MERRY_API_KEY_FILE`,
//!   `config.toml`/`state/`) and `.git` metadata are rejected from persistence.

use crate::cli_error::{CliError, unexpected};
use crate::config::XdgPaths;
use crate::workspace_trust::canonical_workspace_root;
use merry::paths::HostPathPolicy;
use merry::permissions::{
    CapabilityPolicy, MAX_PERMISSION_USER_NOTE_BYTES, PathAccess, PathAccessRule,
    PathAccessRuleSource, PermissionRequest, RequestedCapability, is_explicit_local_network_host,
    normalize_network_domain,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

/// File name under `$XDG_STATE_HOME/merry/` for per-workspace permissions.
pub const WORKSPACE_PERMISSIONS_FILE_NAME: &str = "workspace-permissions.json";

const WORKSPACE_PERMISSIONS_SCHEMA_VERSION: u32 = 1;
const MAX_WORKSPACE_REVIEW_NOTES: usize = 64;
const MAX_WORKSPACE_ALLOWED_DOMAINS: usize = 256;
const MAX_WORKSPACE_EXTRA_PATHS: usize = 256;

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Access level stored for an extra path in `workspace-permissions.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkspacePathAccess {
    /// Read-only access.
    Ro,
    /// Read-write access.
    Rw,
}

impl WorkspacePathAccess {
    /// Converts this persisted access level to a runtime [`PathAccess`].
    #[must_use]
    pub const fn to_path_access(self) -> PathAccess {
        match self {
            Self::Ro => PathAccess::ReadOnly,
            Self::Rw => PathAccess::ReadWrite,
        }
    }

    /// Converts a non-deny [`PathAccess`] into a persistable access level.
    #[must_use]
    pub const fn from_path_access(access: PathAccess) -> Option<Self> {
        match access {
            PathAccess::ReadOnly => Some(Self::Ro),
            PathAccess::ReadWrite => Some(Self::Rw),
            PathAccess::Deny => None,
        }
    }

    /// Returns the concise label shown in UIs and serialized JSON.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ro => "ro",
            Self::Rw => "rw",
        }
    }
}

/// One persisted extra filesystem path grant for a workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceExtraPath {
    /// Absolute normalized host path.
    pub path: PathBuf,
    /// Granted access mode (`ro` or `rw`).
    pub access: WorkspacePathAccess,
}

/// Persisted permission overrides and AI review notes for one workspace.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspacePermissions {
    /// External filesystem paths pre-authorized for this workspace.
    #[serde(default)]
    pub extra_paths: Vec<WorkspaceExtraPath>,
    /// Optional workspace-level network capability policy.
    #[serde(default)]
    pub network: Option<CapabilityPolicy>,
    /// Domain allowlist reserved for M4 web/browser tools.
    #[serde(default)]
    pub allowed_domains: Vec<String>,
    /// Workspace-scoped human review guidance notes for the AI reviewer.
    #[serde(default)]
    pub review_notes: Vec<String>,
}

impl WorkspacePermissions {
    /// Returns whether no permissions or review notes are saved for this workspace.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.extra_paths.is_empty()
            && self.network.is_none()
            && self.allowed_domains.is_empty()
            && self.review_notes.is_empty()
    }

    /// Converts saved extra paths into [`PathAccessRule`]s tagged with
    /// [`PathAccessRuleSource::WorkspacePermissions`].
    #[must_use]
    pub fn path_access_rules(&self) -> Vec<PathAccessRule> {
        self.extra_paths
            .iter()
            .map(|entry| {
                PathAccessRule::new(
                    entry.path.clone(),
                    entry.access.to_path_access(),
                    PathAccessRuleSource::WorkspacePermissions,
                )
            })
            .collect()
    }

    /// Applies the workspace network override while respecting a global hard
    /// `Deny` ceiling.
    #[must_use]
    pub const fn effective_network_policy(&self, base: CapabilityPolicy) -> CapabilityPolicy {
        if matches!(base, CapabilityPolicy::Deny) {
            return CapabilityPolicy::Deny;
        }
        match self.network {
            Some(policy) => policy,
            None => base,
        }
    }

    /// Adds or upgrades an extra path entry in place.
    pub fn upsert_extra_path(&mut self, path: PathBuf, access: WorkspacePathAccess) {
        let normalized = normalize_path_lexically(&path);
        if let Some(existing) = self
            .extra_paths
            .iter_mut()
            .find(|entry| entry.path == normalized)
        {
            if access == WorkspacePathAccess::Rw {
                existing.access = WorkspacePathAccess::Rw;
            }
            return;
        }
        self.extra_paths.push(WorkspaceExtraPath {
            path: normalized,
            access,
        });
        self.extra_paths
            .sort_by(|left, right| left.path.cmp(&right.path));
    }

    /// Removes one saved extra path entry, returning `true` when found.
    pub fn remove_extra_path(&mut self, path: &Path) -> bool {
        let normalized = normalize_path_lexically(path);
        let before = self.extra_paths.len();
        self.extra_paths
            .retain(|entry| entry.path != normalized && entry.path != path);
        self.extra_paths.len() != before
    }

    /// Adds one normalized review note when not already present.
    pub fn add_review_note(&mut self, note: &str) -> Result<(), CliError> {
        let validated = validate_review_note(note)?;
        if !self
            .review_notes
            .iter()
            .any(|existing| existing == &validated)
        {
            if self.review_notes.len() >= MAX_WORKSPACE_REVIEW_NOTES {
                return Err(unexpected(format!(
                    "workspace review notes cannot exceed {MAX_WORKSPACE_REVIEW_NOTES} entries"
                )));
            }
            self.review_notes.push(validated);
        }
        Ok(())
    }

    /// Removes one saved review note, returning `true` when found.
    pub fn remove_review_note(&mut self, note: &str) -> bool {
        let before = self.review_notes.len();
        self.review_notes.retain(|existing| existing != note);
        self.review_notes.len() != before
    }

    /// Adds one normalized external domain to the workspace allowlist when not
    /// already present.
    pub fn upsert_allowed_domain(&mut self, domain: &str) -> Result<(), CliError> {
        let normalized = normalize_network_domain(domain).ok_or_else(|| {
            unexpected(format!(
                "refusing to persist invalid network domain {domain:?}"
            ))
        })?;
        if is_explicit_local_network_host(&normalized) {
            return Err(unexpected(format!(
                "local loopback host `{normalized}` is controlled by [browser].allow_local and is not persisted in allowed_domains"
            )));
        }
        if !self
            .allowed_domains
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&normalized))
        {
            if self.allowed_domains.len() >= MAX_WORKSPACE_ALLOWED_DOMAINS {
                return Err(unexpected(format!(
                    "workspace allowed_domains cannot exceed {MAX_WORKSPACE_ALLOWED_DOMAINS} entries"
                )));
            }
            self.allowed_domains.push(normalized);
            self.allowed_domains.sort();
        }
        Ok(())
    }

    /// Removes one saved allowed domain, returning `true` when found.
    pub fn remove_allowed_domain(&mut self, domain: &str) -> bool {
        let target =
            normalize_network_domain(domain).unwrap_or_else(|| domain.trim().to_ascii_lowercase());
        let before = self.allowed_domains.len();
        self.allowed_domains
            .retain(|existing| existing.to_ascii_lowercase() != target);
        self.allowed_domains.len() != before
    }

    fn validate(&self, store_path: &Path) -> Result<(), CliError> {
        if self.extra_paths.len() > MAX_WORKSPACE_EXTRA_PATHS {
            return Err(unexpected(format!(
                "workspace permissions file {} has too many extra_paths entries (max {MAX_WORKSPACE_EXTRA_PATHS})",
                store_path.display()
            )));
        }
        for entry in &self.extra_paths {
            if entry.path.as_os_str().is_empty() || !entry.path.is_absolute() {
                return Err(unexpected(format!(
                    "workspace permissions file {} contains a non-absolute extra_paths entry `{}`",
                    store_path.display(),
                    entry.path.display()
                )));
            }
            if is_git_metadata_path(&entry.path) {
                return Err(unexpected(format!(
                    "workspace permissions file {} must not persist .git metadata path `{}`",
                    store_path.display(),
                    entry.path.display()
                )));
            }
        }
        if self.allowed_domains.len() > MAX_WORKSPACE_ALLOWED_DOMAINS {
            return Err(unexpected(format!(
                "workspace permissions file {} has too many allowed_domains entries (max {MAX_WORKSPACE_ALLOWED_DOMAINS})",
                store_path.display()
            )));
        }
        for domain in &self.allowed_domains {
            let Some(normalized) = normalize_network_domain(domain) else {
                return Err(unexpected(format!(
                    "workspace permissions file {} contains an invalid allowed_domains entry {:?}",
                    store_path.display(),
                    domain
                )));
            };
            if is_explicit_local_network_host(&normalized) {
                return Err(unexpected(format!(
                    "workspace permissions file {} must not persist local host {:?}",
                    store_path.display(),
                    domain
                )));
            }
        }
        if self.review_notes.len() > MAX_WORKSPACE_REVIEW_NOTES {
            return Err(unexpected(format!(
                "workspace permissions file {} has too many review_notes entries (max {MAX_WORKSPACE_REVIEW_NOTES})",
                store_path.display()
            )));
        }
        for note in &self.review_notes {
            validate_review_note(note).map_err(|error| {
                unexpected(format!(
                    "workspace permissions file {} contains an invalid review note: {error}",
                    store_path.display()
                ))
            })?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspacePermissionsFile {
    version: u32,
    #[serde(default)]
    workspaces: BTreeMap<String, WorkspacePermissions>,
}

impl Default for WorkspacePermissionsFile {
    fn default() -> Self {
        Self {
            version: WORKSPACE_PERMISSIONS_SCHEMA_VERSION,
            workspaces: BTreeMap::new(),
        }
    }
}

/// Handle to `$XDG_STATE_HOME/merry/workspace-permissions.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspacePermissionsStore {
    path: PathBuf,
}

impl WorkspacePermissionsStore {
    /// Creates a store handle inside an explicit state directory.
    #[must_use]
    pub fn in_state_dir(state_dir: &Path) -> Self {
        Self {
            path: state_dir.join(WORKSPACE_PERMISSIONS_FILE_NAME),
        }
    }

    /// Creates a store handle from resolved [`XdgPaths`].
    #[must_use]
    pub fn from_xdg_paths(paths: &XdgPaths) -> Self {
        Self {
            path: paths.workspace_permissions_file(),
        }
    }

    /// Returns the backing JSON file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Loads persisted permissions for `workspace` (indexed by canonical Git
    /// root or workspace directory).
    ///
    /// Returns an empty [`WorkspacePermissions`] when the file or workspace
    /// entry does not exist yet. Fails closed without modifying disk when the
    /// file is corrupt, uses an unknown schema version, or contains unknown fields.
    pub fn load_for_workspace(&self, workspace: &Path) -> Result<WorkspacePermissions, CliError> {
        let key = workspace_key(workspace)?;
        let file = load_store(&self.path)?;
        Ok(file.workspaces.get(&key).cloned().unwrap_or_default())
    }

    /// Atomically updates persisted permissions for `workspace` and returns the
    /// resulting [`WorkspacePermissions`] entry.
    ///
    /// Acquires an exclusive lock on the sibling `.lock` file around the
    /// load-modify-rename cycle so concurrent Merry instances do not lose
    /// updates. Fails closed before writing if the existing file is corrupt.
    pub fn mutate_for_workspace<F>(
        &self,
        workspace: &Path,
        mutate: F,
    ) -> Result<WorkspacePermissions, CliError>
    where
        F: FnOnce(&mut WorkspacePermissions) -> Result<(), CliError>,
    {
        let key = workspace_key(workspace)?;
        let _lock = acquire_store_lock(&self.path)?;
        let mut file = load_store(&self.path)?;
        let mut entry = file.workspaces.get(&key).cloned().unwrap_or_default();
        mutate(&mut entry)?;
        entry.validate(&self.path)?;
        if entry.is_empty() {
            file.workspaces.remove(&key);
        } else {
            file.workspaces.insert(key, entry.clone());
        }
        write_store(&self.path, &file)?;
        Ok(entry)
    }

    /// Persists all eligible capabilities (and optional review note) from an
    /// approved [`PermissionRequest`] for `workspace`.
    ///
    /// Enforces Merry's persistence redlines: protected Merry targets
    /// (`providers/`, `MERRY_API_KEY_FILE`, `config.toml`/`state/`), `.git`
    /// metadata, action triggers, and host integrations are rejected.
    pub fn record_approved_request(
        &self,
        workspace: &Path,
        request: &PermissionRequest,
        note: Option<&str>,
        host_path_policy: &HostPathPolicy,
    ) -> Result<WorkspacePermissions, CliError> {
        if !request.allows_workspace_persistence() {
            return Err(unexpected(
                "this permission request is not eligible for workspace persistence",
            ));
        }

        let mut paths_to_save = Vec::new();
        let mut domains_to_save = Vec::new();
        let mut grant_network = false;
        for capability in request.requested() {
            match capability {
                RequestedCapability::Network => {
                    grant_network = true;
                }
                RequestedCapability::NetworkDomain(domain) => {
                    let normalized = normalize_network_domain(domain).ok_or_else(|| {
                        unexpected(format!(
                            "refusing to persist invalid network domain {domain:?}"
                        ))
                    })?;
                    if is_explicit_local_network_host(&normalized) {
                        return Err(unexpected(format!(
                            "refusing to persist local loopback host `{normalized}`"
                        )));
                    }
                    domains_to_save.push(normalized);
                }
                RequestedCapability::Path(requested) => {
                    let access = WorkspacePathAccess::from_path_access(requested.access())
                        .ok_or_else(|| {
                            unexpected("deny path rules cannot be persisted as workspace grants")
                        })?;
                    let resolved = resolve_requested_path(workspace, requested.path());
                    if is_git_metadata_path(&resolved) {
                        return Err(unexpected(format!(
                            "refusing to persist .git metadata path `{}`",
                            resolved.display()
                        )));
                    }
                    if is_protected_host_path(&resolved, requested.access(), host_path_policy) {
                        return Err(unexpected(format!(
                            "refusing to persist protected Merry path `{}`",
                            resolved.display()
                        )));
                    }
                    paths_to_save.push((resolved, access));
                }
                RequestedCapability::HostIntegration(_) => {
                    return Err(unexpected(
                        "host integrations are configured globally and cannot be persisted per workspace",
                    ));
                }
            }
        }

        self.mutate_for_workspace(workspace, |entry| {
            for (path, access) in paths_to_save {
                entry.upsert_extra_path(path, access);
            }
            for domain in domains_to_save {
                entry.upsert_allowed_domain(&domain)?;
            }
            if grant_network {
                entry.network = Some(CapabilityPolicy::Allow);
            }
            if let Some(note) = note.map(str::trim).filter(|text| !text.is_empty()) {
                entry.add_review_note(note)?;
            }
            Ok(())
        })
    }

    /// Removes one saved extra path entry for `workspace`.
    pub fn remove_extra_path(
        &self,
        workspace: &Path,
        path: &Path,
    ) -> Result<WorkspacePermissions, CliError> {
        self.mutate_for_workspace(workspace, |entry| {
            entry.remove_extra_path(path);
            Ok(())
        })
    }

    /// Removes the saved network override for `workspace`.
    pub fn clear_network(&self, workspace: &Path) -> Result<WorkspacePermissions, CliError> {
        self.mutate_for_workspace(workspace, |entry| {
            entry.network = None;
            Ok(())
        })
    }

    /// Removes one saved allowed domain for `workspace`.
    pub fn remove_allowed_domain(
        &self,
        workspace: &Path,
        domain: &str,
    ) -> Result<WorkspacePermissions, CliError> {
        self.mutate_for_workspace(workspace, |entry| {
            entry.remove_allowed_domain(domain);
            Ok(())
        })
    }

    /// Removes one saved workspace review note for `workspace`.
    pub fn remove_review_note(
        &self,
        workspace: &Path,
        note: &str,
    ) -> Result<WorkspacePermissions, CliError> {
        self.mutate_for_workspace(workspace, |entry| {
            entry.remove_review_note(note);
            Ok(())
        })
    }

    /// Async wrapper around [`Self::load_for_workspace`] that offloads blocking
    /// filesystem IO to Tokio's blocking pool.
    pub async fn load_for_workspace_async(
        &self,
        workspace: PathBuf,
    ) -> Result<WorkspacePermissions, CliError> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.load_for_workspace(&workspace))
            .await
            .map_err(unexpected)?
    }

    /// Async wrapper around [`Self::record_approved_request`] that offloads
    /// blocking lock/read/fsync/rename IO to Tokio's blocking pool.
    pub async fn record_approved_request_async(
        &self,
        workspace: PathBuf,
        request: PermissionRequest,
        note: Option<String>,
        host_path_policy: HostPathPolicy,
    ) -> Result<WorkspacePermissions, CliError> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.record_approved_request(&workspace, &request, note.as_deref(), &host_path_policy)
        })
        .await
        .map_err(unexpected)?
    }

    /// Async wrapper around [`Self::remove_extra_path`].
    pub async fn remove_extra_path_async(
        &self,
        workspace: PathBuf,
        path: PathBuf,
    ) -> Result<WorkspacePermissions, CliError> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.remove_extra_path(&workspace, &path))
            .await
            .map_err(unexpected)?
    }

    /// Async wrapper around [`Self::clear_network`].
    pub async fn clear_network_async(
        &self,
        workspace: PathBuf,
    ) -> Result<WorkspacePermissions, CliError> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.clear_network(&workspace))
            .await
            .map_err(unexpected)?
    }

    /// Async wrapper around [`Self::remove_allowed_domain`].
    pub async fn remove_allowed_domain_async(
        &self,
        workspace: PathBuf,
        domain: String,
    ) -> Result<WorkspacePermissions, CliError> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.remove_allowed_domain(&workspace, &domain))
            .await
            .map_err(unexpected)?
    }

    /// Async wrapper around [`Self::remove_review_note`].
    pub async fn remove_review_note_async(
        &self,
        workspace: PathBuf,
        note: String,
    ) -> Result<WorkspacePermissions, CliError> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.remove_review_note(&workspace, &note))
            .await
            .map_err(unexpected)?
    }
}

fn acquire_store_lock(store_path: &Path) -> Result<fs::File, CliError> {
    if let Some(parent) = store_path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            unexpected(format!(
                "could not create the workspace permissions directory {}: {error}",
                parent.display()
            ))
        })?;
    }
    let lock_path = store_path.with_extension("json.lock");
    let mut options = fs::OpenOptions::new();
    options.create(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock_file = options.open(&lock_path).map_err(|error| {
        unexpected(format!(
            "could not open workspace permissions lock file {}: {error}",
            lock_path.display()
        ))
    })?;
    lock_file.lock().map_err(|error| {
        unexpected(format!(
            "could not lock workspace permissions file {}: {error}",
            lock_path.display()
        ))
    })?;
    Ok(lock_file)
}

fn workspace_key(workspace: &Path) -> Result<String, CliError> {
    let root = canonical_workspace_root(workspace)?;
    root.to_str().map(str::to_owned).ok_or_else(|| {
        unexpected(format!(
            "workspace path `{}` is not valid UTF-8",
            root.display()
        ))
    })
}

fn load_store(path: &Path) -> Result<WorkspacePermissionsFile, CliError> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(WorkspacePermissionsFile::default());
        }
        Err(error) => {
            return Err(unexpected(format!(
                "could not inspect the workspace permissions file {}: {error}",
                path.display()
            )));
        }
        Ok(_) => {}
    }
    let bytes = fs::read(path).map_err(|error| {
        unexpected(format!(
            "could not read the workspace permissions file {}: {error}",
            path.display()
        ))
    })?;
    let file: WorkspacePermissionsFile = serde_json::from_slice(&bytes).map_err(|error| {
        unexpected(format!(
            "could not parse the workspace permissions file {}: {error}. Fix that file or remove it.",
            path.display()
        ))
    })?;
    if file.version != WORKSPACE_PERMISSIONS_SCHEMA_VERSION {
        return Err(unexpected(format!(
            "unsupported workspace permissions file version {} in {} (expected {}). Fix that file or remove it.",
            file.version,
            path.display(),
            WORKSPACE_PERMISSIONS_SCHEMA_VERSION
        )));
    }
    for entry in file.workspaces.values() {
        entry.validate(path)?;
    }
    Ok(file)
}

fn write_store(path: &Path, file: &WorkspacePermissionsFile) -> Result<(), CliError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            unexpected(format!(
                "could not create the workspace permissions directory {}: {error}",
                parent.display()
            ))
        })?;
    }
    let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_name = format!(
        "{}.{}.{}.tmp",
        WORKSPACE_PERMISSIONS_FILE_NAME,
        std::process::id(),
        seq
    );
    let temporary = path.parent().map_or_else(
        || PathBuf::from(&temp_name),
        |parent| parent.join(&temp_name),
    );

    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut output = options.open(&temporary).map_err(|error| {
        unexpected(format!(
            "could not create temporary workspace permissions file {}: {error}",
            temporary.display()
        ))
    })?;
    let write_result = (|| -> Result<(), CliError> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600)).map_err(
                |error| {
                    unexpected(format!(
                        "could not set 0600 permissions on {}: {error}",
                        temporary.display()
                    ))
                },
            )?;
        }
        let bytes = serde_json::to_vec_pretty(file).map_err(|error| {
            unexpected(format!(
                "could not encode the workspace permissions file: {error}"
            ))
        })?;
        output.write_all(&bytes).map_err(unexpected)?;
        output.write_all(b"\n").map_err(unexpected)?;
        output.sync_all().map_err(unexpected)?;
        fs::rename(&temporary, path).map_err(|error| {
            unexpected(format!(
                "could not save the workspace permissions file {}: {error}",
                path.display()
            ))
        })
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    write_result
}

fn validate_review_note(note: &str) -> Result<String, CliError> {
    let trimmed = note.trim();
    if trimmed.is_empty() {
        return Err(unexpected("review note must not be blank"));
    }
    if trimmed.len() > MAX_PERMISSION_USER_NOTE_BYTES {
        return Err(unexpected(format!(
            "review note exceeds {MAX_PERMISSION_USER_NOTE_BYTES} bytes"
        )));
    }
    if trimmed.chars().any(|ch| ch.is_control() && ch != '\t') {
        return Err(unexpected(
            "review note must not contain control characters",
        ));
    }
    Ok(trimmed.to_owned())
}

fn resolve_requested_path(workspace: &Path, raw: &str) -> PathBuf {
    let candidate = Path::new(raw);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        workspace.join(candidate)
    };
    let lexical = normalize_path_lexically(&joined);
    resolve_with_existing_ancestor(&lexical)
}

fn resolve_with_existing_ancestor(path: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        return simplify_verbatim_path(&canonical);
    }
    let mut suffix = Vec::new();
    let mut current = path;
    while let Some(parent) = current.parent() {
        if let Some(name) = current.file_name() {
            suffix.push(name.to_os_string());
        }
        if let Ok(canonical_parent) = fs::canonicalize(parent) {
            let mut resolved = simplify_verbatim_path(&canonical_parent);
            for part in suffix.into_iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
        current = parent;
    }
    path.to_path_buf()
}

fn simplify_verbatim_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(text) = path.to_str()
            && let Some(stripped) = text.strip_prefix(r"\\?\")
        {
            return PathBuf::from(stripped);
        }
    }
    path.to_path_buf()
}

fn normalize_path_lexically(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    let is_absolute = path.is_absolute();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() && !is_absolute {
                    normalized.push("..");
                }
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    normalized
}

fn is_git_metadata_path(path: &Path) -> bool {
    path.components()
        .any(|component| matches!(component, Component::Normal(name) if name == ".git"))
}

fn is_protected_host_path(path: &Path, access: PathAccess, policy: &HostPathPolicy) -> bool {
    let resolved = resolve_with_existing_ancestor(&normalize_path_lexically(path));
    let within = |root: &Path| {
        let resolved_root = resolve_with_existing_ancestor(&normalize_path_lexically(root));
        resolved == resolved_root || resolved.starts_with(&resolved_root)
    };
    let overlaps = |root: &Path| {
        let resolved_root = resolve_with_existing_ancestor(&normalize_path_lexically(root));
        resolved == resolved_root
            || resolved.starts_with(&resolved_root)
            || resolved_root.starts_with(&resolved)
    };
    if policy.denied().iter().any(|root| overlaps(root)) {
        return true;
    }
    if access == PathAccess::ReadWrite
        && policy.product_readonly().iter().any(|root| overlaps(root))
        && !policy
            .product_writable_config()
            .iter()
            .any(|root| within(root))
        && !policy.durable_memory_root().is_some_and(within)
    {
        return true;
    }
    false
}

#[cfg(test)]
mod tests;
