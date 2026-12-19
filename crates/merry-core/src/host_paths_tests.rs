use super::*;
use std::ffi::OsString;

#[test]
fn windows_home_prefers_userprofile_then_homedrive_homepath_then_home() {
    assert_eq!(
        user_home_dir_for_windows(
            Some(OsStr::new(r"C:\Users\Alice")),
            Some(OsStr::new("D:")),
            Some(OsStr::new(r"\Users\Bob")),
            Some(OsStr::new(r"E:\Home")),
        ),
        Some(PathBuf::from(r"C:\Users\Alice"))
    );
    assert_eq!(
        user_home_dir_for_windows(
            None,
            Some(OsStr::new("C:")),
            Some(OsStr::new(r"\Users\Bob")),
            Some(OsStr::new(r"E:\Home")),
        ),
        Some(PathBuf::from(r"C:\Users\Bob"))
    );
    assert_eq!(
        user_home_dir_for_windows(None, None, None, Some(OsStr::new(r"C:\Users\Fallback"))),
        Some(PathBuf::from(r"C:\Users\Fallback"))
    );
    assert_eq!(
        user_home_dir_for_windows(Some(OsStr::new("relative")), None, None, None),
        None
    );
}

#[test]
fn windows_platform_bases_respect_xdg_overrides_and_fall_back_to_appdata() {
    let home = Path::new(r"C:\Users\Alice");
    assert_eq!(
        resolve_platform_base(
            true,
            home,
            None,
            Some(Path::new(r"C:\Users\Alice\AppData\Roaming")),
            &["AppData", "Roaming"],
            ".config",
        ),
        PathBuf::from(r"C:\Users\Alice\AppData\Roaming")
    );
    assert_eq!(
        resolve_platform_base(
            true,
            home,
            Some(Path::new(r"D:\CustomConfig")),
            Some(Path::new(r"C:\Users\Alice\AppData\Roaming")),
            &["AppData", "Roaming"],
            ".config",
        ),
        PathBuf::from(r"D:\CustomConfig")
    );
    assert_eq!(
        resolve_platform_base(
            true,
            home,
            None,
            Some(Path::new(r"C:\Users\Alice\AppData\Local")),
            &["AppData", "Local"],
            ".local/state",
        ),
        PathBuf::from(r"C:\Users\Alice\AppData\Local")
    );
    assert_eq!(
        resolve_platform_base(
            true,
            home,
            None,
            None,
            &["AppData", "Local"],
            ".local/share"
        ),
        home.join("AppData").join("Local")
    );
}

#[test]
fn simplifies_safe_windows_verbatim_paths_and_preserves_unsafe_ones() {
    assert_eq!(
        simplify_windows_verbatim_str(r"\\?\C:\Users\Alice\repo"),
        Some(r"C:\Users\Alice\repo".to_owned())
    );
    assert_eq!(
        simplify_windows_verbatim_str(r"\\?\UNC\server\share\repo"),
        Some(r"\\server\share\repo".to_owned())
    );
    assert_eq!(simplify_windows_verbatim_str(r"C:\Users\Alice"), None);
    assert_eq!(
        simplify_windows_verbatim_str(r"\\?\C:\Users\Alice\NUL\file.txt"),
        None
    );
    assert_eq!(
        simplify_windows_verbatim_str(r"\\?\C:\Users\Alice\trailing."),
        None
    );
    let long = format!(r"\\?\C:\{}", "a".repeat(260));
    assert_eq!(simplify_windows_verbatim_str(&long), None);
}

#[test]
fn strip_home_tilde_prefix_accepts_forward_and_backslash() {
    assert_eq!(
        strip_home_tilde_prefix("~/.config/merry"),
        Some(".config/merry")
    );
    assert_eq!(
        strip_home_tilde_prefix(r"~\AppData\Roaming"),
        Some(r"AppData\Roaming")
    );
    assert_eq!(strip_home_tilde_prefix("~alice/foo"), None);
}

#[test]
fn find_executable_in_path_for_expands_pathext_when_enabled() {
    let bin_dir = Path::new("/tools/bin");
    let expected = bin_dir.join("rg.exe");
    let path_env = env::join_paths([bin_dir]).expect("join paths");
    let found = find_executable_in_path_for(
        &path_env,
        &["rg"],
        Some(&OsString::from(".COM;.EXE;.CMD")),
        true,
        |candidate| candidate == expected,
    );
    assert_eq!(found, Some(expected.clone()));

    let not_found_unix = find_executable_in_path_for(
        &path_env,
        &["rg"],
        Some(&OsString::from(".EXE")),
        false,
        |candidate| candidate == expected,
    );
    assert_eq!(not_found_unix, None);
}

#[test]
fn host_path_policy_deduplicates_rejects_unclean_paths_and_exposes_readonly_state_dir() {
    let home = if cfg!(windows) {
        PathBuf::from(r"C:\Users\alice")
    } else {
        PathBuf::from("/home/alice")
    };
    let state_dir = home.join(".local").join("state").join("merry");
    let sessions_dir = state_dir.join("sessions");
    let providers_dir = home
        .join(".local")
        .join("share")
        .join("merry")
        .join("providers");
    let policy = HostPathPolicy::new()
        .with_denied([
            providers_dir.clone(),
            PathBuf::from("relative/secret"),
            home.join("..").join("etc"),
            providers_dir.clone(),
        ])
        .with_product_readonly([state_dir.clone(), PathBuf::from("relative/state")]);

    assert_eq!(policy.denied(), std::slice::from_ref(&providers_dir));
    assert_eq!(policy.product_readonly(), std::slice::from_ref(&state_dir));
    assert_eq!(
        HostPathPolicy::from_merry_dirs(state_dir.clone(), providers_dir.clone()),
        policy
    );

    let nested_secret = state_dir.join("external.key");
    let policy_with_nested_secret = policy.extend_denied([nested_secret.clone()]);
    let journal_file = sessions_dir.join("sess-1").join("journal.jsonl");
    let input_history = state_dir.join("input-history").join("workspace.jsonl");
    let log_file = state_dir.join("logs").join("merry.jsonl");
    let trust_file = state_dir.join("workspace-trust.json");
    let providers_file = providers_dir.join("providers.toml");

    for readonly_target in [
        state_dir.as_path(),
        journal_file.as_path(),
        input_history.as_path(),
        log_file.as_path(),
        trust_file.as_path(),
    ] {
        assert!(!policy_with_nested_secret.is_denied_for_read(readonly_target));
        assert!(policy_with_nested_secret.is_product_readonly(readonly_target));
        assert!(policy_with_nested_secret.is_denied_for_write(readonly_target));
    }

    assert!(policy_with_nested_secret.is_denied_for_read(&nested_secret));
    assert!(!policy_with_nested_secret.is_product_readonly(&nested_secret));
    assert!(policy_with_nested_secret.is_denied_for_write(&nested_secret));
    assert!(policy_with_nested_secret.is_denied_for_read(&providers_file));
    assert!(policy_with_nested_secret.is_denied_for_write(&providers_file));
}

#[test]
fn host_path_policy_handles_shared_state_and_data_parent_cross_platform() {
    // Mirrors Windows (`%LOCALAPPDATA%\merry`) and Unix when
    // `XDG_STATE_HOME == XDG_DATA_HOME`, where `providers/` and `memory/`
    // both live inside `state_dir`.
    let root = if cfg!(windows) {
        PathBuf::from(r"C:\Users\alice\AppData\Local\merry")
    } else {
        PathBuf::from("/home/alice/.local/share/merry")
    };
    let providers_dir = root.join("providers");
    let memory_dir = root.join("memory");
    let secret_in_memory = memory_dir.join("leaked.key");

    let policy = HostPathPolicy::from_merry_dirs(root.clone(), providers_dir.clone())
        .with_durable_memory_root(Some(memory_dir.clone()))
        .extend_denied([secret_in_memory.clone()]);

    let history = root.join("sessions").join("s1").join("journal.jsonl");
    let provider_secret = providers_dir.join("secrets").join("openai.key");
    let memory_note = memory_dir.join("topics").join("sandbox.md");

    assert!(!policy.is_denied_for_read(&history));
    assert!(policy.is_product_readonly(&history));
    assert!(policy.is_denied_for_write(&history));

    assert!(policy.is_denied_for_read(&provider_secret));
    assert!(!policy.is_product_readonly(&provider_secret));
    assert!(policy.is_denied_for_write(&provider_secret));

    assert!(!policy.is_denied_for_read(&memory_note));
    assert!(!policy.is_product_readonly(&memory_note));
    assert!(!policy.is_denied_for_write(&memory_note));

    assert!(policy.is_denied_for_read(&secret_in_memory));
    assert!(policy.is_denied_for_write(&secret_in_memory));
}

#[test]
fn expand_home_tilde_path_with_home_handles_user_home_only() {
    let h = PathBuf::from("/h");
    for (inp, want) in [
        ("~", Some("/h")),
        ("~/", Some("/h")),
        ("~/.cfg/a", Some("/h/.cfg/a")),
        ("~\\a\\b", Some("/h/a\\b")),
        ("~bob/.ssh", None),
        ("rel/p", None),
        ("/etc/hosts", None),
    ] {
        assert_eq!(
            expand_home_tilde_path_with_home(inp, Some(&h)),
            want.map(PathBuf::from)
        );
    }
    assert_eq!(expand_home_tilde_path_with_home("~/.cfg", None), None);
}

#[test]
fn normalize_path_lexically_collapses_dot_and_parent_segments() {
    assert_eq!(
        normalize_path_lexically(Path::new("/a/./b/../c")),
        PathBuf::from("/a/c")
    );
    assert_eq!(
        normalize_path_lexically(Path::new("../a/../b/./c")),
        PathBuf::from("../b/c")
    );
}

#[cfg(unix)]
mod unix_ancestor_resolution {
    use super::*;
    use std::os::unix::fs::symlink;

    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new() -> Self {
            let path =
                env::temp_dir().join(format!("merry-host-paths-test-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&path).expect("scratch directory");
            Self(path)
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn resolves_existing_symlink_missing_leaf_and_dangling_symlink() {
        let scratch = ScratchDir::new();
        let real = scratch.0.join("real");
        let link = scratch.0.join("link");
        fs::create_dir_all(&real).expect("real directory");
        symlink(&real, &link).expect("directory symlink");
        let canonical_real = fs::canonicalize(&real).expect("canonical real");

        assert_eq!(resolve_path_with_existing_ancestor(&link), canonical_real);
        assert_eq!(
            resolve_path_with_existing_ancestor(&link.join("future").join("file")),
            canonical_real.join("future").join("file")
        );

        let dangling = scratch.0.join("dangling");
        symlink(Path::new("missing"), &dangling).expect("dangling symlink");
        assert_eq!(
            resolve_path_with_existing_ancestor(&dangling),
            fs::canonicalize(&scratch.0)
                .expect("canonical scratch")
                .join("dangling")
        );
    }

    #[test]
    fn resolved_host_path_policy_handles_symlinked_prefixes_and_bidirectional_overlap() {
        let scratch = ScratchDir::new();
        let real_prefix = scratch.0.join("private_var");
        let link_prefix = scratch.0.join("var");
        let real_merry = real_prefix.join("alice/.local/share/merry");
        let real_providers = real_merry.join("providers");
        let real_sessions = real_merry.join("sessions");
        fs::create_dir_all(&real_providers).expect("providers dir");
        fs::create_dir_all(&real_sessions).expect("sessions dir");
        fs::write(real_providers.join("openai.key"), "secret").expect("secret");
        symlink(&real_prefix, &link_prefix).expect("symlink prefix");

        let link_merry = link_prefix.join("alice/.local/share/merry");
        let link_providers = link_merry.join("providers");
        let link_sessions = link_merry.join("sessions");

        let policy = HostPathPolicy::new()
            .with_denied([link_providers.clone()])
            .with_product_readonly([link_merry.clone()]);
        let canonical_key = fs::canonicalize(real_providers.join("openai.key")).expect("canon key");
        let canonical_session = fs::canonicalize(&real_sessions).expect("canon sessions");

        assert!(policy.is_denied_for_read_resolved(&canonical_key));
        assert!(policy.is_denied_for_read_resolved(&link_providers.join("openai.key")));
        assert!(!policy.is_denied_for_read_resolved(&canonical_session));
        assert!(!policy.is_denied_for_read_resolved(&link_sessions));

        // Bidirectional overlap blocks both targeting a denied path and
        // targeting an ancestor of a denied path (Landlock ancestor leak).
        assert!(policy.overlaps_denied_resolved(&canonical_key));
        assert!(policy.overlaps_denied_resolved(&fs::canonicalize(&real_merry).expect("canon")));
        assert!(policy.overlaps_denied_resolved(&link_prefix.join("alice")));
        assert!(!policy.overlaps_denied_resolved(&canonical_session));

        // Product readonly deeper than denied overrides read denial in resolved space.
        let nested_policy = HostPathPolicy::new()
            .with_denied([link_merry.clone()])
            .with_product_readonly([link_sessions.clone()]);
        assert!(!nested_policy.is_denied_for_read_resolved(&canonical_session.join("s1")));
        assert!(nested_policy.is_denied_for_read_resolved(&canonical_key));
    }

    #[test]
    fn overly_broad_directory_guard_uses_explicit_home_and_xdg_bases() {
        let scratch = ScratchDir::new();
        let home = scratch.0.join("home");
        let xdg_cfg = scratch.0.join("xdg-config");
        let skill_dir = home.join(".agents/skills/my-skill");
        for dir in [
            home.join(".config"),
            home.join(".local/share"),
            xdg_cfg.clone(),
            skill_dir.clone(),
        ] {
            fs::create_dir_all(dir).expect("mkdir");
        }

        let checker = BroadDirChecker::from_bases(Some(&home), std::slice::from_ref(&xdg_cfg));
        for broad in [
            PathBuf::from("/"),
            home.clone(),
            home.join(".config"),
            home.join(".local"),
            home.join(".local/share"),
            home.join(".local/state"),
            home.join(".cache"),
            xdg_cfg,
        ] {
            assert!(
                checker.is_overly_broad(&broad),
                "expected `{}` to be rejected as overly broad",
                broad.display()
            );
        }
        assert!(!checker.is_overly_broad(&skill_dir));
    }
}
