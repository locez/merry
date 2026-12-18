use crate::tui::{
    keymap::Keymap,
    projector::TuiProjector,
    render::render_to_text,
    state::{TimelineItem, TuiState},
    tests::{pending_call_with_args, source},
    theme::TuiTheme,
};
use merry::events::SessionTranscriptItem;
use merry::events::{
    ErrorInfo, QueuedInputView, RuntimeEvent, ToolCallId, ToolCallResult, ToolOutput,
};
use serde_json::json;

#[test]
fn projector_renders_assistant_text_as_primary_timeline_item() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::AssistantMessage {
            text: "hello from assistant".to_owned(),
            source: source(),
        },
        &mut state,
    );

    assert_eq!(
        state.timeline(),
        &[TimelineItem::Assistant {
            text: "hello from assistant".to_owned()
        }]
    );
}

#[test]
fn projector_rebuilds_resume_transcript_history() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    )
    .with_successful_command_output(true);
    let mut projector = TuiProjector::default();
    let call = pending_call_with_args("call-read", "read_file", json!({"path": "hello_world.py"}));
    let result = ToolCallResult::succeeded(call.id().clone());

    projector.apply_transcript_item(
        SessionTranscriptItem::UserMessage {
            text: "看看 hello_world.py".to_owned(),
            images: Vec::new(),
        },
        &mut state,
    );
    projector.apply_transcript_item(
        SessionTranscriptItem::AssistantText {
            text: "我先读一下文件。".to_owned(),
        },
        &mut state,
    );
    projector.apply_transcript_item(SessionTranscriptItem::ToolCall { call }, &mut state);
    projector.apply_transcript_item(
        SessionTranscriptItem::ToolResult {
            call_id: ToolCallId::new("call-read").expect("valid call id"),
            result,
            output: Some(ToolOutput::Json {
                json: json!({
                    "ok": true,
                    "tool": "read_file",
                    "path": "hello_world.py",
                    "content": "print('hi')\n",
                    "bytes": 12,
                    "truncated": false
                })
                .to_string(),
            }),
        },
        &mut state,
    );

    assert!(matches!(
        &state.timeline()[0],
        TimelineItem::User { text } if text == "看看 hello_world.py"
    ));
    assert!(matches!(
        &state.timeline()[1],
        TimelineItem::Assistant { text } if text == "我先读一下文件。"
    ));
    let collapsed = render_to_text(&state, 120, 24);
    assert!(collapsed.contains("Read    hello_world.py"), "{collapsed}");
    assert!(!collapsed.contains("read_file path="), "{collapsed}");
    assert!(collapsed.contains('▸'), "{collapsed}");
    assert!(!collapsed.contains("print('hi')"), "{collapsed}");
    state.toggle_command_expanded(2);
    let rendered = render_to_text(&state, 120, 24);
    assert!(rendered.contains("print('hi')"));
}

#[test]
fn projector_updates_streaming_assistant_delta_until_final_message() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::AssistantMessageDelta {
            delta: "hel".to_owned(),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::AssistantMessageDelta {
            delta: "lo".to_owned(),
            source: source(),
        },
        &mut state,
    );

    assert_eq!(
        state.timeline(),
        [TimelineItem::Assistant {
            text: "hello".to_owned()
        }]
    );

    projector.apply(
        RuntimeEvent::AssistantMessage {
            text: "hello final".to_owned(),
            source: source(),
        },
        &mut state,
    );

    assert_eq!(
        state.timeline(),
        [TimelineItem::Assistant {
            text: "hello final".to_owned()
        }]
    );
}

#[test]
fn projector_resets_streaming_assistant_after_terminal_error() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::AssistantMessageDelta {
            delta: "partial".to_owned(),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::RunFailed {
            diagnostic: ErrorInfo::new("model_protocol", "stream failed").unwrap(),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::AssistantMessageDelta {
            delta: "fresh".to_owned(),
            source: source(),
        },
        &mut state,
    );

    assert_eq!(
        state.timeline(),
        [
            TimelineItem::Assistant {
                text: "partial".to_owned()
            },
            TimelineItem::Diagnostic {
                title: "model_protocol".to_owned(),
                body: "stream failed".to_owned()
            },
            TimelineItem::Assistant {
                text: "fresh".to_owned()
            }
        ]
    );
}

#[test]
fn projector_discards_streaming_assistant_on_model_retry_scheduled() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::AssistantMessageDelta {
            delta: "板框是 1 条闭合折线 (layer 11) 。算尺寸。".to_owned(),
            source: source(),
        },
        &mut state,
    );
    assert_eq!(state.timeline().len(), 1);

    projector.apply(
        RuntimeEvent::ModelRetryScheduled {
            attempt: 1,
            next_attempt: 2,
            max_attempts: 3,
            delay_ms: 200,
            error_kind: "invalid_tool_call".to_owned(),
            source: source(),
        },
        &mut state,
    );
    assert!(
        state.timeline().is_empty(),
        "partial commentary from a retried attempt must be discarded before the next attempt"
    );

    projector.apply(
        RuntimeEvent::AssistantMessageDelta {
            delta: "重试后的回复".to_owned(),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::AssistantMessage {
            text: "重试后的回复".to_owned(),
            source: source(),
        },
        &mut state,
    );

    assert_eq!(
        state.timeline(),
        [TimelineItem::Assistant {
            text: "重试后的回复".to_owned()
        }]
    );
}

#[test]
fn projector_replaces_compaction_progress_with_a_durable_timeline_trace() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::CompactionStarted { source: source() },
        &mut state,
    );
    assert_eq!(
        state.timeline(),
        [TimelineItem::Muted {
            title: "Compacting".to_owned(),
            detail: "preparing checkpoint".to_owned(),
        }]
    );

    projector.apply(
        RuntimeEvent::CompactionCompleted {
            checkpoint_id: "checkpoint-session-42".to_owned(),
            covered_history_item_count: 48,
            source: source(),
        },
        &mut state,
    );

    assert_eq!(
        state.timeline(),
        [TimelineItem::Muted {
            title: "Compacted".to_owned(),
            detail: "48 history items · checkpoint-session-42".to_owned(),
        }]
    );
}

#[test]
fn projector_replaces_compaction_progress_with_failure() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::CompactionStarted { source: source() },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::RunFailed {
            diagnostic: ErrorInfo::new(
                "auto_compaction",
                "OpenAI Responses request to host api.example.test:443 returned HTTP 400 (type: invalid_request_error) (code: invalid_json_schema) (param: text.format.schema) (server error: Invalid schema for response_format 'compacted_checkpoint_candidate': Missing 'rationale'.)",
            )
            .unwrap(),
            source: source(),
        },
        &mut state,
    );

    assert_eq!(
        state.timeline(),
        [TimelineItem::Diagnostic {
            title: "compaction failed".to_owned(),
            body: "OpenAI Responses request to host api.example.test:443 returned HTTP 400 (type: invalid_request_error) (code: invalid_json_schema) (param: text.format.schema) (server error: Invalid schema for response_format 'compacted_checkpoint_candidate': Missing 'rationale'.)".to_owned(),
        }]
    );
    let rendered = render_to_text(&state, 120, 10);
    assert!(rendered.contains("HTTP 400"));
    assert!(rendered.contains("api.example.test:443"));
    assert!(rendered.contains("invalid_json_schema"));
    assert!(rendered.contains("Missing 'rationale'."));
}

#[test]
fn projector_replaces_compaction_progress_with_cancellation() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::CompactionStarted { source: source() },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::RunCancelled {
            diagnostic: ErrorInfo::new("run_cancelled", "cancelled by user").unwrap(),
            source: source(),
        },
        &mut state,
    );

    assert_eq!(
        state.timeline(),
        [TimelineItem::Muted {
            title: "Compaction cancelled".to_owned(),
            detail: "cancelled by user".to_owned(),
        }]
    );
}

#[test]
fn projector_projects_accepted_user_input_into_timeline() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::QueuedInputAccepted {
            inputs: vec![QueuedInputView {
                id: 1,
                text: "查一下 baidu.com".to_owned(),
                position: 0,
            }],
        },
        &mut state,
    );

    assert_eq!(
        state.timeline(),
        &[TimelineItem::User {
            text: "查一下 baidu.com".to_owned(),
        }]
    );
}

#[test]
fn projector_confirms_local_echo_without_duplicate_user_line() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();

    state.push_local_user_echo("same".to_owned());
    state.push_local_user_echo("same".to_owned());
    projector.apply(
        RuntimeEvent::QueuedInputAccepted {
            inputs: vec![QueuedInputView {
                id: 1,
                text: "same".to_owned(),
                position: 0,
            }],
        },
        &mut state,
    );

    assert_eq!(
        state.timeline(),
        &[
            TimelineItem::User {
                text: "same".to_owned(),
            },
            TimelineItem::User {
                text: "same".to_owned(),
            },
        ]
    );
}

#[test]
fn projector_finishes_replayed_reasoning_so_resumed_thoughts_are_foldable() {
    let mut state = TuiState::new(
        "/repo".into(),
        "deepseek-reasoner".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();

    projector.apply_transcript_item(
        SessionTranscriptItem::UserMessage {
            text: "Explain the bug".to_owned(),
            images: Vec::new(),
        },
        &mut state,
    );
    projector.apply_transcript_item(
        SessionTranscriptItem::AssistantReasoning {
            text: "Check the transcript projection order.".to_owned(),
        },
        &mut state,
    );
    projector.apply_transcript_item(
        SessionTranscriptItem::AssistantText {
            text: "The projection order is fixed.".to_owned(),
        },
        &mut state,
    );

    assert!(matches!(
        &state.timeline()[1],
        TimelineItem::Thinking {
            text,
            elapsed: Some(_),
            expanded: false,
            ..
        } if text == "Check the transcript projection order."
    ));
    let collapsed = render_to_text(&state, 100, 20);
    assert!(collapsed.contains("Thought for"), "{collapsed}");
    assert!(!collapsed.contains("Thinking…"), "{collapsed}");
    assert!(
        !collapsed.contains("Check the transcript projection order."),
        "{collapsed}"
    );

    state.toggle_thinking_expanded(1);
    let expanded = render_to_text(&state, 100, 20);
    assert!(
        expanded.contains("Check the transcript projection order."),
        "{expanded}"
    );
}

#[test]
fn projector_discards_blank_streaming_assistant_delta_when_tool_starts() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::AssistantMessageDelta {
            delta: "\n\n".to_owned(),
            source: source(),
        },
        &mut state,
    );
    assert_eq!(state.timeline().len(), 1);

    let call = pending_call_with_args("call-read", "read_file", json!({"path": "Cargo.toml"}));
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call,
            source: source(),
        },
        &mut state,
    );

    assert_eq!(state.timeline().len(), 1);
    assert!(
        !matches!(state.timeline()[0], TimelineItem::Assistant { .. }),
        "blank pre-tool delta must not leave an empty assistant timeline item"
    );
}

#[test]
fn projector_renders_retry_and_quota_wait_countdowns_and_clears_on_recovery() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();
    projector.apply(
        RuntimeEvent::AgentRunStateChanged {
            state: merry::events::AgentRunState::RunningModel,
        },
        &mut state,
    );

    // 1. Standard transient retry countdown -> attempt started -> cleared on delta.
    projector.apply(
        RuntimeEvent::ModelRetryScheduled {
            attempt: 1,
            next_attempt: 2,
            max_attempts: 6,
            delay_ms: 4_000,
            error_kind: "unavailable".to_owned(),
            source: source(),
        },
        &mut state,
    );
    let retry_start = state
        .active_model_retry()
        .expect("retry state should be active")
        .scheduled_at;
    assert_eq!(
        state.active_phase_status_label_at(retry_start),
        "Retrying (2/6 · transient error) in 4s"
    );
    assert_eq!(
        state.active_phase_status_label_at(retry_start + std::time::Duration::from_secs(2)),
        "Retrying (2/6 · transient error) in 2s"
    );

    projector.apply(
        RuntimeEvent::ModelRetryAttemptStarted {
            attempt: 2,
            max_attempts: 6,
            source: source(),
        },
        &mut state,
    );
    assert_eq!(
        state.active_phase_status_label_at(retry_start + std::time::Duration::from_secs(4)),
        "Retrying (2/6)…"
    );

    projector.apply(
        RuntimeEvent::AssistantMessageDelta {
            delta: "Recovered".to_owned(),
            source: source(),
        },
        &mut state,
    );
    assert!(state.active_model_retry().is_none());

    // 2. 429 quota wait renders countdown + muted timeline notice + Esc hint.
    projector.apply(
        RuntimeEvent::ModelRetryScheduled {
            attempt: 1,
            next_attempt: 2,
            max_attempts: 0,
            delay_ms: 900_000,
            error_kind: "quota_exceeded".to_owned(),
            source: source(),
        },
        &mut state,
    );
    let wait_start = state
        .active_model_retry()
        .expect("quota wait state should be active")
        .scheduled_at;
    assert_eq!(
        state.active_phase_status_label_at(wait_start),
        "Quota limit · retrying in 15m 00s (Esc to cancel)"
    );
    assert_eq!(
        state.active_phase_status_label_at(wait_start + std::time::Duration::from_secs(65)),
        "Quota limit · retrying in 13m 55s (Esc to cancel)"
    );
    assert!(state.timeline().iter().any(|item| matches!(
        item,
        TimelineItem::Muted { title, detail }
            if title == "Waiting for quota" && detail.contains("15m 00s") && detail.contains("Esc")
    )));
    let frame = render_to_text(&state, 100, 20);
    assert!(frame.contains("Waiting for quota"), "{frame}");
    assert!(frame.contains("Quota limit"), "{frame}");

    // Transitioning back to WaitingForInput clears any active retry/quota-wait state.
    projector.apply(
        RuntimeEvent::AgentRunStateChanged {
            state: merry::events::AgentRunState::WaitingForInput,
        },
        &mut state,
    );
    assert!(state.active_model_retry().is_none());

    // 3. Settings overlay toggles WaitOnQuotaExhausted cleanly and Reset restores None.
    use crate::tui::settings_overlay::SettingItem;
    assert_eq!(state.preferences().wait_on_quota_exhausted, None);
    assert!(state.toggle_setting(SettingItem::WaitOnQuotaExhausted));
    assert_eq!(state.preferences().wait_on_quota_exhausted, Some(true));
    assert!(state.toggle_setting(SettingItem::WaitOnQuotaExhausted));
    assert_eq!(state.preferences().wait_on_quota_exhausted, Some(false));
    assert!(state.reset_setting(SettingItem::WaitOnQuotaExhausted));
    assert_eq!(state.preferences().wait_on_quota_exhausted, None);
}
