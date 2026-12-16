use super::action_process_backend_options;
use crate::config::{MerryConfig, XdgPaths};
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

#[tokio::test]
async fn product_private_paths_are_not_inherited_as_task_grants() {
    use merry::process::{LocalProcessBackend, ProcessBackend, ProcessBackendMode};
    use merry::process::{ProcessActionIntent, ProcessEnvPolicy, ProcessRunnerContext};
    let fixture = temp_home_outside_baseline_writes();
    let paths = XdgPaths::from_parts(
        fixture.path().to_path_buf(),
        Some(fixture.path().join("config")),
        Some(fixture.path().join("state")),
    )
    .with_data_home(fixture.path().join("data"));
    let custom_skills = fixture.path().join("custom-skills");
    fs::create_dir_all(paths.config_dir().join("skills")).unwrap();
    fs::create_dir_all(&custom_skills).unwrap();
    fs::create_dir_all(paths.sessions_dir().join("s1")).unwrap();
    fs::create_dir_all(paths.input_history_dir()).unwrap();
    fs::create_dir_all(paths.settings_dir()).unwrap();
    fs::create_dir_all(paths.logs_dir()).unwrap();
    fs::create_dir_all(paths.managed_secrets_dir()).unwrap();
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
    let config = MerryConfig::load_optional(&paths).unwrap().unwrap();
    let options = action_process_backend_options(Some(&config), &[]).unwrap();
    let backend =
        LocalProcessBackend::new(&workspace, ProcessBackendMode::Isolated, options).unwrap();
    let session = backend.new_session();

    // Merry's config directory is readable, while configured skill roots
    // (including default `config_dir/skills` under read-only `config_dir`)
    // remain readable and writable by sandboxed actions.
    for (path, expected) in [
        (paths.config_file().to_path_buf(), user_config.as_str()),
        (default_skill.clone(), "default skill fixture"),
        (custom_skill.clone(), "custom skill fixture"),
    ] {
        let intent = ProcessActionIntent::new(
            vec!["/bin/cat".into(), path.to_str().unwrap().into()],
            None,
            ProcessEnvPolicy::empty(),
            None,
            1024,
            1024,
        )
        .unwrap();
        let output = session
            .runner()
            .run(intent, ProcessRunnerContext::new(Default::default()))
            .await
            .unwrap();
        assert_eq!(output.stdout_text(), expected, "{output:?}");
    }
    for writable in [
        paths.config_dir().join("skills/added.md"),
        custom_skills.join("added.md"),
    ] {
        let intent = ProcessActionIntent::new(
            vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf 'ok' > \"$1\"".into(),
                "sh".into(),
                writable.to_str().unwrap().into(),
            ],
            None,
            ProcessEnvPolicy::empty(),
            None,
            1024,
            1024,
        )
        .unwrap();
        let output = session
            .runner()
            .run(intent, ProcessRunnerContext::new(Default::default()))
            .await
            .unwrap();
        assert_eq!(output.status().exit_code(), Some(0), "{output:?}");
        assert_eq!(fs::read_to_string(&writable).unwrap(), "ok");
    }
    for readonly_config_target in [
        paths.config_file().to_path_buf(),
        paths.config_dir().join("agent-note.toml"),
    ] {
        let intent = ProcessActionIntent::new(
            vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf 'tampered' > \"$1\"".into(),
                "sh".into(),
                readonly_config_target.to_str().unwrap().into(),
            ],
            None,
            ProcessEnvPolicy::empty(),
            None,
            1024,
            1024,
        )
        .unwrap();
        let output = session
            .runner()
            .run(intent, ProcessRunnerContext::new(Default::default()))
            .await
            .unwrap();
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
    let list_sessions = ProcessActionIntent::new(
        vec![
            "/bin/ls".into(),
            paths.sessions_dir().to_str().unwrap().into(),
        ],
        None,
        ProcessEnvPolicy::empty(),
        None,
        1024,
        1024,
    )
    .unwrap();
    let list_output = session
        .runner()
        .run(list_sessions, ProcessRunnerContext::new(Default::default()))
        .await
        .unwrap();
    assert_eq!(list_output.status().exit_code(), Some(0), "{list_output:?}");
    assert!(list_output.stdout_text().contains("s1"), "{list_output:?}");

    for (path, expected) in [
        (state_journal.clone(), "{\"event\":\"started\"}\n"),
        (state_input_history.clone(), "\"previous prompt\"\n"),
        (state_log.clone(), "{\"level\":\"INFO\"}\n"),
        (state_trust.clone(), "{\"trusted\":true}\n"),
    ] {
        let intent = ProcessActionIntent::new(
            vec!["/bin/cat".into(), path.to_str().unwrap().into()],
            None,
            ProcessEnvPolicy::empty(),
            None,
            1024,
            1024,
        )
        .unwrap();
        let output = session
            .runner()
            .run(intent, ProcessRunnerContext::new(Default::default()))
            .await
            .unwrap();
        assert_eq!(output.stdout_text(), expected, "{output:?}");
    }

    for readonly_target in [
        state_trust.clone(),
        paths.settings_dir().join("tampered.txt"),
        paths.sessions_dir().join("tampered.txt"),
        paths.logs_dir().join("tampered.txt"),
    ] {
        let write_state = ProcessActionIntent::new(
            vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf 'tampered' > \"$1\"".into(),
                "sh".into(),
                readonly_target.to_str().unwrap().into(),
            ],
            None,
            ProcessEnvPolicy::empty(),
            None,
            1024,
            1024,
        )
        .unwrap();
        let output = session
            .runner()
            .run(write_state, ProcessRunnerContext::new(Default::default()))
            .await
            .unwrap();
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
    let list_data_root = ProcessActionIntent::new(
        vec!["/bin/ls".into(), paths.data_dir().to_str().unwrap().into()],
        None,
        ProcessEnvPolicy::empty(),
        None,
        1024,
        1024,
    )
    .unwrap();
    let list_data_output = session
        .runner()
        .run(
            list_data_root,
            ProcessRunnerContext::new(Default::default()),
        )
        .await
        .unwrap();
    assert_ne!(
        list_data_output.status().exit_code(),
        Some(0),
        "{list_data_output:?}"
    );
    assert!(
        !list_data_output.stdout_text().contains("providers"),
        "{list_data_output:?}"
    );

    // Managed provider credentials remain strictly unreadable and unwritable.
    for path in [paths.managed_providers_file(), credential.clone()] {
        let intent = ProcessActionIntent::new(
            vec!["/bin/cat".into(), path.to_str().unwrap().into()],
            None,
            ProcessEnvPolicy::empty(),
            None,
            1024,
            1024,
        )
        .unwrap();
        let output = session
            .runner()
            .run(intent, ProcessRunnerContext::new(Default::default()))
            .await
            .unwrap();
        assert_eq!(output.stdout_text(), "", "{output:?}");
    }
    let write_secret = ProcessActionIntent::new(
        vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf 'tampered' > \"$1\"".into(),
            "sh".into(),
            credential.to_str().unwrap().into(),
        ],
        None,
        ProcessEnvPolicy::empty(),
        None,
        1024,
        1024,
    )
    .unwrap();
    let output = session
        .runner()
        .run(write_secret, ProcessRunnerContext::new(Default::default()))
        .await
        .unwrap();
    assert_ne!(output.status().exit_code(), Some(0), "{output:?}");
    assert_eq!(
        fs::read_to_string(&credential).unwrap(),
        "synthetic credential fixture"
    );
}
