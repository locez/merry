//! Deterministic token estimates used by request budgeting and compaction planning.

use crate::StoredMediaRef;
use merry_core::{MediaKind, MimeType};
use merry_llm::{
    ModelCapabilities, ModelContent, ModelInputItem, ModelMedia, ModelRequest, ModelResponseFormat,
    ReasoningInputReplay, ReasoningReplayBlock,
};

mod calibration;

pub(crate) use calibration::{
    RequestTokenCalibration, RequestTokenObservation, TokenEstimateScale,
};

/// How replayed assistant reasoning items count toward estimated input tokens.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum ReasoningTokenAccounting {
    /// Exclude reasoning items because the target provider drops them on the wire.
    #[default]
    Exclude,
    /// Include plain-text reasoning items because the target provider replays them on the wire.
    Include,
    /// Count only structured replay blocks because the target provider never replays raw text.
    ReplayBlocksOnly,
}

impl ReasoningTokenAccounting {
    #[must_use]
    pub(crate) const fn from_capabilities(capabilities: &ModelCapabilities) -> Self {
        match capabilities.reasoning_input_replay() {
            ReasoningInputReplay::None => Self::Exclude,
            ReasoningInputReplay::PlainText => Self::Include,
            ReasoningInputReplay::ReplayBlocksOnly => Self::ReplayBlocksOnly,
        }
    }
}

/// Estimates the complete input, including tools and response schemas, before calibration.
pub(crate) fn estimate_request_input_tokens(
    request: &ModelRequest,
    reasoning: ReasoningTokenAccounting,
) -> u64 {
    estimate_model_input_tokens(request.input(), reasoning)
        .saturating_add(estimate_request_contract_tokens(request))
}

/// Estimates provider-visible tools and response schemas in addition to messages.
pub(crate) fn estimate_request_contract_tokens(request: &ModelRequest) -> u64 {
    let tools = request
        .tools()
        .iter()
        .map(|tool| {
            estimate_text_tokens(tool.name().as_str())
                + estimate_text_tokens(tool.description())
                + estimate_text_tokens(&tool.input_schema().as_schema().as_value().to_string())
        })
        .sum::<u64>();
    let format = match request.response_format() {
        Some(ModelResponseFormat::StructuredOutput(format)) => {
            estimate_text_tokens(&format.schema().as_value().to_string())
        }
        Some(ModelResponseFormat::JsonObject) | None => 0,
    };
    tools.saturating_add(format)
}

/// Bytes per token used by the deterministic base text estimate.
///
/// Primary request budgets and destination-history planning apply session-owned
/// usage calibration on top. Independent compactor requests do not inherit that
/// model's multiplier. This remains distinct from compaction's accepted-output
/// byte ceiling ([`crate::compaction`]), which adds slack so a checkpoint that
/// fits the token budget is not rejected on byte count.
pub(crate) const BYTES_PER_TOKEN: u64 = 4;

pub(crate) fn estimate_model_input_tokens(
    input: &[ModelInputItem],
    reasoning: ReasoningTokenAccounting,
) -> u64 {
    input
        .iter()
        .map(|item| estimate_model_input_item_tokens(item, reasoning))
        .sum()
}

pub(crate) fn estimate_text_tokens(text: &str) -> u64 {
    estimate_utf8_tokens(u64::try_from(text.len()).unwrap_or(u64::MAX))
}

pub(crate) const fn estimate_utf8_tokens(bytes: u64) -> u64 {
    bytes.div_ceil(BYTES_PER_TOKEN)
}

pub(crate) fn estimate_reasoning_tokens(
    text: &str,
    replay_blocks: &[ReasoningReplayBlock],
    accounting: ReasoningTokenAccounting,
) -> u64 {
    let replay_tokens = || -> u64 {
        replay_blocks
            .iter()
            .map(|block| match block {
                ReasoningReplayBlock::SignedThinking { text, .. } => estimate_text_tokens(text),
                ReasoningReplayBlock::EncryptedReasoning { summary, .. } => {
                    summary.iter().map(|s| estimate_text_tokens(s)).sum()
                }
                _ => 0,
            })
            .sum()
    };
    match accounting {
        ReasoningTokenAccounting::Exclude => 0,
        ReasoningTokenAccounting::ReplayBlocksOnly => replay_tokens(),
        ReasoningTokenAccounting::Include => estimate_text_tokens(text).max(replay_tokens()),
    }
}

fn estimate_model_input_item_tokens(
    item: &ModelInputItem,
    reasoning_accounting: ReasoningTokenAccounting,
) -> u64 {
    match item {
        ModelInputItem::Message(message) => estimate_model_content_tokens(message.content()),
        ModelInputItem::Reasoning(reasoning) => estimate_reasoning_tokens(
            reasoning.text(),
            reasoning.replay_blocks(),
            reasoning_accounting,
        ),
        ModelInputItem::ToolCall(call) => {
            estimate_text_tokens(call.name().as_str())
                + estimate_text_tokens(
                    &serde_json::to_string(call.arguments().as_object())
                        .expect("tool arguments must serialize for budget estimation"),
                )
        }
        ModelInputItem::ToolResult(result) => estimate_media_tokens(
            estimate_text_tokens(result.content().as_str()),
            result.media().iter(),
        ),
    }
}

fn estimate_model_content_tokens(content: &ModelContent) -> u64 {
    estimate_media_tokens(estimate_text_tokens(content.as_text()), content.media())
}

pub(crate) fn estimate_stored_media_tokens(items: &[StoredMediaRef]) -> u64 {
    items.iter().fold(0_u64, |acc, m| {
        let s = &m.summary;
        acc.saturating_add(estimate_one_media_tokens(
            s.kind,
            &s.mime_type,
            s.byte_len,
            s.width,
            s.height,
            s.duration_ms,
            s.page_count,
        ))
    })
}

fn estimate_media_tokens<'a>(base: u64, media: impl Iterator<Item = &'a ModelMedia>) -> u64 {
    media.fold(base, |acc, m| {
        acc.saturating_add(estimate_one_media_tokens(
            m.kind,
            &m.mime_type,
            m.byte_len,
            m.width,
            m.height,
            m.duration_ms,
            m.page_count,
        ))
    })
}

fn estimate_one_media_tokens(
    kind: MediaKind,
    mime: &MimeType,
    byte_len: u64,
    width: Option<u32>,
    height: Option<u32>,
    duration_ms: Option<u64>,
    page_count: Option<u32>,
) -> u64 {
    match kind {
        MediaKind::Image => {
            let px = u64::from(width.unwrap_or(1024)) * u64::from(height.unwrap_or(1024));
            px.div_ceil(750).max(85)
        }
        MediaKind::Audio => duration_ms.map_or_else(
            || byte_len.div_ceil(2_000).max(32),
            |ms| ms.div_ceil(1_000).saturating_mul(32).max(32),
        ),
        MediaKind::Video => duration_ms.map_or_else(
            || byte_len.div_ceil(4_000).max(258),
            |ms| ms.div_ceil(1_000).saturating_mul(258).max(258),
        ),
        MediaKind::Document if mime.as_str() == "application/pdf" => page_count.map_or_else(
            || byte_len.div_ceil(10_000).clamp(1, 200).saturating_mul(258),
            |p| u64::from(p.max(1)).saturating_mul(258),
        ),
        MediaKind::Document => estimate_utf8_tokens(byte_len).max(64),
        MediaKind::Binary => byte_len.div_ceil(1_024).max(64),
    }
}

#[cfg(test)]
mod tests {
    use super::{ReasoningTokenAccounting, estimate_model_input_item_tokens, estimate_text_tokens};
    use merry_llm::{
        ModelContent, ModelInputItem, ModelMedia, ModelMessage, ModelMessageRole, ModelToolCallId,
        ModelToolResult, ModelToolResultContent,
    };
    use std::sync::Arc;

    #[test]
    fn image_token_estimate_adds_each_image_to_the_text_projection() {
        let png = Arc::<[u8]>::from([137, 80, 78, 71, 13, 10, 26, 10]);
        let content = ModelContent::user_with_media(
            "inspect [Image #1] and [Image #2]",
            vec![
                ModelMedia::png("[Image #1]", Arc::clone(&png), 1, 1).expect("valid small image"),
                ModelMedia::png("[Image #2]", png, 1_000, 1_000).expect("valid large image"),
            ],
        )
        .expect("valid image content");
        let text_tokens = estimate_text_tokens(content.as_text());
        let item = ModelInputItem::Message(
            ModelMessage::new(ModelMessageRole::User, content).expect("valid user message"),
        );

        assert_eq!(
            estimate_model_input_item_tokens(&item, ReasoningTokenAccounting::Include),
            text_tokens + 85 + 1_000_000_u64.div_ceil(750)
        );
    }

    #[test]
    fn tool_result_image_token_estimate_adds_attached_images() {
        let png = Arc::<[u8]>::from([137, 80, 78, 71, 13, 10, 26, 10]);
        let result = ModelToolResult::succeeded(
            ModelToolCallId::new("call-img").expect("valid call id"),
            ModelToolResultContent::text("assets/ui.png: png image").expect("valid text"),
        )
        .with_media(vec![
            ModelMedia::png("assets/ui.png", png, 1_200, 800).expect("valid image"),
        ]);
        let text_tokens = estimate_text_tokens(result.content().as_str());
        let item = ModelInputItem::ToolResult(result);

        assert_eq!(
            estimate_model_input_item_tokens(&item, ReasoningTokenAccounting::Include),
            text_tokens + (1_200_u64 * 800).div_ceil(750)
        );
    }

    #[test]
    fn reasoning_token_accounting_distinguishes_plain_text_and_replay_blocks_only() {
        use super::estimate_reasoning_tokens;
        use merry_llm::{
            ModelCapabilities, ModelReasoning, ReasoningInputReplay, ReasoningReplayBlock,
        };

        let huge_text = "x".repeat(100 * 1024);
        assert_eq!(
            estimate_reasoning_tokens(&huge_text, &[], ReasoningTokenAccounting::ReplayBlocksOnly),
            0
        );
        assert_eq!(
            estimate_reasoning_tokens(&huge_text, &[], ReasoningTokenAccounting::Exclude),
            0
        );
        assert_eq!(
            estimate_reasoning_tokens(&huge_text, &[], ReasoningTokenAccounting::Include),
            estimate_text_tokens(&huge_text)
        );

        let blocks = vec![
            ReasoningReplayBlock::SignedThinking {
                text: "signed thought".to_owned(),
                signature: "S".repeat(1024),
            },
            ReasoningReplayBlock::EncryptedReasoning {
                id: Some("rs_1".to_owned()),
                summary: vec!["encrypted summary".to_owned()],
                encrypted_content: "E".repeat(1024),
            },
        ];
        let expected_replay =
            estimate_text_tokens("signed thought") + estimate_text_tokens("encrypted summary");
        assert_eq!(
            estimate_reasoning_tokens(
                &huge_text,
                &blocks,
                ReasoningTokenAccounting::ReplayBlocksOnly
            ),
            expected_replay
        );
        assert_eq!(
            estimate_reasoning_tokens(&huge_text, &blocks, ReasoningTokenAccounting::Include),
            estimate_text_tokens(&huge_text)
        );

        let item = ModelInputItem::Reasoning(
            ModelReasoning::new(&huge_text).expect("valid plain-text reasoning"),
        );
        assert_eq!(
            estimate_model_input_item_tokens(&item, ReasoningTokenAccounting::ReplayBlocksOnly),
            0
        );
        assert_eq!(
            estimate_model_input_item_tokens(&item, ReasoningTokenAccounting::Include),
            estimate_text_tokens(&huge_text)
        );

        let base = ModelCapabilities::default();
        assert_eq!(
            ReasoningTokenAccounting::from_capabilities(&base),
            ReasoningTokenAccounting::Exclude
        );
        assert_eq!(
            ReasoningTokenAccounting::from_capabilities(
                &base
                    .clone()
                    .with_reasoning_input_replay(ReasoningInputReplay::PlainText)
            ),
            ReasoningTokenAccounting::Include
        );
        assert_eq!(
            ReasoningTokenAccounting::from_capabilities(
                &base.with_reasoning_input_replay(ReasoningInputReplay::ReplayBlocksOnly)
            ),
            ReasoningTokenAccounting::ReplayBlocksOnly
        );
    }
}
