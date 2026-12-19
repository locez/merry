use crate::{
    config::{MerryConfig, XdgPaths, load_global_instructions},
    runtime_config::{host_path_policy_with_extra_denied, validate_loaded_config},
};
use merry::coding::MAX_GLOBAL_INSTRUCTIONS_BYTES;
use std::{fs, path::Path};
use tempfile::TempDir;

fn temp_xdg(base: &Path) -> XdgPaths {
    let (home, config, data, state) = (
        base.join("home"),
        base.join("xdg-config"),
        base.join("xdg-data"),
        base.join("xdg-state"),
    );
    fs::create_dir_all(config.join("merry")).unwrap();
    fs::create_dir_all(data.join("merry/providers/secrets")).unwrap();
    fs::create_dir_all(&state).unwrap();
    XdgPaths::from_parts(home, Some(config), Some(state)).with_data_home(data)
}

#[test]
fn loads_file_and_inline_global_instructions_and_validates_fs_failures() {
    let temp = TempDir::new().unwrap();
    let paths = temp_xdg(temp.path());
    let agents = paths.global_instructions_file();
    let policy = host_path_policy_with_extra_denied(None, Some(&paths), &[]).unwrap();

    // Missing AGENTS.md + missing config.toml returns None cleanly.
    assert_eq!(
        load_global_instructions(None, &paths, &policy).unwrap(),
        None
    );
    validate_loaded_config(None, &paths).unwrap();

    // Regular file loads without config.toml, then combines with [global].instructions.
    fs::write(&agents, "File preference.").unwrap();
    let file_only = load_global_instructions(None, &paths, &policy)
        .unwrap()
        .unwrap();
    assert_eq!(file_only.sections().len(), 1);
    assert_eq!(file_only.sections()[0].source(), "AGENTS.md");
    validate_loaded_config(None, &paths).unwrap();

    let cfg = MerryConfig::load_optional_from_text(
        Some("[global]\ninstructions = \"Inline preference.\"\n"),
        &paths,
    )
    .unwrap()
    .unwrap();
    assert_eq!(cfg.global_instructions_inline(), Some("Inline preference."));
    let cfg_policy = host_path_policy_with_extra_denied(Some(&cfg), Some(&paths), &[]).unwrap();
    let combined = load_global_instructions(Some(&cfg), &paths, &cfg_policy)
        .unwrap()
        .unwrap();
    assert_eq!(
        combined
            .sections()
            .iter()
            .map(|s| s.source())
            .collect::<Vec<_>>(),
        vec!["AGENTS.md", "config.toml"]
    );

    // FS validation failures fail fast even without config.toml.
    for (bytes, needle) in [
        (
            "a".repeat(MAX_GLOBAL_INSTRUCTIONS_BYTES + 1).into_bytes(),
            "exceeds maximum size",
        ),
        (vec![0xff, 0xfe, 0x80], "UTF-8"),
    ] {
        fs::write(&agents, bytes).unwrap();
        let err = validate_loaded_config(None, &paths).unwrap_err();
        assert!(err.to_string().contains(needle), "got: {err}");
    }
    fs::remove_file(&agents).unwrap();
    fs::create_dir(&agents).unwrap();
    let err = validate_loaded_config(None, &paths).unwrap_err();
    assert!(err.to_string().contains("regular file"), "got: {err}");
}

#[cfg(unix)]
#[test]
fn unix_symlinks_support_store_targets_and_reject_dangling_or_denied_secrets() {
    use std::os::unix::fs::symlink;

    let temp = TempDir::new().unwrap();
    let real_base = temp.path().join("real-root");
    let link_base = temp.path().join("link-root");
    let _ = temp_xdg(&real_base);
    symlink(&real_base, &link_base).unwrap();
    let paths = temp_xdg(&link_base);
    let agents = paths.global_instructions_file();

    let store_target = temp.path().join("fake-nix-store-AGENTS.md");
    fs::write(&store_target, "Nix-managed global instructions.\n").unwrap();
    symlink(&store_target, &agents).unwrap();
    let policy = host_path_policy_with_extra_denied(None, Some(&paths), &[]).unwrap();
    assert_eq!(
        load_global_instructions(None, &paths, &policy)
            .unwrap()
            .unwrap()
            .sections()[0]
            .text(),
        "Nix-managed global instructions.\n"
    );
    validate_loaded_config(None, &paths).unwrap();

    // Dangling symlink fails loudly.
    fs::remove_file(&agents).unwrap();
    symlink(temp.path().join("missing-target.md"), &agents).unwrap();
    assert!(
        validate_loaded_config(None, &paths)
            .unwrap_err()
            .to_string()
            .contains("dangling")
    );

    // Symlink into providers/ through symlinked parent prefix is rejected canonically.
    fs::remove_file(&agents).unwrap();
    let provider_secret = real_base.join("xdg-data/merry/providers/secrets/key.txt");
    fs::write(&provider_secret, "secret-token").unwrap();
    symlink(&provider_secret, &agents).unwrap();
    assert!(
        validate_loaded_config(None, &paths)
            .unwrap_err()
            .to_string()
            .contains("denied path")
    );

    // Symlink into extra denied secret (MERRY_API_KEY_FILE) is rejected.
    fs::remove_file(&agents).unwrap();
    let api_key_file = real_base.join("home/api.key");
    fs::create_dir_all(api_key_file.parent().unwrap()).unwrap();
    fs::write(&api_key_file, "sk-env-secret").unwrap();
    symlink(&api_key_file, &agents).unwrap();
    let env_policy =
        host_path_policy_with_extra_denied(None, Some(&paths), &[link_base.join("home/api.key")])
            .unwrap();
    assert!(
        load_global_instructions(None, &paths, &env_policy)
            .unwrap_err()
            .to_string()
            .contains("denied path")
    );
}
