use super::{
    LaunchMode,
    api_tests::{VirtualScreenCapture, final_text_step},
    config::{TuiConfig, TuiProcessConfig, TuiProviderConfig},
    handoff_launch::{
        HandoffLaunchMode, HandoffLaunchSpec, apply_handoff_to_new_session,
        build_handoff_user_message,
    },
    input_history_store::InputHistoryStore,
    keymap::Keymap,
    preferences::TuiPreferences,
    projector::TuiProjector,
    run_with_config,
    runtime::{TuiRuntimeSession, start_tui_runtime_session_with_config},
    session_list::{TuiSessionMetadata, TuiSessionStore},
    session_picker::{SessionPickerEntry, SessionPickerOverlay, SessionPickerSelection},
    state::{TimelineItem, TuiState},
    terminal::TerminalSession,
    theme::TuiTheme,
    virtual_terminal::{VirtualTerminalConfig, VirtualTerminalHandle},
};
use crate::{
    coding::{AutoFallback, PermissionMode},
    config::TuiUiConfig,
    testing::{FakeProcessRunner, ScriptedProvider, model_name},
};
use merry::{
    SessionPreview, SessionPreviewMessage, SessionPreviewRole,
    events::{AgentRunState, RuntimeEvent, SessionId},
    providers::{
        FinishReason, ModelEvent, ModelOutput, ModelResponse, ModelToolCall, ModelToolCallId,
        ToolArguments,
    },
};
use ratatui::{Terminal, backend::TestBackend};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tempfile::TempDir;
use tokio::time::timeout;

fn test_state(workspace: &Path) -> TuiState {
    TuiState::new(
        workspace.to_path_buf(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    )
}

fn direct_tui_config(workspace: &Path, state_dir: &Path, provider: ScriptedProvider) -> TuiConfig {
    let provider_cfg = TuiProviderConfig::from_provider(Arc::new(provider), model_name());
    TuiConfig::new(workspace, state_dir, provider_cfg)
        .without_durable_memory()
        .with_workspace_writable(true)
        .with_mcp_servers(Vec::new())
        .with_ui(TuiUiConfig::default())
        .with_launch_mode(LaunchMode::New)
        .with_permission_mode(PermissionMode::AlwaysApprove)
        .with_auto_fallback(AutoFallback::Deny)
        .with_process(TuiProcessConfig::from_runner(Arc::new(
            FakeProcessRunner::succeeding("ok\n"),
        )))
        .with_skip_workspace_trust(true)
}

async fn start_direct_session(
    workspace: &Path,
    state_dir: &Path,
    provider: ScriptedProvider,
) -> TuiRuntimeSession {
    let config = direct_tui_config(workspace, state_dir, provider);
    let store = TuiSessionStore::new(state_dir.join("sessions"));
    start_tui_runtime_session_with_config(
        &config,
        store,
        SessionPickerSelection::New,
        &TuiPreferences::default(),
    )
    .await
    .map_err(|_| "start failed")
    .expect("direct TUI session starts")
}

fn tool_call_event(
    call_id: &str,
    tool_name: &str,
    args: serde_json::Value,
) -> Vec<Result<ModelEvent, merry::providers::ModelError>> {
    let map = args.as_object().cloned().expect("object");
    let call = ModelToolCall::new(
        ModelToolCallId::new(call_id).expect("call id"),
        merry::events::ToolName::new(tool_name).expect("tool name"),
        ToolArguments::new(map),
    );
    vec![Ok(ModelEvent::Completed {
        response: ModelResponse::new(
            vec![ModelOutput::ToolCall { call }],
            FinishReason::ToolCalls,
            None,
        ),
    })]
}

struct VirtualTuiHandoffHarness {
    _temp: TempDir,
    workspace: PathBuf,
    state_dir: PathBuf,
    capture: VirtualScreenCapture,
    handle: VirtualTerminalHandle,
    run_task: tokio::task::JoinHandle<Result<(), crate::cli_error::CliError>>,
}

impl VirtualTuiHandoffHarness {
    async fn start(
        steps: Vec<Vec<Result<ModelEvent, merry::providers::ModelError>>>,
        permission_mode: PermissionMode,
        seed_plan: Option<(&str, &str)>,
    ) -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        let state_dir = temp.path().join("state");
        fs::create_dir_all(&workspace).expect("workspace dir");
        if let Some((rel, body)) = seed_plan {
            let path = workspace.join(rel);
            fs::create_dir_all(path.parent().expect("parent")).expect("plans dir");
            fs::write(path, body).expect("write plan");
        }
        let config = direct_tui_config(&workspace, &state_dir, ScriptedProvider::new(steps))
            .with_permission_mode(permission_mode);
        let capture = VirtualScreenCapture::default();
        let (mut terminal, handle) =
            TerminalSession::enter_virtual(VirtualTerminalConfig::new(110, 30), capture.sink())
                .expect("enter virtual terminal");
        let run_task = tokio::spawn(async move {
            let result = run_with_config(&mut terminal, config).await;
            drop(terminal);
            result
        });
        capture
            .wait_until_contains("\x1b]7501;state=idle:app=merry\x1b\\")
            .await;
        Self {
            _temp: temp,
            workspace,
            state_dir,
            capture,
            handle,
            run_task,
        }
    }

    fn send(&self, bytes: &[u8]) {
        self.handle.send_input(bytes.to_vec()).expect("send input");
    }

    async fn exit_and_assert_handoff(
        self,
        expected_topic: &str,
    ) -> (TempDir, TuiSessionStore, TuiSessionMetadata) {
        self.send(b"/exit\r");
        timeout(Duration::from_secs(10), self.run_task)
            .await
            .expect("TUI exit timed out")
            .expect("run task joins")
            .expect("run_with_config exits cleanly");
        let store = TuiSessionStore::new(self.state_dir.join("sessions"));
        let sessions = store.all_sessions().expect("list sessions");
        assert_eq!(
            sessions.len(),
            2,
            "expected Session A and Session B: {sessions:?}"
        );
        let parent = sessions
            .iter()
            .find(|m| m.handed_off_from.is_none())
            .expect("Session A exists");
        let child = sessions
            .iter()
            .find(|m| m.handed_off_from.is_some())
            .cloned()
            .expect("Session B carries handed_off_from");
        assert_eq!(child.handed_off_from.as_ref(), Some(&parent.session_id));
        assert_eq!(child.topic.as_deref(), Some(expected_topic));
        (self._temp, store, child)
    }
}

#[tokio::test]
async fn apply_handoff_sets_lineage_clean_topic_skips_history_rereads_disk_folds_and_rolls_back() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let state_dir = temp.path().join("state");
    fs::create_dir_all(workspace.join(".merry/handoffs")).expect("handoffs dir");

    let rel_path =
        ".merry/handoffs/20261217-153000-auth-refactor-session-preview-long-slug-48-chars.md";
    let disk_content = "# Handoff: Auth Refactor\n\nLive disk edit applied before launch.\n";
    fs::write(workspace.join(rel_path), disk_content).expect("write disk handoff");

    let provider = ScriptedProvider::new(vec![final_text_step("Session B executing handoff.")]);
    let mut session = start_direct_session(&workspace, &state_dir, provider.clone()).await;
    let mut state = test_state(&workspace);
    let history_store = InputHistoryStore::for_workspace(&state_dir, &workspace);

    let source_id = SessionId::new("550e8400-e29b-41d4-a716-446655440000").expect("id");
    let spec = HandoffLaunchSpec {
        source_session_id: source_id.clone(),
        source_file: rel_path.to_owned(),
        source_is_workspace_file: true,
        title: "Auth Refactor".to_owned(),
        content: "STALE_IN_MEMORY_CONTENT".to_owned(),
        user_note: Some("Focus on <edge> cases\nfirst".to_owned()),
        launch_mode: HandoffLaunchMode::Orchestrate,
    };

    apply_handoff_to_new_session(&mut session, &mut state, spec.clone())
        .await
        .expect("apply_handoff_to_new_session succeeds");

    // 1. Metadata lineage & custom topic (protected from background auto-topic overwrite).
    assert_eq!(session.metadata.handed_off_from, Some(source_id.clone()));
    assert_eq!(session.metadata.topic.as_deref(), Some("Auth Refactor"));
    assert!(session.metadata.topic_custom);
    session
        .metadata
        .apply_auto_topic("Auto Overwrite Attempt".to_owned());
    assert_eq!(session.metadata.topic.as_deref(), Some("Auth Refactor"));
    assert_eq!(state.session_topic(), Some("Auth Refactor"));
    let persisted = session
        .session_store()
        .read_metadata(&session.metadata.session_id)
        .expect("read meta")
        .expect("meta exists");
    assert_eq!(persisted.handed_off_from, Some(source_id));
    assert_eq!(persisted.topic.as_deref(), Some("Auth Refactor"));

    // 2. Input history untouched; local echo folded.
    assert!(state.input_history_entries().is_empty());
    assert!(history_store.load().await.is_empty());
    let expected_card =
        format!("Handoff · {rel_path} (orchestrate) · Note: Focus on edge cases first");
    assert_eq!(
        state.timeline(),
        &[TimelineItem::User {
            text: expected_card.clone(),
        }]
    );

    // 3. Drive live stream: provider gets live disk edit + QueuedInputAccepted dedups cleanly.
    let mut projector = TuiProjector::default();
    timeout(Duration::from_secs(5), async {
        while let Some(msg) = session.stream.next_message().await.expect("msg") {
            if let merry::coding::AgentRunMessage::Event(event) = msg {
                let done = matches!(
                    event,
                    RuntimeEvent::AgentRunStateChanged {
                        state: AgentRunState::WaitingForInput
                    }
                );
                projector.apply(event, &mut state);
                if done {
                    break;
                }
            }
        }
    })
    .await
    .expect("Session B turn settles");

    let user_items: Vec<&str> = state
        .timeline()
        .iter()
        .filter_map(|item| match item {
            TimelineItem::User { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(user_items, vec![expected_card.as_str()]);

    let first_req_json = serde_json::to_string(&provider.recorded_requests()[0]).expect("json");
    assert!(first_req_json.contains("Live disk edit applied before launch."));
    assert!(!first_req_json.contains("STALE_IN_MEMORY_CONTENT"));

    // 4. Transcript + archived replay produce the exact same folded card.
    let transcript = session.session_transcript().await.expect("transcript");
    let mut resumed_state = test_state(&workspace);
    let mut resume_projector = TuiProjector::default();
    for item in transcript.clone() {
        resume_projector.apply_transcript_item(item, &mut resumed_state);
    }
    assert_eq!(
        resumed_state.timeline()[0],
        TimelineItem::User {
            text: expected_card.clone(),
        }
    );
    let archived = TuiProjector::project_archived_transcript_items(transcript, &resumed_state);
    assert_eq!(
        archived[0],
        TimelineItem::User {
            text: expected_card,
        }
    );

    session.control.close().await.expect("close");
    session.stream.wait_until_closed().await.expect("closed");

    // 5. B4 rollback: failing submit on a closed session rolls back metadata & leaves state clean.
    let mut fail_session =
        start_direct_session(&workspace, &state_dir, ScriptedProvider::new(vec![])).await;
    let mut fail_state = test_state(&workspace);
    fail_session
        .control
        .close()
        .await
        .expect("close before handoff");
    fail_session
        .stream
        .wait_until_closed()
        .await
        .expect("closed");
    assert!(
        apply_handoff_to_new_session(&mut fail_session, &mut fail_state, spec)
            .await
            .is_err()
    );
    assert_eq!(fail_session.metadata.handed_off_from, None);
    assert_eq!(fail_session.metadata.topic, None);
    assert!(!fail_session.metadata.topic_custom);
    assert_eq!(fail_state.session_topic(), None);
}

#[test]
fn resume_session_picker_renders_handoff_lineage_badge_detail_and_folded_preview() {
    let parent_id = SessionId::new("ses-parent-abcdef123456").expect("parent id");
    let child_id = SessionId::new("ses-child-999999").expect("child id");

    let mut meta = TuiSessionMetadata::new(child_id.clone(), "/repo".into(), 1_796_386_400_000);
    meta.topic = Some("Auth Refactor".to_owned());
    meta.model = Some("gpt-5.4".to_owned());
    meta.handed_off_from = Some(parent_id);

    let mut picker = SessionPickerOverlay::new(
        "/repo".into(),
        vec![SessionPickerEntry {
            metadata: meta,
            in_use: false,
        }],
        None,
        true,
    );
    let long_rel = format!(".merry/handoffs/20261217-153000-{}.md", "a".repeat(48));
    let raw_handoff = build_handoff_user_message(
        &HandoffLaunchSpec {
            source_session_id: SessionId::new("550e8400-e29b-41d4-a716-446655440000")
                .expect("uuid id"),
            source_file: long_rel,
            source_is_workspace_file: true,
            title: "Auth Refactor".to_owned(),
            content: "# Auth".to_owned(),
            user_note: None,
            launch_mode: HandoffLaunchMode::Orchestrate,
        },
        "# Auth",
    );
    picker.apply_preview_result(
        child_id,
        Ok(SessionPreview {
            turn_count: 1,
            messages: vec![SessionPreviewMessage {
                role: SessionPreviewRole::User,
                excerpt: raw_handoff.chars().take(160).collect(),
            }],
            compatible: true,
        }),
    );

    let mut term = Terminal::new(TestBackend::new(110, 22)).expect("terminal");
    term.draw(|f| {
        super::session_picker::render_session_picker(
            f,
            f.area(),
            &picker,
            &TuiTheme::default(),
            "🎀 ",
            1_796_386_500_000,
        )
    })
    .expect("draw picker");
    let buf = term.backend().buffer();
    let rendered = (0..22)
        .map(|y| (0..110).map(|x| buf[(x, y)].symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");

    assert!(rendered.contains("↳ handoff"), "{rendered}");
    assert!(
        rendered.contains("Handed off from #ses-parent"),
        "{rendered}"
    );
    assert!(
        rendered.contains("You: Handoff ·")
            && rendered.contains(".merry/handoffs/20261217-153000-")
            && rendered.contains("(orchestrate)")
            && !rendered.contains("<merry_handoff"),
        "{rendered}"
    );
}

#[tokio::test]
async fn virtual_tui_plan_view_approve_and_handoff_end_to_end() {
    let plan_rel = ".merry/plans/20261217-120000-e2e-handoff.md";
    let h = VirtualTuiHandoffHarness::start(
        vec![
            tool_call_event(
                "call-e2e-exit",
                "exit_plan_mode",
                serde_json::json!({ "file_path": plan_rel }),
            ),
            final_text_step("SESSION_B_HANDOFF_EXECUTED"),
        ],
        PermissionMode::AlwaysApprove,
        Some((
            plan_rel,
            "# E2E Handoff Plan\n\n- Implement clean Session B launch.\n",
        )),
    )
    .await;

    h.send(b"/plan draft e2e\r");
    h.capture.wait_until_contains("Approve & Handoff").await;
    h.capture
        .wait_until_contains("state=blocked:kind=permission")
        .await;
    h.send(b"\r");
    h.capture
        .wait_until_contains("SESSION_B_HANDOFF_EXECUTED")
        .await;
    h.capture
        .wait_until_contains("Handoff · .merry/plans/20261217-120000-e2e-handoff.md (orchestrate)")
        .await;
    h.capture
        .wait_until_contains("\x1b]7501;state=done:app=merry\x1b\\")
        .await;

    assert!(!h.workspace.join(".merry/handoffs").exists());
    let (_temp, store, child) = h.exit_and_assert_handoff("E2E Handoff Plan").await;
    let preview = store
        .session_state_store()
        .load_session_preview(&child.session_id, 4)
        .await
        .expect("load preview");
    assert!(
        preview.messages.first().is_some_and(|msg| {
            msg.role == SessionPreviewRole::User && msg.excerpt.starts_with("<merry_handoff ")
        }),
        "unexpected preview messages: {preview:?}"
    );
}

#[tokio::test]
async fn virtual_tui_slash_handoff_distill_preview_and_launch() {
    let distilled_md =
        "# Handoff: Cache Slice\n\n## Objective & Non-Goals\nImplement cache slice.\n";
    let h = VirtualTuiHandoffHarness::start(
        vec![
            final_text_step("SESSION_A_RECON_DONE"),
            final_text_step(distilled_md),
            final_text_step("SESSION_B_SLASH_HANDOFF_DONE"),
        ],
        PermissionMode::AlwaysApprove,
        None,
    )
    .await;

    h.send(b"inspect cache layer\r");
    h.capture.wait_until_contains("SESSION_A_RECON_DONE").await;
    h.capture
        .wait_until_contains("\x1b]7501;state=done:app=merry\x1b\\")
        .await;

    h.send(b"/handoff focus on cache\r");
    h.capture.wait_until_contains("Handoff · Cache Slice").await;
    h.capture.wait_until_contains(".merry/handoffs/").await;
    h.send(b"\r");
    h.capture
        .wait_until_contains("SESSION_B_SLASH_HANDOFF_DONE")
        .await;

    let handoffs: Vec<_> = fs::read_dir(h.workspace.join(".merry/handoffs"))
        .expect("handoffs dir")
        .filter_map(Result::ok)
        .collect();
    assert_eq!(handoffs.len(), 1);
    let _ = h.exit_and_assert_handoff("Cache Slice").await;
}

#[tokio::test]
async fn virtual_tui_verbal_ok_in_plan_view_triggers_permission_confirmed_model_handoff() {
    let plan_rel = ".merry/plans/20261217-160000-model-perm-handoff.md";
    let h = VirtualTuiHandoffHarness::start(
        vec![
            tool_call_event(
                "call-review-1",
                "exit_plan_mode",
                serde_json::json!({ "file_path": plan_rel }),
            ),
            tool_call_event(
                "call-model-handoff",
                "exit_plan_mode",
                serde_json::json!({
                    "action": "approve_and_handoff",
                    "handoff_mode": "orchestrate",
                    "reason": "Clean context after verbal user approval"
                }),
            ),
            final_text_step("SESSION_B_MODEL_HANDOFF_DONE"),
        ],
        PermissionMode::Ask,
        Some((
            plan_rel,
            "# Model Permission Handoff\n\n## Steps\n- Implement via clean session\n",
        )),
    )
    .await;

    h.send(b"/plan design the handoff flow\r");
    h.capture
        .wait_until_contains("Model Permission Handoff")
        .await;
    h.capture
        .wait_until_contains("\x1b]7501;state=blocked:kind=permission:app=merry")
        .await;
    h.send(b"r");
    h.capture.wait_until_contains("Type revision").await;
    h.send(b"ok\r");
    h.capture
        .wait_until_contains("Session handoff approval")
        .await;
    h.send(b"\r");
    h.capture
        .wait_until_contains("SESSION_B_MODEL_HANDOFF_DONE")
        .await;

    let _ = h.exit_and_assert_handoff("Model Permission Handoff").await;
}

#[tokio::test]
async fn virtual_tui_always_approve_handoff_session_launches_session_b_without_popup() {
    let h = VirtualTuiHandoffHarness::start(
        vec![
            tool_call_event(
                "call-ho-session",
                "handoff_session",
                serde_json::json!({
                    "focus": "cache refactor",
                    "launch_mode": "orchestrate",
                    "reason": "User requested autonomous handoff"
                }),
            ),
            final_text_step(
                "# Handoff: Autonomous Cache\n\n## Objective & Non-Goals\n- Ship cache.\n",
            ),
            final_text_step("SESSION_B_AUTONOMOUS_HANDOFF_DONE"),
        ],
        PermissionMode::AlwaysApprove,
        None,
    )
    .await;

    h.send(b"explore and hand off to orchestrate\r");
    h.capture
        .wait_until_contains("SESSION_B_AUTONOMOUS_HANDOFF_DONE")
        .await;

    let _ = h.exit_and_assert_handoff("Autonomous Cache").await;
}
