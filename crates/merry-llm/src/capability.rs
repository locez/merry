//! Model capability declarations.

use crate::{ModelCard, ModelError, ModelModalities};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Multimodal input, files API, and inline payload limits declared by a provider/model.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MediaCapabilities {
    #[serde(default, skip_serializing_if = "ModelModalities::is_empty")]
    pub input_modalities: ModelModalities,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_files_api: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_remote_urls: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_tool_result_media: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_assistant_media: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_inline_request_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_inline_part_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_inline_image_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_media_items_per_request: Option<u32>,
}

impl MediaCapabilities {
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Per-item inline base64 byte ceiling for `kind` (prefers `max_inline_image_bytes` for images).
    #[must_use]
    pub const fn inline_part_limit(&self, kind: merry_core::MediaKind) -> Option<u64> {
        if matches!(kind, merry_core::MediaKind::Image) && self.max_inline_image_bytes.is_some() {
            self.max_inline_image_bytes
        } else {
            self.max_inline_part_bytes
        }
    }
}

/// How outbound wire requests replay [`crate::ModelInputItem::Reasoning`] items:
/// `None` drops them, `PlainText` sends `reasoning_content`, and `ReplayBlocksOnly`
/// sends only structured [`crate::ReasoningReplayBlock`] items.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningInputReplay {
    #[default]
    None,
    PlainText,
    ReplayBlocksOnly,
}

/// Provider-neutral model capability flags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(into = "ModelCapabilitiesWire", try_from = "ModelCapabilitiesWire")]
pub struct ModelCapabilities {
    streaming: bool,
    tool_calls: bool,
    parallel_tool_calls: bool,
    usage_reporting: bool,
    max_input_tokens: Option<u64>,
    max_output_tokens: Option<u64>,
    reasoning_input_replay: ReasoningInputReplay,
    tool_choice_none_invalidates_messages_cache: bool,
    structured_output: bool,
    json_object: bool,
    media: MediaCapabilities,
}

impl ModelCapabilities {
    /// Creates a validated capability declaration.
    pub fn new(
        streaming: bool,
        tool_calls: bool,
        parallel_tool_calls: bool,
        usage_reporting: bool,
        max_input_tokens: Option<u64>,
        max_output_tokens: Option<u64>,
    ) -> Result<Self, ModelError> {
        validate_positive_optional("max_input_tokens", max_input_tokens)?;
        validate_positive_optional("max_output_tokens", max_output_tokens)?;

        if parallel_tool_calls && !tool_calls {
            return Err(ModelError::invalid_request(
                "parallel tool calls require tool call support",
            ));
        }

        Ok(Self {
            streaming,
            tool_calls,
            parallel_tool_calls,
            usage_reporting,
            max_input_tokens,
            max_output_tokens,
            reasoning_input_replay: ReasoningInputReplay::None,
            tool_choice_none_invalidates_messages_cache: false,
            structured_output: false,
            json_object: false,
            media: MediaCapabilities::default(),
        })
    }

    /// Whether this model can stream normalized events.
    #[must_use]
    pub fn supports_streaming(&self) -> bool {
        self.streaming
    }

    /// Whether this model can request tool calls.
    #[must_use]
    pub fn supports_tool_calls(&self) -> bool {
        self.tool_calls
    }

    /// Whether this model can request more than one pending tool call at a time.
    #[must_use]
    pub fn supports_parallel_tool_calls(&self) -> bool {
        self.parallel_tool_calls
    }

    /// Whether this model can report token usage.
    #[must_use]
    pub fn supports_usage_reporting(&self) -> bool {
        self.usage_reporting
    }

    /// Optional provider-reported input token limit.
    #[must_use]
    pub fn max_input_tokens(&self) -> Option<u64> {
        self.max_input_tokens
    }

    /// Optional provider-reported output token limit.
    #[must_use]
    pub fn max_output_tokens(&self) -> Option<u64> {
        self.max_output_tokens
    }

    /// Returns a copy with an explicit provider-reported input token limit.
    #[must_use]
    pub fn with_max_input_tokens(mut self, max_input_tokens: std::num::NonZeroU64) -> Self {
        self.max_input_tokens = Some(max_input_tokens.get());
        self
    }

    /// How outbound wire requests replay [`crate::ModelInputItem::Reasoning`] items.
    #[must_use]
    pub const fn reasoning_input_replay(&self) -> ReasoningInputReplay {
        self.reasoning_input_replay
    }

    /// Whether this provider serializes [`crate::ModelInputItem::Reasoning`]
    /// into outbound wire requests.
    #[must_use]
    pub const fn replays_reasoning_input(&self) -> bool {
        !matches!(self.reasoning_input_replay, ReasoningInputReplay::None)
    }

    /// Returns a copy declaring how outbound requests replay reasoning items.
    #[must_use]
    pub const fn with_reasoning_input_replay(mut self, mode: ReasoningInputReplay) -> Self {
        self.reasoning_input_replay = mode;
        self
    }

    /// Whether switching `tool_choice` to `none` invalidates cached message
    /// prefixes on this provider (true for Anthropic Messages, false for
    /// OpenAI Responses / Chat Completions).
    #[must_use]
    pub const fn tool_choice_none_invalidates_messages_cache(&self) -> bool {
        self.tool_choice_none_invalidates_messages_cache
    }

    /// Returns a copy declaring whether `tool_choice: none` invalidates
    /// cached message prefixes.
    #[must_use]
    pub const fn with_tool_choice_none_invalidates_messages_cache(
        mut self,
        invalidates: bool,
    ) -> Self {
        self.tool_choice_none_invalidates_messages_cache = invalidates;
        self
    }

    /// Whether this provider/model is confirmed to support native JSON Schema
    /// structured output (`json_schema` / `output_config.format`).
    #[must_use]
    pub const fn supports_structured_output(&self) -> bool {
        self.structured_output
    }

    /// Returns a copy declaring whether native JSON Schema structured output is supported.
    #[must_use]
    pub const fn with_structured_output(mut self, structured_output: bool) -> Self {
        self.structured_output = structured_output;
        self
    }

    /// Whether this provider/model is confirmed to support JSON object mode
    /// (`{"type": "json_object"}`).
    #[must_use]
    pub const fn supports_json_object(&self) -> bool {
        self.json_object
    }

    /// Returns a copy declaring whether JSON object mode is supported.
    #[must_use]
    pub const fn with_json_object(mut self, json_object: bool) -> Self {
        self.json_object = json_object;
        self
    }

    #[must_use]
    pub const fn media(&self) -> &MediaCapabilities {
        &self.media
    }
    #[must_use]
    pub const fn with_media(mut self, media: MediaCapabilities) -> Self {
        self.media = media;
        self
    }
    /// Folds `input_modalities` and `supports_structured_output` from a [`ModelCard`].
    #[must_use]
    pub fn with_model_card(mut self, card: &ModelCard) -> Self {
        self.media.input_modalities = card.input_modalities.unwrap_or(self.media.input_modalities);
        self.structured_output = card
            .supports_structured_output
            .unwrap_or(self.structured_output);
        self
    }
}

impl Default for ModelCapabilities {
    fn default() -> Self {
        Self {
            streaming: true,
            tool_calls: false,
            parallel_tool_calls: false,
            usage_reporting: false,
            max_input_tokens: None,
            max_output_tokens: None,
            reasoning_input_replay: ReasoningInputReplay::None,
            tool_choice_none_invalidates_messages_cache: false,
            structured_output: false,
            json_object: false,
            media: MediaCapabilities::default(),
        }
    }
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ModelCapabilitiesWire {
    streaming: bool,
    tool_calls: bool,
    parallel_tool_calls: bool,
    usage_reporting: bool,
    max_input_tokens: Option<u64>,
    max_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    replays_reasoning_input: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning_input_replay: Option<ReasoningInputReplay>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    tool_choice_none_invalidates_messages_cache: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    structured_output: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    json_object: bool,
    #[serde(default, skip_serializing_if = "MediaCapabilities::is_default")]
    media: MediaCapabilities,
}

impl From<ModelCapabilities> for ModelCapabilitiesWire {
    fn from(c: ModelCapabilities) -> Self {
        let replays = c.replays_reasoning_input();
        Self {
            streaming: c.streaming,
            tool_calls: c.tool_calls,
            parallel_tool_calls: c.parallel_tool_calls,
            usage_reporting: c.usage_reporting,
            max_input_tokens: c.max_input_tokens,
            max_output_tokens: c.max_output_tokens,
            replays_reasoning_input: replays,
            reasoning_input_replay: replays.then_some(c.reasoning_input_replay),
            tool_choice_none_invalidates_messages_cache: c
                .tool_choice_none_invalidates_messages_cache,
            structured_output: c.structured_output,
            json_object: c.json_object,
            media: c.media,
        }
    }
}

impl TryFrom<ModelCapabilitiesWire> for ModelCapabilities {
    type Error = ModelError;

    fn try_from(w: ModelCapabilitiesWire) -> Result<Self, Self::Error> {
        let replay = match w.reasoning_input_replay {
            Some(mode) => mode,
            None if w.replays_reasoning_input => ReasoningInputReplay::PlainText,
            None => ReasoningInputReplay::None,
        };
        Self::new(
            w.streaming,
            w.tool_calls,
            w.parallel_tool_calls,
            w.usage_reporting,
            w.max_input_tokens,
            w.max_output_tokens,
        )
        .map(|c| {
            c.with_reasoning_input_replay(replay)
                .with_tool_choice_none_invalidates_messages_cache(
                    w.tool_choice_none_invalidates_messages_cache,
                )
                .with_structured_output(w.structured_output)
                .with_json_object(w.json_object)
                .with_media(w.media)
        })
    }
}

fn validate_positive_optional(field: &'static str, value: Option<u64>) -> Result<(), ModelError> {
    if value == Some(0) {
        return Err(ModelError::invalid_request(format!(
            "{field} must be greater than zero"
        )));
    }

    Ok(())
}
