//! Ordered model input and validated message contracts.

use crate::{
    ModelError,
    content::{ModelContent, validate_text},
    tool::{ModelToolCall, ModelToolCallId, ModelToolResult},
};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize, de};

/// Provider-neutral message role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModelMessageRole {
    /// Instructions from the system/developer layer after context compilation.
    System,
    /// User-originated request content after context compilation.
    User,
    /// Assistant-originated content included in the compiled snapshot.
    Assistant,
}

/// Provider-neutral message in a compiled model input snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelMessage {
    role: ModelMessageRole,
    content: ModelContent,
}

impl ModelMessage {
    /// Creates a validated model message.
    pub fn new(role: ModelMessageRole, content: ModelContent) -> Result<Self, ModelError> {
        if !content.has_media() {
            validate_text("ModelMessage content", content.as_text())?;
        }
        if role == ModelMessageRole::System && content.has_media() {
            return Err(ModelError::invalid_request(
                "ModelMessage media content is allowed only for user and assistant roles",
            ));
        }
        Ok(Self { role, content })
    }

    /// Message role.
    #[must_use]
    pub fn role(&self) -> ModelMessageRole {
        self.role
    }

    /// Message content.
    #[must_use]
    pub fn content(&self) -> &ModelContent {
        &self.content
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelMessageWire {
    role: ModelMessageRole,
    content: ModelContent,
}

impl<'de> Deserialize<'de> for ModelMessage {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = ModelMessageWire::deserialize(deserializer)?;
        Self::new(wire.role, wire.content).map_err(de::Error::custom)
    }
}

fn non_blank<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let value = String::deserialize(d)?;
    validate_text("ReasoningReplayBlock field", &value).map_err(de::Error::custom)?;
    Ok(value)
}

fn opt_non_blank<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let value = Option::<String>::deserialize(d)?;
    if let Some(text) = &value {
        validate_text("ReasoningReplayBlock id", text).map_err(de::Error::custom)?;
    }
    Ok(value)
}

/// Provider-neutral opaque reasoning block replayed across multi-turn tool loops.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReasoningReplayBlock {
    /// Signed thinking block (e.g. Anthropic `thinking`).
    SignedThinking {
        #[serde(default)]
        text: String,
        #[serde(deserialize_with = "non_blank")]
        signature: String,
    },
    /// Redacted thinking payload (e.g. Anthropic `redacted_thinking`).
    RedactedThinking {
        #[serde(deserialize_with = "non_blank")]
        data: String,
    },
    /// Encrypted reasoning item (e.g. OpenAI Responses `reasoning` with `store = false`).
    EncryptedReasoning {
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "opt_non_blank"
        )]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        summary: Vec<String>,
        #[serde(deserialize_with = "non_blank")]
        encrypted_content: String,
    },
    /// Thought signature paired with a model tool call (e.g. Gemini `thoughtSignature`).
    ToolCallSignature {
        call_id: ModelToolCallId,
        #[serde(deserialize_with = "non_blank")]
        signature: String,
    },
}

impl ReasoningReplayBlock {
    /// Validates provider-neutral invariants for this replay block.
    pub fn validate(&self) -> Result<(), ModelError> {
        match self {
            Self::SignedThinking { signature, .. } | Self::ToolCallSignature { signature, .. } => {
                validate_text("replay signature", signature)
            }
            Self::RedactedThinking { data } => validate_text("redacted data", data),
            Self::EncryptedReasoning {
                id,
                encrypted_content,
                ..
            } => {
                id.as_deref()
                    .map_or(Ok(()), |id| validate_text("reasoning id", id))?;
                validate_text("encrypted_content", encrypted_content)
            }
        }
    }
}

/// Provider-neutral assistant reasoning replayed into provider-visible history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelReasoning {
    text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    replay_blocks: Vec<ReasoningReplayBlock>,
}

impl ModelReasoning {
    /// Creates validated reasoning text without opaque replay blocks.
    pub fn new(text: &str) -> Result<Self, ModelError> {
        Self::with_replay_blocks(text, Vec::new())
    }

    /// Creates validated reasoning with optional text and opaque replay blocks.
    /// Empty text is allowed iff `replay_blocks` is non-empty.
    pub fn with_replay_blocks(
        text: &str,
        replay_blocks: Vec<ReasoningReplayBlock>,
    ) -> Result<Self, ModelError> {
        if replay_blocks.is_empty() {
            validate_text("ModelReasoning text", text)?;
        }
        replay_blocks
            .iter()
            .try_for_each(ReasoningReplayBlock::validate)?;
        Ok(Self {
            text: text.to_owned(),
            replay_blocks,
        })
    }

    /// Reasoning text content (may be empty when replay blocks are present).
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Validated opaque reasoning replay blocks.
    #[must_use]
    pub fn replay_blocks(&self) -> &[ReasoningReplayBlock] {
        &self.replay_blocks
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelReasoningWire {
    #[serde(default)]
    text: String,
    #[serde(default)]
    replay_blocks: Vec<ReasoningReplayBlock>,
}

impl<'de> Deserialize<'de> for ModelReasoning {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = ModelReasoningWire::deserialize(deserializer)?;
        Self::with_replay_blocks(&wire.text, wire.replay_blocks).map_err(de::Error::custom)
    }
}

/// Provider-neutral ordered model input item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    content = "item",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum ModelInputItem {
    /// User, assistant, or system text message.
    Message(ModelMessage),
    /// Assistant reasoning replayed before the assistant turn it belongs to.
    Reasoning(ModelReasoning),
    /// Model-requested tool call replayed into provider-visible history.
    ToolCall(ModelToolCall),
    /// Tool result replayed into provider-visible history.
    ToolResult(ModelToolResult),
}
