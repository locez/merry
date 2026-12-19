use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::external_tree::ExternalTreePolicy;
use merry_core::HostPathPolicy;
use merry_runtime::LivePolicyHandle;
use thiserror::Error;

/// Limits applied by workspace tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceToolLimits {
    /// Maximum bytes returned or scanned by one text `read_file` request.
    pub max_read_bytes: usize,
    /// Maximum lines returned by one text `read_file` request, also used when omitted.
    /// Defaults to 2,000 lines; the independent byte limit still applies.
    pub max_read_lines: usize,
    /// Maximum bytes written to one file by `apply_patch`.
    pub max_write_bytes: usize,
    /// Maximum bytes accepted in one `apply_patch` patch payload.
    pub max_patch_bytes: usize,
}

impl Default for WorkspaceToolLimits {
    fn default() -> Self {
        Self {
            max_read_bytes: 1024 * 1024,
            max_read_lines: 2_000,
            max_write_bytes: 1024 * 1024,
            max_patch_bytes: 128 * 1024,
        }
    }
}

/// Configuration for workspace tools.
#[derive(Debug, Clone)]
pub struct WorkspaceToolsConfig {
    pub(crate) root: PathBuf,
    pub(crate) default_working_dir: Option<PathBuf>,
    pub(crate) readonly_resource_roots: Vec<PathBuf>,
    pub(crate) readonly_resource_symlink_targets: Vec<PathBuf>,
    pub(crate) limits: WorkspaceToolLimits,
    pub(crate) read_scope: Option<Vec<PathBuf>>,
    pub(crate) patch_write_scope: Option<Vec<PathBuf>>,
    pub(crate) forbidden_paths: Vec<PathBuf>,
    pub(crate) write_forbidden_paths: Vec<PathBuf>,
    pub(crate) host_path_policy: HostPathPolicy,
    pub(crate) access_policy: Option<LivePolicyHandle>,
    pub(crate) external_tree_policy: Option<Arc<dyn ExternalTreePolicy>>,
}

impl WorkspaceToolsConfig {
    /// Creates a config with one workspace root.
    ///
    /// A workspace has exactly one root, so a relative path never has to be
    /// guessed between candidates. Anything outside that root is named by its
    /// own absolute path, where the configured access policy decides reachability.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            default_working_dir: None,
            readonly_resource_roots: Vec::new(),
            readonly_resource_symlink_targets: Vec::new(),
            limits: WorkspaceToolLimits::default(),
            read_scope: None,
            patch_write_scope: None,
            forbidden_paths: Vec::new(),
            write_forbidden_paths: Vec::new(),
            host_path_policy: HostPathPolicy::new(),
            access_policy: None,
            external_tree_policy: None,
        }
    }

    /// Attaches the live unified [`LivePolicyHandle`] shared with the process
    /// sandbox and runtime permission review.
    #[must_use]
    pub fn with_live_access_policy(mut self, policy: LivePolicyHandle) -> Self {
        self.access_policy = Some(policy);
        self
    }

    /// Attaches an external writable-tree policy enforced by read and patch tools.
    #[must_use]
    pub fn with_external_tree_policy(mut self, policy: Arc<dyn ExternalTreePolicy>) -> Self {
        self.external_tree_policy = Some(policy);
        self
    }

    /// Returns the configured, pre-canonical workspace root.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the optional workspace-relative default working directory for
    /// relative tool paths.
    #[must_use]
    pub fn default_working_dir(&self) -> Option<&Path> {
        self.default_working_dir.as_deref()
    }

    /// Sets an optional workspace-relative subdirectory used as the base for
    /// relative tool paths without narrowing the workspace root or changing
    /// root-relative scope normalization.
    #[must_use]
    pub fn with_default_working_dir(mut self, path: Option<PathBuf>) -> Self {
        self.default_working_dir = path;
        self
    }

    /// Returns independent read-only resource roots, such as skill directories.
    /// Resources are addressable by the same relative read APIs but are never
    /// patch targets.
    #[must_use]
    pub fn readonly_resource_roots(&self) -> &[PathBuf] {
        &self.readonly_resource_roots
    }

    /// Adds read-only resource roots without treating them as a workspace root.
    #[must_use]
    pub fn with_readonly_resource_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.readonly_resource_roots = roots;
        self
    }

    /// Returns startup-snapshotted canonical symlink targets belonging to
    /// validated skills under [`Self::readonly_resource_roots`].
    #[must_use]
    pub fn readonly_resource_symlink_targets(&self) -> &[PathBuf] {
        &self.readonly_resource_symlink_targets
    }

    /// Sets startup-snapshotted canonical symlink targets belonging to
    /// validated skills under [`Self::readonly_resource_roots`].
    #[must_use]
    pub fn with_readonly_resource_symlink_targets(mut self, targets: Vec<PathBuf>) -> Self {
        self.readonly_resource_symlink_targets = targets;
        self
    }

    /// Returns the configured tool limits.
    #[must_use]
    pub fn limits(&self) -> &WorkspaceToolLimits {
        &self.limits
    }

    /// Returns the optional workspace-relative read scope for `read_file`.
    #[must_use]
    pub fn read_scope(&self) -> Option<&[PathBuf]> {
        self.read_scope.as_deref()
    }

    /// Returns the optional workspace-relative write scope for `apply_patch`.
    #[must_use]
    pub fn patch_write_scope(&self) -> Option<&[PathBuf]> {
        self.patch_write_scope.as_deref()
    }

    /// Returns workspace-relative paths forbidden to `apply_patch` and `read_file`.
    #[must_use]
    pub fn forbidden_paths(&self) -> &[PathBuf] {
        &self.forbidden_paths
    }

    /// Sets workspace tool limits.
    #[must_use]
    pub fn with_limits(mut self, limits: WorkspaceToolLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Sets the optional root-relative read scope for `read_file`.
    ///
    /// `None` preserves existing unrestricted workspace read behavior.
    /// `Some([])` denies all workspace file reads (read-only resource roots
    /// such as skills remain readable).
    #[must_use]
    pub fn with_read_scope(mut self, paths: Option<Vec<PathBuf>>) -> Self {
        self.read_scope = paths;
        self
    }

    /// Sets the optional root-relative write scope for `apply_patch`.
    ///
    /// `None` preserves existing unrestricted patch behavior. `Some([])` makes
    /// the patch tool read-only by denying all writes.
    #[must_use]
    pub fn with_patch_write_scope(mut self, paths: Option<Vec<PathBuf>>) -> Self {
        self.patch_write_scope = paths;
        self
    }

    /// Sets root-relative paths forbidden to `read_file` and `apply_patch`.
    #[must_use]
    pub fn with_forbidden_paths(mut self, paths: Vec<PathBuf>) -> Self {
        self.forbidden_paths = paths;
        self
    }

    /// Sets root-relative paths forbidden to `apply_patch` while remaining readable.
    #[must_use]
    pub fn with_write_forbidden_paths(mut self, paths: Vec<PathBuf>) -> Self {
        self.write_forbidden_paths = paths;
        self
    }

    /// Sets the shared host path policy for `read_file` and `apply_patch`.
    #[must_use]
    pub fn with_host_path_policy(mut self, policy: HostPathPolicy) -> Self {
        self.host_path_policy = policy;
        self
    }
}

/// Errors raised while validating workspace tool configuration.
#[derive(Debug, Error)]
pub enum WorkspaceToolConfigError {
    /// A built-in tool declaration could not be validated.
    #[error("invalid built-in tool definition: {0}")]
    ToolDefinition(#[from] merry_runtime::ToolBuildError),
    /// A configured root does not exist.
    #[error("workspace root does not exist: {root}")]
    RootNotFound {
        /// Configured root path.
        root: PathBuf,
    },
    /// A configured root could not be canonicalized.
    #[error("could not canonicalize workspace root {root}: {source}")]
    RootCanonicalize {
        /// Configured root path.
        root: PathBuf,
        /// Source IO error.
        #[source]
        source: io::Error,
    },
    /// A configured root is not a directory.
    #[error("workspace root is not a directory: {root}")]
    RootNotDirectory {
        /// Configured root path.
        root: PathBuf,
    },
    /// A numeric limit is invalid.
    #[error("workspace tool limit {name} must be greater than zero")]
    InvalidLimit {
        /// Limit name.
        name: &'static str,
    },
    /// A workspace tool scope path was not relative and normalized.
    #[error("workspace tool scope path must be relative and normalized: {path}")]
    InvalidScopePath {
        /// Rejected scope path.
        path: PathBuf,
    },
    /// A configured default working directory is invalid, missing, not a
    /// directory, or escapes the workspace root.
    #[error("invalid default working directory `{path}`: {reason}")]
    InvalidDefaultWorkingDir {
        /// Rejected default working directory path.
        path: PathBuf,
        /// Actionable validation failure detail.
        reason: &'static str,
    },
}
