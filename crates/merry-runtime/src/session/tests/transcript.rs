use super::*;
use crate::session::transcript::{
    PersistedTranscript, ToolResultPayload, ToolResultPromptProjection,
};
use crate::session::{ModelTurnId, ModelTurnStatus, Transcript, TranscriptItem, UserInputOrigin};
use crate::{UserMediaInput, UserMessageInput};
use std::sync::Arc;

fn image_message() -> UserMessageInput {
    UserMessageInput::new(
        "inspect [Image #1] and [Image #2]",
        vec![
            UserMediaInput::png(
                "[Image #1]",
                Arc::<[u8]>::from([137, 80, 78, 71, 13, 10, 26, 10, 1]),
                2,
                3,
            )
            .expect("valid first image"),
            UserMediaInput::png(
                "[Image #2]",
                Arc::<[u8]>::from([137, 80, 78, 71, 13, 10, 26, 10, 2]),
                4,
                5,
            )
            .expect("valid second image"),
        ],
    )
    .expect("valid image message")
}

#[test]
fn transcript_assigns_monotonic_model_turn_ids_starting_at_one() {
    let mut transcript = Transcript::new();

    let first = transcript
        .begin_model_turn()
        .expect("first model turn should allocate");
    transcript
        .abort_model_turn(first)
        .expect("first model turn should abort");
    let second = transcript
        .begin_model_turn()
        .expect("second model turn should allocate");

    assert_eq!(first, ModelTurnId::new(1));
    assert_eq!(second, ModelTurnId::new(2));
    assert_eq!(transcript.status(first), Some(ModelTurnStatus::Aborted));
    assert_eq!(transcript.status(second), Some(ModelTurnStatus::InProgress));
}

#[test]
fn unknown_model_turn_mutations_are_rejected() {
    let mut transcript = Transcript::new();
    let unknown = ModelTurnId::new(42);

    for error in [
        transcript
            .close_model_response(unknown, false)
            .expect_err("unknown close should fail"),
        transcript
            .abort_model_turn(unknown)
            .expect_err("unknown abort should fail"),
        transcript
            .push_user_message(unknown, "unknown-turn-user", UserInputOrigin::ExternalUser)
            .expect_err("unknown output should fail"),
    ] {
        assert!(matches!(
            error,
            RuntimeError::UnknownModelTurn { model_turn_id: 42 }
        ));
    }
}

#[test]
fn terminal_model_turn_rejects_reclose_reabort_and_new_output() {
    let mut transcript = Transcript::new();
    let completed = transcript
        .begin_model_turn()
        .expect("completed turn should begin");
    transcript
        .close_model_response(completed, false)
        .expect("turn should complete");

    assert!(matches!(
        transcript.close_model_response(completed, false),
        Err(RuntimeError::InvalidModelTurnTransition { .. })
    ));
    assert!(matches!(
        transcript.abort_model_turn(completed),
        Err(RuntimeError::InvalidModelTurnTransition { .. })
    ));
    assert!(matches!(
        transcript.push_assistant_text(completed, "late-assistant".into(), Vec::new()),
        Err(RuntimeError::InvalidModelTurnTransition { .. })
    ));

    let aborted = transcript
        .begin_model_turn()
        .expect("aborted turn should begin");
    transcript
        .abort_model_turn(aborted)
        .expect("turn should abort");
    assert!(matches!(
        transcript.close_model_response(aborted, false),
        Err(RuntimeError::InvalidModelTurnTransition { .. })
    ));
    assert!(matches!(
        transcript.abort_model_turn(aborted),
        Err(RuntimeError::InvalidModelTurnTransition { .. })
    ));
    assert!(matches!(
        transcript.push_user_message(aborted, "late-user", UserInputOrigin::ExternalUser),
        Err(RuntimeError::InvalidModelTurnTransition { .. })
    ));
}

#[test]
fn awaiting_tool_results_model_turn_cannot_abort() {
    let mut transcript = Transcript::new();
    let turn_id = transcript
        .begin_model_turn()
        .expect("model turn should begin");
    transcript
        .push_tool_call(turn_id, pending_tool_call("awaiting-result"))
        .expect("tool call should record");
    transcript
        .close_model_response(turn_id, true)
        .expect("tool-call response should await results");

    let error = transcript
        .abort_model_turn(turn_id)
        .expect_err("awaiting tool results must not transition to aborted");

    assert!(matches!(
        error,
        RuntimeError::InvalidModelTurnTransition {
            model_turn_id,
            attempted: "abort model turn",
        } if model_turn_id == turn_id.as_u64()
    ));
    assert_eq!(
        transcript.status(turn_id),
        Some(ModelTurnStatus::AwaitingToolResults)
    );
}

#[test]
fn session_user_message_keeps_exact_text_in_transcript() {
    let mut session = SessionState::new(session_id());
    let turn_id = session.begin_model_turn().expect("model turn should begin");
    let exact_text = "  exact user text\nwith trailing space \n";

    session
        .record_user_message_body(turn_id, exact_text)
        .expect("user message should record");

    let [
        TranscriptItem::UserMessage {
            text,
            model_turn_id,
            ..
        },
    ] = session.transcript.items()
    else {
        panic!("transcript should contain one user message");
    };
    assert_eq!(*model_turn_id, turn_id);
    assert_eq!(text.as_ref(), exact_text);
}

#[test]
fn session_user_message_records_ordered_normalized_images() {
    let mut session = SessionState::new(session_id());
    let turn_id = session.begin_model_turn().expect("model turn should begin");
    let message = image_message();

    session
        .record_user_message(turn_id, &message)
        .expect("image message should record");

    let [TranscriptItem::UserMessage { text, media, .. }] = session.transcript.items() else {
        panic!("transcript should contain one image-bearing user message");
    };
    assert_eq!(text.as_ref(), message.text());
    assert_eq!(media.len(), message.media().len());

    let snapshot = session.provider_transcript_snapshot();
    let [crate::session::TranscriptItemSnapshot::UserMessage { text, media, .. }] =
        snapshot.as_slice()
    else {
        panic!("provider snapshot should contain one user message");
    };
    assert_eq!(text, message.text());
    assert_eq!(media.len(), message.media().len());
}

#[test]
fn user_message_transcript_id_exhaustion_leaves_state_unchanged() {
    let mut session = SessionState::new(session_id());
    let turn_id = ModelTurnId::new(1);
    session.transcript = Transcript::from_persisted(PersistedTranscript {
        items: Vec::new(),
        next_id: u64::MAX,
        model_turns: [(turn_id, ModelTurnStatus::InProgress)]
            .into_iter()
            .collect(),
        model_turn_sequences: std::collections::BTreeMap::new(),
        model_turn_timestamps: std::collections::BTreeMap::new(),
        next_model_turn_id: 2,
        pruned_through: None,
        pruned_external_turns: 0,
    })
    .expect("exhausted transcript fixture should restore");
    let transcript_before = session.transcript.persisted();

    let error = session
        .record_user_message_body(turn_id, "cannot allocate")
        .expect_err("transcript item id exhaustion should fail");

    assert!(matches!(error, RuntimeError::TranscriptItemIdExhausted));
    assert_eq!(session.transcript.persisted(), transcript_before);
}

#[test]
fn transcript_assigns_monotonic_ids_and_never_reuses_after_retain() {
    let mut transcript = Transcript::new();
    let turn_id = transcript
        .begin_model_turn()
        .expect("model turn should allocate");

    let first = transcript
        .push_user_message(turn_id, "first-user", UserInputOrigin::ExternalUser)
        .expect("first id should allocate");
    let second = transcript
        .push_user_message(turn_id, "second-user", UserInputOrigin::ExternalUser)
        .expect("second id should allocate");

    assert_eq!(first.as_u64(), 0);
    assert_eq!(second.as_u64(), 1);

    transcript.retain_ids([second].into_iter().collect());

    let third = transcript
        .push_user_message(turn_id, "third-user", UserInputOrigin::ExternalUser)
        .expect("third id should allocate");

    assert_eq!(third.as_u64(), 2);
    assert_eq!(
        transcript
            .items()
            .iter()
            .map(|item| item.id().as_u64())
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
}

#[test]
fn model_turn_grouping_keeps_full_batch_pairs_intact() {
    let mut transcript = Transcript::new();
    let turn_id = transcript
        .begin_model_turn()
        .expect("model turn should allocate");
    let call_a = pending_tool_call("batch-a");
    let call_b = pending_tool_call("batch-b");
    transcript
        .push_tool_call(turn_id, call_a.clone())
        .expect("first call records");
    transcript
        .push_tool_call(turn_id, call_b.clone())
        .expect("second call records");
    transcript
        .close_model_response(turn_id, true)
        .expect("tool call response should close");
    let result_b_id = transcript
        .push_tool_result(
            call_b.id().clone(),
            ToolCallResult::succeeded(call_b.id().clone()),
            ToolResultPayload::new(
                ToolOutput::json(r#"{"b":true}"#),
                None,
                Vec::new(),
                Vec::new(),
            ),
            ToolResultPromptProjection::Full,
        )
        .expect("second result records first");
    let result_a_id = transcript
        .push_tool_result(
            call_a.id().clone(),
            ToolCallResult::succeeded(call_a.id().clone()),
            ToolResultPayload::new(
                ToolOutput::json(r#"{"a":true}"#),
                None,
                Vec::new(),
                Vec::new(),
            ),
            ToolResultPromptProjection::Full,
        )
        .expect("first result records second");
    let tail_turn_id = transcript
        .begin_model_turn()
        .expect("tail model turn should allocate");
    let tail_id = transcript
        .push_user_message(tail_turn_id, "tail-user", UserInputOrigin::ExternalUser)
        .expect("tail records");

    let turns = transcript.model_turns().expect("model turns should group");

    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].id(), turn_id);
    assert_eq!(turns[0].status(), ModelTurnStatus::Completed);
    assert_eq!(turns[0].items().len(), 4);
    assert_eq!(turns[1].id(), tail_turn_id);
    assert_eq!(turns[1].status(), ModelTurnStatus::InProgress);
    assert_eq!(turns[1].items().len(), 1);
    assert_eq!(
        transcript
            .tool_result_payload(call_a.id())
            .map(|payload| payload.full()),
        Some(&ToolOutput::json(r#"{"a":true}"#))
    );
    assert_eq!(
        transcript
            .tool_result_payload(call_b.id())
            .map(|payload| payload.full()),
        Some(&ToolOutput::json(r#"{"b":true}"#))
    );
    assert_eq!(
        transcript
            .items()
            .iter()
            .map(|item| item.id().as_u64())
            .collect::<Vec<_>>(),
        vec![
            0,
            1,
            result_b_id.as_u64(),
            result_a_id.as_u64(),
            tail_id.as_u64()
        ]
    );
}

#[test]
fn session_records_user_tool_result_assistant_and_second_user_in_transcript_order() {
    let mut session = SessionState::new(session_id());
    let call = pending_tool_call("call-order");
    let first_turn = session
        .begin_model_turn()
        .expect("first model turn should begin");

    session
        .record_user_message_body(first_turn, "first user")
        .expect("first user records");
    session
        .record_tool_call_pending(first_turn, call.clone())
        .expect("tool call should become pending");
    session
        .close_model_response(first_turn, true)
        .expect("tool response should close");
    let result = ToolCallResult::succeeded(call.id().clone());
    session
        .submit_tool_result(result, ToolOutput::text("tool output"))
        .expect("tool result records");
    let assistant_turn = session
        .begin_model_turn()
        .expect("assistant model turn should begin");
    session
        .record_assistant_text_output(assistant_turn, "assistant answer".to_owned(), None)
        .expect("assistant records");
    session
        .close_model_response(assistant_turn, false)
        .expect("assistant response should close");
    let second_user_turn = session
        .begin_model_turn()
        .expect("second user model turn should begin");
    session
        .record_user_message_body(second_user_turn, "second user")
        .expect("second user records");

    assert_eq!(
        session.transcript_items_for_tests(),
        vec![
            "user:first user",
            "tool_call:call-order",
            "tool_result:call-order:tool output",
            "assistant:assistant answer",
            "user:second user",
        ]
    );
}

fn compile_provider_request(session: &SessionState) -> merry_llm::ModelRequest {
    use crate::step::{
        DynamicContextSlots, StablePrefixParts, StepInput, StepModelRequestParts,
        compile_step_model_request,
    };
    use crate::{ContextCompiler, PromptProfile};
    use merry_llm::{GenerationConfig, ModelName};

    let snapshot = session.provider_transcript_snapshot();
    let context = ContextCompiler::new()
        .compile(&session.context_snapshot())
        .expect("context compiles");
    let model = ModelName::new("test/model").expect("valid model name");
    let input = StepInput::user_text("next question").expect("valid step input");
    compile_step_model_request(StepModelRequestParts {
        input: &input,
        model: &model,
        stable_prefix: StablePrefixParts {
            prompt_profile: &PromptProfile::default(),
            progress_commentary: false,
            skill_catalog: None,
            global_instructions: None,
            project_rules: None,
        },
        dynamic_slots: DynamicContextSlots {
            memory_context: None,
            task_anchor: None,
            plan_control: None,
            context: &context,
        },
        transcript: &snapshot,
        tool_specs: Vec::new(),
        generation_config: GenerationConfig::default(),
        response_format: None,
        resolved_media: None,
    })
    .expect("request compilation succeeds")
}

#[test]
fn provider_transcript_projection_skips_blank_assistant_items_and_compiles() {
    use crate::session::TranscriptItemSnapshot;

    let mut session = SessionState::new(session_id());

    // Turn 1: reasoning + blank assistant commentary + tool call + tool result.
    let call = pending_tool_call("call-legacy-blank");
    let turn1 = session.begin_model_turn().expect("turn 1 begins");
    session
        .record_user_message_body(turn1, "first user")
        .expect("turn 1 user");
    session
        .record_model_tool_call_response(
            turn1,
            Some(" \n\n ".to_owned()),
            Vec::new(),
            vec![call.clone()],
            Some("turn 1 thought".to_owned()),
            Vec::new(),
        )
        .expect("turn 1 tool call response");
    session
        .submit_tool_result(
            ToolCallResult::succeeded(call.id().clone()),
            ToolOutput::text("tool output"),
        )
        .expect("turn 1 tool result");

    // Turn 2: reasoning + blank assistant text with no tool calls (orphaned reasoning).
    let turn2 = session.begin_model_turn().expect("turn 2 begins");
    session
        .record_user_message_body(turn2, "second user")
        .expect("turn 2 user");
    session
        .record_assistant_text_output(
            turn2,
            "\n\t ".to_owned(),
            Some("orphaned thought".to_owned()),
        )
        .expect("turn 2 blank assistant");
    session
        .close_model_response(turn2, false)
        .expect("turn 2 closes");

    // Turn 3: blank reasoning + non-blank assistant answer.
    let turn3 = session.begin_model_turn().expect("turn 3 begins");
    session
        .record_user_message_body(turn3, "third user")
        .expect("turn 3 user");
    session
        .record_assistant_text_output(turn3, "final answer".to_owned(), Some("   ".to_owned()))
        .expect("turn 3 assistant");
    session
        .close_model_response(turn3, false)
        .expect("turn 3 closes");

    let snapshot = session.provider_transcript_snapshot();
    assert!(snapshot.iter().all(|item| match item {
        TranscriptItemSnapshot::AssistantText { text, .. } => !text.trim().is_empty(),
        TranscriptItemSnapshot::AssistantReasoning { text, .. } => text == "turn 1 thought",
        _ => true,
    }));
    assert!(snapshot.iter().any(|item| matches!(
        item,
        TranscriptItemSnapshot::AssistantReasoning { text, .. } if text == "turn 1 thought"
    )));
    assert!(snapshot.iter().any(|item| matches!(
        item,
        TranscriptItemSnapshot::AssistantText { text, .. } if text == "final answer"
    )));

    let _ = compile_provider_request(&session);
}

#[test]
fn provider_transcript_projection_preserves_replay_only_reasoning_and_token_estimates() {
    use crate::token_estimate::{
        ReasoningTokenAccounting, estimate_model_input_tokens, estimate_reasoning_tokens,
        estimate_text_tokens,
    };
    use merry_llm::{ModelInputItem, ModelToolCallId, ReasoningReplayBlock};

    let mut session = SessionState::new(session_id());
    let call = pending_tool_call("call-replay-only");
    let blocks = vec![
        ReasoningReplayBlock::SignedThinking {
            text: "short note".to_owned(),
            signature: "S".repeat(400),
        },
        ReasoningReplayBlock::RedactedThinking {
            data: "R".repeat(400),
        },
        ReasoningReplayBlock::EncryptedReasoning {
            id: Some("rs_1".to_owned()),
            summary: vec!["brief sum".to_owned()],
            encrypted_content: "E".repeat(400),
        },
        ReasoningReplayBlock::ToolCallSignature {
            call_id: ModelToolCallId::new(call.id().as_str()).expect("valid call id"),
            signature: "G".repeat(400),
        },
    ];

    let turn1 = session.begin_model_turn().expect("turn 1 begins");
    session
        .record_user_message_body(turn1, "run tool")
        .expect("turn 1 user");
    session
        .record_model_tool_call_response(
            turn1,
            None,
            Vec::new(),
            vec![call.clone()],
            None,
            blocks.clone(),
        )
        .expect("turn 1 replay-only tool call");
    session
        .submit_tool_result(
            ToolCallResult::succeeded(call.id().clone()),
            ToolOutput::text("done"),
        )
        .expect("turn 1 result");

    let turn2 = session.begin_model_turn().expect("turn 2 begins");
    session
        .record_user_message_body(turn2, "follow up")
        .expect("turn 2 user");
    session
        .record_assistant_text_output(turn2, "reply".to_owned(), Some("   ".to_owned()))
        .expect("turn 2 blank reasoning");
    session
        .close_model_response(turn2, false)
        .expect("turn 2 closes");

    let request = compile_provider_request(&session);
    let reasoning_items: Vec<_> = request
        .input()
        .iter()
        .filter(|item| matches!(item, ModelInputItem::Reasoning(_)))
        .cloned()
        .collect();
    assert_eq!(reasoning_items.len(), 1);
    let ModelInputItem::Reasoning(reasoning) = &reasoning_items[0] else {
        unreachable!();
    };
    assert_eq!(reasoning.text(), "");
    assert_eq!(reasoning.replay_blocks(), blocks.as_slice());

    let expected = estimate_text_tokens("short note") + estimate_text_tokens("brief sum");
    assert_eq!(
        estimate_model_input_tokens(&reasoning_items, ReasoningTokenAccounting::Include),
        expected
    );
    assert_eq!(
        estimate_model_input_tokens(&reasoning_items, ReasoningTokenAccounting::ReplayBlocksOnly),
        expected
    );
    assert_eq!(
        estimate_model_input_tokens(&reasoning_items, ReasoningTokenAccounting::Exclude),
        0
    );
    // Avoid double-counting when visible text mirrors SignedThinking.text.
    assert_eq!(
        estimate_reasoning_tokens(
            "short note",
            &blocks[..1],
            ReasoningTokenAccounting::Include
        ),
        estimate_text_tokens("short note")
    );
}

#[test]
fn compaction_window_planning_counts_only_replay_blocks_for_replay_blocks_only_providers() {
    use crate::compaction::{CitationCompactionPolicy, CompactionError, CompactionWindowBudget};
    use crate::token_estimate::ReasoningTokenAccounting;
    use merry_llm::ReasoningReplayBlock;

    let policy = CitationCompactionPolicy::default()
        .with_retained_model_turns(1)
        .expect("valid retained turns");
    let budget = CompactionWindowBudget::new(64_000, 200, 0, 0, 128).expect("valid budget");
    let push_text_turn = |session: &mut SessionState, user: &str, reasoning: Option<String>| {
        let turn = session.begin_model_turn().expect("turn begins");
        session.record_user_message_body(turn, user).expect("user");
        session
            .record_assistant_text_output(turn, "ok".to_owned(), reasoning)
            .expect("assistant");
        session.close_model_response(turn, false).expect("closes");
    };

    let mut plain_session = SessionState::new(session_id());
    push_text_turn(&mut plain_session, "turn 1", None);
    push_text_turn(&mut plain_session, "turn 2", Some("r".repeat(100 * 1024)));

    assert!(
        plain_session
            .plan_compaction_window(
                policy,
                budget.with_reasoning_tokens(ReasoningTokenAccounting::ReplayBlocksOnly),
            )
            .expect("empty replay_blocks must count as 0 for ReplayBlocksOnly")
            .is_some()
    );
    assert!(matches!(
        plain_session.plan_compaction_window(
            policy,
            budget.with_reasoning_tokens(ReasoningTokenAccounting::Include),
        ),
        Err(RuntimeError::Compaction {
            source: CompactionError::MinimumRawTurnCannotFit { .. }
        })
    ));

    let mut replay_session = SessionState::new(session_id());
    push_text_turn(&mut replay_session, "turn 1", None);
    let t2 = replay_session.begin_model_turn().expect("t2");
    replay_session
        .record_user_message_body(t2, "turn 2")
        .expect("t2 user");
    let call = pending_tool_call("call-replay-block");
    replay_session
        .record_model_tool_call_response(
            t2,
            None,
            Vec::new(),
            vec![call.clone()],
            None,
            vec![ReasoningReplayBlock::SignedThinking {
                text: "thought ".repeat(200),
                signature: "sig-1".to_owned(),
            }],
        )
        .expect("t2 tool call");
    replay_session
        .submit_tool_result(
            ToolCallResult::succeeded(call.id().clone()),
            ToolOutput::text("done"),
        )
        .expect("t2 tool result");

    assert!(matches!(
        replay_session.plan_compaction_window(
            policy,
            budget.with_reasoning_tokens(ReasoningTokenAccounting::ReplayBlocksOnly),
        ),
        Err(RuntimeError::Compaction {
            source: CompactionError::MinimumRawTurnCannotFit { .. }
        })
    ));
}
