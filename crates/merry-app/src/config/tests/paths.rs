use super::home;
use crate::config::XdgPaths;
use std::path::{Path, PathBuf};

#[test]
fn xdg_paths_use_defaults_when_env_is_missing_empty_or_relative() {
    let paths = XdgPaths::from_parts(home(), None, None);
    assert_eq!(paths.config_dir(), Path::new("/home/alice/.config/merry"));
    assert_eq!(
        paths.config_file(),
        Path::new("/home/alice/.config/merry/config.toml")
    );
    assert_eq!(
        paths.state_dir(),
        Path::new("/home/alice/.local/state/merry")
    );
    assert_eq!(
        paths.default_log_file(),
        Path::new("/home/alice/.local/state/merry/logs/merry.jsonl")
    );
    assert_eq!(
        paths.sessions_dir(),
        Path::new("/home/alice/.local/share/merry/sessions")
    );
    assert_eq!(
        paths.tui_preferences_file(),
        Path::new("/home/alice/.local/share/merry/settings/tui-preferences.toml")
    );
    assert_eq!(
        paths.update_check_file(),
        Path::new("/home/alice/.cache/merry/update-check.json")
    );
    assert_eq!(
        paths.managed_mcp_dir(),
        Path::new("/home/alice/.local/share/merry/mcp")
    );
    assert_eq!(
        paths.managed_mcp_file(),
        Path::new("/home/alice/.local/share/merry/mcp/servers.toml")
    );

    let paths = XdgPaths::from_parts(home(), Some(PathBuf::new()), Some(PathBuf::from("state")));
    assert_eq!(paths.config_dir(), Path::new("/home/alice/.config/merry"));
    assert_eq!(
        paths.state_dir(),
        Path::new("/home/alice/.local/state/merry")
    );
}

#[cfg(unix)]
#[test]
fn xdg_paths_use_absolute_env_values() {
    let paths = XdgPaths::from_parts(
        home(),
        Some(PathBuf::from("/tmp/config")),
        Some(PathBuf::from("/tmp/state")),
    );
    assert_eq!(paths.config_dir(), Path::new("/tmp/config/merry"));
    assert_eq!(
        paths.config_file(),
        Path::new("/tmp/config/merry/config.toml")
    );
    assert_eq!(paths.state_dir(), Path::new("/tmp/state/merry"));
    assert_eq!(
        paths.default_log_file(),
        Path::new("/tmp/state/merry/logs/merry.jsonl")
    );
}

#[cfg(unix)]
#[test]
fn xdg_paths_normalize_absolute_environment_values() {
    let paths = XdgPaths::from_parts(
        PathBuf::from("/home/alice/../alice"),
        Some(PathBuf::from("/tmp/config/../config")),
        Some(PathBuf::from("/tmp/state/./nested/..")),
    )
    .with_data_home(PathBuf::from("/tmp/data/../data"))
    .with_cache_home(PathBuf::from("/tmp/cache/../cache"));

    assert_eq!(paths.home(), Path::new("/home/alice"));
    assert_eq!(paths.config_dir(), Path::new("/tmp/config/merry"));
    assert_eq!(paths.state_dir(), Path::new("/tmp/state/merry"));
    assert_eq!(paths.data_dir(), Path::new("/tmp/data/merry"));
    assert_eq!(
        paths.model_catalog_cache_dir(),
        Path::new("/tmp/cache/merry/model-catalogs")
    );
    assert_eq!(
        paths.managed_config_dir(),
        Path::new("/tmp/data/merry/providers")
    );
    assert_eq!(paths.managed_mcp_dir(), Path::new("/tmp/data/merry/mcp"));
    assert_eq!(
        paths.managed_mcp_file(),
        Path::new("/tmp/data/merry/mcp/servers.toml")
    );
}
