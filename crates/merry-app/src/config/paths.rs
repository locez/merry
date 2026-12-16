use super::ConfigError;
use merry::paths::{
    HostPathPolicy, platform_cache_base, platform_config_base, platform_data_base,
    platform_state_base, strip_home_tilde_prefix, user_home_dir,
};
use std::{
    env,
    path::{Path, PathBuf},
};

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
