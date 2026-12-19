//! Cross-platform host path, directory, and executable-lookup helpers.
//!
//! Centralizes operating-system path conventions so lower and higher layers
//! agree on home/config/state/data/cache directories, Windows verbatim
//! (`\\?\`) path simplification, clean absolute path checks, and `PATH`
//! resolution with `PATHEXT`.

use std::{
    env,
    ffi::OsStr,
    fs, io,
    path::{Component, Path, PathBuf},
};

/// Single-source-of-truth host path policy shared by OS process sandboxes
/// (`merry-process`) and in-process workspace file tools (`merry-tools`).
///
/// Centralizing all product path categories in one immutable value object
/// eliminates drift between sandbox rules and in-process tool checks:
/// - `denied`: invisible to both reads and writes (managed provider
///   credentials and external API key files).
/// - `product_readonly`: Merry-owned read-only subtrees (such as
///   `$XDG_CONFIG_HOME/merry`, `$XDG_DATA_HOME/merry/{sessions,input-history,settings}`,
///   and `$XDG_STATE_HOME/merry/logs`) that stay readable for history and
///   config inspection while remaining strictly non-writable.
/// - `product_writable_config`: non-secret Merry-owned writable directories
///   (configured skill roots, defaulting to `<config_dir>/skills`).
/// - `durable_memory_root`: optional durable memory root that stays writable
///   even when the workspace itself is read-only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostPathPolicy {
    denied: Vec<PathBuf>,
    product_readonly: Vec<PathBuf>,
    product_writable_config: Vec<PathBuf>,
    durable_memory_root: Option<PathBuf>,
}

impl HostPathPolicy {
    /// Creates an empty host path policy.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds a host path policy covering a single read-only product root
    /// (`<state_dir>`, e.g. for isolated embedded hosts or tests) and denied
    /// managed provider credentials (`<providers_dir>`).
    ///
    /// On platforms where `providers_dir` or `durable_memory_root` lives inside
    /// `state_dir` (such as Windows `%LOCALAPPDATA%\merry`), most-specific-prefix
    /// precedence keeps `providers_dir` denied while keeping `durable_memory_root`
    /// writable.
    #[must_use]
    pub fn from_merry_dirs(state_dir: PathBuf, providers_dir: PathBuf) -> Self {
        Self::new()
            .with_denied([providers_dir])
            .with_product_readonly([state_dir])
    }

    /// Replaces the denied absolute paths (invisible to both reads and writes).
    ///
    /// Non-absolute paths or paths containing `.` / `..` segments are ignored.
    #[must_use]
    pub fn with_denied(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        self.denied = clean_unique_absolute_paths(paths);
        self
    }

    /// Appends additional denied absolute paths without duplicates.
    #[must_use]
    pub fn extend_denied(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        for path in paths {
            if is_clean_absolute_path(&path) && !self.denied.contains(&path) {
                self.denied.push(path);
            }
        }
        self
    }

    /// Replaces Merry-owned read-only paths (readable even under a denied
    /// parent directory, never writable unless overridden by a strictly deeper
    /// writable product root such as configured skill roots or durable memory).
    #[must_use]
    pub fn with_product_readonly(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        self.product_readonly = clean_unique_absolute_paths(paths);
        self
    }

    /// Appends additional Merry-owned read-only paths without duplicates.
    #[must_use]
    pub fn extend_product_readonly(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        for path in paths {
            if is_clean_absolute_path(&path) && !self.product_readonly.contains(&path) {
                self.product_readonly.push(path);
            }
        }
        self
    }

    /// Replaces Merry-owned non-secret writable config and skill roots.
    #[must_use]
    pub fn with_product_writable_config(
        mut self,
        paths: impl IntoIterator<Item = PathBuf>,
    ) -> Self {
        self.product_writable_config = clean_unique_absolute_paths(paths);
        self
    }

    /// Sets the optional durable memory root directory.
    #[must_use]
    pub fn with_durable_memory_root(mut self, root: Option<PathBuf>) -> Self {
        self.durable_memory_root = root.filter(|path| is_clean_absolute_path(path));
        self
    }

    /// Returns denied paths in deterministic order.
    #[must_use]
    pub fn denied(&self) -> &[PathBuf] {
        &self.denied
    }

    /// Returns Merry-owned read-only paths in deterministic order.
    #[must_use]
    pub fn product_readonly(&self) -> &[PathBuf] {
        &self.product_readonly
    }

    /// Returns Merry-owned non-secret writable config and skill paths in
    /// deterministic order.
    #[must_use]
    pub fn product_writable_config(&self) -> &[PathBuf] {
        &self.product_writable_config
    }

    /// Returns the optional durable memory root.
    #[must_use]
    pub fn durable_memory_root(&self) -> Option<&Path> {
        self.durable_memory_root.as_deref()
    }

    /// Returns whether `path` is denied for reads by this policy.
    ///
    /// Precedence follows the most specific matching prefix (component depth):
    /// a `product_readonly` subtree overrides a broader denied parent, while an
    /// equally specific or deeper denied path (such as `<state_dir>/providers`
    /// on Windows or an external `api_key_file` inside `<state_dir>`) wins over
    /// `product_readonly`.
    #[must_use]
    pub fn is_denied_for_read(&self, path: &Path) -> bool {
        is_denied_for_read_in(&self.denied, &self.product_readonly, path)
    }

    /// Returns whether `path` is denied for reads after resolving symlinks on
    /// both `path` and the policy's configured prefixes.
    ///
    /// Checks both lexical and existing-ancestor canonical forms without
    /// cloning policy prefix vectors so symlinked host prefixes (such as macOS
    /// `/var` → `/private/var` or Fedora Silverblue `/home` → `/var/home`) and
    /// symlinks rooted inside a denied subtree cannot bypass read denial.
    #[must_use]
    pub fn is_denied_for_read_resolved(&self, path: &Path) -> bool {
        if self.denied.is_empty() {
            return false;
        }
        let lexical = normalize_path_lexically(path);
        if is_denied_for_read_resolved_for(&self.denied, &self.product_readonly, &lexical) {
            return true;
        }
        let resolved = resolve_path_with_existing_ancestor(&lexical);
        resolved != lexical
            && is_denied_for_read_resolved_for(&self.denied, &self.product_readonly, &resolved)
    }

    /// Returns whether `path` bidirectionally overlaps any `denied` entry
    /// (`candidate.starts_with(denied) || denied.starts_with(candidate)`) in
    /// either lexical or existing-ancestor canonical form.
    ///
    /// Blocks both targeting a denied path directly and targeting an ancestor
    /// of a denied directory (which allow-list sandboxes such as Linux Landlock
    /// cannot subtract from an allowed parent).
    #[must_use]
    pub fn overlaps_denied_resolved(&self, path: &Path) -> bool {
        if self.denied.is_empty() {
            return false;
        }
        let lexical = normalize_path_lexically(path);
        let resolved = resolve_path_with_existing_ancestor(&lexical);
        self.denied.iter().any(|denied| {
            let resolved_denied = resolve_path_with_existing_ancestor(denied);
            paths_overlap(&lexical, denied)
                || paths_overlap(&lexical, &resolved_denied)
                || paths_overlap(&resolved, denied)
                || paths_overlap(&resolved, &resolved_denied)
        })
    }

    /// Returns whether `path` falls inside an effective `product_readonly`
    /// subtree (not overridden by an equally specific or deeper `denied` path,
    /// nor by a strictly deeper writable product root such as durable memory).
    #[must_use]
    pub fn is_product_readonly(&self, path: &Path) -> bool {
        let Some(readonly_depth) = deepest_matching_prefix_depth(&self.product_readonly, path)
        else {
            return false;
        };
        let denied_depth = deepest_matching_prefix_depth(&self.denied, path);
        if matches!(denied_depth, Some(depth) if depth >= readonly_depth) {
            return false;
        }
        let writable_depth = self.deepest_writable_prefix_depth(path);
        !matches!(writable_depth, Some(depth) if depth > readonly_depth)
    }

    /// Returns whether `path` is denied for writes by this policy.
    ///
    /// `denied` paths are always non-writable. `product_readonly` paths are
    /// non-writable unless overridden by a strictly deeper writable product
    /// root (such as `durable_memory_root` under `%LOCALAPPDATA%\merry` on
    /// Windows).
    #[must_use]
    pub fn is_denied_for_write(&self, path: &Path) -> bool {
        if self.denied.iter().any(|denied| path.starts_with(denied)) {
            return true;
        }
        let Some(readonly_depth) = deepest_matching_prefix_depth(&self.product_readonly, path)
        else {
            return false;
        };
        let writable_depth = self.deepest_writable_prefix_depth(path);
        !matches!(writable_depth, Some(depth) if depth > readonly_depth)
    }

    fn deepest_writable_prefix_depth(&self, path: &Path) -> Option<usize> {
        self.product_writable_config
            .iter()
            .chain(self.durable_memory_root.iter())
            .filter(|prefix| path.starts_with(prefix))
            .map(|prefix| prefix.components().count())
            .max()
    }
}

fn is_denied_for_read_in(denied: &[PathBuf], product_readonly: &[PathBuf], path: &Path) -> bool {
    let Some(denied_depth) = deepest_matching_prefix_depth(denied, path) else {
        return false;
    };
    let readonly_depth = deepest_matching_prefix_depth(product_readonly, path);
    !matches!(readonly_depth, Some(depth) if depth > denied_depth)
}

fn is_denied_for_read_resolved_for(
    denied: &[PathBuf],
    product_readonly: &[PathBuf],
    path: &Path,
) -> bool {
    let Some(denied_depth) = deepest_matching_prefix_depth_resolved(denied, path) else {
        return false;
    };
    let readonly_depth = deepest_matching_prefix_depth_resolved(product_readonly, path);
    !matches!(readonly_depth, Some(depth) if depth > denied_depth)
}

/// Returns whether two paths overlap (one is equal to or an ancestor of the other).
#[must_use]
pub fn paths_overlap(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

fn deepest_matching_prefix_depth(prefixes: &[PathBuf], path: &Path) -> Option<usize> {
    prefixes
        .iter()
        .filter(|prefix| path.starts_with(prefix))
        .map(|prefix| prefix.components().count())
        .max()
}

fn deepest_matching_prefix_depth_resolved(prefixes: &[PathBuf], path: &Path) -> Option<usize> {
    prefixes
        .iter()
        .filter_map(|prefix| {
            let lex = path
                .starts_with(prefix)
                .then(|| prefix.components().count());
            let resolved = resolve_path_with_existing_ancestor(prefix);
            let res = path
                .starts_with(&resolved)
                .then(|| resolved.components().count());
            lex.max(res)
        })
        .max()
}

/// Pre-resolved checker for overly broad directory roots (`/`, filesystem roots,
/// `$HOME`, standard XDG base directories under `$HOME`, and configured
/// `$XDG_{CONFIG,DATA,STATE,CACHE}_HOME`) that must not be granted broadly for
/// symlinked skills or sandbox parent suggestions.
#[derive(Debug, Clone)]
pub struct BroadDirChecker {
    broad_roots: Vec<PathBuf>,
}

impl BroadDirChecker {
    /// Builds a checker from process environment `HOME` and XDG base directories.
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_env_with_home(user_home_dir().as_deref())
    }

    /// Builds a checker from an explicit `home` plus process environment XDG bases.
    #[must_use]
    pub fn from_env_with_home(home: Option<&Path>) -> Self {
        let xdg_bases: Vec<PathBuf> = [
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_STATE_HOME",
            "XDG_CACHE_HOME",
        ]
        .into_iter()
        .filter_map(env::var_os)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .collect();
        Self::from_bases(home, &xdg_bases)
    }

    /// Builds a checker from explicit `home` and `xdg_bases` without reading
    /// process environment variables (concurrent-test safe).
    #[must_use]
    pub fn from_bases(home: Option<&Path>, xdg_bases: &[PathBuf]) -> Self {
        let mut broad_roots = Vec::new();
        let mut push_resolved = |path: &Path| {
            let resolved = resolve_path_with_existing_ancestor(path);
            if !broad_roots.contains(&resolved) {
                broad_roots.push(resolved);
            }
        };
        if let Some(home) = home {
            let resolved_home = resolve_path_with_existing_ancestor(home);
            for sub in [
                "",
                ".config",
                ".local",
                ".local/share",
                ".local/state",
                ".cache",
            ] {
                push_resolved(&resolved_home.join(sub));
            }
        }
        for base in xdg_bases.iter().filter(|base| base.is_absolute()) {
            push_resolved(base);
        }
        Self { broad_roots }
    }

    /// Returns whether `candidate` resolves to a filesystem root or any
    /// pre-resolved overly broad directory root.
    #[must_use]
    pub fn is_overly_broad(&self, candidate: &Path) -> bool {
        let resolved = resolve_path_with_existing_ancestor(candidate);
        resolved.parent().is_none() || self.broad_roots.contains(&resolved)
    }
}

fn clean_unique_absolute_paths(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut unique = Vec::new();
    for path in paths {
        if is_clean_absolute_path(&path) && !unique.contains(&path) {
            unique.push(path);
        }
    }
    unique
}

/// Default Windows executable extensions tried when `PATHEXT` is unset.
const DEFAULT_WINDOWS_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

/// Windows `MAX_PATH` limit where verbatim `\\?\` paths must be preserved.
const WINDOWS_MAX_PATH: usize = 260;

/// Resolves the current user's home directory from process environment.
///
/// On Unix, returns `HOME` when it is absolute. On Windows, prefers
/// `USERPROFILE`, then `HOMEDRIVE` + `HOMEPATH`, then `HOME` (for MSYS2 /
/// Git Bash and test overrides). Any Windows verbatim prefix is simplified
/// when safe.
#[must_use]
pub fn user_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        user_home_dir_for_windows(
            env::var_os("USERPROFILE").as_deref(),
            env::var_os("HOMEDRIVE").as_deref(),
            env::var_os("HOMEPATH").as_deref(),
            env::var_os("HOME").as_deref(),
        )
    }
    #[cfg(not(windows))]
    {
        user_home_dir_for_unix(env::var_os("HOME").as_deref())
    }
}

/// Pure Unix home-directory resolution from an explicit `HOME` value.
#[cfg(not(windows))]
fn user_home_dir_for_unix(home: Option<&OsStr>) -> Option<PathBuf> {
    non_empty_absolute_path(home)
}

/// Pure Windows home-directory resolution from explicit environment values.
///
/// Prefers `USERPROFILE`, then `HOMEDRIVE` + `HOMEPATH`, then `HOME`.
#[cfg(any(windows, test))]
fn user_home_dir_for_windows(
    userprofile: Option<&OsStr>,
    homedrive: Option<&OsStr>,
    homepath: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(path) = non_empty_windows_absolute_path(userprofile) {
        return Some(path);
    }
    if let (Some(drive), Some(path)) = (non_empty_str(homedrive), non_empty_str(homepath)) {
        let combined = format!("{drive}{path}");
        if is_windows_or_native_absolute(&combined) {
            return Some(PathBuf::from(simplify_windows_verbatim_owned(combined)));
        }
    }
    non_empty_windows_absolute_path(home)
}

/// Resolves the platform base directory for configuration files (`merry` is
/// appended by callers).
///
/// An explicit absolute `XDG_CONFIG_HOME` always wins. On Windows, falls back
/// to `%APPDATA%` when absolute, then `<home>/AppData/Roaming`. On Unix, falls
/// back to `<home>/.config`.
#[must_use]
pub fn platform_config_base(
    home: &Path,
    xdg_config_home: Option<&Path>,
    appdata: Option<&Path>,
) -> PathBuf {
    resolve_platform_base(
        cfg!(windows),
        home,
        xdg_config_home,
        appdata,
        &["AppData", "Roaming"],
        ".config",
    )
}

/// Resolves the platform base directory for runtime state and logs (`merry` is
/// appended by callers).
///
/// An explicit absolute `XDG_STATE_HOME` always wins. On Windows, falls back
/// to `%LOCALAPPDATA%` when absolute, then `<home>/AppData/Local`. On Unix,
/// falls back to `<home>/.local/state`.
#[must_use]
pub fn platform_state_base(
    home: &Path,
    xdg_state_home: Option<&Path>,
    local_appdata: Option<&Path>,
) -> PathBuf {
    resolve_platform_base(
        cfg!(windows),
        home,
        xdg_state_home,
        local_appdata,
        &["AppData", "Local"],
        ".local/state",
    )
}

/// Resolves the platform base directory for durable data (`merry` is appended
/// by callers).
///
/// An explicit absolute `XDG_DATA_HOME` always wins. On Windows, falls back to
/// `%LOCALAPPDATA%` when absolute, then `<home>/AppData/Local`. On Unix, falls
/// back to `<home>/.local/share`.
#[must_use]
pub fn platform_data_base(
    home: &Path,
    xdg_data_home: Option<&Path>,
    local_appdata: Option<&Path>,
) -> PathBuf {
    resolve_platform_base(
        cfg!(windows),
        home,
        xdg_data_home,
        local_appdata,
        &["AppData", "Local"],
        ".local/share",
    )
}

/// Resolves the platform base directory for caches (`merry` is appended by callers).
///
/// An explicit absolute `XDG_CACHE_HOME` always wins. On Windows, falls back
/// to `%LOCALAPPDATA%` when absolute, then `<home>/AppData/Local`. On Unix,
/// falls back to `<home>/.cache`.
#[must_use]
pub fn platform_cache_base(
    home: &Path,
    xdg_cache_home: Option<&Path>,
    local_appdata: Option<&Path>,
) -> PathBuf {
    resolve_platform_base(
        cfg!(windows),
        home,
        xdg_cache_home,
        local_appdata,
        &["AppData", "Local"],
        ".cache",
    )
}

/// Validates a workspace-relative `working_dir` against a canonicalized root.
/// Returns `Ok(None)` for `"."`, or `Ok(Some(components))` for an existing
/// non-symlink subdirectory inside `canonical_root`.
pub fn validate_workspace_relative_working_dir(
    canonical_root: &Path,
    working_dir: &Path,
) -> Result<Option<Vec<String>>, &'static str> {
    let text = working_dir.to_str().ok_or("path must be valid UTF-8")?;
    if text == "." {
        return Ok(None);
    }
    if text.is_empty()
        || working_dir.is_absolute()
        || text.contains('\\')
        || text.chars().any(char::is_control)
        || text.split('/').any(|s| matches!(s, "" | "." | ".."))
    {
        return Err("must be a normalized relative subdirectory");
    }
    let (mut current, mut components) = (canonical_root.to_path_buf(), Vec::new());
    for component in working_dir.components() {
        let Component::Normal(part) = component else {
            return Err("must contain only normal relative path components");
        };
        current.push(part);
        let meta = fs::symlink_metadata(&current)
            .map_err(|_| "directory does not exist inside workspace")?;
        if meta.file_type().is_symlink() {
            return Err("symlinks are not allowed in default_working_dir");
        }
        if !meta.is_dir() {
            return Err("path is not a directory");
        }
        let s = part.to_str().ok_or("path component must be UTF-8")?;
        components.push(s.to_owned());
    }
    let canonical =
        fs::canonicalize(&current).map_err(|_| "could not canonicalize target directory")?;
    if !canonical.is_dir() || !canonical.starts_with(canonical_root) {
        return Err("path escapes workspace root");
    }
    Ok(Some(components))
}

fn resolve_platform_base(
    windows: bool,
    home: &Path,
    xdg_override: Option<&Path>,
    windows_override: Option<&Path>,
    windows_fallback: &[&str],
    unix_fallback: &str,
) -> PathBuf {
    if let Some(path) = usable_base_path(windows, xdg_override) {
        return path;
    }
    if windows {
        if let Some(path) = usable_base_path(true, windows_override) {
            return path;
        }
        return windows_fallback
            .iter()
            .fold(home.to_path_buf(), |acc, segment| acc.join(segment));
    }
    home.join(unix_fallback)
}

/// Strips a leading `~/` or `~\` prefix from a user-configured path.
#[must_use]
pub fn strip_home_tilde_prefix(value: &str) -> Option<&str> {
    value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
}

/// Expands `~`, `~/...`, or `~\...` against an explicit `home` directory.
#[must_use]
pub fn expand_home_tilde_path_with_home(value: &str, home: Option<&Path>) -> Option<PathBuf> {
    let home = home?;
    let suffix = if value == "~" {
        ""
    } else {
        strip_home_tilde_prefix(value)?
    };
    Some(if suffix.is_empty() {
        home.to_path_buf()
    } else {
        home.join(suffix)
    })
}

/// Expands `~`, `~/...`, or `~\...` against [`user_home_dir`].
#[must_use]
pub fn expand_home_tilde_path(value: &str) -> Option<PathBuf> {
    (value == "~" || strip_home_tilde_prefix(value).is_some())
        .then(user_home_dir)
        .flatten()
        .and_then(|h| expand_home_tilde_path_with_home(value, Some(&h)))
}

/// Returns whether `path` is an absolute path without `.` or `..` components.
///
/// Accepts Windows drive/UNC prefixes (`Component::Prefix`) alongside
/// `Component::RootDir` and `Component::Normal`.
#[must_use]
pub fn is_clean_absolute_path(path: &Path) -> bool {
    path.is_absolute()
        && path.components().all(|component| {
            matches!(
                component,
                Component::Prefix(_) | Component::RootDir | Component::Normal(_)
            )
        })
}

/// Canonicalizes `path` and simplifies a Windows verbatim (`\\?\`) prefix when
/// safe so paths remain comparable with user/model inputs and external tools
/// such as `git`.
pub fn canonicalize_clean(path: &Path) -> io::Result<PathBuf> {
    let canonical = fs::canonicalize(path)?;
    Ok(simplify_verbatim_path(&canonical))
}

/// Canonicalizes `path`, or canonicalizes its deepest existing ancestor and
/// appends the remaining lexical components, simplifying Windows verbatim prefixes.
#[must_use]
pub fn resolve_path_with_existing_ancestor(path: &Path) -> PathBuf {
    let lexical = normalize_path_lexically(path);
    if let Ok(canonical) = fs::canonicalize(&lexical) {
        return simplify_verbatim_path(&canonical);
    }
    let mut suffix = Vec::new();
    let mut current = lexical.as_path();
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
    lexical
}

/// Lexically normalizes `.` and `..` components without touching the filesystem.
#[must_use]
pub fn normalize_path_lexically(path: &Path) -> PathBuf {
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

/// Simplifies a Windows verbatim (`\\?\`) path prefix when safe.
///
/// Leaves paths untouched on non-Windows targets or when the simplified form
/// would violate Windows `MAX_PATH`, reserved DOS device name, or trailing
/// dot/space rules.
#[must_use]
pub fn simplify_verbatim_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        match path.to_str().and_then(simplify_windows_verbatim_str) {
            Some(simplified) => PathBuf::from(simplified),
            None => path.to_path_buf(),
        }
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

/// Pure Windows verbatim-prefix simplifier (`\\?\C:\...` -> `C:\...`,
/// `\\?\UNC\server\share\...` -> `\\server\share\...`).
///
/// Returns `None` if `raw` does not carry a simplifiable verbatim prefix or
/// must retain verbatim syntax for Windows filesystem safety.
fn simplify_windows_verbatim_str(raw: &str) -> Option<String> {
    let stripped = if let Some(unc_rest) = raw
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| raw.strip_prefix(r"\\?\unc\"))
    {
        format!(r"\\{unc_rest}")
    } else {
        let rest = raw.strip_prefix(r"\\?\")?;
        let bytes = rest.as_bytes();
        if bytes.len() < 3
            || !bytes[0].is_ascii_alphabetic()
            || bytes[1] != b':'
            || bytes[2] != b'\\'
        {
            return None;
        }
        rest.to_owned()
    };

    if stripped.len() >= WINDOWS_MAX_PATH {
        return None;
    }
    if stripped.contains('/') {
        return None;
    }
    for segment in stripped.split('\\').skip(1) {
        if segment.is_empty() {
            continue;
        }
        if segment == "." || segment == ".." {
            return None;
        }
        if segment.ends_with('.') || segment.ends_with(' ') {
            return None;
        }
        if is_windows_reserved_device_name(segment) {
            return None;
        }
    }
    Some(stripped)
}

/// Searches `path_env` for the first runnable executable matching any entry in
/// `names`, expanding `PATHEXT` extensions on Windows.
pub fn find_executable_in_path(
    path_env: &OsStr,
    names: &[&str],
    mut is_executable: impl FnMut(&Path) -> bool,
) -> Option<PathBuf> {
    let pathext = env::var_os("PATHEXT");
    find_executable_in_path_for(
        path_env,
        names,
        pathext.as_deref(),
        cfg!(windows),
        &mut is_executable,
    )
}

/// Pure testable variant of [`find_executable_in_path`].
pub fn find_executable_in_path_for(
    path_env: &OsStr,
    names: &[&str],
    pathext: Option<&OsStr>,
    use_pathext: bool,
    mut is_executable: impl FnMut(&Path) -> bool,
) -> Option<PathBuf> {
    let extensions = if use_pathext {
        parse_pathext(pathext)
    } else {
        Vec::new()
    };

    for directory in env::split_paths(path_env) {
        if directory.as_os_str().is_empty() {
            continue;
        }
        for name in names {
            let direct = directory.join(name);
            if is_executable(&direct) {
                return Some(direct);
            }
            if use_pathext && !has_windows_executable_extension(name, &extensions) {
                for ext in &extensions {
                    let candidate = directory.join(format!("{name}{ext}"));
                    if is_executable(&candidate) {
                        return Some(candidate);
                    }
                }
            }
        }
    }
    None
}

fn parse_pathext(pathext: Option<&OsStr>) -> Vec<String> {
    let raw = pathext
        .and_then(OsStr::to_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(DEFAULT_WINDOWS_PATHEXT);
    let mut extensions = Vec::new();
    for entry in raw.split(';') {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        let normalized = if trimmed.starts_with('.') {
            trimmed.to_ascii_lowercase()
        } else {
            format!(".{}", trimmed.to_ascii_lowercase())
        };
        if !extensions.contains(&normalized) {
            extensions.push(normalized);
        }
    }
    if extensions.is_empty() {
        extensions.push(".exe".to_owned());
    }
    extensions
}

fn has_windows_executable_extension(name: &str, extensions: &[String]) -> bool {
    let lower = name.to_ascii_lowercase();
    extensions.iter().any(|ext| lower.ends_with(ext))
}

fn is_windows_reserved_device_name(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or(segment);
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

#[cfg(any(windows, test))]
fn non_empty_str(value: Option<&OsStr>) -> Option<&str> {
    value.and_then(OsStr::to_str).filter(|s| !s.is_empty())
}

#[cfg(not(windows))]
fn non_empty_absolute_path(value: Option<&OsStr>) -> Option<PathBuf> {
    value
        .filter(|raw| !raw.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

#[cfg(any(windows, test))]
fn non_empty_windows_absolute_path(value: Option<&OsStr>) -> Option<PathBuf> {
    let raw = value.filter(|raw| !raw.is_empty())?;
    let as_str = raw.to_str();
    if let Some(text) = as_str {
        if is_windows_or_native_absolute(text) {
            return Some(PathBuf::from(simplify_windows_verbatim_owned(
                text.to_owned(),
            )));
        }
        return None;
    }
    let path = PathBuf::from(raw);
    path.is_absolute().then_some(path)
}

fn is_windows_or_native_absolute(value: &str) -> bool {
    if Path::new(value).is_absolute() {
        return true;
    }
    let bytes = value.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/'))
        || value.starts_with(r"\\")
}

fn usable_base_path(windows: bool, candidate: Option<&Path>) -> Option<PathBuf> {
    let path = candidate?;
    if path.as_os_str().is_empty() {
        return None;
    }
    let is_abs = if windows {
        path.to_str().is_some_and(is_windows_or_native_absolute) || path.is_absolute()
    } else {
        path.is_absolute()
    };
    if !is_abs {
        return None;
    }
    Some(if windows {
        match path.to_str().and_then(simplify_windows_verbatim_str) {
            Some(simplified) => PathBuf::from(simplified),
            None => path.to_path_buf(),
        }
    } else {
        path.to_path_buf()
    })
}

#[cfg(any(windows, test))]
fn simplify_windows_verbatim_owned(raw: String) -> String {
    simplify_windows_verbatim_str(&raw).unwrap_or(raw)
}

#[cfg(test)]
#[path = "host_paths_tests.rs"]
mod tests;
