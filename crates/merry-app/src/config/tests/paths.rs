use super::home;
use crate::config::{MerryConfig, XdgPaths};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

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
}

#[test]
fn copies_legacy_settings_idempotently_with_private_modes_and_no_clobber() {
    let temp = tempfile::tempdir().expect("tempdir");
    let paths = XdgPaths::from_parts(
        temp.path().join("home"),
        Some(temp.path().join("config")),
        Some(temp.path().join("state")),
    )
    .with_data_home(temp.path().join("data"));

    fs::create_dir_all(paths.state_dir()).unwrap();
    fs::create_dir_all(paths.settings_dir()).unwrap();
    fs::write(
        paths.state_dir().join("workspace-trust.json"),
        "legacy-trust",
    )
    .unwrap();
    fs::write(
        paths.state_dir().join("workspace-permissions.json"),
        "legacy-perms",
    )
    .unwrap();
    fs::write(
        paths.state_dir().join("tui-preferences.toml"),
        "legacy-prefs",
    )
    .unwrap();
    fs::write(paths.tui_preferences_file(), "active-prefs").unwrap();

    MerryConfig::load_optional(&paths).expect("load triggers settings copy");

    assert_eq!(
        fs::read_to_string(paths.workspace_trust_file()).unwrap(),
        "legacy-trust"
    );
    assert_eq!(
        fs::read_to_string(paths.workspace_permissions_file()).unwrap(),
        "legacy-perms"
    );
    assert_eq!(
        fs::read_to_string(paths.tui_preferences_file()).unwrap(),
        "active-prefs"
    );
    // Legacy source files are never deleted.
    assert!(paths.state_dir().join("workspace-trust.json").is_file());
    assert!(
        paths
            .state_dir()
            .join("workspace-permissions.json")
            .is_file()
    );
    assert!(paths.state_dir().join("tui-preferences.toml").is_file());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for private_file in [
            paths.workspace_trust_file(),
            paths.workspace_permissions_file(),
        ] {
            let mode = fs::metadata(&private_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{}", private_file.display());
        }
    }
}

#[test]
fn legacy_settings_copy_handles_shared_state_data_dir_symlinks_and_concurrency() {
    let temp = tempfile::tempdir().expect("tempdir");
    // Shared state == data root (mirrors Windows %LOCALAPPDATA%\merry).
    let shared = temp.path().join("local");
    let paths = Arc::new(
        XdgPaths::from_parts(
            temp.path().join("home"),
            Some(temp.path().join("config")),
            Some(shared.clone()),
        )
        .with_data_home(shared),
    );
    fs::create_dir_all(paths.state_dir()).unwrap();
    fs::write(
        paths.state_dir().join("workspace-trust.json"),
        "shared-trust",
    )
    .unwrap();

    #[cfg(unix)]
    {
        let secret = temp.path().join("outside-secret");
        fs::write(&secret, "do-not-copy").unwrap();
        std::os::unix::fs::symlink(
            &secret,
            paths.state_dir().join("workspace-permissions.json"),
        )
        .unwrap();
    }

    let handles: Vec<_> = (0..8)
        .map(|_| {
            let paths = Arc::clone(&paths);
            std::thread::spawn(move || MerryConfig::load_optional(&paths))
        })
        .collect();
    for handle in handles {
        handle.join().unwrap().expect("concurrent copy succeeds");
    }

    assert_eq!(
        fs::read_to_string(paths.workspace_trust_file()).unwrap(),
        "shared-trust"
    );
    #[cfg(unix)]
    assert!(
        !paths.workspace_permissions_file().exists(),
        "symlink legacy source must be skipped"
    );
    assert!(
        fs::read_dir(paths.settings_dir())
            .unwrap()
            .filter_map(Result::ok)
            .all(|entry| !entry.file_name().to_string_lossy().ends_with(".tmp")),
        "no leftover temporary files"
    );
}
