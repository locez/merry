//! Deterministic token estimates used by request budgeting and compaction planning.

use merry_llm::{
    ModelCapabilities, ModelContent, ModelImage, ModelInputItem, ModelRequest, ModelResponseFormat,
};

mod calibration;

pub(crate) use calibration::{
    RequestTokenCalibration, RequestTokenObservation, TokenEstimateScale,
};

/// Whether replayed assistant reasoning items count toward estimated input tokens.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum ReasoningTokenAccounting {
    /// Exclude reasoning items because the target provider drops them on the wire.
    #[default]
    Exclude,
    /// Include reasoning items because the target provider replays them on the wire.
    Include,
}

impl ReasoningTokenAccounting {
    #[must_use]
    pub(crate) const fn from_capabilities(capabilities: &ModelCapabilities) -> Self {
        if capabilities.replays_reasoning_input() {
            Self::Include
        } else {
            Self::Exclude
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

fn estimate_model_input_item_tokens(
    item: &ModelInputItem,
    reasoning_accounting: ReasoningTokenAccounting,
) -> u64 {
    match item {
        ModelInputItem::Message(message) => estimate_model_content_tokens(message.content()),
        ModelInputItem::Reasoning(reasoning) => match reasoning_accounting {
            ReasoningTokenAccounting::Include => estimate_text_tokens(reasoning.text()),
            ReasoningTokenAccounting::Exclude => 0,
        },
        ModelInputItem::ToolCall(call) => {
            estimate_text_tokens(call.name().as_str())
                + estimate_text_tokens(
                    &serde_json::to_string(call.arguments().as_object())
                        .expect("tool arguments must serialize for budget estimation"),
                )
        }
        ModelInputItem::ToolResult(result) => estimate_images_tokens(
            estimate_text_tokens(result.content().as_str()),
            result.images().iter(),
        ),
    }
}

fn estimate_model_content_tokens(content: &ModelContent) -> u64 {
    estimate_images_tokens(estimate_text_tokens(content.as_text()), content.images())
}

fn estimate_images_tokens<'a>(
    base_tokens: u64,
    images: impl Iterator<Item = &'a ModelImage>,
) -> u64 {
    images.fold(base_tokens, |estimated_tokens, image| {
        let pixels = u64::from(image.width()) * u64::from(image.height());
        estimated_tokens.saturating_add(pixels.div_ceil(750).max(85))
    })
}

#[cfg(test)]
mod tests {
    use super::{ReasoningTokenAccounting, estimate_model_input_item_tokens, estimate_text_tokens};
    use merry_llm::{
        ModelContent, ModelImage, ModelInputItem, ModelMessage, ModelMessageRole, ModelToolCallId,
        ModelToolResult, ModelToolResultContent,
    };
    use std::sync::Arc;

    #[test]
    fn image_token_estimate_adds_each_image_to_the_text_projection() {
        let png = Arc::<[u8]>::from([137, 80, 78, 71, 13, 10, 26, 10]);
        let content = ModelContent::user_with_images(
            "inspect [Image #1] and [Image #2]",
            vec![
                ModelImage::png("[Image #1]", Arc::clone(&png), 1, 1).expect("valid small image"),
                ModelImage::png("[Image #2]", png, 1_000, 1_000).expect("valid large image"),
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
        .with_images(vec![
            ModelImage::png("assets/ui.png", png, 1_200, 800).expect("valid image"),
        ]);
        let text_tokens = estimate_text_tokens(result.content().as_str());
        let item = ModelInputItem::ToolResult(result);

        assert_eq!(
            estimate_model_input_item_tokens(&item, ReasoningTokenAccounting::Include),
            text_tokens + (1_200_u64 * 800).div_ceil(750)
        );
    }
}
