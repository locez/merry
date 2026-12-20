use super::*;

#[test]
fn browser_sandbox_profile_isolates_workspace_home_and_providers_in_launch_and_seatbelt() {
    let profile_dir = tempfile::tempdir().expect("temp profile dir");
    let workspace = PathBuf::from("/srv/merry-workspace");
    let fake_home = PathBuf::from("/home/alice");
    let providers = PathBuf::from("/home/alice/.local/share/merry/providers");

    let profile = BrowserSandboxProfile::new(
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        profile_dir.path(),
    )
    .with_denied_paths([workspace.clone(), fake_home.clone(), providers.clone()]);

    let launch = profile
        .prepare_launch(&["--headless=new".to_owned(), "about:blank".to_owned()])
        .expect("browser sandbox launch prepares");
    let resolved_profile = resolve_path_with_existing_ancestor(profile_dir.path());
    let resolved_profile_str = resolved_profile.to_str().expect("utf-8 profile");

    assert!(
        launch.network(),
        "browser sandbox must allow loopback CDP + HTTP(S)"
    );
    #[cfg(target_os = "linux")]
    {
        assert!(
            launch.read_write().iter().any(|p| p == "/proc"),
            "Linux browser sandbox must allow /proc writes for Chromium CLONE_NEWUSER uid_map/gid_map setup"
        );
        assert!(
            !launch.read_only().iter().any(|p| p == "/proc"),
            "/proc must not stay read-only in Linux browser sandbox"
        );
    }
    assert!(
        launch
            .read_write()
            .iter()
            .any(|p| p == resolved_profile_str)
    );
    let resolved_workspace = resolve_path_with_existing_ancestor(&workspace);
    let resolved_home = resolve_path_with_existing_ancestor(&fake_home);
    let resolved_providers = resolve_path_with_existing_ancestor(&providers);
    for forbidden in [&resolved_workspace, &resolved_home, &resolved_providers] {
        let forbidden = forbidden.to_str().expect("utf-8 path");
        assert!(
            !launch.read_only().iter().any(|p| p == forbidden),
            "read_only must not include {forbidden}"
        );
        assert!(
            !launch.read_write().iter().any(|p| p == forbidden),
            "read_write must not include {forbidden}"
        );
    }
    assert!(
        launch
            .env()
            .iter()
            .any(|(k, v)| k == "HOME" && v == resolved_profile_str),
        "browser HOME must point to the ephemeral profile_dir"
    );
    assert!(
        launch.remove_env().iter().any(|k| k == "SSH_AUTH_SOCK"),
        "browser sandbox must strip host IPC socket env vars"
    );

    let seatbelt = profile
        .seatbelt_profile_for_test(&["--headless=new".to_owned()])
        .expect("seatbelt profile renders");
    assert!(seatbelt.contains("(allow network*)"));
    assert!(
        seatbelt.contains(
            "(allow mach-register (global-name-regex #\"\\.MachPortRendezvousServer\\.[0-9]+$\"))"
        ),
        "macOS browser sandbox must allow scoped Chromium MachPortRendezvousServer registration:\n{seatbelt}"
    );
    assert!(
        !seatbelt.contains("(allow mach-register)\n"),
        "macOS browser sandbox must not grant unscoped mach-register:\n{seatbelt}"
    );
    assert!(is_darwin_user_temp_dir(Path::new(
        "/private/var/folders/pp/tfktnmsx7dx1xcbx05v7rzn40000gn/T"
    )));
    for rejected in [
        "/private/var/folders",
        "/private/var/folders/pp/tfktnmsx7dx1xcbx05v7rzn40000gn/C",
        "/private/var/folders/pp/tfktnmsx7dx1xcbx05v7rzn40000gn/T/nested",
    ] {
        assert!(
            !is_darwin_user_temp_dir(Path::new(rejected)),
            "must reject non-Darwin-user-temp path {rejected}"
        );
    }
    #[cfg(target_os = "macos")]
    assert_eq!(
        launch.args.first().map(String::as_str),
        Some("--no-sandbox"),
        "macOS Seatbelt browser launches must pass --no-sandbox to avoid nested sandbox_init EPERM"
    );
    #[cfg(not(target_os = "macos"))]
    assert!(
        !launch.args.iter().any(|arg| arg == "--no-sandbox"),
        "non-macOS browser launches must keep Chromium's own renderer sandbox enabled"
    );
    assert!(seatbelt.contains(&format!(
        "(allow file-write* (subpath \"{resolved_profile_str}\"))"
    )));
    assert!(seatbelt.contains(&format!(
        "(deny file-read* (subpath \"{}\"))",
        resolved_workspace.display()
    )));
    assert!(seatbelt.contains(&format!(
        "(deny file-read* (subpath \"{}\"))",
        resolved_home.display()
    )));
    assert!(seatbelt.contains(&format!(
        "(deny file-read* (subpath \"{}\"))",
        resolved_providers.display()
    )));
    assert!(
        !seatbelt.contains("(allow file-read* (subpath \"/Applications\"))"),
        "macOS browser sandbox must never grant all of /Applications"
    );
}

#[test]
fn browser_sandbox_profile_hardens_tmp_workspace_home_profile_and_root_executable() {
    // 1. A workspace located under `/tmp` must prevent `/tmp` from being added
    //    to `read_write` (otherwise Linux Landlock would expose the workspace).
    let tmp_workspace = PathBuf::from("/tmp/merry-tmp-workspace");
    let profile_dir = tempfile::tempdir().expect("temp profile dir");
    let tmp_profile = BrowserSandboxProfile::new("/chrome", profile_dir.path())
        .with_denied_paths([tmp_workspace.clone()]);
    let tmp_launch = tmp_profile
        .prepare_launch(&["about:blank".to_owned()])
        .expect("launch prepares");
    let resolved_tmp = resolve_path_with_existing_ancestor(Path::new("/tmp"));
    let resolved_tmp_str = resolved_tmp.to_str().expect("utf-8 /tmp");
    assert!(
        !tmp_launch
            .read_write()
            .iter()
            .any(|p| p == "/tmp" || p == resolved_tmp_str),
        "workspace under /tmp must exclude /tmp from read_write: {:?}",
        tmp_launch.read_write()
    );
    assert!(
        !tmp_launch.read_only().iter().any(|p| p == "/"),
        "root-level executable /chrome must never grant / as read_only: {:?}",
        tmp_launch.read_only()
    );

    // 2. When `profile_dir` lives inside `$HOME` (e.g. TMPDIR=$HOME/tmp), `$HOME`
    //    stays in `deny` while Seatbelt re-allows only the exact `profile_dir`.
    let fake_home = PathBuf::from("/home/bob");
    let nested_profile = fake_home.join("tmp/merry-browser-123");
    let nested = BrowserSandboxProfile::new("/usr/bin/chromium", &nested_profile)
        .with_denied_paths([fake_home.clone()]);
    let seatbelt = nested
        .seatbelt_profile_for_test(&["about:blank".to_owned()])
        .expect("seatbelt renders");
    let resolved_bob = resolve_path_with_existing_ancestor(&fake_home);
    let resolved_nested_profile = resolve_path_with_existing_ancestor(&nested_profile);
    let deny_pos = seatbelt
        .find(&format!(
            "(deny file-read* (subpath \"{}\"))",
            resolved_bob.display()
        ))
        .expect("$HOME must remain explicitly denied");
    let allow_profile_pos = seatbelt
        .rfind(&format!(
            "(allow file-write* (subpath \"{}\"))",
            resolved_nested_profile.display()
        ))
        .expect("exact profile_dir must be re-allowed after $HOME deny");
    assert!(
        allow_profile_pos > deny_pos,
        "Seatbelt must re-allow exact profile_dir after denying $HOME:\n{seatbelt}"
    );
}

#[cfg(target_os = "linux")]
mod linux_tests {
    use super::*;
    use std::fs;

    fn outside_tmp_fixture_root() -> PathBuf {
        for candidate in [env::var_os("XDG_RUNTIME_DIR"), env::var_os("HOME")] {
            let Some(value) = candidate else {
                continue;
            };
            let path = PathBuf::from(value);
            if path.is_dir() && !is_tmp_root(&path) {
                return path;
            }
        }
        let manifest_target = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target");
        if manifest_target.is_dir() && !is_tmp_root(&manifest_target) {
            return manifest_target;
        }
        panic!("need a writable test directory outside /tmp, /var/tmp, and /dev");
    }

    fn is_tmp_root(path: &Path) -> bool {
        let resolved = resolve_path_with_existing_ancestor(path);
        [
            "/tmp",
            "/private/tmp",
            "/var/tmp",
            "/private/var/tmp",
            "/dev",
        ]
        .iter()
        .any(|prefix| {
            let root = resolve_path_with_existing_ancestor(Path::new(prefix));
            resolved == root || resolved.starts_with(&root)
        })
    }

    #[tokio::test]
    async fn linux_browser_sandbox_blocks_workspace_home_and_providers_while_allowing_profile_and_no_seccomp()
     {
        if let Err(reason) = crate::probe_workspace_sandbox() {
            eprintln!("skipping Linux Landlock browser sandbox test: {reason}");
            return;
        }

        let host_root = tempfile::tempdir_in(outside_tmp_fixture_root()).expect("host fixture dir");
        let workspace = host_root.path().join("workspace");
        let fake_home = host_root.path().join("home");
        let providers = fake_home.join(".local/share/merry/providers");
        fs::create_dir_all(&workspace).expect("workspace dir");
        fs::create_dir_all(&providers).expect("providers dir");

        let workspace_secret = workspace.join("workspace-secret.txt");
        let home_secret = fake_home.join("home-secret.txt");
        let provider_secret = providers.join("providers.toml");
        fs::write(&workspace_secret, "TOP_SECRET_WORKSPACE\n").expect("write workspace secret");
        fs::write(&home_secret, "TOP_SECRET_HOME\n").expect("write home secret");
        fs::write(&provider_secret, "api_key = \"sk-secret\"\n").expect("write provider secret");

        let profile_dir = tempfile::tempdir().expect("temp profile dir");
        let profile = BrowserSandboxProfile::new("/bin/sh", profile_dir.path())
            .with_denied_paths([workspace.clone(), fake_home.clone(), providers.clone()]);

        let unshare_bin = crate::tests::find_unix_bin("unshare");
        let host_supports_userns = unshare_bin.as_deref().is_some_and(|unshare| {
            std::process::Command::new(unshare)
                .args(["-Ur", "/bin/sh", "-c", ":"])
                .status()
                .is_ok_and(|status| status.success())
        });
        let unshare_check = match unshare_bin {
            Some(unshare) => {
                let escaped = unshare.replace('\'', "'\\''");
                format!(
                    "if '{escaped}' -Ur /bin/sh -c : 2>/dev/null; then\n  echo USERNS_OK >&2\nfi\n"
                )
            }
            None => String::new(),
        };

        let script = format!(
            concat!(
                "set -u\n",
                "printf 'ok' > \"$HOME/profile-write-check.txt\" || exit 10\n",
                "(exec < \"$HOME/profile-write-check.txt\") 2>/dev/null || exit 13\n",
                "if [ -e /proc/self/oom_score_adj ]; then\n",
                "  IFS= read -r oom < /proc/self/oom_score_adj || exit 11\n",
                "  printf '%s\\n' \"$oom\" > /proc/self/oom_score_adj || exit 12\n",
                "fi\n",
                "{unshare_check}",
                "if (exec < '{ws}') 2>/dev/null; then echo LEAK_WORKSPACE >&2; exit 21; fi\n",
                "if (exec < '{hm}') 2>/dev/null; then echo LEAK_HOME >&2; exit 22; fi\n",
                "if (exec < '{pr}') 2>/dev/null; then echo LEAK_PROVIDERS >&2; exit 23; fi\n",
                "while IFS= read -r line; do\n",
                "  case \"$line\" in\n",
                "    Seccomp:*) printf '%s\\n' \"$line\" >&2 ;;\n",
                "  esac\n",
                "done < /proc/self/status\n",
                "printf 'HOME=%s\\n' \"$HOME\" >&2\n",
            ),
            unshare_check = unshare_check,
            ws = workspace_secret.display(),
            hm = home_secret.display(),
            pr = provider_secret.display(),
        );

        let child = profile
            .spawn(&["-c".to_owned(), script])
            .await
            .expect("sandboxed browser helper spawns");
        let output = child
            .wait_with_output()
            .await
            .expect("wait sandboxed child");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "sandboxed browser child should succeed without leaking files; status={:?}, stderr={stderr}",
            output.status
        );
        assert!(
            profile_dir.path().join("profile-write-check.txt").is_file(),
            "browser must be able to write inside its ephemeral profile_dir"
        );
        assert!(
            stderr.contains("Seccomp:\t0"),
            "Linux browser sandbox must apply Landlock only (no seccomp filter) to stay compatible with Chromium renderer sandbox; stderr={stderr}"
        );
        if host_supports_userns {
            assert!(
                stderr.contains("USERNS_OK"),
                "Linux browser sandbox must permit Chromium unprivileged user-namespace uid_map writes under /proc; stderr={stderr}"
            );
        }
        let resolved_profile = resolve_path_with_existing_ancestor(profile_dir.path());
        assert!(
            stderr.contains(&format!("HOME={}", resolved_profile.display())),
            "browser HOME must be redirected to ephemeral profile_dir; stderr={stderr}"
        );
    }
}
