#[path = "runtime_tests/permissions.rs"]
mod permissions;
#[path = "runtime_tests/steering_and_exit.rs"]
mod steering_and_exit;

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
    let CodingSessionRun {
        stream,
        input,
        control,
        subagent_activity,
        skills,
    } = session
        .start_session(GenerationConfig::default())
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
    use merry::runtime::AgentRunMessage;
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
            AgentRunMessage::Event(RuntimeEvent::ToolCallFinished { .. }) => {
                saw_tool_finished = true;
            }
            AgentRunMessage::Event(RuntimeEvent::AssistantMessageDelta { .. }) => {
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
    use merry::events::{InteractiveRunState, RuntimeEvent, UserMessageInput};
    use merry::providers::{FinishReason, ModelEvent, ModelOutput, ModelResponse};
    use merry::runtime::AgentRunMessage;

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
            AgentRunMessage::Event(RuntimeEvent::InteractiveRunStateChanged {
                state: InteractiveRunState::RunningModel,
            }) => {
                saw_running = true;
            }
            AgentRunMessage::Event(RuntimeEvent::InteractiveRunStateChanged {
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
    use crate::coding::{CodingSubagentsConfig, build_coding_session_builder_with_memory_root};
    use crate::testing::{ScriptedProvider, model_name, process_tool_call};
    use merry::events::{InteractiveRunState, RuntimeEvent, UserMessageInput};
    use merry::process::{ProcessBackend, ProcessBackendMode, ProcessBackendOptions};
    use merry::providers::{FinishReason, ModelEvent, ModelOutput, ModelResponse};
    use merry::runtime::{AgentEventStream, AgentInput, AgentRunMessage};
    use merry::{AgentProcessExecutionUpdate, AgentSettingsUpdate};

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
    let session = build_coding_session_builder_with_memory_root(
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
        None,
    )
    .expect("coding session builder")
    .open(state_store, CodingSessionOpenMode::New)
    .await
    .expect("coding session open");
    let CodingSessionRun {
        mut stream,
        input,
        control,
        ..
    } = session
        .start_session(GenerationConfig::default())
        .await
        .expect("interactive run should start");

    async fn run_turn_to_completion(
        input: &AgentInput,
        stream: &mut AgentEventStream,
        prompt: &str,
    ) {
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
                AgentRunMessage::Event(RuntimeEvent::InteractiveRunStateChanged {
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
        .update_settings(AgentSettingsUpdate::default().with_process_execution(
            AgentProcessExecutionUpdate::new(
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
        .update_settings(AgentSettingsUpdate::default().with_process_execution(
            AgentProcessExecutionUpdate::new(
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
async fn configured_session_falls_back_on_invalid_persisted_model_and_applies_role_overrides() {
    use crate::testing::{ScriptedProvider, model_name};
    use crate::tui::{
        config::{TuiConfig, TuiProcessConfig, TuiProviderConfig},
        preferences::{RoleModelOverride, TuiPreferences},
        session_list::TuiSessionStore,
        session_picker::SessionPickerSelection,
    };

    let temp = tempfile::tempdir().expect("tempdir");
    let workspace_root = temp.path().join("workspace");
    let state_dir = temp.path().join("state");
    std::fs::create_dir_all(&workspace_root).expect("workspace dir");

    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let provider_cfg = TuiProviderConfig::from_provider(provider, model_name());
    let config = TuiConfig::new(&workspace_root, &state_dir, provider_cfg)
        .with_process(TuiProcessConfig::disabled());

    // Corrupt persisted primary and role models must warn and fall back rather than bricking startup.
    let corrupt_prefs: TuiPreferences = serde_json::from_value(serde_json::json!({
        "provider_states": { "primary": { "model": "   " } },
        "context_compaction_model": { "provider": "primary", "model": "   " }
    }))
    .expect("corrupt preferences");
    let session_store = TuiSessionStore::new(state_dir.join("sessions"));
    let mut session = start_tui_runtime_session_with_config(
        &config,
        session_store,
        SessionPickerSelection::New,
        &corrupt_prefs,
    )
    .await
    .map_err(|_| "start failed")
    .expect("corrupt persisted model must fall back to configured primary model");
    assert_eq!(session.model_label, model_name().as_str());

    // Valid primary and role model overrides apply live.
    let mut valid_prefs = TuiPreferences::default();
    valid_prefs
        .set_model_for_provider("primary", Some("gpt-live-override"))
        .expect("valid primary model");
    valid_prefs.context_compaction_model = Some(RoleModelOverride {
        provider: Some("primary".to_owned()),
        model: Some("gpt-compact-role".to_owned()),
        reasoning_effort: None,
    });
    valid_prefs.approval_review_model = Some(RoleModelOverride {
        provider: Some("primary".to_owned()),
        model: Some("gpt-review-role".to_owned()),
        reasoning_effort: None,
    });
    session
        .apply_preferences(&valid_prefs)
        .await
        .expect("valid primary and role overrides must apply cleanly");
    assert_eq!(session.model_label, "gpt-live-override");

    session.stream.request_cancel();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        session.stream.wait_until_closed(),
    )
    .await
    .expect("close must not hang")
    .expect("clean close");
}
