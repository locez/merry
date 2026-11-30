use super::*;
use crate::config::XdgPaths;

#[test]
fn default_tui_session_id_is_filesystem_safe() {
    let session_id = default_tui_session_id();

    assert!(!session_id.as_str().is_empty());
    assert!(
        session_id
            .as_str()
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    );
}

#[test]
fn tui_reasoning_preference_overrides_provider_default() {
    let paths = XdgPaths::from_parts(std::path::PathBuf::from("/home/alice"), None, None);
    let config = MerryConfig::load_with_managed_from_text(
        Some(
            r#"
[providers.default]
provider = "compat"
model = "gpt-test"
reasoning_effort = "low"
"#,
        ),
        Some(
            r#"
version = 1

[providers.compat]
type = "openai-compatible"
api_key_file = "managed/secrets/compat.key"
"#,
        ),
        &paths,
    )
    .expect("config should parse")
    .expect("config should exist");
    let mut preferences = TuiPreferences::default();
    preferences
        .set_reasoning_effort_for_provider(
            "compat",
            Some(merry::providers::ReasoningEffort::new("high").unwrap()),
        )
        .expect("reasoning preference should be valid");

    let generation = generation_config_with_preferences(Some(&config), &preferences)
        .expect("generation config should build");

    assert_eq!(
        generation.reasoning_effort().map(|effort| effort.as_str()),
        Some("high")
    );
}

#[test]
fn selected_provider_reasoning_effort_is_used_when_preference_is_inherited() {
    let paths = XdgPaths::from_parts(std::path::PathBuf::from("/home/alice"), None, None);
    let config = MerryConfig::load_with_managed_from_text(
        Some(
            r#"
[providers.default]
provider = "compat"
model = "gpt-test"
"#,
        ),
        Some(
            r#"
version = 1

[providers.compat]
type = "openai-compatible"
api_key_file = "managed/secrets/compat.key"

[providers.alt]
type = "openai-compatible"
default_model = "alt-model"
reasoning_effort = "high"
api_key_file = "managed/secrets/alt.key"
"#,
        ),
        &paths,
    )
    .expect("config should parse")
    .expect("config should exist");
    let mut preferences = TuiPreferences::default();
    preferences.provider = Some("alt".to_owned());

    let generation = generation_config_with_preferences(Some(&config), &preferences)
        .expect("generation config should build");

    assert_eq!(
        generation.reasoning_effort().map(|effort| effort.as_str()),
        Some("high")
    );
}

#[test]
fn selected_provider_does_not_inherit_the_default_provider_service_tier() {
    let paths = XdgPaths::from_parts(std::path::PathBuf::from("/home/alice"), None, None);
    let config = MerryConfig::load_with_managed_from_text(
        Some(
            r#"
[providers.default]
provider = "compat"
model = "gpt-test"
service_tier = "priority"
"#,
        ),
        Some(
            r#"
version = 1

[providers.compat]
type = "openai-compatible"
api_key_file = "managed/secrets/compat.key"

[providers.alt]
type = "openai-compatible"
default_model = "alt-model"
api_key_file = "managed/secrets/alt.key"
"#,
        ),
        &paths,
    )
    .expect("config should parse")
    .expect("config should exist");
    let mut preferences = TuiPreferences::default();
    preferences.provider = Some("alt".to_owned());

    let generation = generation_config_with_preferences(Some(&config), &preferences)
        .expect("generation config should build");

    assert_eq!(generation.service_tier(), None);

    preferences.provider = Some("compat".to_owned());
    let generation = generation_config_with_preferences(Some(&config), &preferences)
        .expect("generation config should build");

    assert_eq!(
        generation.service_tier(),
        Some(merry::providers::ServiceTier::Priority)
    );
}

#[test]
fn tui_compaction_strategies_only_change_retained_model_turns() {
    let paths = XdgPaths::from_parts(std::path::PathBuf::from("/home/alice"), None, None);
    let config = MerryConfig::load_optional_from_text(
        Some(
            r#"
[runtime.auto_compaction]
target_output_tokens = 9000
max_accepted_output_bytes = 72000
retained_model_turns = 5
"#,
        ),
        &paths,
    )
    .expect("config should parse")
    .expect("config should exist");

    for (strategy, expected_turns) in [
        (crate::tui::preferences::CompactionStrategy::Compact, 3),
        (crate::tui::preferences::CompactionStrategy::Balanced, 5),
        (
            crate::tui::preferences::CompactionStrategy::PreserveDetail,
            7,
        ),
    ] {
        let mut preferences = TuiPreferences::default();
        preferences.compaction_strategy = Some(strategy);
        let policy = automatic_compaction_with_preferences(Some(&config), Some(&preferences))
            .expect("TUI compaction config should build")
            .policy();

        assert_eq!(policy.retained_model_turns(), expected_turns);
        assert_eq!(policy.target_output_tokens(), Some(9_000));
        assert_eq!(policy.max_accepted_output_bytes(), Some(72_000));
    }
}

async fn test_tui_runtime_session(
    workspace: &std::path::Path,
    sessions_dir: &std::path::Path,
    session_id: &str,
    provider: Arc<dyn merry::providers::ModelProvider>,
) -> TuiRuntimeSession {
    use crate::coding::CodingSubagentsConfig;
    use crate::testing::{FakeProcessRunner, model_name};
    use merry::process::ProcessSession;
    use merry::process::{
        AcceptedLocalWorkspaceProcessAdmission, ProcessRunner,
        StaticPermissionedProcessRunnerFactory,
    };

    let session_store = TuiSessionStore::new(sessions_dir.to_path_buf());
    let state_store = session_store.session_state_store();
    let session_id = SessionId::new(session_id).expect("valid session id");
    let runner: Arc<dyn ProcessRunner> = Arc::new(FakeProcessRunner::succeeding("ok\n"));
    let permissioned_factory = Arc::new(StaticPermissionedProcessRunnerFactory::new(Arc::clone(
        &runner,
    )));
    let (permission_source, permission_requests) = ChannelPermissionAdmissionSource::channel(8);
    let permission_source = Arc::new(permission_source);
    let permission_policy = CodingPermissionPolicy::for_permission_mode(
        PermissionMode::AlwaysApprove.coding_mode(),
        AutoFallback::Deny.coding_fallback(),
        Some(Arc::clone(&permission_source)
            as Arc<dyn merry::permissions::PermissionAdmissionSource>),
    )
    .expect("permission policy should build");
    let live_process_backend = Arc::new(LiveProcessBackend::from_session(
        ProcessSession::from_parts(
            AcceptedLocalWorkspaceProcessAdmission::accept_local_workspace(),
            runner,
            permissioned_factory,
        ),
    ));
    let session = build_coding_session_builder(
        HeadlessCodingRuntimeInput {
            session_id: session_id.as_str(),
            root: workspace,
            provider,
            model: model_name(),
            process_backend: Arc::clone(&live_process_backend)
                as Arc<dyn merry::process::ProcessBackend>,
            extra_tools: Vec::new(),
            automatic_compaction: merry::CompactionConfig::disabled(),
            history_retention: merry::HistoryRetention::default(),
            retry_policy: None,
            context_compaction: None,
            approval_review: None,
            context_window_tokens: None,
            skill_roots: Vec::new(),
            host_path_policy: merry::paths::HostPathPolicy::new(),
            subagents: CodingSubagentsConfig::default(),
            workspace_tool_limits: None,
            workspace_writable: true,
        },
        permission_policy,
        merry::permissions::PermissionReviewRules::default(),
        None,
    )
    .expect("coding session builder should build")
    .open(state_store, CodingSessionOpenMode::New)
    .await
    .expect("coding session should open");
    let InteractiveCodingRun {
        stream,
        input,
        control,
        subagent_activity,
        skills,
    } = session
        .start_interactive(GenerationConfig::default())
        .await
        .expect("interactive run should start");
    let mut metadata = TuiSessionMetadata::new(session_id, workspace.to_path_buf(), now_unix_ms());
    metadata.model = Some("test-model".to_owned());

    TuiRuntimeSession {
        workspace_root: workspace.to_path_buf(),
        workspace_writable: true,
        model_label: "test-model".to_owned(),
        reasoning_effort_label: None,
        metadata,
        metadata_written: false,
        resumed: false,
        startup_warnings: Vec::new(),
        session,
        session_store,
        stream,
        subagent_activity,
        input,
        control,
        skills,
        merry_config: MerryConfig::load_optional_from_text(
            Some(""),
            &XdgPaths::from_parts(workspace.to_path_buf(), None, None),
        )
        .expect("empty config should parse")
        .expect("empty config should exist"),
        explicit_cli_flags: crate::cli::ExplicitCliFlags::default(),
        configured_sandbox_mode: SandboxMode::Workspace,
        configured_permission_mode: PermissionMode::AlwaysApprove,
        configured_auto_fallback: AutoFallback::Deny,
        live_process_backend,
        active_sandbox: ActiveSandboxSnapshot::from_effective(
            SandboxMode::Workspace,
            &TuiPermissionPreferences::default(),
        ),
        sandbox_config_dirty: false,
        last_applied_preferences: TuiPreferences::default(),
        permission_source,
        permission_requests,
        pending_permission_reviews: VecDeque::new(),
    }
}

#[tokio::test]
async fn untouched_session_writes_no_metadata_and_cleans_up_on_discard() {
    let workspace = tempfile::tempdir().expect("workspace tempdir");
    let sessions = tempfile::tempdir().expect("sessions tempdir");
    let provider = Arc::new(crate::testing::ScriptedProvider::new(Vec::new()));
    let mut session = test_tui_runtime_session(
        workspace.path(),
        sessions.path(),
        "empty-tui-session",
        provider,
    )
    .await;
    let session_id = session.metadata.session_id.clone();
    let store = TuiSessionStore::new(sessions.path().to_path_buf());

    assert!(!session.is_metadata_written());
    assert!(!store.metadata_path(&session_id).exists());
    assert!(!session.has_persistable_activity().await);

    session.discard_if_empty().await;

    assert!(
        !store
            .session_state_store()
            .session_dir(&session_id)
            .exists()
    );
    assert!(
        store
            .sessions_for_workspace(workspace.path())
            .expect("sessions should list")
            .is_empty()
    );
}

#[tokio::test]
async fn submit_writes_metadata_immediately_so_mid_turn_crash_is_resumable() {
    use futures_util::stream::{self, StreamExt};
    use merry::events::UserMessageInput;
    use merry::events::{ProviderName, RuntimeEvent};
    use merry::providers::{
        ModelCapabilities, ModelError, ModelEvent, ModelEventStream, ModelProvider,
        ModelProviderFuture, ModelRequest, ModelStreamContext,
    };
    use merry::runtime::InteractiveRunMessage;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MidStreamStallingProvider {
        name: ProviderName,
        capabilities: ModelCapabilities,
        calls: AtomicUsize,
    }

    impl ModelProvider for MidStreamStallingProvider {
        fn name(&self) -> &ProviderName {
            &self.name
        }

        fn capabilities(&self) -> &ModelCapabilities {
            &self.capabilities
        }

        fn stream_model<'a>(
            &'a self,
            _request: ModelRequest,
            _context: ModelStreamContext,
        ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if call == 0 {
                    let event = crate::testing::process_tool_call("call-1", &["pwd"], Some("."))
                        .expect("tool call event should build");
                    Ok(Box::pin(stream::iter(vec![Ok(event)])) as ModelEventStream)
                } else {
                    // Emit a partial delta and keep the stream open so turn 1 cannot settle
                    // before the simulated mid-stream crash drops the session.
                    let head = stream::iter(vec![
                        Ok(ModelEvent::Started),
                        Ok(ModelEvent::OutputTextDelta {
                            delta: "partial `【完】`".to_owned(),
                        }),
                    ]);
                    Ok(Box::pin(head.chain(stream::pending())) as ModelEventStream)
                }
            })
        }
    }

    let workspace = tempfile::tempdir().expect("workspace tempdir");
    let sessions = tempfile::tempdir().expect("sessions tempdir");
    let provider = Arc::new(MidStreamStallingProvider {
        name: ProviderName::new("mid-stream-crash-provider").expect("valid provider name"),
        capabilities: ModelCapabilities::new(true, true, false, true, None, None)
            .expect("valid capabilities"),
        calls: AtomicUsize::new(0),
    });
    let mut session = test_tui_runtime_session(
        workspace.path(),
        sessions.path(),
        "mid-turn-crash-session",
        provider,
    )
    .await;
    let session_id = session.metadata.session_id.clone();
    let store = TuiSessionStore::new(sessions.path().to_path_buf());

    assert!(!store.metadata_path(&session_id).exists());
    session
        .submit_message(
            UserMessageInput::text_only("  fix   crash\nresume  ").expect("valid input"),
            "  fix   crash\nresume  ",
        )
        .await
        .expect("submit should succeed");
    assert!(session.is_metadata_written());
    assert!(store.metadata_path(&session_id).exists());

    // Advance until tool 1 finishes (writing journal.jsonl savepoint) AND step 2 is
    // actively streaming, then drop the session without settling or saving on exit.
    let mut saw_tool_finished = false;
    let mut saw_mid_stream_delta = false;
    while let Some(message) = session
        .stream
        .next_message()
        .await
        .expect("stream should yield")
    {
        match message {
            InteractiveRunMessage::Event(RuntimeEvent::ToolCallFinished { .. }) => {
                saw_tool_finished = true;
            }
            InteractiveRunMessage::Event(RuntimeEvent::AssistantMessageDelta { .. }) => {
                saw_mid_stream_delta = true;
                break;
            }
            _ => {}
        }
    }
    assert!(
        saw_tool_finished,
        "tool call should complete before simulated crash"
    );
    assert!(
        saw_mid_stream_delta,
        "step 2 should be mid-stream when simulated crash happens"
    );
    drop(session);

    let listed = store
        .sessions_for_workspace(workspace.path())
        .expect("sessions should list after mid-turn crash");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].session_id, session_id);
    assert_eq!(listed[0].topic.as_deref(), Some("fix crash resume"));
    merry::runtime::LoadedSession::load(&store.session_state_store(), &session_id)
        .await
        .expect("mid-turn savepoint should load cleanly for resume");
}

#[cfg(all(feature = "sandbox", any(target_os = "linux", target_os = "macos")))]
#[tokio::test]
async fn live_sandbox_update_switches_between_workspace_and_host_without_restart() {
    use crate::coding::CodingSubagentsConfig;
    use crate::testing::{ScriptedProvider, model_name, process_tool_call};
    use merry::coding::InteractiveRunMessage;
    use merry::events::{InteractiveRunState, RuntimeEvent, UserMessageInput};
    use merry::process::{ProcessBackend, ProcessBackendMode, ProcessBackendOptions};
    use merry::providers::{FinishReason, ModelEvent, ModelOutput, ModelResponse};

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
    let fixture = tempfile::tempdir_in(home_parent).expect("fixture dir outside /tmp");
    let workspace = fixture.path().join("workspace");
    let sessions = fixture.path().join("sessions");
    let outside_file = fixture.path().join("outside-sandbox.txt");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    std::fs::create_dir_all(&sessions).expect("sessions dir");

    let write_confined = format!("printf 'confined' > '{}'", outside_file.display());
    let write_host = format!("printf 'from-host' > '{}'", outside_file.display());
    let write_reconfined = format!("printf 'reconfined' > '{}'", outside_file.display());
    let done_step = |text: &str| {
        vec![Ok(ModelEvent::Completed {
            response: ModelResponse::new(vec![ModelOutput::text(text)], FinishReason::Stop, None),
        })]
    };

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![Ok(process_tool_call(
            "call-1",
            &[&write_confined],
            Some("."),
        )
        .expect("turn 1 tool call"))],
        done_step("turn 1 done"),
        vec![Ok(
            process_tool_call("call-2", &[&write_host], Some(".")).expect("turn 2 tool call")
        )],
        done_step("turn 2 done"),
        vec![Ok(process_tool_call(
            "call-3",
            &[&write_reconfined],
            Some("."),
        )
        .expect("turn 3 tool call"))],
        done_step("turn 3 done"),
    ]));

    let live_backend = Arc::new(
        LiveProcessBackend::new(
            &workspace,
            ProcessBackendMode::Isolated,
            ProcessBackendOptions::new(),
        )
        .expect("live isolated backend"),
    );
    let session_store = TuiSessionStore::new(sessions);
    let state_store = session_store.session_state_store();
    let session_id = SessionId::new("live-sandbox-toggle-session").expect("valid session id");
    let (permission_source, _permission_requests) = ChannelPermissionAdmissionSource::channel(8);
    let permission_policy = CodingPermissionPolicy::for_permission_mode(
        PermissionMode::AlwaysApprove.coding_mode(),
        AutoFallback::Deny.coding_fallback(),
        Some(Arc::new(permission_source) as Arc<dyn merry::permissions::PermissionAdmissionSource>),
    )
    .expect("permission policy");
    let session = build_coding_session_builder(
        HeadlessCodingRuntimeInput {
            session_id: session_id.as_str(),
            root: &workspace,
            provider,
            model: model_name(),
            process_backend: Arc::clone(&live_backend) as Arc<dyn ProcessBackend>,
            extra_tools: Vec::new(),
            automatic_compaction: merry::CompactionConfig::disabled(),
            history_retention: merry::HistoryRetention::default(),
            retry_policy: None,
            context_compaction: None,
            approval_review: None,
            context_window_tokens: None,
            skill_roots: Vec::new(),
            host_path_policy: merry::paths::HostPathPolicy::new(),
            subagents: CodingSubagentsConfig::default(),
            workspace_tool_limits: None,
            workspace_writable: true,
        },
        permission_policy,
        merry::permissions::PermissionReviewRules::default(),
        None,
    )
    .expect("coding session builder")
    .open(state_store, CodingSessionOpenMode::New)
    .await
    .expect("coding session open");
    let InteractiveCodingRun {
        mut stream,
        input,
        control,
        ..
    } = session
        .start_interactive(GenerationConfig::default())
        .await
        .expect("interactive run should start");

    async fn run_turn_to_completion(
        input: &AgentLoopInput,
        stream: &mut InteractiveRunEventStream,
        prompt: &str,
    ) {
        input
            .submit_message(UserMessageInput::text_only(prompt).expect("prompt"))
            .await
            .expect("submit");
        let mut saw_tool_finished = false;
        while let Some(message) = stream.next_message().await.expect("stream yield") {
            match message {
                InteractiveRunMessage::Event(RuntimeEvent::ToolCallFinished { .. }) => {
                    saw_tool_finished = true;
                }
                InteractiveRunMessage::Event(RuntimeEvent::InteractiveRunStateChanged {
                    state: InteractiveRunState::WaitingForInput,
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

    // Turn 1: sandboxed — write outside workspace must be blocked.
    run_turn_to_completion(&input, &mut stream, "turn 1").await;
    assert!(
        !outside_file.exists(),
        "sandboxed workspace mode must block writes outside workspace"
    );

    // Hot-swap to Host mode without exiting or resuming the session.
    let host_session = live_backend
        .replace(
            &workspace,
            ProcessBackendMode::Host,
            ProcessBackendOptions::new(),
        )
        .expect("replace to host");
    control
        .update_settings(InteractiveSettingsUpdate::default().with_process_execution(
            InteractiveProcessExecutionUpdate::new(
                host_session.admission(),
                host_session.runner(),
                host_session.permissioned_factory(),
            ),
        ))
        .await
        .expect("live switch to host should apply");

    // Turn 2: host mode — write outside workspace now succeeds in the same session.
    run_turn_to_completion(&input, &mut stream, "turn 2").await;
    assert_eq!(
        std::fs::read_to_string(&outside_file).expect("host mode should write outside file"),
        "from-host"
    );

    // Hot-swap back to Workspace sandbox without exiting.
    let isolated_session = live_backend
        .replace(
            &workspace,
            ProcessBackendMode::Isolated,
            ProcessBackendOptions::new(),
        )
        .expect("replace back to isolated");
    control
        .update_settings(InteractiveSettingsUpdate::default().with_process_execution(
            InteractiveProcessExecutionUpdate::new(
                isolated_session.admission(),
                isolated_session.runner(),
                isolated_session.permissioned_factory(),
            ),
        ))
        .await
        .expect("live switch back to workspace should apply");

    // Turn 3: sandboxed again — overwrite outside workspace must be blocked again.
    run_turn_to_completion(&input, &mut stream, "turn 3").await;
    assert_eq!(
        std::fs::read_to_string(&outside_file).expect("outside file should remain unchanged"),
        "from-host"
    );

    control.close().await.expect("close session");
}

#[tokio::test]
async fn rename_session_persists_the_name_and_survives_generated_topics() {
    let workspace = tempfile::tempdir().expect("workspace tempdir");
    let sessions = tempfile::tempdir().expect("sessions tempdir");
    let provider = Arc::new(crate::testing::ScriptedProvider::new(Vec::new()));
    let mut session = test_tui_runtime_session(
        workspace.path(),
        sessions.path(),
        "renamed-tui-session",
        provider,
    )
    .await;
    let session_id = session.metadata.session_id.clone();
    let store = TuiSessionStore::new(sessions.path().to_path_buf());

    let saved = session
        .rename_session("  Investigate Ark drop  ".to_owned())
        .await
        .expect("rename should persist");
    assert_eq!(saved, "Investigate Ark drop");

    let written = store
        .read_metadata(&session_id)
        .expect("metadata read")
        .expect("metadata should exist");
    assert_eq!(written.topic.as_deref(), Some("Investigate Ark drop"));

    // A later turn must not replace the chosen name with a generated topic.
    session
        .sync_metadata_on_turn_settled(Some("fallback topic".to_owned()))
        .await;
    assert_eq!(
        session.metadata.topic.as_deref(),
        Some("Investigate Ark drop"),
        "generated topics must not overwrite a renamed session"
    );
    assert_eq!(
        session.session_topic(),
        Some("Investigate Ark drop"),
        "the status bar reads the settled name through session_topic()"
    );

    // `/save` adopts a generated topic; it must not replace the chosen name.
    session
        .save_now()
        .await
        .expect("explicit save should succeed");
    assert_eq!(
        session.metadata.topic.as_deref(),
        Some("Investigate Ark drop"),
        "`/save` must not overwrite a renamed session"
    );

    // The flag lives in `meta.json`, so a resume keeps honouring the rename.
    let written = store
        .read_metadata(&session_id)
        .expect("metadata read")
        .expect("metadata should exist");
    assert!(written.topic_renamed, "the rename flag must survive resume");

    // `/save` and exit both call `apply_generated_topic` before persisting.
    session.apply_generated_topic().await;
    assert_eq!(
        session.metadata.topic.as_deref(),
        Some("Investigate Ark drop"),
        "the save-code path must not overwrite a renamed session"
    );
}

#[tokio::test]
async fn settled_first_turn_exposes_a_generated_topic_to_the_status_bar() {
    let workspace = tempfile::tempdir().expect("workspace tempdir");
    let sessions = tempfile::tempdir().expect("sessions tempdir");
    let provider = Arc::new(crate::testing::ScriptedProvider::new(Vec::new()));
    let mut session = test_tui_runtime_session(
        workspace.path(),
        sessions.path(),
        "untitled-tui-session",
        provider,
    )
    .await;
    assert_eq!(session.session_topic(), None);

    session
        .sync_metadata_on_turn_settled(Some("Investigate Ark drop".to_owned()))
        .await;

    assert_eq!(
        session.session_topic(),
        Some("Investigate Ark drop"),
        "a first turn without a generated topic still exposes the fallback name"
    );
}
