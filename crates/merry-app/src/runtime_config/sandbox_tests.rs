use super::action_process_backend_options;
use crate::config::{MerryConfig, XdgPaths};
use crate::testing::unix_bin;
use std::{
    env, fs,
    path::{Path, PathBuf},
};

pub(super) fn temp_home_outside_baseline_writes() -> tempfile::TempDir {
    let parent = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_dir() && !is_baseline_write_path(path))
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_dir() && !is_baseline_write_path(path))
        })
        .expect("a writable directory outside /tmp, /var/tmp, and /dev");
    tempfile::tempdir_in(parent).expect("fixture home outside the baseline write allow list")
}

fn is_baseline_write_path(path: &Path) -> bool {
    [
        "/tmp",
        "/private/tmp",
        "/var/tmp",
        "/private/var/tmp",
        "/var/folders",
        "/private/var/folders",
        "/dev",
        "/dev/shm",
        "/dev/pts",
    ]
    .iter()
    .any(|root| path == Path::new(root) || path.starts_with(root))
}

fn fixture_xdg_paths(root: &Path) -> XdgPaths {
    XdgPaths::from_parts(
        root.to_path_buf(),
        Some(root.join("config")),
        Some(root.join("state")),
    )
    .with_data_home(root.join("data"))
}

async fn run_sandbox_cmd(
    session: &merry::process::ProcessSession,
    argv: &[&str],
) -> merry::process::ProcessRunnerOutput {
    use merry::process::{ProcessActionIntent, ProcessEnvPolicy, ProcessRunnerContext};
    let intent = ProcessActionIntent::new(
        argv.iter().map(|s| (*s).to_owned()).collect(),
        None,
        ProcessEnvPolicy::empty(),
        None,
        1024,
        1024,
    )
    .unwrap();
    session
        .runner()
        .run(intent, ProcessRunnerContext::new(Default::default()))
        .await
        .unwrap()
}

#[tokio::test]
async fn product_private_paths_are_not_inherited_as_task_grants() {
    use merry::process::{LocalProcessBackend, ProcessBackend, ProcessBackendMode};
    let fixture = temp_home_outside_baseline_writes();
    let paths = fixture_xdg_paths(fixture.path());
    let custom_skills = fixture.path().join("custom-skills");
    fs::create_dir_all(paths.config_dir().join("skills")).unwrap();
    fs::create_dir_all(&custom_skills).unwrap();
    fs::create_dir_all(paths.sessions_dir().join("s1")).unwrap();
    fs::create_dir_all(paths.input_history_dir()).unwrap();
    fs::create_dir_all(paths.settings_dir()).unwrap();
    fs::create_dir_all(paths.logs_dir()).unwrap();
    fs::create_dir_all(paths.managed_secrets_dir()).unwrap();
    fs::create_dir_all(paths.managed_mcp_dir()).unwrap();
    let workspace = fixture.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let user_config = format!(
        "[skills]\nroots = [\"skills\", \"{}\"]\n",
        custom_skills.to_str().expect("utf8 skill root")
    );
    fs::write(paths.config_file(), &user_config).unwrap();
    let default_skill = paths.config_dir().join("skills/default.md");
    fs::write(&default_skill, "default skill fixture").unwrap();
    let custom_skill = custom_skills.join("custom.md");
    fs::write(&custom_skill, "custom skill fixture").unwrap();
    let state_journal = paths.sessions_dir().join("s1/journal.jsonl");
    let state_input_history = paths.input_history_dir().join("workspace.jsonl");
    let state_log = paths.default_log_file().to_path_buf();
    let state_trust = paths.settings_dir().join("workspace-trust.json");
    fs::write(&state_journal, "{\"event\":\"started\"}\n").unwrap();
    fs::write(&state_input_history, "\"previous prompt\"\n").unwrap();
    fs::write(&state_log, "{\"level\":\"INFO\"}\n").unwrap();
    fs::write(&state_trust, "{\"trusted\":true}\n").unwrap();
    let credential = paths.managed_secrets_dir().join("test.key");
    fs::write(&credential, "synthetic credential fixture").unwrap();
    fs::write(
        paths.managed_providers_file(),
        r#"
version = 1

[providers.test]
type = "openai-compatible"
base_url = "https://provider.example.test"
api_key_file = "secrets/test.key"
"#,
    )
    .unwrap();
    let managed_mcp_content = "version = 1\n\n[servers.test]\nurl = \"https://mcp.example.test/mcp\"\n\n[servers.test.headers]\nAuthorization = \"Bearer synthetic-mcp-secret\"\n";
    fs::write(paths.managed_mcp_file(), managed_mcp_content).unwrap();
    let config = MerryConfig::load_optional(&paths).unwrap().unwrap();
    let options = action_process_backend_options(Some(&config), &[]).unwrap();
    let backend =
        LocalProcessBackend::new(&workspace, ProcessBackendMode::Isolated, options).unwrap();
    let session = backend.new_session();

    let cat = unix_bin("cat");
    let ls = unix_bin("ls");

    // Merry's config directory is readable, while configured skill roots
    // (including default `config_dir/skills` under read-only `config_dir`)
    // remain readable and writable by sandboxed actions.
    for (path, expected) in [
        (paths.config_file().to_path_buf(), user_config.as_str()),
        (default_skill.clone(), "default skill fixture"),
        (custom_skill.clone(), "custom skill fixture"),
    ] {
        let output = run_sandbox_cmd(&session, &[&cat, path.to_str().unwrap()]).await;
        assert_eq!(output.stdout_text(), expected, "{output:?}");
    }
    for writable in [
        paths.config_dir().join("skills/added.md"),
        custom_skills.join("added.md"),
    ] {
        let output = run_sandbox_cmd(
            &session,
            &[
                "/bin/sh",
                "-c",
                "printf 'ok' > \"$1\"",
                "sh",
                writable.to_str().unwrap(),
            ],
        )
        .await;
        assert_eq!(output.status().exit_code(), Some(0), "{output:?}");
        assert_eq!(fs::read_to_string(&writable).unwrap(), "ok");
    }
    for readonly_config_target in [
        paths.config_file().to_path_buf(),
        paths.config_dir().join("agent-note.toml"),
    ] {
        let output = run_sandbox_cmd(
            &session,
            &[
                "/bin/sh",
                "-c",
                "printf 'tampered' > \"$1\"",
                "sh",
                readonly_config_target.to_str().unwrap(),
            ],
        )
        .await;
        assert_ne!(output.status().exit_code(), Some(0), "{output:?}");
    }
    assert_eq!(
        fs::read_to_string(paths.config_file()).unwrap(),
        user_config
    );
    assert!(!paths.config_dir().join("agent-note.toml").exists());

    // Merry's non-secret data subtrees (`sessions/`, `input-history/`,
    // `settings/`) and `logs/` are readable while staying strictly
    // non-writable.
    let list_output =
        run_sandbox_cmd(&session, &[&ls, paths.sessions_dir().to_str().unwrap()]).await;
    assert_eq!(list_output.status().exit_code(), Some(0), "{list_output:?}");
    assert!(list_output.stdout_text().contains("s1"), "{list_output:?}");

    for (path, expected) in [
        (state_journal.clone(), "{\"event\":\"started\"}\n"),
        (state_input_history.clone(), "\"previous prompt\"\n"),
        (state_log.clone(), "{\"level\":\"INFO\"}\n"),
        (state_trust.clone(), "{\"trusted\":true}\n"),
    ] {
        let output = run_sandbox_cmd(&session, &[&cat, path.to_str().unwrap()]).await;
        assert_eq!(output.stdout_text(), expected, "{output:?}");
    }

    for readonly_target in [
        state_trust.clone(),
        paths.settings_dir().join("tampered.txt"),
        paths.sessions_dir().join("tampered.txt"),
        paths.logs_dir().join("tampered.txt"),
    ] {
        let output = run_sandbox_cmd(
            &session,
            &[
                "/bin/sh",
                "-c",
                "printf 'tampered' > \"$1\"",
                "sh",
                readonly_target.to_str().unwrap(),
            ],
        )
        .await;
        assert_ne!(output.status().exit_code(), Some(0), "{output:?}");
    }
    assert_eq!(
        fs::read_to_string(&state_trust).unwrap(),
        "{\"trusted\":true}\n"
    );
    assert!(!paths.settings_dir().join("tampered.txt").exists());
    assert!(!paths.sessions_dir().join("tampered.txt").exists());
    assert!(!paths.logs_dir().join("tampered.txt").exists());

    // The `$XDG_DATA_HOME/merry` root itself must not be listable so sibling
    // `providers/` credentials are never exposed under Landlock.
    let list_data_output =
        run_sandbox_cmd(&session, &[&ls, paths.data_dir().to_str().unwrap()]).await;
    assert_ne!(
        list_data_output.status().exit_code(),
        Some(0),
        "{list_data_output:?}"
    );
    assert!(
        !list_data_output.stdout_text().contains("providers")
            && !list_data_output.stdout_text().contains("mcp"),
        "{list_data_output:?}"
    );

    // Managed provider and MCP credentials remain strictly unreadable and unwritable.
    for path in [
        paths.managed_providers_file(),
        paths.managed_mcp_file(),
        credential.clone(),
    ] {
        let output = run_sandbox_cmd(&session, &[&cat, path.to_str().unwrap()]).await;
        assert_eq!(output.stdout_text(), "", "{output:?}");
    }
    for (target, expected) in [
        (credential.clone(), "synthetic credential fixture"),
        (paths.managed_mcp_file(), managed_mcp_content),
    ] {
        let output = run_sandbox_cmd(
            &session,
            &[
                "/bin/sh",
                "-c",
                "printf 'tampered' > \"$1\"",
                "sh",
                target.to_str().unwrap(),
            ],
        )
        .await;
        assert_ne!(output.status().exit_code(), Some(0), "{output:?}");
        assert_eq!(fs::read_to_string(&target).unwrap(), expected);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_allows_readonly_access_to_symlinked_skill_dirs_and_single_files() {
    use super::{apply_symlinked_skill_rules_to_backend_options, skill_sandbox_readonly_rules};
    use merry::coding::SkillCatalog;
    use merry::process::{LocalProcessBackend, ProcessBackend, ProcessBackendMode};
    use std::os::unix::fs::symlink;

    let fixture = temp_home_outside_baseline_writes();
    let paths = fixture_xdg_paths(fixture.path());
    let workspace = fixture.path().join("workspace");
    let skills_root = paths.config_dir().join("skills");
    let ext_dir = fixture.path().join("agents/skills/dir-skill");
    let ext_file = fixture.path().join("dotfiles/skills/file-skill/SKILL.md");
    for d in [
        &workspace,
        &skills_root,
        &ext_dir,
        ext_file.parent().unwrap(),
    ] {
        fs::create_dir_all(d).unwrap();
    }
    let ext_dir_doc = ext_dir.join("SKILL.md");
    fs::write(
        &ext_dir_doc,
        "---\nname: dir-skill\ndescription: A.\n---\npattern-a\n",
    )
    .unwrap();
    symlink(&ext_dir, skills_root.join("dir-skill")).unwrap();
    fs::write(
        &ext_file,
        "---\nname: file-skill\ndescription: B.\n---\npattern-b\n",
    )
    .unwrap();
    fs::create_dir_all(skills_root.join("file-skill")).unwrap();
    symlink(&ext_file, skills_root.join("file-skill/SKILL.md")).unwrap();

    fs::write(paths.config_file(), "[skills]\nroots = [\"skills\"]\n").unwrap();
    let config = MerryConfig::load_optional(&paths).unwrap().unwrap();
    let host_policy = config.host_path_policy().unwrap();
    let catalog =
        SkillCatalog::load_from_roots_with_policy(config.skill_roots().unwrap(), &host_policy)
            .unwrap();
    let skill_rules = skill_sandbox_readonly_rules(Some(&catalog), &host_policy, &workspace);
    assert_eq!(skill_rules.len(), 2, "{skill_rules:?}");

    let options = apply_symlinked_skill_rules_to_backend_options(
        action_process_backend_options(Some(&config), &[]).unwrap(),
        &skill_rules,
    );
    let session = LocalProcessBackend::new(&workspace, ProcessBackendMode::Isolated, options)
        .unwrap()
        .new_session();

    let cat = unix_bin("cat");
    for (path, expected) in [(&ext_dir_doc, "pattern-a"), (&ext_file, "pattern-b")] {
        let out = run_sandbox_cmd(&session, &[&cat, path.to_str().unwrap()]).await;
        assert_eq!(out.status().exit_code(), Some(0), "{out:?}");
        assert!(out.stdout_text().contains(expected), "{out:?}");
    }
    for target in [ext_dir.join("tampered.txt"), ext_file.clone()] {
        let out = run_sandbox_cmd(
            &session,
            &[
                "/bin/sh",
                "-c",
                "printf 'bad' > \"$1\"",
                "sh",
                target.to_str().unwrap(),
            ],
        )
        .await;
        assert_ne!(out.status().exit_code(), Some(0), "{out:?}");
    }
}
