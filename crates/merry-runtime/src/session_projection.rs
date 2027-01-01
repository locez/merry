use crate::session::TranscriptItemSnapshot;
use merry_core::{ImageSummary, PendingToolCall, ToolCallId, ToolCallResult, ToolOutput};

/// Read-only public projection of persisted session transcript items.
///
/// This is intended for UI/SDK resume views. It is not provider wire history and
/// does not mutate runtime state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionTranscriptItem {
    UserMessage {
        text: String,
        images: Vec<ImageSummary>,
    },
    AssistantText {
        text: String,
    },
    AssistantReasoning {
        text: String,
    },
    ToolCall {
        call: PendingToolCall,
    },
    ToolResult {
        call_id: ToolCallId,
        result: ToolCallResult,
        output: Option<ToolOutput>,
    },
}

impl From<TranscriptItemSnapshot> for SessionTranscriptItem {
    fn from(value: TranscriptItemSnapshot) -> Self {
        match value {
            TranscriptItemSnapshot::UserMessage { text, media, .. } => Self::UserMessage {
                text,
                images: media
                    .into_iter()
                    .filter(|m| m.summary.kind == merry_core::MediaKind::Image)
                    .map(|m| {
                        ImageSummary::new(
                            m.summary.label,
                            m.summary.width.unwrap_or(0),
                            m.summary.height.unwrap_or(0),
                        )
                    })
                    .collect(),
            },
            TranscriptItemSnapshot::AssistantText { text, .. } => Self::AssistantText { text },
            TranscriptItemSnapshot::AssistantReasoning { text, .. } => {
                Self::AssistantReasoning { text }
            }
            TranscriptItemSnapshot::ToolCall { call } => Self::ToolCall { call },
            TranscriptItemSnapshot::ToolResult {
                call_id,
                result,
                output,
                ..
            } => Self::ToolResult {
                call_id,
                result,
                output: Some(output),
            },
        }
    }
}
