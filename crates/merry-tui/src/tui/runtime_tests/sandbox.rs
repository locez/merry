use super::*;
use crate::testing::{ScriptedProvider, process_tool_call};
use merry::events::{AgentRunState, RuntimeEvent, UserMessageInput};
use merry::process::{ProcessBackend, ProcessBackendMode, ProcessBackendOptions};
use merry::runtime::{AgentControl, AgentEventStream, AgentInput, AgentRunMessage};
use merry::{AgentProcessExecutionUpdate, AgentSettingsUpdate};

async fn run_turn_to_completion(input: &AgentInput, stream: &mut AgentEventStream, prompt: &str) {
    input
        .submit_message(
            UserMessageInput::text_only(prompt).expect("prompt"),
            None,
            merry::InputDelivery::AfterTurn,
        )
        .await
        .expect("submit");
    let mut saw_tool_finished = false;
    while let Some(message) = stream.next_message().await.expect("stream yield") {
        match message {
            AgentRunMessage::Event(RuntimeEvent::ToolCallFinished { .. }) => {
                saw_tool_finished = true;
            }
            AgentRunMessage::Event(RuntimeEvent::AgentRunStateChanged {
                state: AgentRunState::WaitingForInput,
            }) if saw_tool_finished => {
                break;
            }
            _ => {}
        }
    }
    assert!(
        saw_tool_finished,
        "turn `{prompt}` must execute its tool call"
    );
}

async fn switch_process_mode(
    live_backend: &LiveProcessBackend,
    workspace: &std::path::Path,
    control: &AgentControl,
    mode: ProcessBackendMode,
) {
    let next_session = live_backend
        .replace(workspace, mode, ProcessBackendOptions::new())
        .expect("replace process backend mode");
    control
        .update_settings(AgentSettingsUpdate::default().with_process_execution(
            AgentProcessExecutionUpdate::new(
                next_session.admission(),
                next_session.runner(),
                next_session.permissioned_factory(),
            ),
        ))
        .await
        .expect("live process mode switch should apply");
}

fn fixture_tempdir_outside_tmp() -> tempfile::TempDir {
    let home_parent = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_dir() && !path.starts_with("/tmp") && !path.starts_with("/var/tmp"))
        .or_else(|| {
            std::env::var_os("HOME")
                .map(std::path::PathBuf::from)
                .filter(|path| {
                    path.is_dir() && !path.starts_with("/tmp") && !path.starts_with("/var/tmp")
                })
        })
        .expect("writable fixture parent outside /tmp");
    tempfile::tempdir_in(home_parent).expect("fixture dir outside /tmp")
}

#[tokio::test]
async fn live_sandbox_update_switches_between_workspace_and_host_without_restart() {
    let fixture = fixture_tempdir_outside_tmp();
    let workspace = fixture.path().join("workspace");
    let sessions = fixture.path().join("sessions");
    let outside_file = fixture.path().join("outside-sandbox.txt");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    std::fs::create_dir_all(&sessions).expect("sessions dir");

    let write_confined = format!("printf 'confined' > '{}'", outside_file.display());
    let write_host = format!("printf 'from-host' > '{}'", outside_file.display());
    let write_reconfined = format!("printf 'reconfined' > '{}'", outside_file.display());

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![Ok(process_tool_call(
            "call-1",
            &[&write_confined],
            Some("."),
        )
        .expect("turn 1 tool call"))],
        text_completed_step("turn 1 done"),
        vec![Ok(
            process_tool_call("call-2", &[&write_host], Some(".")).expect("turn 2 tool call")
        )],
        text_completed_step("turn 2 done"),
        vec![Ok(process_tool_call(
            "call-3",
            &[&write_reconfined],
            Some("."),
        )
        .expect("turn 3 tool call"))],
        text_completed_step("turn 3 done"),
    ]));

    let live_backend = Arc::new(
        LiveProcessBackend::new(
            &workspace,
            ProcessBackendMode::Isolated,
            ProcessBackendOptions::new(),
        )
        .expect("live isolated backend"),
    );
    let (permission_source, _permission_requests) = ChannelPermissionAdmissionSource::channel(8);
    let (
        _,
        _,
        _session,
        CodingSessionRun {
            mut stream,
            input,
            control,
            ..
        },
    ) = open_test_coding_session(
        &workspace,
        &sessions,
        "live-sandbox-toggle-session",
        provider,
        Arc::clone(&live_backend) as Arc<dyn ProcessBackend>,
        Arc::new(permission_source),
    )
    .await;

    // Turn 1: sandboxed — write outside workspace must be blocked.
    run_turn_to_completion(&input, &mut stream, "turn 1").await;
    assert!(
        !outside_file.exists(),
        "sandboxed workspace mode must block writes outside workspace"
    );

    // Hot-swap to Host mode without exiting or resuming the session.
    switch_process_mode(
        &live_backend,
        &workspace,
        &control,
        ProcessBackendMode::Host,
    )
    .await;

    // Turn 2: host mode — write outside workspace now succeeds in the same session.
    run_turn_to_completion(&input, &mut stream, "turn 2").await;
    assert_eq!(
        std::fs::read_to_string(&outside_file).expect("host mode should write outside file"),
        "from-host"
    );

    // Hot-swap back to Workspace sandbox without exiting.
    switch_process_mode(
        &live_backend,
        &workspace,
        &control,
        ProcessBackendMode::Isolated,
    )
    .await;

    // Turn 3: sandboxed again — overwrite outside workspace must be blocked again.
    run_turn_to_completion(&input, &mut stream, "turn 3").await;
    assert_eq!(
        std::fs::read_to_string(&outside_file).expect("outside file should remain unchanged"),
        "from-host"
    );

    control.close().await.expect("close session");
}

#[cfg(unix)]
#[tokio::test]
async fn live_sandbox_reloads_retain_startup_snapshotted_skill_rules_without_rescanning() {
    use merry::permissions::{CapabilityPolicy, PathAccess, PathAccessRule, PathAccessRuleSource};
    use merry::process::{ProcessActionIntent, ProcessEnvPolicy, ProcessRunnerContext};
    use std::os::unix::fs::symlink;

    let fixture = fixture_tempdir_outside_tmp();
    let workspace = fixture.path().join("workspace");
    let sessions = fixture.path().join("sessions");
    let startup_skill = fixture.path().join("agents/startup-skill");
    let late_skill = fixture.path().join("agents/late-skill");
    let skills_root = fixture.path().join("config/merry/skills");
    for d in [
        &workspace,
        &sessions,
        &startup_skill,
        &late_skill,
        &skills_root,
    ] {
        std::fs::create_dir_all(d).unwrap();
    }
    let startup_doc = startup_skill.join("SKILL.md");
    let late_doc = late_skill.join("SKILL.md");
    std::fs::write(&startup_doc, "startup-ok\n").unwrap();
    std::fs::write(&late_doc, "late-secret\n").unwrap();

    let paths = XdgPaths::from_parts(
        fixture.path().to_path_buf(),
        Some(fixture.path().join("config")),
        Some(fixture.path().join("state")),
    )
    .with_data_home(fixture.path().join("data"));
    std::fs::create_dir_all(paths.managed_secrets_dir()).unwrap();
    std::fs::write(paths.managed_secrets_dir().join("test.key"), "k\n").unwrap();
    let cfg = MerryConfig::load_with_managed_from_text(
        Some("[providers.default]\nprovider = \"t\"\nmodel = \"m\"\n[skills]\nroots = [\"skills\"]\n"),
        Some("version = 1\n[providers.t]\ntype = \"openai-compatible\"\nbase_url = \"https://example.invalid/v1\"\napi_key_file = \"secrets/test.key\"\n"),
        &paths,
    )
    .unwrap()
    .unwrap();

    let mut session = start_configured_tui_session(
        &workspace,
        &sessions,
        Arc::new(ScriptedProvider::new(Vec::new())),
        TuiProcessConfig::Disabled,
        |c| c,
        &TuiPreferences::default(),
    )
    .await;
    session.configured_sandbox_mode = SandboxMode::Workspace;
    session.provider_source = TuiProviderSource::CliConfig(Box::new(cfg));
    let skill_rule = PathAccessRule::new(
        std::fs::canonicalize(&startup_skill).unwrap(),
        PathAccess::ReadOnly,
        PathAccessRuleSource::ProductConfig,
    );
    let live_backend = Arc::new(
        LiveProcessBackend::new(
            &workspace,
            ProcessBackendMode::Isolated,
            ProcessBackendOptions::new().extend_path_rules([skill_rule.clone()]),
        )
        .expect("live isolated backend"),
    );
    session.local_process = Some(LocalProcessController::CliConfig {
        live_process_backend: Arc::clone(&live_backend),
        active_sandbox: ActiveSandboxSnapshot::from_effective(
            SandboxMode::Workspace,
            &TuiPermissionPreferences::default(),
        ),
        sandbox_config_dirty: false,
        skill_sandbox_rules: vec![skill_rule],
    });

    // Inject a late symlink after startup; Site 2 + Site 1 live reloads must retain
    // startup rules and never re-scan disk.
    symlink(&late_skill, skills_root.join("late-skill")).unwrap();
    session
        .reload_workspace_permissions(WorkspacePermissions::default())
        .await
        .expect("Site 2 reload succeeds");
    let mut prefs = TuiPreferences::default();
    prefs.permissions.network = Some(CapabilityPolicy::Deny);
    session
        .apply_preferences(&prefs)
        .await
        .expect("Site 1 reload succeeds");

    let cat_bin = crate::testing::unix_bin("cat");

    let runner = live_backend.new_session().runner();
    let cat = |path: &std::path::Path| {
        let runner = Arc::clone(&runner);
        let cat_bin = cat_bin.clone();
        let arg = path.to_str().unwrap().to_owned();
        async move {
            let intent = ProcessActionIntent::new(
                vec![cat_bin, arg],
                None,
                ProcessEnvPolicy::empty(),
                None,
                1024,
                1024,
            )
            .unwrap();
            runner
                .run(intent, ProcessRunnerContext::new(Default::default()))
                .await
                .unwrap()
        }
    };
    let startup_out = cat(&startup_doc).await;
    assert_eq!(startup_out.status().exit_code(), Some(0), "{startup_out:?}");
    assert!(startup_out.stdout_text().contains("startup-ok"));
    let late_out = cat(&late_doc).await;
    assert_ne!(late_out.status().exit_code(), Some(0), "{late_out:?}");
    assert!(!late_out.stdout_text().contains("late-secret"));
}
