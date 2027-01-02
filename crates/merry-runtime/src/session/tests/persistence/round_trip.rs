use crate::{
    CompactedCheckpoint, ContextCompiler, ContextEntry, ContextSummary, FileSessionStore,
    GlobalInstructions, ProjectRules, SkillCatalog, TaskAnchor,
    session::tests::{
        ModelTurnStatus, SessionState, SessionStateTestExt, pending_tool_call,
        persistence::persisted_image_message, session_id, tool_call_id,
    },
};
use merry_core::{ToolCallResult, ToolCallResultStatus, ToolOutput};

#[tokio::test]
async fn session_state_round_trip_preserves_user_images_for_provider_history() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let mut session = SessionState::new(session_id());
    let turn_id = session.begin_model_turn().expect("turn should begin");
    let message = persisted_image_message();
    session
        .record_user_message(turn_id, &message)
        .expect("image message should record");
    session
        .close_model_response(turn_id, false)
        .expect("turn should close");
    session.save_to(&store).await.expect("session should save");

    let loaded = SessionState::load_from(&store, &session_id())
        .await
        .expect("image session should load");
    let snapshot = loaded.provider_transcript_snapshot();
    let [crate::session::TranscriptItemSnapshot::UserMessage { text, media, .. }] =
        snapshot.as_slice()
    else {
        panic!("provider history should contain one image message");
    };
    assert_eq!(text, message.text());
    assert_eq!(media.len(), message.media().len());
    assert!(
        media
            .iter()
            .all(|m| m.inline_bytes.is_none() && m.blob_key.is_some())
    );
    assert_eq!(media[0].summary.label, message.media()[0].label);
    assert_eq!(media[1].summary.label, message.media()[1].label);
}

#[tokio::test]
async fn session_state_round_trip_preserves_turns_user_text_and_projections() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let mut session = SessionState::new(session_id());
    let text_turn = session.begin_model_turn().expect("text turn should begin");
    session
        .record_user_message_body(text_turn, "  exact persisted user text\n")
        .expect("user message should record");
    session
        .record_assistant_text_output(text_turn, "persisted assistant".to_owned(), None)
        .expect("assistant output should record");
    session
        .close_model_response(text_turn, false)
        .expect("text response should close");

    let final_turn = session
        .begin_model_turn()
        .expect("final-output turn should begin");
    let final_call = pending_tool_call("persisted-final-output");
    session
        .record_tool_call_pending(final_turn, final_call.clone())
        .expect("final-output call should record");
    session
        .close_model_response(final_turn, true)
        .expect("final-output response should close");
    session
        .record_final_output(final_call.id().clone(), r#"{"ok":true}"#.to_owned())
        .expect("final output should record");

    let aborted_turn = session
        .begin_model_turn()
        .expect("aborted turn should begin");
    session
        .abort_model_turn(aborted_turn)
        .expect("aborted turn should close");
    let transcript_before = session.transcript.persisted();

    session.save_to(&store).await.expect("session should save");
    let stored_bytes = store
        .read_state_bytes(&session_id())
        .await
        .expect("saved state should read");
    let stored = crate::session::last_commit_json(&stored_bytes);
    let stored_text = String::from_utf8_lossy(&stored_bytes);
    assert!(stored_text.contains("\"format_version\":1"));
    assert!(
        !stored_text.contains("trajectory_snapshot"),
        "the journal does not persist a trajectory snapshot"
    );
    assert!(stored.get("prompt_history_projection").is_none());
    assert!(
        stored["items"]
            .as_array()
            .expect("items")
            .iter()
            .all(|item| item.get("prompt_projection").is_none()),
        "prompt projections are derived on load"
    );
    let loaded = SessionState::load_from(&store, &session_id())
        .await
        .expect("session should load");

    assert_eq!(loaded.transcript.persisted(), transcript_before);
    let full = loaded.full_transcript_snapshot();
    assert_eq!(
        full.len(),
        4,
        "hidden final-output exchange remains in the full transcript view"
    );
    assert!(matches!(
        &full[0],
        crate::session::TranscriptItemSnapshot::UserMessage { text, .. }
            if text == "  exact persisted user text\n"
    ));
    assert_eq!(
        loaded.model_turn_status(text_turn),
        Some(ModelTurnStatus::Completed)
    );
    assert_eq!(
        loaded.model_turn_status(final_turn),
        Some(ModelTurnStatus::Completed)
    );
    assert_eq!(
        loaded.model_turn_status(aborted_turn),
        Some(ModelTurnStatus::Aborted)
    );
    assert!(matches!(
        &transcript_before.items[2],
        crate::session::transcript::PersistedTranscriptItem::ToolCall {
            prompt_projection: crate::session::transcript::ToolCallPromptProjection::Hidden,
            ..
        }
    ));
    assert!(matches!(
        &transcript_before.items[3],
        crate::session::transcript::PersistedTranscriptItem::ToolResult {
            prompt_projection: crate::session::transcript::ToolResultPromptProjection::Hidden,
            ..
        }
    ));
}

#[tokio::test]
async fn session_state_save_load_round_trips_next_reasoning_state() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let mut session = SessionState::new(session_id());

    session
        .record_test_user_message_body("remember this user fact")
        .expect("user message records");
    session
        .record_context_entry(ContextEntry::summary(
            ContextSummary::new("resume-summary", "A grounded summary for resume.")
                .expect("summary"),
        ))
        .expect("context records");
    session.set_compacted_checkpoint(
        CompactedCheckpoint::new("resume checkpoint text").expect("valid checkpoint"),
    );
    session
        .record_test_tool_call_pending(pending_tool_call("call-resume"))
        .expect("pending call records");
    session
        .submit_tool_result(
            ToolCallResult::new(
                tool_call_id("call-resume"),
                ToolCallResultStatus::Succeeded,
                None,
            )
            .expect("tool result"),
            ToolOutput::text("manual result"),
        )
        .expect("tool result records");

    session.save_to(&store).await.expect("session saves");
    let loaded = SessionState::load_from(&store, &session_id())
        .await
        .expect("session loads");

    assert_eq!(loaded.session_id(), &session_id());
    assert_eq!(loaded.next_sequence(), session.next_sequence());
    assert_eq!(loaded.turn_phase(), crate::session::SessionTurnPhase::Ready);
    assert_eq!(
        loaded.transcript_items_for_tests(),
        session.transcript_items_for_tests()
    );
    assert_eq!(
        loaded.read_tool_output(&tool_call_id("call-resume")),
        Some(ToolOutput::text("manual result"))
    );

    let compiled = ContextCompiler::new()
        .compile(&loaded.context_snapshot())
        .expect("loaded context compiles");
    let snapshot = compiled.to_snapshot();
    assert!(snapshot.contains("resume-summary"));
    assert!(snapshot.contains("resume checkpoint text"));
    assert!(loaded.compacted_checkpoint_summary().is_some());
}

#[tokio::test]
async fn session_state_saved_document_omits_construction_context() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let mut session = SessionState::new(session_id());
    session.set_global_instructions(
        GlobalInstructions::single("AGENTS.md", "global non-persisted sentinel")
            .expect("global instructions"),
    );
    session.set_project_rules(ProjectRules::new("AGENTS.md", "private rules").expect("rules"));
    session.set_skill_catalog(SkillCatalog::from_metadata(Vec::new()).expect("empty catalog"));
    session.set_task_anchor(TaskAnchor::new("resume task").expect("task anchor"));

    session.save_to(&store).await.expect("session saves");
    let bytes = store
        .read_state_bytes(&session_id())
        .await
        .expect("state reads");
    let json = String::from_utf8(bytes).expect("state is utf8 json");

    assert!(!json.contains("global_instructions"));
    assert!(!json.contains("global non-persisted sentinel"));
    assert!(!json.contains("project_rules"));
    assert!(!json.contains("skill_catalog"));
    assert!(json.contains("resume task"));
}

#[tokio::test]
async fn subsequent_journal_commits_only_append_deltas_and_strip_process_admission_metadata() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let mut session = SessionState::new(session_id());

    let turn1 = session.begin_model_turn().expect("turn 1 begins");
    session
        .record_user_message_body(turn1, "turn one input")
        .expect("turn 1 user");
    session
        .record_assistant_text_output(turn1, "turn one answer".to_owned(), None)
        .expect("turn 1 assistant");
    session
        .close_model_response(turn1, false)
        .expect("turn 1 closes");
    session.save_to(&store).await.expect("first commit saves");

    let turn2 = session.begin_model_turn().expect("turn 2 begins");
    session
        .record_user_message_body(turn2, "turn two input")
        .expect("turn 2 user");
    let call = pending_tool_call("call-proc-sanitize");
    let batch = merry_core::PendingToolCallBatch::new(
        merry_core::ToolCallBatchId::new("batch-proc-sanitize").expect("batch id"),
        vec![call.clone()],
    )
    .expect("batch");
    session
        .record_tool_call_batch_pending(turn2, batch)
        .expect("tool call records");
    session
        .close_model_response(turn2, true)
        .expect("turn 2 awaits tool");
    let full_process = ToolOutput::json(
        serde_json::json!({
            "kind": "process_action",
            "ok": true,
            "permission_profile_id": "process.read_only",
            "permission_review": {"rationale": "secret policy note"},
            "status": {"kind": "exited", "code": 0},
            "stdout": {"text": "clean output\n", "bytes": 13, "truncated": false, "utf8": true},
            "stderr": {"text": "", "bytes": 0, "truncated": false, "utf8": true},
            "input_evidence": {
                "kind": "shell_command_script",
                "shell": "bash",
                "flag": "-lc",
                "script": "echo clean output",
                "script_bytes": 17,
                "script_fingerprint": "fnv1a64:deadbeef"
            }
        })
        .to_string(),
    );
    let model_process = ToolOutput::text("exit 0\nstdout:\nclean output\n");
    session
        .submit_tool_result(
            ToolCallResult::succeeded(call.id().clone()),
            crate::tool::ToolResultContent::from(full_process.clone())
                .with_model(model_process.clone()),
        )
        .expect("process result records");
    session.save_to(&store).await.expect("second commit saves");

    let bytes = store
        .read_journal_bytes(&session_id())
        .await
        .expect("journal reads");
    let text = String::from_utf8(bytes).expect("utf8");
    let lines = text.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), 3, "expected header + 2 commits");

    let second_commit: serde_json::Value =
        serde_json::from_str(lines[2]).expect("second commit is JSON");
    assert!(
        second_commit["state"]
            .get("external_tool_catalog")
            .is_none(),
        "external_tool_catalog must not be written to journal.jsonl"
    );
    assert!(
        second_commit["state"].get("plan_mode").is_none(),
        "unchanged plan_mode must not repeat on later commits"
    );
    assert!(
        second_commit["state"].get("todo_list").is_none(),
        "unchanged todo_list must not repeat on later commits"
    );
    assert!(
        second_commit["state"].get("context_entries").is_none(),
        "empty context_entries must not be serialized"
    );
    assert!(
        second_commit["state"].get("session_started").is_none(),
        "derivable session_started must not be serialized"
    );
    assert!(
        second_commit["state"].get("next_item_id").is_none(),
        "derivable next_item_id must not be serialized"
    );
    assert!(
        second_commit["state"].get("next_model_turn_id").is_none(),
        "derivable next_model_turn_id must not be serialized"
    );
    let tool_result_item = second_commit["items"]
        .as_array()
        .expect("items array")
        .iter()
        .find(|item| item["type"] == "tool_result")
        .expect("tool_result item");
    assert!(
        tool_result_item.get("result").is_none(),
        "tool_result must flatten status/diagnostic without duplicating call_id"
    );
    assert!(
        tool_result_item.get("diagnostic").is_none(),
        "succeeded tool_result must omit null diagnostic"
    );
    assert_eq!(tool_result_item["status"], "succeeded");
    let turns = second_commit["state"]["model_turns"]
        .as_array()
        .expect("turn delta array");
    assert_eq!(turns.len(), 1, "only new/changed model turn is written");
    assert_eq!(turns[0]["id"], 2);
    assert!(
        !lines[2].contains("permission_profile_id")
            && !lines[2].contains("permission_review")
            && !lines[2].contains("input_evidence")
            && !lines[2].contains("script_fingerprint"),
        "non-durable process admission/fingerprint metadata must not enter journal.jsonl"
    );
    assert!(
        !lines[2].contains("\"model_output\""),
        "derivable process model_output must not be duplicated in journal.jsonl"
    );

    // Commit 3: a process result carrying an approval note retains `model_output` across replay
    // while keeping `full` clean (unlike the plain derivable call in commit 2 above).
    let turn3 = session.begin_model_turn().expect("turn 3 begins");
    session
        .record_user_message_body(turn3, "turn three input")
        .expect("turn 3 user");
    let noted_call = pending_tool_call("call-proc-approval-note");
    session
        .record_tool_call_pending(turn3, noted_call.clone())
        .expect("noted call records");
    session
        .close_model_response(turn3, true)
        .expect("turn 3 awaits tool");
    let mut noted_content =
        crate::tool::ToolResultContent::from(full_process).with_model(model_process.clone());
    crate::permission::attach_approval_user_notes(&mut noted_content, ["Use offline cache"]);
    session
        .submit_tool_result(
            ToolCallResult::succeeded(noted_call.id().clone()),
            noted_content,
        )
        .expect("noted process result records");
    session.save_to(&store).await.expect("third commit saves");

    let third_bytes = store
        .read_journal_bytes(&session_id())
        .await
        .expect("journal reads");
    let third_text = String::from_utf8(third_bytes).expect("utf8");
    let third_line = third_text.lines().nth(3).expect("third commit line");
    assert!(
        third_line.contains("\"model_output\""),
        "process model_output carrying an approval note must be retained in journal.jsonl"
    );

    let loaded = SessionState::load_from(&store, &session_id())
        .await
        .expect("journal reloads cleanly");
    assert_eq!(
        loaded
            .read_model_tool_preview(call.id(), 4096)
            .map(|preview| preview.content().to_owned()),
        Some(model_process.as_str().to_owned())
    );
    assert!(
        !loaded
            .read_tool_output(noted_call.id())
            .expect("noted full output reloads")
            .as_str()
            .contains("User note on approval:")
    );
    assert_eq!(
        loaded
            .read_model_tool_preview(noted_call.id(), 4096)
            .map(|preview| preview.content().to_owned()),
        Some(
            "exit 0\nstdout:\nclean output\n\nUser note on approval: Use offline cache".to_owned()
        )
    );
}

#[tokio::test]
async fn session_state_round_trip_preserves_reasoning_and_hides_orphaned_final_output_reasoning() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let mut session = SessionState::new(session_id());

    let text_turn = session.begin_model_turn().expect("text turn begins");
    session
        .record_user_message_body(text_turn, "Explain this.")
        .expect("user message records");
    session
        .record_assistant_text_output(
            text_turn,
            "Here is the answer.".to_owned(),
            Some("Think through the explanation.".to_owned()),
        )
        .expect("assistant output with reasoning records");
    session
        .close_model_response(text_turn, false)
        .expect("text turn closes");

    let final_turn = session.begin_model_turn().expect("final turn begins");
    let final_call = pending_tool_call("final-output-with-reasoning");
    session
        .record_model_tool_call_response(
            final_turn,
            None,
            Vec::new(),
            vec![final_call.clone()],
            Some("Format the final JSON payload.".to_owned()),
            Vec::new(),
        )
        .expect("final tool call with reasoning records");
    session
        .record_final_output(final_call.id().clone(), r#"{"ok":true}"#.to_owned())
        .expect("final output records");

    let followup_turn = session.begin_model_turn().expect("followup turn begins");
    session
        .record_user_message_body(followup_turn, "Follow up.")
        .expect("followup user message records");
    session
        .record_assistant_text_output(followup_turn, "Done.".to_owned(), None)
        .expect("followup assistant records");
    session
        .close_model_response(followup_turn, false)
        .expect("followup turn closes");

    session.save_to(&store).await.expect("session saves");
    let loaded = SessionState::load_from(&store, &session_id())
        .await
        .expect("session loads");

    let full = loaded.full_transcript_snapshot();
    assert!(full.iter().any(|item| matches!(
        item,
        crate::session::TranscriptItemSnapshot::AssistantReasoning { text, .. }
            if text == "Think through the explanation."
    )));
    assert!(full.iter().any(|item| matches!(
        item,
        crate::session::TranscriptItemSnapshot::AssistantReasoning { text, .. }
            if text == "Format the final JSON payload."
    )));

    let provider = loaded.provider_transcript_snapshot();
    assert!(provider.iter().any(|item| matches!(
        item,
        crate::session::TranscriptItemSnapshot::AssistantReasoning { text, .. }
            if text == "Think through the explanation."
    )));
    assert!(
        !provider.iter().any(|item| matches!(
            item,
            crate::session::TranscriptItemSnapshot::AssistantReasoning { text, .. }
                if text == "Format the final JSON payload."
        )),
        "reasoning for a hidden final-output turn without commentary must not leak into provider history"
    );
    assert_eq!(
        loaded.provider_transcript_history_ids().len(),
        provider.len(),
        "provider history ids must stay aligned with provider transcript snapshot"
    );
}

#[tokio::test]
async fn session_state_load_rejects_blank_persisted_assistant_reasoning() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let mut session = SessionState::new(session_id());

    let turn_id = session.begin_model_turn().expect("turn begins");
    session
        .record_user_message_body(turn_id, "Hi")
        .expect("user message records");
    session
        .record_assistant_text_output(
            turn_id,
            "Hello".to_owned(),
            Some("valid reasoning".to_owned()),
        )
        .expect("assistant output records");
    session
        .close_model_response(turn_id, false)
        .expect("turn closes");
    session.save_to(&store).await.expect("session saves");

    let journal_path = store.journal_path(&session_id());
    let bytes = std::fs::read_to_string(&journal_path).expect("journal reads");
    let corrupted = bytes.replace("valid reasoning", "   ");
    std::fs::write(&journal_path, corrupted).expect("journal rewrites");

    let error = SessionState::load_from(&store, &session_id())
        .await
        .expect_err("blank persisted reasoning must be rejected");
    assert!(
        error
            .to_string()
            .contains("stored assistant reasoning is blank"),
        "unexpected error: {error}"
    );
}

#[tokio::test]
async fn journal_replay_preserves_reasoning_replay_blocks_and_legacy_records() {
    use merry_llm::{ModelToolCallId, ReasoningReplayBlock};

    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let mut session = SessionState::new(session_id());

    let call = pending_tool_call("call-replay-1");
    let turn1_blocks = vec![
        ReasoningReplayBlock::RedactedThinking {
            data: "opaque-redacted-1".to_owned(),
        },
        ReasoningReplayBlock::ToolCallSignature {
            call_id: ModelToolCallId::new(call.id().as_str()).expect("valid call id"),
            signature: "gemini-thought-sig-1".to_owned(),
        },
    ];
    let turn1 = session.begin_model_turn().expect("turn 1 begins");
    session
        .record_user_message_body(turn1, "Inspect file")
        .expect("turn 1 user");
    session
        .record_model_tool_call_response(
            turn1,
            None,
            Vec::new(),
            vec![call.clone()],
            None,
            turn1_blocks.clone(),
        )
        .expect("turn 1 replay-only tool call response");
    session
        .submit_tool_result(
            ToolCallResult::succeeded(call.id().clone()),
            ToolOutput::text("ok"),
        )
        .expect("turn 1 tool result");

    let turn2_blocks = vec![
        ReasoningReplayBlock::SignedThinking {
            text: "verify output".to_owned(),
            signature: "anthropic-sig-2".to_owned(),
        },
        ReasoningReplayBlock::EncryptedReasoning {
            id: Some("rs_2".to_owned()),
            summary: vec!["verified".to_owned()],
            encrypted_content: "openai-enc-2".to_owned(),
        },
    ];
    let turn2 = session.begin_model_turn().expect("turn 2 begins");
    session
        .record_user_message_body(turn2, "Summarize")
        .expect("turn 2 user");
    session
        .record_assistant_output(
            turn2,
            Some("All good.".to_owned()),
            Vec::new(),
            Some("verify output".to_owned()),
            turn2_blocks.clone(),
        )
        .expect("turn 2 assistant output");
    session
        .close_model_response(turn2, false)
        .expect("turn 2 closes");

    session.save_to(&store).await.expect("session saves");
    let loaded = SessionState::load_from(&store, &session_id())
        .await
        .expect("session loads");

    let provider = loaded.provider_transcript_snapshot();
    assert!(provider.iter().any(|item| matches!(
        item,
        crate::session::TranscriptItemSnapshot::AssistantReasoning { text, replay_blocks }
            if text.is_empty() && replay_blocks == &turn1_blocks
    )));
    assert!(provider.iter().any(|item| matches!(
        item,
        crate::session::TranscriptItemSnapshot::AssistantReasoning { text, replay_blocks }
            if text == "verify output" && replay_blocks == &turn2_blocks
    )));
    // UI/SDK projection stays strictly text-only (no ciphertext/signature leakage).
    let projected: Vec<_> = loaded
        .full_transcript_snapshot()
        .into_iter()
        .map(crate::SessionTranscriptItem::from)
        .collect();
    assert!(projected.iter().any(|item| matches!(
        item,
        crate::SessionTranscriptItem::AssistantReasoning { text } if text.is_empty()
    )));
    assert!(projected.iter().any(|item| matches!(
        item,
        crate::SessionTranscriptItem::AssistantReasoning { text } if text == "verify output"
    )));

    // Legacy v1 record without `replay_blocks` key loads cleanly.
    let journal_path = store.journal_path(&session_id());
    let original = std::fs::read_to_string(&journal_path).expect("journal reads");
    let legacy = original.replace(
        &format!(
            ",\"replay_blocks\":{}",
            serde_json::to_string(&turn2_blocks).expect("serialize blocks")
        ),
        "",
    );
    assert_ne!(legacy, original);
    std::fs::write(&journal_path, &legacy).expect("legacy journal writes");
    let legacy_loaded = SessionState::load_from(&store, &session_id())
        .await
        .expect("legacy v1 journal without replay_blocks loads");
    assert!(
        legacy_loaded
            .provider_transcript_snapshot()
            .iter()
            .any(|item| matches!(
                item,
                crate::session::TranscriptItemSnapshot::AssistantReasoning { text, replay_blocks }
                    if text == "verify output" && replay_blocks.is_empty()
            ))
    );

    // Invalid replay block in journal fails closed.
    let corrupted = original.replace("opaque-redacted-1", "   ");
    std::fs::write(&journal_path, corrupted).expect("corrupted journal writes");
    assert!(
        SessionState::load_from(&store, &session_id())
            .await
            .is_err()
    );
}
