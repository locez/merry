use super::{ConfigError, secret_file};
use merry::paths::{
    HostPathPolicy, platform_cache_base, platform_config_base, platform_data_base,
    platform_state_base, strip_home_tilde_prefix, user_home_dir,
};
use std::{
    env, fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

static LEGACY_COPY_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XdgPaths {
    home: PathBuf,
    config_dir: PathBuf,
    config_file: PathBuf,
    state_dir: PathBuf,
    data_dir: PathBuf,
    cache_dir: PathBuf,
    default_log_file: PathBuf,
}

impl XdgPaths {
    pub fn from_env() -> Result<Self, ConfigError> {
        let home = user_home_dir().ok_or(ConfigError::HomeMissingOrRelative)?;
        let xdg_config_home = env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
        let xdg_state_home = env::var_os("XDG_STATE_HOME").map(PathBuf::from);
        let xdg_data_home = env::var_os("XDG_DATA_HOME").map(PathBuf::from);
        let xdg_cache_home = env::var_os("XDG_CACHE_HOME").map(PathBuf::from);
        let appdata = env::var_os("APPDATA").map(PathBuf::from);
        let local_appdata = env::var_os("LOCALAPPDATA").map(PathBuf::from);
        Ok(Self::from_env_parts(
            home,
            xdg_config_home.as_deref(),
            xdg_state_home.as_deref(),
            xdg_data_home.as_deref(),
            xdg_cache_home.as_deref(),
            appdata.as_deref(),
            local_appdata.as_deref(),
        ))
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn from_parts(
        home: PathBuf,
        xdg_config_home: Option<PathBuf>,
        xdg_state_home: Option<PathBuf>,
    ) -> Self {
        let home = normalize_path_lexically(&home);
        let config_base = absolute_or_default(xdg_config_home, home.join(".config"));
        let state_base = absolute_or_default(xdg_state_home, home.join(".local/state"));
        let data_base = normalize_path_lexically(&home.join(".local/share"));
        let cache_base = normalize_path_lexically(&home.join(".cache"));
        Self::from_resolved_bases(home, config_base, state_base, data_base, cache_base)
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn with_data_home(mut self, xdg_data_home: PathBuf) -> Self {
        let data_base = absolute_or_default(Some(xdg_data_home), self.home.join(".local/share"));
        self.data_dir = data_base.join("merry");
        self
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn with_cache_home(mut self, xdg_cache_home: PathBuf) -> Self {
        let cache_base = absolute_or_default(Some(xdg_cache_home), self.home.join(".cache"));
        self.cache_dir = cache_base.join("merry");
        self
    }

    fn from_env_parts(
        home: PathBuf,
        xdg_config_home: Option<&Path>,
        xdg_state_home: Option<&Path>,
        xdg_data_home: Option<&Path>,
        xdg_cache_home: Option<&Path>,
        appdata: Option<&Path>,
        local_appdata: Option<&Path>,
    ) -> Self {
        let home = normalize_path_lexically(&home);
        let config_base =
            normalize_path_lexically(&platform_config_base(&home, xdg_config_home, appdata));
        let state_base =
            normalize_path_lexically(&platform_state_base(&home, xdg_state_home, local_appdata));
        let data_base =
            normalize_path_lexically(&platform_data_base(&home, xdg_data_home, local_appdata));
        let cache_base =
            normalize_path_lexically(&platform_cache_base(&home, xdg_cache_home, local_appdata));
        Self::from_resolved_bases(home, config_base, state_base, data_base, cache_base)
    }

    fn from_resolved_bases(
        home: PathBuf,
        config_base: PathBuf,
        state_base: PathBuf,
        data_base: PathBuf,
        cache_base: PathBuf,
    ) -> Self {
        let config_dir = config_base.join("merry");
        let state_dir = state_base.join("merry");
        let data_dir = data_base.join("merry");
        let cache_dir = cache_base.join("merry");
        let config_file = config_dir.join("config.toml");
        let default_log_file = state_dir.join("logs").join("merry.jsonl");
        Self {
            home,
            config_dir,
            config_file,
            state_dir,
            data_dir,
            cache_dir,
            default_log_file,
        }
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    pub fn config_file(&self) -> &Path {
        &self.config_file
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub(crate) fn logs_dir(&self) -> PathBuf {
        self.state_dir.join("logs")
    }

    pub fn default_log_file(&self) -> &Path {
        &self.default_log_file
    }

    pub fn sessions_dir(&self) -> PathBuf {
        self.data_dir.join("sessions")
    }

    pub(crate) fn input_history_dir(&self) -> PathBuf {
        self.data_dir.join("input-history")
    }

    pub fn settings_dir(&self) -> PathBuf {
        self.data_dir.join("settings")
    }

    pub fn tui_preferences_file(&self) -> PathBuf {
        self.settings_dir().join("tui-preferences.toml")
    }

    pub fn workspace_permissions_file(&self) -> PathBuf {
        self.settings_dir().join("workspace-permissions.json")
    }

    pub(crate) fn workspace_trust_file(&self) -> PathBuf {
        self.settings_dir().join("workspace-trust.json")
    }

    pub fn managed_config_dir(&self) -> PathBuf {
        self.data_dir.join("providers")
    }

    pub fn host_path_policy(&self) -> HostPathPolicy {
        let default_skills = self.config_dir.join("skills");
        HostPathPolicy::new()
            .with_denied([self.managed_config_dir()])
            .with_product_readonly([
                self.config_dir.clone(),
                self.logs_dir(),
                self.sessions_dir(),
                self.input_history_dir(),
                self.settings_dir(),
            ])
            .with_product_writable_config([default_skills])
    }

    /// Previous location of the managed provider registry before it moved out
    /// of writable `$XDG_CONFIG_HOME/merry`.
    pub(super) fn legacy_managed_config_dir(&self) -> PathBuf {
        self.config_dir.join("managed")
    }

    pub fn managed_providers_file(&self) -> PathBuf {
        self.managed_config_dir().join("providers.toml")
    }

    pub fn managed_secrets_dir(&self) -> PathBuf {
        self.managed_config_dir().join("secrets")
    }

    pub fn chatgpt_siwc_store_file(&self) -> PathBuf {
        self.managed_config_dir().join("chatgpt-siwc.json")
    }

    pub fn chatgpt_siwc_lock_file(&self) -> PathBuf {
        self.managed_config_dir().join("chatgpt-siwc.lock")
    }

    pub fn chatgpt_siwc_login_lock_file(&self) -> PathBuf {
        self.managed_config_dir().join("chatgpt-siwc.login.lock")
    }

    pub fn model_catalog_cache_dir(&self) -> PathBuf {
        self.cache_dir.join("model-catalogs")
    }

    pub fn model_cards_cache_file(&self) -> PathBuf {
        self.cache_dir.join("model-cards.json")
    }

    pub fn update_check_file(&self) -> PathBuf {
        self.cache_dir.join("update-check.json")
    }

    /// Idempotently copies legacy settings files from `$XDG_STATE_HOME/merry`
    /// into `$XDG_DATA_HOME/merry/settings` without modifying or deleting the
    /// source files and without overwriting existing targets.
    ///
    /// TODO: Remove legacy `$XDG_STATE_HOME/merry` settings copy once pre-#114
    /// installations are no longer supported (Refs: #114).
    pub(super) fn copy_legacy_settings_if_missing(&self) -> Result<(), ConfigError> {
        for (legacy, target, private) in [
            (
                self.state_dir.join("tui-preferences.toml"),
                self.tui_preferences_file(),
                false,
            ),
            (
                self.state_dir.join("workspace-trust.json"),
                self.workspace_trust_file(),
                true,
            ),
            (
                self.state_dir.join("workspace-permissions.json"),
                self.workspace_permissions_file(),
                true,
            ),
        ] {
            copy_legacy_file_no_clobber(&legacy, &target, private)?;
        }
        Ok(())
    }
}

fn copy_legacy_file_no_clobber(
    legacy: &Path,
    target: &Path,
    private: bool,
) -> Result<(), ConfigError> {
    if legacy == target {
        return Ok(());
    }
    match fs::symlink_metadata(legacy) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => return Ok(()),
        Err(err) if is_missing(&err) => return Ok(()),
        Err(source) => {
            return Err(ConfigError::Read {
                path: legacy.to_path_buf(),
                source,
            });
        }
    }
    match fs::symlink_metadata(target) {
        Ok(_) => return Ok(()),
        Err(err) if is_missing(&err) => {}
        Err(source) => {
            return Err(ConfigError::Read {
                path: target.to_path_buf(),
                source,
            });
        }
    }
    let bytes = match fs::read(legacy) {
        Ok(bytes) => bytes,
        Err(err) if is_missing(&err) => return Ok(()),
        Err(source) => {
            return Err(ConfigError::Read {
                path: legacy.to_path_buf(),
                source,
            });
        }
    };
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|err| {
            ConfigError::Invalid(format!("failed to create {}: {err}", parent.display()))
        })?;
    }
    write_file_no_clobber(target, &bytes, private).map_err(|err| {
        ConfigError::Invalid(format!(
            "failed to copy legacy settings file {} to {}: {err}",
            legacy.display(),
            target.display()
        ))
    })
}

fn write_file_no_clobber(target: &Path, bytes: &[u8], private: bool) -> io::Result<()> {
    let parent = target
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "target path has no parent"))?;
    let name = target
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or("settings");
    let seq = LEGACY_COPY_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp = parent.join(format!(".{name}.copy-{}-{seq}.tmp", std::process::id()));
    if private {
        secret_file::write_new_private_file_sync(&temp, bytes)?;
    } else {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o644);
        }
        let mut file = options.open(&temp)?;
        let write_result = file.write_all(bytes).and_then(|()| file.sync_all());
        drop(file);
        if let Err(err) = write_result {
            let _ = fs::remove_file(&temp);
            return Err(err);
        }
    }
    let link_result = fs::hard_link(&temp, target);
    let _ = fs::remove_file(&temp);
    match link_result {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err),
    }
}

fn is_missing(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

#[cfg(any(test, feature = "test-utils"))]
fn absolute_or_default(value: Option<PathBuf>, default: PathBuf) -> PathBuf {
    let path = match value {
        Some(path) if path.is_absolute() && !path.as_os_str().is_empty() => path,
        _ => default,
    };
    normalize_path_lexically(&path)
}

pub(super) fn resolve_user_path(
    value: &str,
    config_dir: &Path,
    home: &Path,
) -> Result<PathBuf, ConfigError> {
    if let Some(rest) = strip_home_tilde_prefix(value) {
        return Ok(home.join(rest));
    }
    let path = PathBuf::from(value);
    if path.is_absolute() {
        return Ok(path);
    }
    Err(ConfigError::Invalid(format!(
        "log path must be absolute or start with ~/; relative path {value:?} was configured under {}",
        config_dir.display()
    )))
}

pub(super) fn resolve_config_relative_path(
    value: &str,
    config_dir: &Path,
    home: &Path,
) -> Result<PathBuf, ConfigError> {
    let path = PathBuf::from(value);
    if path.is_absolute() {
        Ok(path)
    } else if strip_home_tilde_prefix(value).is_some() {
        resolve_user_path(value, config_dir, home)
    } else {
        Ok(config_dir.join(path))
    }
}

/// Resolves a provider `api_key_file` relative to `$XDG_DATA_HOME/merry/providers`.
///
/// Compatibility shim for registries relocated from `$XDG_CONFIG_HOME/merry/managed`,
/// whose `providers.toml` stored `managed/secrets/<file>` relative to `config_dir`.
/// TODO: Remove the `managed/secrets/` prefix compatibility once pre-relocation
/// managed registries are no longer supported.
pub(super) fn resolve_provider_api_key_file_path(
    value: &str,
    providers_dir: &Path,
    home: &Path,
) -> Result<PathBuf, ConfigError> {
    let normalized = value
        .strip_prefix("managed/")
        .filter(|rest| rest.starts_with("secrets/"))
        .unwrap_or(value);
    resolve_config_relative_path(normalized, providers_dir, home)
}

pub(super) fn resolve_path_access_rule_path(
    value: &str,
    config_dir: &Path,
    home: &Path,
) -> Result<PathBuf, ConfigError> {
    if value.trim().is_empty() {
        return Err(ConfigError::Invalid(
            "permissions path entries must not be blank".to_owned(),
        ));
    }
    let path = resolve_config_relative_path(value, config_dir, home)?;
    Ok(normalize_path_lexically(&path))
}

pub(super) fn normalize_path_lexically(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    let is_absolute = path.is_absolute();
    for component in path.components() {
        match component {
            std::path::Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            std::path::Component::RootDir => normalized.push(component.as_os_str()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !normalized.pop() && !is_absolute {
                    normalized.push("..");
                }
            }
            std::path::Component::Normal(part) => normalized.push(part),
        }
    }
    normalized
}
