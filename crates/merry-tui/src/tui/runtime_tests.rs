#[path = "runtime_tests/config.rs"]
mod config;
#[path = "runtime_tests/permissions.rs"]
mod permissions;
#[cfg(all(feature = "sandbox", any(target_os = "linux", target_os = "macos")))]
#[path = "runtime_tests/sandbox.rs"]
mod sandbox;
#[path = "runtime_tests/steering_and_exit.rs"]
mod steering_and_exit;
#[path = "runtime_tests/subagent_fractal.rs"]
mod subagent_fractal;

use super::*;
use crate::coding::HeadlessCodingRuntimeInput;
use crate::config::XdgPaths;
use crate::tui::{
    config::{TuiConfig, TuiProcessConfig, TuiProviderConfig},
    preferences::TuiPreferences,
    session_list::TuiSessionStore,
    session_picker::SessionPickerSelection,
};
use merry::coding::{CodingPermissionPolicy, CodingSessionOpenMode, CodingSessionRun};
use merry::providers::{
    FinishReason, GenerationConfig, ModelError, ModelEvent, ModelOutput, ModelProvider,
    ModelResponse,
};

fn text_completed_step(text: &str) -> Vec<Result<ModelEvent, ModelError>> {
    vec![Ok(ModelEvent::Completed {
        response: ModelResponse::new(vec![ModelOutput::text(text)], FinishReason::Stop, None),
    })]
}

async fn open_test_coding_session(
    workspace: &std::path::Path,
    sessions_dir: &std::path::Path,
    session_id: &str,
    provider: Arc<dyn ModelProvider>,
    process_backend: Arc<dyn merry::process::ProcessBackend>,
    permission_source: Arc<ChannelPermissionAdmissionSource>,
) -> (
    TuiSessionStore,
    SessionId,
    merry::coding::CodingSession,
    CodingSessionRun,
) {
    use crate::coding::{CodingSubagentsConfig, build_coding_session_builder_with_memory_root};
    use crate::testing::model_name;

    let session_store = TuiSessionStore::new(sessions_dir.to_path_buf());
    let state_store = session_store.session_state_store();
    let session_id = SessionId::new(session_id).expect("valid session id");
    let permission_policy = CodingPermissionPolicy::for_permission_mode(
        PermissionMode::AlwaysApprove.coding_mode(),
        AutoFallback::Deny.coding_fallback(),
        Some(permission_source as Arc<dyn merry::permissions::PermissionAdmissionSource>),
    )
    .expect("permission policy should build");
    let session = build_coding_session_builder_with_memory_root(
        HeadlessCodingRuntimeInput {
            session_id: session_id.as_str(),
            root: workspace,
            provider,
            model: model_name(),
            process_backend,
            extra_tools: Vec::new(),
            automatic_compaction: merry::CompactionConfig::disabled(),
            history_retention: merry::HistoryRetention::default(),
            retry_policy: None,
            context_compaction: None,
            approval_review: None,
            context_window_tokens: None,
            catalog_context_window: None,
            skill_roots: Vec::new(),
            skill_catalog: None,
            global_instructions: None,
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
    .expect("coding session builder should build")
    .open(state_store, CodingSessionOpenMode::New)
    .await
    .expect("coding session should open");
    let run = session
        .start_session(GenerationConfig::default())
        .await
        .expect("interactive run should start");
    (session_store, session_id, session, run)
}

async fn start_configured_tui_session(
    workspace: &std::path::Path,
    state_dir: &std::path::Path,
    provider: Arc<dyn ModelProvider>,
    process: TuiProcessConfig,
    customize: impl FnOnce(TuiConfig) -> TuiConfig,
    preferences: &TuiPreferences,
) -> TuiRuntimeSession {
    let provider_cfg = TuiProviderConfig::from_provider(provider, crate::testing::model_name());
    let config =
        customize(TuiConfig::new(workspace, state_dir, provider_cfg).with_process(process));
    let session_store = TuiSessionStore::new(state_dir.join("sessions"));
    start_tui_runtime_session_with_config(
        &config,
        session_store,
        SessionPickerSelection::New,
        preferences,
    )
    .await
    .map_err(|_| "start failed")
    .expect("configured TUI session should start")
}

async fn test_tui_runtime_session(
    workspace: &std::path::Path,
    sessions_dir: &std::path::Path,
    session_id: &str,
    provider: Arc<dyn ModelProvider>,
) -> TuiRuntimeSession {
    use crate::testing::FakeProcessRunner;
    use merry::process::{
        AcceptedLocalWorkspaceProcessAdmission, ProcessRunner, ProcessSession,
        StaticPermissionedProcessRunnerFactory,
    };

    let runner: Arc<dyn ProcessRunner> = Arc::new(FakeProcessRunner::succeeding("ok\n"));
    let permissioned_factory = Arc::new(StaticPermissionedProcessRunnerFactory::new(Arc::clone(
        &runner,
    )));
    let live_process_backend = Arc::new(LiveProcessBackend::from_session(
        ProcessSession::from_parts(
            AcceptedLocalWorkspaceProcessAdmission::accept_local_workspace(),
            runner,
            permissioned_factory,
        ),
    ));
    let (permission_source, permission_requests) = ChannelPermissionAdmissionSource::channel(8);
    let permission_source = Arc::new(permission_source);
    let (
        session_store,
        session_id,
        session,
        CodingSessionRun {
            stream,
            input,
            control,
            subagent_activity,
            skills,
        },
    ) = open_test_coding_session(
        workspace,
        sessions_dir,
        session_id,
        provider,
        Arc::clone(&live_process_backend) as Arc<dyn merry::process::ProcessBackend>,
        Arc::clone(&permission_source),
    )
    .await;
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
        active_permission_mode: PermissionMode::AlwaysApprove,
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
            skill_sandbox_rules: Vec::new(),
        }),
        user_shell_process_config: TuiProcessConfig::local(sandbox_mode),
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
    use merry::events::{ProviderName, RuntimeEvent, UserMessageInput};
    use merry::providers::{
        ModelCapabilities, ModelEventStream, ModelProviderFuture, ModelRequest, ModelStreamContext,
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
    use merry::events::{AgentRunState, RuntimeEvent, UserMessageInput};
    use merry::runtime::AgentRunMessage;

    let workspace = tempfile::tempdir().expect("workspace tempdir");
    let sessions = tempfile::tempdir().expect("sessions tempdir");
    let provider = Arc::new(ScriptedProvider::new(vec![text_completed_step("done")]));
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
            AgentRunMessage::Event(RuntimeEvent::AgentRunStateChanged {
                state: AgentRunState::RunningModel,
            }) => {
                saw_running = true;
            }
            AgentRunMessage::Event(RuntimeEvent::AgentRunStateChanged {
                state: AgentRunState::WaitingForInput,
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

#[tokio::test]
async fn configured_session_falls_back_on_invalid_persisted_model_and_applies_role_overrides() {
    use crate::testing::{ScriptedProvider, model_name};
    use crate::tui::preferences::RoleModelOverride;

    let temp = tempfile::tempdir().expect("tempdir");
    let workspace_root = temp.path().join("workspace");
    let state_dir = temp.path().join("state");
    std::fs::create_dir_all(&workspace_root).expect("workspace dir");

    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    // Corrupt persisted primary and role models must warn and fall back rather than bricking startup.
    let corrupt_prefs: TuiPreferences = serde_json::from_value(serde_json::json!({
        "provider_states": { "primary": { "model": "   " } },
        "context_compaction_model": { "provider": "primary", "model": "   " }
    }))
    .expect("corrupt preferences");
    let mut session = start_configured_tui_session(
        &workspace_root,
        &state_dir,
        provider,
        TuiProcessConfig::disabled(),
        |cfg| cfg,
        &corrupt_prefs,
    )
    .await;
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

#[tokio::test]
async fn plan_view_refresh_effect_reloads_external_disk_edits_into_state_and_overlay() {
    use crate::testing::ScriptedProvider;
    use crate::tui::{
        controller::{ControllerEffect, handle_key_action},
        keymap::KeyAction,
        overlay::{Overlay, PaletteCommand},
        plan_controller::{self, PlanEffect},
        projector::TuiProjector,
        render::render_to_text,
        state::TuiState,
        theme::TuiTheme,
    };
    use merry::events::{AgentRunState, RuntimeEvent, ToolName, UserMessageInput};
    use merry::providers::{ModelToolCall, ModelToolCallId, ToolArguments};

    let workspace = tempfile::tempdir().expect("workspace tempdir");
    let sessions = tempfile::tempdir().expect("sessions tempdir");
    let rel_path = ".merry/plans/20261217-160000-tui-refresh.md";
    let disk_path = workspace.path().join(rel_path);
    std::fs::create_dir_all(disk_path.parent().expect("plans dir")).expect("create plans dir");
    std::fs::write(&disk_path, "# TUI Refresh Plan\n\nOriginal body on disk.\n")
        .expect("seed plan file");

    let mut args = serde_json::Map::new();
    args.insert("file_path".to_owned(), serde_json::json!(rel_path));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![Ok(
        ModelEvent::Completed {
            response: ModelResponse::new(
                vec![ModelOutput::tool_call(ModelToolCall::new(
                    ModelToolCallId::new("call-exit-plan").expect("call id"),
                    ToolName::new("exit_plan_mode").expect("tool name"),
                    ToolArguments::new(args),
                ))],
                FinishReason::ToolCalls,
                None,
            ),
        },
    )]]));

    let mut session = test_tui_runtime_session(
        workspace.path(),
        sessions.path(),
        "tui-plan-refresh-disk",
        provider,
    )
    .await;
    let mut state = TuiState::new(
        workspace.path().to_path_buf(),
        "test/model".to_owned(),
        crate::tui::keymap::Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();

    // Drain initial WaitingForInput, then submit a turn that runs exit_plan_mode.
    let timeout = std::time::Duration::from_secs(5);
    let _ = tokio::time::timeout(timeout, session.stream.next_event())
        .await
        .expect("initial event timed out")
        .expect("initial event");
    session
        .submit_message(
            UserMessageInput::text_only("Submit plan").expect("msg"),
            "Submit plan",
        )
        .await
        .expect("submit");
    let mut saw_approval = false;
    tokio::time::timeout(timeout, async {
        while let Some(event) = session.stream.next_event().await.expect("stream event") {
            let is_waiting = matches!(
                event,
                RuntimeEvent::AgentRunStateChanged {
                    state: AgentRunState::WaitingForInput
                }
            );
            if matches!(event, RuntimeEvent::PlanApprovalRequested { .. }) {
                saw_approval = true;
            }
            projector.apply(event, &mut state);
            if saw_approval && is_waiting {
                break;
            }
        }
    })
    .await
    .expect("plan approval turn timed out");
    assert!(saw_approval);
    assert!(matches!(state.overlay(), Some(Overlay::PlanView(_))));

    // Close PlanView and externally edit the workspace plan file on disk.
    state.close_overlay();
    let updated_markdown = "# TUI Refresh Plan\n\nEdited externally on disk!\n";
    std::fs::write(&disk_path, updated_markdown).expect("external disk edit");

    // 1. `/plans` (PaletteCommand::ViewPlans) opens PlanView and emits RefreshPlans.
    assert_eq!(
        plan_controller::palette_effect(PaletteCommand::ViewPlans, &mut state),
        Some(ControllerEffect::Plan(PlanEffect::RefreshPlans))
    );
    assert!(matches!(state.overlay(), Some(Overlay::PlanView(_))));

    // 2. Closing and reopening via Alt+P (`KeyAction::TogglePlan`) also emits RefreshPlans.
    state.close_overlay();
    assert_eq!(
        handle_key_action(KeyAction::TogglePlan, &mut state),
        ControllerEffect::Plan(PlanEffect::RefreshPlans)
    );
    assert!(matches!(state.overlay(), Some(Overlay::PlanView(_))));

    // 3. Dispatching RefreshPlans re-reads disk truth into both PlanUiState and PlanViewOverlay.
    plan_controller::dispatch_effect(PlanEffect::RefreshPlans, &mut session, &mut state).await;
    assert_eq!(state.plan().plans().len(), 1);
    assert_eq!(state.plan().plans()[0].content, updated_markdown);
    let rendered = render_to_text(&state, 100, 24);
    assert!(
        rendered.contains("Edited externally on disk!"),
        "open PlanViewOverlay must render refreshed disk content:\n{rendered}"
    );

    session.control.close().await.expect("close session");
}
