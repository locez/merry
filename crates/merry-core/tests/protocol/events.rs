use crate::assert_json_round_trip;
use merry_core::{
    AgentRunState, ArtifactId, ErrorInfo, MediaSummary, QueuedInputView, QueuedInputsView,
    RuntimeEvent, RuntimeEventSource, RuntimeJournalEvent, RuntimeJournalPayload, SessionId,
    ToolCallId,
};
use serde_json::json;

#[test]
fn public_runtime_event_assistant_message_uses_top_level_type() {
    let source = RuntimeEventSource::new(SessionId::new("session-1").expect("valid session id"), 4);
    let event = RuntimeEvent::AssistantMessage {
        text: "hello from the model".to_owned(),
        source,
    };

    assert_eq!(
        serde_json::to_value(&event).expect("event serializes"),
        json!({
            "type": "assistant_message",
            "text": "hello from the model",
            "source": {
                "session_id": "session-1",
                "sequence": 4
            }
        })
    );
    assert_json_round_trip(&event);
}

#[test]
fn public_runtime_event_assistant_message_delta_uses_top_level_type() {
    let source = RuntimeEventSource::new(SessionId::new("session-1").expect("valid session id"), 5);
    let event = RuntimeEvent::AssistantMessageDelta {
        delta: "hel".to_owned(),
        source,
    };

    assert_eq!(
        serde_json::to_value(&event).expect("event serializes"),
        json!({
            "type": "assistant_message_delta",
            "delta": "hel",
            "source": {
                "session_id": "session-1",
                "sequence": 5
            }
        })
    );
    assert_json_round_trip(&event);
}

#[test]
fn public_runtime_event_reasoning_delta_uses_top_level_type() {
    let source = RuntimeEventSource::new(SessionId::new("session-1").expect("valid session id"), 6);
    let event = RuntimeEvent::ReasoningDelta {
        delta: "thinking".to_owned(),
        source,
    };

    assert_eq!(
        serde_json::to_value(&event).expect("event serializes"),
        json!({
            "type": "reasoning_delta",
            "delta": "thinking",
            "source": {
                "session_id": "session-1",
                "sequence": 6
            }
        })
    );
    assert_json_round_trip(&event);
}

#[test]
fn public_queued_inputs_changed_uses_inputs_view() {
    let event = RuntimeEvent::QueuedInputsChanged {
        inputs: QueuedInputsView {
            items: vec![
                QueuedInputView {
                    id: 1,
                    text: "use the other approach".to_owned(),
                    position: 0,
                },
                QueuedInputView {
                    id: 2,
                    text: "run tests after that".to_owned(),
                    position: 1,
                },
            ],
            paused: true,
        },
    };

    assert_eq!(
        serde_json::to_value(&event).expect("event serializes"),
        json!({
            "type": "queued_inputs_changed",
            "inputs": {
                "items": [
                    {
                        "id": 1,
                        "text": "use the other approach",
                        "position": 0
                    },
                    {
                        "id": 2,
                        "text": "run tests after that",
                        "position": 1
                    }
                ],
                "paused": true
            }
        })
    );
    assert_json_round_trip(&event);
}

#[test]
fn skill_used_event_records_catalog_skill_read() {
    let event = RuntimeJournalEvent::new(
        SessionId::new("session-1").expect("valid session id"),
        11,
        RuntimeJournalPayload::SkillUsed {
            skill_name: "demo-skill".to_owned(),
            skill_md_path: "demo/SKILL.md".to_owned(),
            tool_call_id: ToolCallId::new("call-read-skill").expect("valid call id"),
        },
    );

    assert_eq!(
        serde_json::to_value(&event).expect("event serializes"),
        json!({
            "session_id": "session-1",
            "sequence": 11,
            "payload": {
                "type": "skill_used",
                "skill_name": "demo-skill",
                "skill_md_path": "demo/SKILL.md",
                "tool_call_id": "call-read-skill"
            }
        })
    );
    assert_json_round_trip(&event);
}

#[test]
fn runtime_event_uses_stable_snake_case_tags_and_round_trips() {
    let event = RuntimeJournalEvent::new(
        SessionId::new("session-1").expect("valid session id"),
        7,
        RuntimeJournalPayload::AssistantOutputRecorded {
            text: "hello".to_owned(),
        },
    );

    assert_eq!(
        serde_json::to_value(&event).expect("event serializes"),
        json!({
            "session_id": "session-1",
            "sequence": 7,
            "payload": {
                "type": "assistant_output_recorded",
                "text": "hello"
            }
        })
    );
    assert_json_round_trip(&event);

    let final_output = RuntimeJournalEvent::new(
        SessionId::new("session-1").expect("valid session id"),
        9,
        RuntimeJournalPayload::FinalOutputRecorded {
            call_id: Some(ToolCallId::new("call-final").expect("valid call id")),
            json: r#"{"ok":true}"#.to_owned(),
        },
    );
    assert_json_round_trip(&final_output);

    let native_final_output = RuntimeJournalEvent::new(
        SessionId::new("session-1").expect("valid session id"),
        10,
        RuntimeJournalPayload::FinalOutputRecorded {
            call_id: None,
            json: r#"{"ok":true}"#.to_owned(),
        },
    );
    let native_json =
        serde_json::to_value(&native_final_output).expect("native final output serializes");
    assert!(native_json["payload"].get("call_id").is_none());
    assert_json_round_trip(&native_final_output);
    let legacy_json = serde_json::json!({
        "session_id": "session-1",
        "sequence": 11,
        "payload": {
            "type": "final_output_recorded",
            "call_id": "call-legacy",
            "json": "{\"legacy\":true}"
        }
    });
    let legacy_decoded: RuntimeJournalEvent =
        serde_json::from_value(legacy_json).expect("legacy journal event with call_id decodes");
    assert!(matches!(
        legacy_decoded.payload,
        RuntimeJournalPayload::FinalOutputRecorded {
            call_id: Some(ref id),
            ref json,
        } if id.as_str() == "call-legacy" && json == "{\"legacy\":true}"
    ));

    let failed = RuntimeJournalEvent::new(
        SessionId::new("session-1").expect("valid session id"),
        8,
        RuntimeJournalPayload::Failed {
            diagnostic: ErrorInfo::new("validation", "Tool spec was invalid")
                .expect("valid diagnostic"),
        },
    );
    let failed_json = serde_json::to_value(&failed).expect("failed event serializes");
    assert!(failed_json.get("provider").is_none());
    assert_json_round_trip(&failed);

    let diagnostic =
        ErrorInfo::new("validation", "Tool spec was invalid").expect("valid diagnostic");
    assert_eq!(diagnostic.code(), "validation");
    assert_eq!(diagnostic.message(), "Tool spec was invalid");

    assert!(ErrorInfo::new("", "message").is_err());
    assert!(ErrorInfo::new("kind", " ").is_err());
    assert!(
        serde_json::from_value::<ErrorInfo>(json!({
            "code": " validation",
            "message": "Tool spec was invalid"
        }))
        .is_err()
    );

    let raw = json!({
        "artifact_id": ArtifactId::random(), "kind": "image", "mime_type": "image/png",
        "label": "generated-1.png", "byte_len": 64, "sha256": "a".repeat(64)
    });
    let media: MediaSummary = serde_json::from_value(raw).unwrap();
    let source = RuntimeEventSource::new(SessionId::new("session-1").unwrap(), 12);
    let media_ev = RuntimeEvent::AssistantMediaProduced { media, source };
    let val = serde_json::to_value(&media_ev).unwrap();
    assert_eq!(val["type"], "assistant_media_produced");
    assert!(val["media"].get("bytes").is_none());
    assert_json_round_trip(&media_ev);
}

#[test]
fn agent_run_state_changed_serializes_with_canonical_wire_tag() {
    for (state, wire_state) in [
        (AgentRunState::WaitingForInput, "waiting_for_input"),
        (AgentRunState::RunningModel, "running_model"),
        (AgentRunState::RunningTool, "running_tool"),
        (AgentRunState::Interrupting, "interrupting"),
        (AgentRunState::Closed, "closed"),
    ] {
        let event = RuntimeEvent::AgentRunStateChanged { state };
        let encoded = serde_json::to_value(&event).expect("event serializes");
        assert_eq!(
            encoded,
            json!({
                "type": "agent_run_state_changed",
                "state": wire_state,
            })
        );
        assert_json_round_trip(&event);
    }
    assert!(
        serde_json::from_value::<RuntimeEvent>(json!({
            "type": "interactive_run_state_changed",
            "state": "waiting_for_input",
        }))
        .is_err()
    );
}
