use super::*;
use crate::config::XdgPaths;
use merry::providers::GenerationConfig;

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
    let model = merry::providers::ModelName::new("gpt-test").unwrap();
    preferences
        .set_reasoning_effort_for_model(
            "compat",
            "gpt-test",
            Some(merry::providers::ReasoningEffort::new("high").unwrap()),
        )
        .expect("reasoning preference should be valid");

    let generation = generation_config_with_preferences(Some(&config), &model, &preferences, None)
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
    let alt_model = merry::providers::ModelName::new("alt-model").unwrap();

    let generation =
        generation_config_with_preferences(Some(&config), &alt_model, &preferences, None)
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

    assert_eq!(
        config
            .effective_provider_tier("alt")
            .expect("alt tier lookup"),
        None
    );
    assert_eq!(
        config.effective_provider_tier("compat").unwrap(),
        Some("priority")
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
            catalog_context_window: None,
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

    let sandbox_mode = if merry::process::probe_workspace_sandbox().is_ok() {
        SandboxMode::Workspace
    } else {
        SandboxMode::Off
    };

    TuiRuntimeSession {
        workspace_root: workspace.to_path_buf(),
        workspace_writable: true,
        state_dir: sessions_dir.to_path_buf(),
        denied_secret_paths: Vec::new(),
        skip_workspace_trust: false,
        model_label: "test-model".to_owned(),
        reasoning_effort_label: None,
        context_window_tokens: None,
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
        flag_overrides: TuiFlagOverrides::default(),
        configured_sandbox_mode: sandbox_mode,
        configured_permission_mode: PermissionMode::AlwaysApprove,
        configured_auto_fallback: AutoFallback::Deny,
        provider_source: TuiProviderSource::CliConfig(Box::new(
            MerryConfig::load_optional_from_text(
                Some(""),
                &XdgPaths::from_parts(workspace.to_path_buf(), None, None),
            )
            .expect("empty config should parse")
            .expect("empty config should exist"),
        )),
        local_process: Some(LocalProcessController::CliConfig {
            live_process_backend,
            active_sandbox: ActiveSandboxSnapshot::from_effective(
                sandbox_mode,
                &TuiPermissionPreferences::default(),
            ),
            sandbox_config_dirty: false,
        }),
        host_path_policy: merry::paths::HostPathPolicy::new(),
        workspace_permissions_store:
            crate::workspace_permissions::WorkspacePermissionsStore::in_state_dir(sessions_dir),
        workspace_permissions: crate::workspace_permissions::WorkspacePermissions::default(),
        last_applied_preferences: TuiPreferences::default(),
        permission_source,
        permission_requests,
        pending_permission_reviews: VecDeque::new(),
        siwc_pool: SiwcStorePool::new(),
        model_cards: Arc::new(merry_app::model_cards::ModelCardRegistry::empty()),
        xdg_paths: None,
        active_provider_alias: "test".to_owned(),
        active_provider_capabilities: None,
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

#[tokio::test]
async fn renamed_session_topic_survives_turn_settlement_and_save() {
    use crate::testing::ScriptedProvider;
    use merry::coding::InteractiveRunMessage;
    use merry::events::{InteractiveRunState, RuntimeEvent, UserMessageInput};
    use merry::providers::{FinishReason, ModelEvent, ModelOutput, ModelResponse};

    let workspace = tempfile::tempdir().expect("workspace tempdir");
    let sessions = tempfile::tempdir().expect("sessions tempdir");
    let provider = Arc::new(ScriptedProvider::new(vec![vec![Ok(
        ModelEvent::Completed {
            response: ModelResponse::new(vec![ModelOutput::text("done")], FinishReason::Stop, None),
        },
    )]]));
    let mut session = test_tui_runtime_session(
        workspace.path(),
        sessions.path(),
        "renamed-runtime-session",
        provider,
    )
    .await;
    let session_id = session.metadata.session_id.clone();
    let store = TuiSessionStore::new(sessions.path().to_path_buf());

    let updated = session
        .rename_topic(Some("User Pinned Title".to_owned()))
        .await
        .expect("rename before first message succeeds");
    assert_eq!(updated.as_deref(), Some("User Pinned Title"));
    assert!(session.metadata.topic_custom);

    session
        .submit_message(
            UserMessageInput::text_only("first user message").expect("valid input"),
            "first user message",
        )
        .await
        .expect("submit succeeds");
    let mut saw_running = false;
    while let Some(message) = session.stream.next_message().await.expect("stream yields") {
        match message {
            InteractiveRunMessage::Event(RuntimeEvent::InteractiveRunStateChanged {
                state: InteractiveRunState::RunningModel,
            }) => {
                saw_running = true;
            }
            InteractiveRunMessage::Event(RuntimeEvent::InteractiveRunStateChanged {
                state: InteractiveRunState::WaitingForInput,
            }) if saw_running => {
                break;
            }
            _ => {}
        }
    }
    session
        .sync_metadata_on_turn_settled(Some("fallback user message".to_owned()))
        .await;
    session.save_now().await.expect("save succeeds");

    let persisted = store
        .read_metadata(&session_id)
        .expect("metadata reads")
        .expect("metadata exists");
    assert_eq!(persisted.topic.as_deref(), Some("User Pinned Title"));
    assert!(persisted.topic_custom);
}

#[cfg(all(feature = "sandbox", any(target_os = "linux", target_os = "macos")))]
#[tokio::test]
async fn live_sandbox_update_switches_between_workspace_and_host_without_restart() {
    use crate::coding::CodingSubagentsConfig;
    use crate::testing::{ScriptedProvider, model_name, process_tool_call};
    use merry::coding::{InteractiveProcessExecutionUpdate, InteractiveRunMessage};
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
            catalog_context_window: None,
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
async fn allow_workspace_persists_to_state_dir_with_0600_hot_reloads_and_deletes_cleanly() {
    use crate::permission_prompt::PermissionOptionAction;
    use crate::workspace_permissions::WorkspacePathAccess;
    use merry::events::{PendingToolCall, ToolCallArguments, ToolCallId, ToolName};
    use merry::permissions::{
        ApprovalScope, CapabilityPolicy, PermissionAdmissionContext, PermissionAdmissionDecision,
        PermissionAdmissionSource, parse_permission_request,
    };
    use tokio_util::sync::CancellationToken;

    let fixture = tempfile::tempdir().expect("fixture tempdir");
    let workspace = fixture.path().join("workspace");
    let state_dir = fixture.path().join("state");
    let external = fixture.path().join("external");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    std::fs::create_dir_all(&state_dir).expect("state dir");
    std::fs::create_dir_all(&external).expect("external dir");
    let external_file = external.join("shared.txt");
    std::fs::write(&external_file, "hello\n").expect("seed external");

    let provider = Arc::new(crate::testing::ScriptedProvider::new(Vec::new()));
    let mut session = test_tui_runtime_session(
        &workspace,
        &state_dir,
        "workspace-persist-tui-session",
        provider,
    )
    .await;

    let request = parse_permission_request(&PendingToolCall::new(
        ToolCallId::new("call-ws-persist").expect("call id"),
        ToolName::new("request_permissions").expect("tool name"),
        ToolCallArguments::try_from(serde_json::json!({
            "requested": {
                "network": true,
                "paths": [{ "path": external_file.display().to_string(), "access": "ro" }]
            },
            "for_action": { "command": "curl https://docs.rs", "cwd": "." }
        }))
        .expect("valid args"),
    ))
    .expect("valid permission request");

    let source = Arc::clone(&session.permission_source);
    let review_task = tokio::spawn(async move {
        source
            .review(
                request,
                PermissionAdmissionContext::new(CancellationToken::new()),
            )
            .await
    });

    let review_request = session
        .permission_requests
        .recv()
        .await
        .expect("review request should arrive");
    let view = session
        .enqueue_permission_review(review_request)
        .expect("review overlay view");
    assert!(view.allows_workspace_persistence);

    let outcome = session
        .resolve_permission_review(
            &view.approval_id,
            PermissionOptionAction::AllowWorkspace,
            Some("Allow docs lookup for this repo".to_owned()),
        )
        .await
        .expect("resolve allow workspace");
    assert!(
        outcome.warning.is_none(),
        "unexpected warning: {:?}",
        outcome.warning
    );

    // Settled decision uses Once (no duplicate session grant) and clears note from session guidance.
    match review_task
        .await
        .expect("join review")
        .expect("review resolved")
    {
        PermissionAdmissionDecision::Approved(review) => {
            assert_eq!(review.approval_scope(), ApprovalScope::Once);
            assert_eq!(review.user_note(), None);
        }
        other => panic!("expected approval, got {other:?}"),
    }

    // Zero files written into project workspace; permissions stored in XDG state dir with 0o600.
    assert_eq!(
        std::fs::read_dir(&workspace)
            .expect("read workspace")
            .count(),
        0,
        "workspace directory must remain completely untouched"
    );
    let perms_file = state_dir.join("workspace-permissions.json");
    assert!(
        perms_file.exists(),
        "workspace-permissions.json must be written"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&perms_file)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "workspace-permissions.json must be 0o600");
    }

    // In-memory state hot-reloaded immediately.
    let saved = session.saved_workspace_permissions().clone();
    assert_eq!(saved.network, Some(CapabilityPolicy::Allow));
    assert_eq!(saved.extra_paths.len(), 1);
    assert_eq!(saved.extra_paths[0].access, WorkspacePathAccess::Ro);
    assert_eq!(
        saved.review_notes,
        vec!["Allow docs lookup for this repo".to_owned()]
    );

    // Deleting each saved rule updates disk and live state cleanly.
    let saved_path = saved.extra_paths[0].path.clone();
    session
        .clear_saved_workspace_network()
        .await
        .expect("clear network");
    session
        .remove_saved_workspace_extra_path(&saved_path)
        .await
        .expect("remove extra path");
    session
        .remove_saved_workspace_review_note("Allow docs lookup for this repo")
        .await
        .expect("remove review note");
    assert!(session.saved_workspace_permissions().is_empty());

    // When process execution is externally managed (`local_process: None`),
    // workspace persistence is hidden from the approval modal presentation and
    // resolving `AllowWorkspace` falls back to `ApprovalScope::Session` so the
    // active session does not lose the grant.
    session.local_process = None;
    assert!(
        !session
            .permission_review_presentation()
            .can_persist_workspace
    );
    let ext_req = parse_permission_request(&PendingToolCall::new(
        ToolCallId::new("call-ws-ext").expect("call id"),
        ToolName::new("request_permissions").expect("tool name"),
        ToolCallArguments::try_from(serde_json::json!({
            "requested": { "network": true },
            "for_action": { "command": "curl https://docs.rs", "cwd": "." }
        }))
        .expect("valid args"),
    ))
    .expect("valid permission request");
    let source = Arc::clone(&session.permission_source);
    let ext_review_task = tokio::spawn(async move {
        source
            .review(
                ext_req,
                PermissionAdmissionContext::new(CancellationToken::new()),
            )
            .await
    });
    let ext_review_request = session
        .permission_requests
        .recv()
        .await
        .expect("external review request");
    let ext_view = session
        .enqueue_permission_review(ext_review_request)
        .expect("external review view");
    assert!(!ext_view.allows_workspace_persistence);
    let ext_outcome = session
        .resolve_permission_review(
            &ext_view.approval_id,
            PermissionOptionAction::AllowWorkspace,
            None,
        )
        .await
        .expect("resolve without local process");
    assert!(ext_outcome.warning.is_none());
    match ext_review_task
        .await
        .expect("join ext review")
        .expect("ext review resolved")
    {
        PermissionAdmissionDecision::Approved(review) => {
            assert_eq!(review.approval_scope(), ApprovalScope::Session);
        }
        other => panic!("expected session approval fallback, got {other:?}"),
    }

    session.control.close().await.expect("close session");
}

#[tokio::test]
async fn surgical_hot_reload_preserves_unrelated_grants_and_off_to_workspace_checks_trust() {
    use merry::events::{PendingToolCall, ToolCallArguments, ToolCallId, ToolName};
    use merry::permissions::{ApprovalScope, parse_permission_request};
    use merry::process::{PermissionedProcessRunnerFactory, ProcessBackend};

    let workspace = tempfile::tempdir().expect("workspace tempdir");
    let sessions = tempfile::tempdir().expect("sessions tempdir");
    let provider_cfg = TuiProviderConfig::from_provider(
        Arc::new(crate::testing::ScriptedProvider::new(Vec::new())),
        merry::providers::ModelName::new("test-model").expect("model"),
    );
    let config = crate::TuiConfig::new(workspace.path(), sessions.path(), provider_cfg)
        .with_process(crate::TuiProcessConfig::local(SandboxMode::Off))
        .with_permission_mode(PermissionMode::AlwaysApprove)
        .with_skip_workspace_trust(false);
    let session_store = TuiSessionStore::new(sessions.path().join("sessions"));
    let mut session = start_tui_runtime_session_with_config(
        &config,
        session_store,
        SessionPickerSelection::New,
        &TuiPreferences::default(),
    )
    .await
    .map_err(|_| "start failed")
    .expect("local TUI session starts");

    let live_backend = match session.local_process.as_ref() {
        Some(LocalProcessController::Direct {
            live_process_backend,
            ..
        }) => Arc::clone(live_process_backend),
        _ => panic!("expected Direct local process controller"),
    };

    // Seed an external domain session grant + ssh_agent session grant via live backend's session.
    let backend_session = live_backend.new_session();
    let perms = backend_session
        .session_permissions()
        .expect("session permissions");
    perms
        .retain_domain_grants(["docs.rs".to_owned()])
        .expect("retain domain grant");
    let ssh_req = parse_permission_request(&PendingToolCall::new(
        ToolCallId::new("call-ssh-tui").expect("call id"),
        ToolName::new("request_permissions").expect("tool name"),
        ToolCallArguments::try_from(serde_json::json!({
            "requested": { "host_integrations": ["ssh-agent"] },
            "for_action": { "command": "ssh-add -l", "cwd": null }
        }))
        .expect("args"),
    ))
    .expect("ssh req");
    struct AcceptAllFactory(Arc<dyn merry::process::ProcessRunner>);
    impl merry::process::PermissionedProcessRunnerFactory for AcceptAllFactory {
        fn runner_for(
            &self,
            _request: &merry::permissions::PermissionRequest,
        ) -> Arc<dyn merry::process::ProcessRunner> {
            Arc::clone(&self.0)
        }
    }
    let _ = perms
        .clone()
        .with_factory(AcceptAllFactory(backend_session.runner()))
        .runner_for_decision(&ssh_req, ApprovalScope::Session);
    assert_eq!(session.active_permission_grants().grants().len(), 2);

    // 1. Toggling ssh_agent to Deny surgically revokes ONLY ssh_agent, preserving the path grant.
    let mut deny_ssh = TuiPreferences::default();
    deny_ssh.permissions.ssh_agent = Some(merry::permissions::CapabilityPolicy::Deny);
    let outcome = session
        .apply_preferences(&deny_ssh)
        .await
        .expect("apply ssh_agent=deny");
    assert!(outcome.notice.is_none());
    let grants = session.active_permission_grants();
    assert_eq!(
        grants.grants().len(),
        1,
        "unrelated external path grant must survive ssh_agent=deny toggle"
    );
    assert!(matches!(
        grants.grants()[0].kind(),
        merry::permissions::SessionPermissionGrantKind::NetworkDomain(d) if d == "docs.rs"
    ));

    // 2. Deleting a saved ReviewNote updates review notes without clearing remaining session grants.
    session
        .workspace_permissions_store
        .mutate_for_workspace(workspace.path(), |entry| {
            entry.add_review_note("Keep this session grant intact")?;
            Ok(())
        })
        .expect("seed review note");
    session
        .remove_saved_workspace_review_note("Keep this session grant intact")
        .await
        .expect("remove review note");
    assert!(
        session
            .saved_workspace_permissions()
            .review_notes
            .is_empty()
    );
    assert_eq!(
        session.active_permission_grants().grants().len(),
        1,
        "deleting a saved review note must not wipe session grants"
    );

    // 3. Switching off -> workspace on an untrusted directory enters workspace (ro) with a notice,
    //    and trust_workspace_read_write() promotes it live and persists workspace-trust.json.
    if merry::process::probe_workspace_sandbox().is_ok() {
        let mut to_workspace = deny_ssh.clone();
        to_workspace.permissions.sandbox = Some(SandboxMode::Workspace);
        let ws_outcome = session
            .apply_preferences(&to_workspace)
            .await
            .expect("switch off -> workspace");
        assert!(
            session.is_workspace_read_only_sandbox(),
            "untrusted directory must enter workspace (ro) on off -> workspace"
        );
        assert!(
            ws_outcome
                .notice
                .as_deref()
                .is_some_and(|n| n.contains("read-only")),
            "untrusted off -> workspace must emit read-only notice: {ws_outcome:?}"
        );
        assert!(
            !backend_session
                .live_policy_handle(workspace.path(), true)
                .workspace_writable(),
            "live policy must reflect read-only workspace"
        );

        session
            .trust_workspace_read_write()
            .await
            .expect("promote workspace trust to rw");
        assert!(
            !session.is_workspace_read_only_sandbox(),
            "trust promotion must flip workspace to rw live"
        );
        assert!(
            backend_session
                .live_policy_handle(workspace.path(), true)
                .workspace_writable(),
            "live policy must reflect rw workspace after trust promotion"
        );
        let (_, stored_trust) = crate::workspace_trust::lookup_stored_trust_async(
            workspace.path().to_path_buf(),
            sessions.path().to_path_buf(),
        )
        .await
        .expect("lookup trust");
        assert_eq!(
            stored_trust,
            Some(crate::workspace_trust::TrustWorkspace::Yes)
        );
    }

    session.control.close().await.expect("close session");
}
