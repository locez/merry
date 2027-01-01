use crate::{
    CheckpointDecision,
    runtime::{
        request_context_budget, step_usage_context_snapshot, tests::support::common::named_model,
    },
};
use merry_llm::{
    GenerationConfig, ModelCapabilities, ModelContent, ModelInputItem, ModelMessage,
    ModelMessageRole, ModelRequest,
};

#[test]
fn request_context_budget_uses_the_dynamic_body_estimate() {
    let capabilities = ModelCapabilities::new(true, true, false, true, Some(100_000), Some(10_000))
        .expect("valid capabilities");
    let request = ModelRequest::new_with_input_and_stable_prefix(
        named_model("fake/budget-test"),
        vec![
            ModelInputItem::Message(
                ModelMessage::new(
                    ModelMessageRole::System,
                    ModelContent::text("Base instructions.").expect("valid content"),
                )
                .expect("valid message"),
            ),
            ModelInputItem::Message(
                ModelMessage::new(
                    ModelMessageRole::User,
                    ModelContent::text(&"a".repeat(320_000)).expect("valid content"),
                )
                .expect("valid message"),
            ),
        ],
        Vec::new(),
        GenerationConfig::new(Some(10_000), false).expect("valid generation"),
        1,
    )
    .expect("valid request");

    let budget = request_context_budget(&capabilities, &request, None, Default::default())
        .expect("budget should calculate");

    assert_eq!(
        budget.window.source(),
        crate::ContextWindowSource::ProviderCapabilities
    );
    assert_eq!(budget.decision, CheckpointDecision::Compact);
    assert!(budget.dynamic_body_estimated_tokens >= budget.budget.compact_at_tokens());
    assert!(budget.dynamic_body_estimated_tokens < budget.budget.body_budget_tokens());

    let usage = step_usage_context_snapshot(Some(&budget), true);
    assert_eq!(
        usage
            .compaction
            .expect("compaction usage should be available")
            .dynamic_body_estimated_tokens,
        budget.dynamic_body_estimated_tokens
    );
}

#[test]
fn calibrated_budget_counts_fixed_input_and_body_without_scaling_output_reserve() {
    let capabilities = ModelCapabilities::new(true, true, false, true, Some(100_000), Some(10_000))
        .expect("capabilities");
    let provider = merry_core::ProviderName::new("calibrated-provider").expect("provider");
    let request = ModelRequest::new_with_input_and_stable_prefix(
        named_model("calibrated-model"),
        vec![
            ModelInputItem::Message(
                ModelMessage::new(
                    ModelMessageRole::System,
                    ModelContent::text(&"rules ".repeat(8_000)).expect("text"),
                )
                .expect("message"),
            ),
            ModelInputItem::Message(
                ModelMessage::new(
                    ModelMessageRole::User,
                    ModelContent::text(&"body ".repeat(40_000)).expect("text"),
                )
                .expect("message"),
            ),
        ],
        Vec::new(),
        GenerationConfig::default(),
        1,
    )
    .expect("request");
    let calibration = crate::token_estimate::RequestTokenCalibration::observe(
        None,
        crate::token_estimate::RequestTokenObservation::new(
            &provider,
            &request,
            crate::token_estimate::ReasoningTokenAccounting::Exclude,
        ),
        crate::token_estimate::estimate_request_input_tokens(
            &request,
            crate::token_estimate::ReasoningTokenAccounting::Exclude,
        ) * 2,
    )
    .expect("calibration");
    let baseline = request_context_budget(&capabilities, &request, None, Default::default())
        .expect("baseline budget");
    let corrected = request_context_budget(
        &capabilities,
        &request,
        None,
        calibration.scale_for(&provider, &request),
    )
    .expect("corrected budget");
    assert_eq!(baseline.decision, CheckpointDecision::Continue);
    assert_eq!(corrected.decision, CheckpointDecision::Compact);
    assert_eq!(
        corrected.budget.stable_prefix_tokens(),
        baseline.budget.stable_prefix_tokens() * 2
    );
    assert_eq!(
        corrected.dynamic_body_estimated_tokens,
        baseline.dynamic_body_estimated_tokens * 2
    );
    assert_eq!(
        corrected.budget.effective_window_tokens(),
        baseline.budget.effective_window_tokens()
    );
    assert_eq!(
        corrected.budget.output_reserve_tokens(),
        baseline.budget.output_reserve_tokens()
    );
    assert_eq!(
        corrected.budget.body_budget_tokens(),
        baseline.budget.body_budget_tokens() - baseline.budget.stable_prefix_tokens()
    );
    assert_eq!(
        corrected.budget.compact_at_tokens(),
        corrected
            .budget
            .body_budget_tokens()
            .saturating_mul(85)
            .div_ceil(100)
    );
}

#[test]
fn request_context_budget_derives_default_output_reserve_from_window() {
    let request = ModelRequest::new(
        named_model("fake/default-output-reserve"),
        vec![
            ModelMessage::new(
                ModelMessageRole::User,
                ModelContent::text("Need budget.").expect("valid content"),
            )
            .expect("valid message"),
        ],
        Vec::new(),
        GenerationConfig::default(),
    )
    .expect("valid request");

    for (window, expected_output_reserve) in [
        (32_000, 3_200),
        (64_000, 3_200),
        (128_000, 6_400),
        (256_000, 8_192),
        (512_000, 8_192),
        (1_000_000, 8_192),
        (2_000_000, 8_192),
    ] {
        let capabilities = ModelCapabilities::new(true, true, false, true, Some(window), None)
            .expect("valid capabilities");
        let budget = request_context_budget(&capabilities, &request, None, Default::default())
            .expect("budget should calculate");

        assert_eq!(
            budget.budget.output_reserve_tokens(),
            expected_output_reserve
        );
    }
}

#[test]
fn request_context_budget_uses_codex_style_fallback_for_unknown_models() {
    let capabilities =
        ModelCapabilities::new(true, true, false, true, None, None).expect("valid capabilities");
    let request = ModelRequest::new(
        named_model("unknown/model"),
        vec![
            ModelMessage::new(
                ModelMessageRole::User,
                ModelContent::text("Need budget.").expect("valid content"),
            )
            .expect("valid message"),
        ],
        Vec::new(),
        GenerationConfig::default(),
    )
    .expect("valid request");

    let budget = request_context_budget(&capabilities, &request, None, Default::default())
        .expect("budget should calculate");

    assert_eq!(budget.window.tokens(), 272_000);
    assert_eq!(budget.window.source(), crate::ContextWindowSource::Fallback);
    assert_eq!(budget.budget.effective_window_tokens(), 258_400);
}

#[test]
fn request_context_budget_prefers_an_explicit_window_override() {
    let capabilities = ModelCapabilities::new(true, true, false, true, Some(64_000), None)
        .expect("valid capabilities");
    let request = ModelRequest::new(
        named_model("configured/model"),
        vec![
            ModelMessage::new(
                ModelMessageRole::User,
                ModelContent::text("Need budget.").expect("valid content"),
            )
            .expect("valid message"),
        ],
        Vec::new(),
        GenerationConfig::default(),
    )
    .expect("valid request");

    let budget = request_context_budget(&capabilities, &request, Some(128_000), Default::default())
        .expect("budget should calculate");

    assert_eq!(budget.window.tokens(), 128_000);
    assert_eq!(
        budget.window.source(),
        crate::ContextWindowSource::ExplicitConfig
    );
}

#[test]
fn request_context_budget_counts_reasoning_only_when_provider_replays_it() {
    use merry_llm::{ReasoningInputReplay, ReasoningReplayBlock};

    let reasoning_request = |model: &str, reasoning: merry_llm::ModelReasoning| {
        ModelRequest::new_with_input_and_stable_prefix(
            named_model(model),
            vec![
                merry_llm::ModelInputItem::Reasoning(reasoning),
                merry_llm::ModelInputItem::Message(
                    ModelMessage::new(
                        ModelMessageRole::Assistant,
                        ModelContent::text("ok").expect("valid content"),
                    )
                    .expect("valid message"),
                ),
            ],
            Vec::new(),
            GenerationConfig::default(),
            0,
        )
        .expect("valid request")
    };
    let plain_request = reasoning_request(
        "deepseek-reasoner",
        merry_llm::ModelReasoning::new(&"thought ".repeat(200)).expect("valid reasoning"),
    );
    let block_request = reasoning_request(
        "gpt-5.4",
        merry_llm::ModelReasoning::with_replay_blocks(
            "summary text",
            vec![ReasoningReplayBlock::EncryptedReasoning {
                id: Some("rs_1".to_owned()),
                summary: vec!["encrypted summary ".repeat(40)],
                encrypted_content: "opaque".to_owned(),
            }],
        )
        .expect("valid replay reasoning"),
    );
    let without_replay = ModelCapabilities::new(true, true, false, true, Some(64_000), None)
        .expect("valid capabilities");
    let with_plain_replay = without_replay
        .clone()
        .with_reasoning_input_replay(ReasoningInputReplay::PlainText);
    let with_block_replay = without_replay
        .clone()
        .with_reasoning_input_replay(ReasoningInputReplay::ReplayBlocksOnly);

    let budget_without =
        request_context_budget(&without_replay, &plain_request, None, Default::default())
            .expect("budget without replay");
    let budget_plain =
        request_context_budget(&with_plain_replay, &plain_request, None, Default::default())
            .expect("budget with plain replay");
    let budget_blocks_plain =
        request_context_budget(&with_block_replay, &plain_request, None, Default::default())
            .expect("budget with block-only replay on plain reasoning");
    let budget_blocks_present =
        request_context_budget(&with_block_replay, &block_request, None, Default::default())
            .expect("budget with block-only replay and replay block");

    assert_eq!(
        budget_without.reasoning_tokens,
        crate::token_estimate::ReasoningTokenAccounting::Exclude
    );
    assert_eq!(
        budget_plain.reasoning_tokens,
        crate::token_estimate::ReasoningTokenAccounting::Include
    );
    assert_eq!(
        budget_blocks_plain.reasoning_tokens,
        crate::token_estimate::ReasoningTokenAccounting::ReplayBlocksOnly
    );
    assert_eq!(
        budget_blocks_plain.dynamic_body_estimated_tokens,
        budget_without.dynamic_body_estimated_tokens
    );
    assert!(
        budget_plain.dynamic_body_estimated_tokens > budget_without.dynamic_body_estimated_tokens
    );
    assert!(
        budget_blocks_present.dynamic_body_estimated_tokens
            > budget_without.dynamic_body_estimated_tokens
    );
}
