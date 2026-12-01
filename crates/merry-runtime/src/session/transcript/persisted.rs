//! Test-only persisted transcript DTOs and round-trip conversions.

use super::{
    ToolCallPromptProjection, ToolResultPayload, ToolResultPromptProjection, TranscriptItem,
    TranscriptItemId, UserInputOrigin,
};
use crate::{
    RuntimeError, UserImageInput,
    session::model_turns::{ModelTurnId, ModelTurnStatus},
};
use merry_core::{PendingToolCall, ToolCallId, ToolCallResult, ToolOutput};
use std::{collections::BTreeMap, sync::Arc};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PersistedUserImage {
    pub(crate) label: String,
    pub(crate) png_bytes: Arc<[u8]>,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

impl From<&UserImageInput> for PersistedUserImage {
    fn from(image: &UserImageInput) -> Self {
        Self {
            label: image.label().to_owned(),
            png_bytes: image.shared_png_bytes(),
            width: image.width(),
            height: image.height(),
        }
    }
}

impl TryFrom<PersistedUserImage> for UserImageInput {
    type Error = RuntimeError;

    fn try_from(image: PersistedUserImage) -> Result<Self, Self::Error> {
        Self::png(&image.label, image.png_bytes, image.width, image.height)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PersistedTranscript {
    pub(crate) items: Vec<PersistedTranscriptItem>,
    pub(crate) next_id: u64,
    pub(crate) model_turns: BTreeMap<ModelTurnId, ModelTurnStatus>,
    pub(crate) model_turn_sequences: BTreeMap<ModelTurnId, u64>,
    pub(crate) model_turn_timestamps: BTreeMap<ModelTurnId, u64>,
    pub(crate) next_model_turn_id: u64,
    pub(crate) pruned_through: Option<ModelTurnId>,
    pub(crate) pruned_external_turns: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PersistedTranscriptItem {
    UserMessage {
        id: u64,
        model_turn_id: ModelTurnId,
        text: String,
        images: Vec<PersistedUserImage>,
        origin: PersistedUserInputOrigin,
    },
    AssistantText {
        id: u64,
        model_turn_id: ModelTurnId,
        text: String,
    },
    AssistantReasoning {
        id: u64,
        model_turn_id: ModelTurnId,
        text: String,
    },
    ToolCall {
        id: u64,
        model_turn_id: ModelTurnId,
        call: PendingToolCall,
        prompt_projection: ToolCallPromptProjection,
    },
    ToolResult {
        id: u64,
        model_turn_id: ModelTurnId,
        call_id: ToolCallId,
        result: ToolCallResult,
        full_output: ToolOutput,
        model_output: Option<ToolOutput>,
        images: Vec<PersistedUserImage>,
        prompt_projection: ToolResultPromptProjection,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PersistedUserInputOrigin {
    ExternalUser,
    RuntimeControl,
}

impl From<UserInputOrigin> for PersistedUserInputOrigin {
    fn from(value: UserInputOrigin) -> Self {
        match value {
            UserInputOrigin::ExternalUser => Self::ExternalUser,
            UserInputOrigin::RuntimeControl => Self::RuntimeControl,
        }
    }
}

impl From<PersistedUserInputOrigin> for UserInputOrigin {
    fn from(value: PersistedUserInputOrigin) -> Self {
        match value {
            PersistedUserInputOrigin::ExternalUser => Self::ExternalUser,
            PersistedUserInputOrigin::RuntimeControl => Self::RuntimeControl,
        }
    }
}

impl From<&TranscriptItem> for PersistedTranscriptItem {
    fn from(value: &TranscriptItem) -> Self {
        match value {
            TranscriptItem::UserMessage {
                id,
                model_turn_id,
                text,
                images,
                origin,
            } => Self::UserMessage {
                id: id.as_u64(),
                model_turn_id: *model_turn_id,
                text: text.to_string(),
                images: images.iter().map(PersistedUserImage::from).collect(),
                origin: (*origin).into(),
            },
            TranscriptItem::AssistantText {
                id,
                model_turn_id,
                text,
            } => Self::AssistantText {
                id: id.as_u64(),
                model_turn_id: *model_turn_id,
                text: text.to_string(),
            },
            TranscriptItem::AssistantReasoning {
                id,
                model_turn_id,
                text,
            } => Self::AssistantReasoning {
                id: id.as_u64(),
                model_turn_id: *model_turn_id,
                text: text.to_string(),
            },
            TranscriptItem::ToolCall {
                id,
                model_turn_id,
                call,
                prompt_projection,
            } => Self::ToolCall {
                id: id.as_u64(),
                model_turn_id: *model_turn_id,
                call: call.clone(),
                prompt_projection: *prompt_projection,
            },
            TranscriptItem::ToolResult {
                id,
                model_turn_id,
                call_id,
                result,
                payload,
                prompt_projection,
            } => Self::ToolResult {
                id: id.as_u64(),
                model_turn_id: *model_turn_id,
                call_id: call_id.clone(),
                result: result.clone(),
                full_output: payload.full().clone(),
                model_output: payload.model().cloned(),
                images: payload
                    .images()
                    .iter()
                    .map(PersistedUserImage::from)
                    .collect(),
                prompt_projection: *prompt_projection,
            },
        }
    }
}

impl TryFrom<PersistedTranscriptItem> for TranscriptItem {
    type Error = RuntimeError;

    fn try_from(value: PersistedTranscriptItem) -> Result<Self, Self::Error> {
        Ok(match value {
            PersistedTranscriptItem::UserMessage {
                id,
                model_turn_id,
                text,
                images,
                origin,
            } => Self::UserMessage {
                id: TranscriptItemId::new(id),
                model_turn_id,
                text: text.into(),
                images: images
                    .into_iter()
                    .map(UserImageInput::try_from)
                    .collect::<Result<Vec<_>, _>>()?,
                origin: origin.into(),
            },
            PersistedTranscriptItem::AssistantText {
                id,
                model_turn_id,
                text,
            } => Self::AssistantText {
                id: TranscriptItemId::new(id),
                model_turn_id,
                text: text.into(),
            },
            PersistedTranscriptItem::AssistantReasoning {
                id,
                model_turn_id,
                text,
            } => Self::AssistantReasoning {
                id: TranscriptItemId::new(id),
                model_turn_id,
                text: text.into(),
            },
            PersistedTranscriptItem::ToolCall {
                id,
                model_turn_id,
                call,
                prompt_projection,
            } => Self::ToolCall {
                id: TranscriptItemId::new(id),
                model_turn_id,
                call,
                prompt_projection,
            },
            PersistedTranscriptItem::ToolResult {
                id,
                model_turn_id,
                call_id,
                result,
                full_output,
                model_output,
                images,
                prompt_projection,
            } => Self::ToolResult {
                id: TranscriptItemId::new(id),
                model_turn_id,
                call_id,
                result,
                payload: ToolResultPayload::new(
                    full_output,
                    model_output,
                    images
                        .into_iter()
                        .map(UserImageInput::try_from)
                        .collect::<Result<Vec<_>, _>>()?,
                ),
                prompt_projection,
            },
        })
    }
}
