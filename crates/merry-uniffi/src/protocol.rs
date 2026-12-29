//! Typed UniFFI message envelopes and conversions for agent runs and interactive sessions.

use crate::{
    config::HookPointKind,
    error::{self, MerryFfiError},
    media::{self, MediaAttachmentRecord},
};
use merry::{
    AgentInputItem, AgentInputSnapshot, CompactionOutcome,
    binding::{
        ErrorInfo, OwnedAgentRunMessage, ToolCallId, ToolInvocationContent, ToolInvocationResult,
        ToolInvocationSubmission,
    },
};

/// One host-executed tool invocation inside a batch.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ToolInvocationItem {
    pub call_id: String,
    pub tool_name: String,
    pub arguments_json: String,
}

/// Content returned by a host-executed tool call.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum ToolInvocationContentRecord {
    Text { text: String },
    Json { json: String },
}

impl ToolInvocationContentRecord {
    fn into_merry(self) -> Result<ToolInvocationContent, MerryFfiError> {
        match self {
            Self::Text { text } => Ok(ToolInvocationContent::text(text)),
            Self::Json { json } => ToolInvocationContent::json(json)
                .map_err(|err| error::protocol_error(err.to_string())),
        }
    }
}

/// Result of one host-executed tool call submitted back to Rust.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum ToolInvocationResultItem {
    Succeeded {
        call_id: String,
        content: ToolInvocationContentRecord,
        media: Vec<MediaAttachmentRecord>,
        artifacts: Vec<String>,
    },
    Failed {
        call_id: String,
        content: ToolInvocationContentRecord,
        error_code: String,
        error_message: String,
        media: Vec<MediaAttachmentRecord>,
        artifacts: Vec<String>,
    },
}

impl ToolInvocationResultItem {
    pub(crate) fn into_merry(self) -> Result<ToolInvocationResult, MerryFfiError> {
        let (call_id, content, diagnostic, media, artifacts) = match self {
            Self::Succeeded {
                call_id,
                content,
                media,
                artifacts,
            } => (call_id, content, None, media, artifacts),
            Self::Failed {
                call_id,
                content,
                error_code,
                error_message,
                media,
                artifacts,
            } => {
                let diag = ErrorInfo::new(&error_code, &error_message).map_err(|err| {
                    error::protocol_error(format!("tool failure diagnostic is invalid: {err}"))
                })?;
                (call_id, content, Some(diag), media, artifacts)
            }
        };
        let call_id = ToolCallId::new(&call_id)
            .map_err(|err| error::protocol_error(format!("tool call id is invalid: {err}")))?;
        let content = content.into_merry()?;
        let base = match diagnostic {
            None => ToolInvocationResult::succeeded(call_id, content),
            Some(diag) => ToolInvocationResult::failed(call_id, content, diag),
        };
        let artifacts = artifacts
            .iter()
            .map(|id| media::parse_artifact_id(id))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(base
            .with_media(media::attachments_to_merry(media)?)
            .with_artifacts(artifacts))
    }
}

/// Outcome returned after submitting a tool invocation batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ToolSubmissionStatus {
    Accepted,
    RejectedAndRecorded,
}

impl TryFrom<ToolInvocationSubmission> for ToolSubmissionStatus {
    type Error = MerryFfiError;

    fn try_from(submission: ToolInvocationSubmission) -> Result<Self, Self::Error> {
        match submission {
            ToolInvocationSubmission::Accepted => Ok(Self::Accepted),
            ToolInvocationSubmission::RejectedAndRecorded => Ok(Self::RejectedAndRecorded),
            _ => Err(error::protocol_error(
                "unsupported provider-neutral tool invocation submission variant",
            )),
        }
    }
}

/// Owned message emitted by `MerryAgentRun::next_message`.
///
/// Exact JSON payload root types:
/// - `Event.event_json`: raw `merry_core::RuntimeEvent` JSON (unwrapped).
/// - `ToolInvocations.invocations[*].arguments_json`: raw `merry_core::ToolCallArguments` JSON object.
/// - `HookInvocation.invocation_json`: raw `merry::HookInvocation` JSON (`{ id, request }`).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum AgentRunMessage {
    Event {
        event_json: String,
    },
    ToolInvocations {
        batch_id: String,
        invocations: Vec<ToolInvocationItem>,
    },
    HookInvocation {
        invocation_id: String,
        hook_point: HookPointKind,
        invocation_json: String,
    },
}

pub(crate) fn message_from_merry(
    message: &OwnedAgentRunMessage,
) -> Result<AgentRunMessage, MerryFfiError> {
    match message {
        OwnedAgentRunMessage::Event(event) => {
            let event_json = serde_json::to_string(event.as_ref())
                .map_err(|err| error::serialization_error(&err))?;
            Ok(AgentRunMessage::Event { event_json })
        }
        OwnedAgentRunMessage::ToolInvocations { batch } => {
            let mut invocations = Vec::with_capacity(batch.len());
            for item in batch.invocations() {
                let arguments_json = serde_json::to_string(item.arguments())
                    .map_err(|err| error::serialization_error(&err))?;
                invocations.push(ToolInvocationItem {
                    call_id: item.id().to_string(),
                    tool_name: item.name().to_string(),
                    arguments_json,
                });
            }
            Ok(AgentRunMessage::ToolInvocations {
                batch_id: batch.id().to_string(),
                invocations,
            })
        }
        OwnedAgentRunMessage::HookInvocation { invocation } => {
            let invocation_json = serde_json::to_string(invocation.as_ref())
                .map_err(|err| error::serialization_error(&err))?;
            Ok(AgentRunMessage::HookInvocation {
                invocation_id: invocation.id().to_string(),
                hook_point: HookPointKind::from(invocation.request().point()),
                invocation_json,
            })
        }
        _ => Err(error::protocol_error(
            "unsupported provider-neutral agent run message variant",
        )),
    }
}

/// Queued interactive input item returned by `submit_input`.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct InteractiveInputItemInfo {
    pub id: u64,
    pub text: String,
}

impl From<&AgentInputItem> for InteractiveInputItemInfo {
    fn from(item: &AgentInputItem) -> Self {
        Self {
            id: item.id().as_u64(),
            text: item.text().to_owned(),
        }
    }
}

/// Positioned entry in an interactive input queue snapshot.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct QueuedInputInfo {
    pub id: u64,
    pub text: String,
    pub position: u64,
}

/// Snapshot of an interactive session's pending input queue.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct InteractiveInputSnapshotInfo {
    pub items: Vec<QueuedInputInfo>,
    pub paused: bool,
}

impl From<&AgentInputSnapshot> for InteractiveInputSnapshotInfo {
    fn from(snapshot: &AgentInputSnapshot) -> Self {
        let items = snapshot
            .items
            .iter()
            .enumerate()
            .map(|(position, item)| QueuedInputInfo {
                id: item.id().as_u64(),
                text: item.text().to_owned(),
                position: u64::try_from(position).unwrap_or(u64::MAX),
            })
            .collect();
        Self {
            items,
            paused: snapshot.paused,
        }
    }
}

/// Summary returned after context compaction writes a checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CompactionOutcomeInfo {
    pub checkpoint_id: String,
    pub covered_model_turn_count: u64,
    pub covered_history_item_count: u64,
    pub retained_history_item_count: u64,
}

impl From<&CompactionOutcome> for CompactionOutcomeInfo {
    fn from(outcome: &CompactionOutcome) -> Self {
        Self {
            checkpoint_id: outcome.checkpoint_id().as_str().to_owned(),
            covered_model_turn_count: u64::try_from(outcome.covered_model_turn_count())
                .unwrap_or(u64::MAX),
            covered_history_item_count: u64::try_from(outcome.covered_history_item_count())
                .unwrap_or(u64::MAX),
            retained_history_item_count: u64::try_from(outcome.retained_history_item_count())
                .unwrap_or(u64::MAX),
        }
    }
}
