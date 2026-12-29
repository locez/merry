use crate::{
    RuntimeError, StoredMediaRef,
    compaction::{CitationCompactionToolResult, CitationCompactionTurnItem, CompactionError},
    permission::PermissionReviewContextEntry,
    token_estimate::{BYTES_PER_TOKEN, estimate_stored_media_tokens, estimate_text_tokens},
};
use merry_core::{MediaSummary, PendingToolCall, ToolCallResult, ToolOutput, ToolOutputKind};
use std::{borrow::Cow, collections::BTreeSet, fmt::Write};

use super::transcript::{
    ToolCallPromptProjection, ToolResultPromptProjection, collapsed_tool_result_notice_json,
};

const PERMISSION_REVIEW_ENTRY_MAX_BYTES: usize = 2048;
const PERMISSION_REVIEW_TOOL_ARGS_MAX_BYTES: usize = 512;
const PERMISSION_REVIEW_SUCCEEDED_TOOL_CONTENT_MAX_BYTES: usize = 256;
const PERMISSION_REVIEW_FAILED_TOOL_CONTENT_MAX_BYTES: usize = 1024;

/// Fixed JSON keys, tags, ids, and separators one payload item adds beyond its text.
///
/// Measured against the serialized payload: a small user item carries about 60
/// bytes beyond its text, and a tool exchange about 160 because it also names the
/// call, the artifact, the result status, and the content kind. These constants
/// are upper bounds, because an underestimated envelope makes the planner believe
/// a larger covered window fits than the runtime can actually measure.
const COMPACTION_PAYLOAD_ITEM_ENVELOPE_BYTES: u64 = 64;
const COMPACTION_PAYLOAD_TOOL_ITEM_ENVELOPE_BYTES: u64 = 192;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CompactionHistoryItem<'a> {
    pub(super) history_id: u64,
    pub(super) kind: CompactionHistoryItemKind<'a>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CompactionHistoryItemKind<'a> {
    User {
        text: &'a str,
        media: &'a [StoredMediaRef],
    },
    Assistant {
        text: &'a str,
        media: &'a [StoredMediaRef],
    },
    ToolExchange {
        call: &'a PendingToolCall,
        result: &'a ToolCallResult,
        content: &'a ToolOutput,
        model_content: &'a ToolOutput,
        media: &'a [StoredMediaRef],
        call_prompt_projection: ToolCallPromptProjection,
        prompt_projection: ToolResultPromptProjection,
    },
}

impl<'a> CompactionHistoryItem<'a> {
    /// Returns whether this item is one user message.
    pub(super) const fn is_user(&self) -> bool {
        matches!(self.kind, CompactionHistoryItemKind::User { .. })
    }

    /// Returns whether this item is one tool exchange, call and result together.
    pub(super) const fn is_tool_exchange(&self) -> bool {
        matches!(self.kind, CompactionHistoryItemKind::ToolExchange { .. })
    }

    pub(super) fn user(history_id: u64, text: &'a str, media: &'a [StoredMediaRef]) -> Self {
        Self {
            history_id,
            kind: CompactionHistoryItemKind::User { text, media },
        }
    }

    pub(super) fn assistant(history_id: u64, text: &'a str, media: &'a [StoredMediaRef]) -> Self {
        Self {
            history_id,
            kind: CompactionHistoryItemKind::Assistant { text, media },
        }
    }

    pub(super) fn tool_exchange(
        history_id: u64,
        call: &'a PendingToolCall,
        result: &'a ToolCallResult,
        payload: &'a crate::session::transcript::ToolResultPayload,
        call_prompt_projection: ToolCallPromptProjection,
        prompt_projection: ToolResultPromptProjection,
    ) -> Self {
        Self {
            history_id,
            kind: CompactionHistoryItemKind::ToolExchange {
                call,
                result,
                content: payload.full(),
                model_content: payload.model().unwrap_or_else(|| payload.full()),
                media: payload.media(),
                call_prompt_projection,
                prompt_projection,
            },
        }
    }

    pub(super) fn to_compaction_turn_item(
        &self,
        ref_id: &str,
    ) -> Result<CitationCompactionTurnItem, RuntimeError> {
        let item = match &self.kind {
            CompactionHistoryItemKind::User { text, media } => CitationCompactionTurnItem::user(
                self.history_id,
                ref_id.to_owned(),
                append_media_placeholders(text, media),
            ),
            CompactionHistoryItemKind::Assistant { text, media } => {
                CitationCompactionTurnItem::assistant(
                    self.history_id,
                    ref_id.to_owned(),
                    append_media_placeholders(text, media),
                )
            }
            CompactionHistoryItemKind::ToolExchange {
                call,
                result,
                model_content,
                media,
                prompt_projection,
                ..
            } => {
                // The request already shortened this result, so the payload carries the
                // same notice instead of the collapsed body.
                let use_notice = *prompt_projection == ToolResultPromptProjection::Collapsed;
                let (content_kind, content) =
                    compaction_tool_result_text(result, model_content, use_notice);
                let body = if use_notice {
                    content.into_owned()
                } else {
                    append_media_placeholders(&content, media)
                };
                CitationCompactionTurnItem::tool_exchange(
                    self.history_id,
                    ref_id.to_owned(),
                    call.id(),
                    call.name().as_str().to_owned(),
                    serde_json::Value::Object(call.arguments().as_object().clone()),
                    CitationCompactionToolResult::new(result.status(), content_kind, body),
                )
            }
        };

        Ok(item)
    }

    pub(super) fn projected_token_estimate(
        &self,
        archived_tool_call_ids: &BTreeSet<merry_core::ToolCallId>,
    ) -> Result<u64, RuntimeError> {
        match &self.kind {
            CompactionHistoryItemKind::User { text, media }
            | CompactionHistoryItemKind::Assistant { text, media } => {
                Ok(estimate_text_tokens(text).saturating_add(estimate_stored_media_tokens(media)))
            }
            CompactionHistoryItemKind::ToolExchange {
                call,
                result,
                model_content,
                media,
                call_prompt_projection,
                prompt_projection,
                ..
            } => {
                match (*call_prompt_projection, *prompt_projection) {
                    (ToolCallPromptProjection::Hidden, ToolResultPromptProjection::Hidden) => {
                        return Ok(0);
                    }
                    (ToolCallPromptProjection::Full, ToolResultPromptProjection::Full)
                    | (ToolCallPromptProjection::Full, ToolResultPromptProjection::Collapsed) => {}
                    (ToolCallPromptProjection::Hidden, _)
                    | (ToolCallPromptProjection::Full, ToolResultPromptProjection::Hidden) => {
                        return Err(CompactionError::StaleWindow.into());
                    }
                }
                let arguments =
                    serde_json::to_string(call.arguments().as_object()).map_err(|error| {
                        CompactionError::PayloadSerialization {
                            message: error.to_string(),
                        }
                    })?;
                let collapsed = *prompt_projection == ToolResultPromptProjection::Collapsed
                    || archived_tool_call_ids.contains(call.id());
                let (_, result_text) =
                    compaction_tool_result_text(result, model_content, collapsed);
                let media_tokens = if collapsed {
                    0
                } else {
                    estimate_stored_media_tokens(media)
                };
                Ok(estimate_text_tokens(call.name().as_str())
                    .saturating_add(estimate_text_tokens(&arguments))
                    .saturating_add(estimate_text_tokens(&result_text))
                    .saturating_add(media_tokens))
            }
        }
    }

    /// Estimated tokens this item contributes to the compaction payload.
    ///
    /// Covered turns travel through the payload with the text the request itself
    /// shows, so an archived tool result contributes its artifact notice rather
    /// than the body the artifact holds. Window planning uses this estimate to cap
    /// how much history one compaction request reads.
    ///
    /// This estimate is not the authority. Text is measured from its raw byte
    /// length while the payload serializes it with JSON escaping, so content with
    /// many newlines can add up to one extra byte per escaped character, and the
    /// envelope constants only bound the fixed part. The authority is
    /// [`crate::compaction::CitationCompactionInput::covered_payload_token_estimate`],
    /// which measures the built payload; the runtime sizes a request from that
    /// value and re-plans when this estimate was too optimistic.
    pub(super) fn compaction_payload_token_estimate(&self) -> Result<u64, RuntimeError> {
        let (content_tokens, envelope_bytes) = match &self.kind {
            CompactionHistoryItemKind::User { text, media }
            | CompactionHistoryItemKind::Assistant { text, media } => (
                estimate_text_tokens(&append_media_placeholders(text, media)),
                COMPACTION_PAYLOAD_ITEM_ENVELOPE_BYTES,
            ),
            CompactionHistoryItemKind::ToolExchange {
                call,
                result,
                model_content,
                media,
                prompt_projection,
                ..
            } => {
                let collapsed = *prompt_projection == ToolResultPromptProjection::Collapsed;
                let result_text = compaction_tool_result_text(result, model_content, collapsed).1;
                let result_body = if collapsed {
                    result_text.into_owned()
                } else {
                    append_media_placeholders(&result_text, media)
                };
                let arguments =
                    serde_json::to_string(call.arguments().as_object()).map_err(|error| {
                        RuntimeError::from(CompactionError::PayloadSerialization {
                            message: error.to_string(),
                        })
                    })?;
                (
                    estimate_text_tokens(call.name().as_str())
                        .saturating_add(estimate_text_tokens(&arguments))
                        .saturating_add(estimate_text_tokens(&result_body)),
                    COMPACTION_PAYLOAD_TOOL_ITEM_ENVELOPE_BYTES,
                )
            }
        };
        Ok(content_tokens.saturating_add(envelope_bytes.div_ceil(BYTES_PER_TOKEN)))
    }

    pub(super) fn tool_result_archive_candidate(
        &self,
    ) -> Option<(u64, merry_core::ToolCallId, bool)> {
        match &self.kind {
            CompactionHistoryItemKind::ToolExchange {
                call,
                call_prompt_projection,
                prompt_projection,
                ..
            } => match (*call_prompt_projection, *prompt_projection) {
                (ToolCallPromptProjection::Full, ToolResultPromptProjection::Full) => {
                    Some((self.history_id, call.id().clone(), false))
                }
                (ToolCallPromptProjection::Full, ToolResultPromptProjection::Collapsed) => {
                    Some((self.history_id, call.id().clone(), true))
                }
                (ToolCallPromptProjection::Hidden, ToolResultPromptProjection::Hidden)
                | (ToolCallPromptProjection::Hidden, _)
                | (ToolCallPromptProjection::Full, ToolResultPromptProjection::Hidden) => None,
            },
            CompactionHistoryItemKind::User { .. }
            | CompactionHistoryItemKind::Assistant { .. } => None,
        }
    }
}

pub(super) fn permission_review_task_anchor_entry(objective: &str) -> PermissionReviewContextEntry {
    PermissionReviewContextEntry::new(
        "task_anchor",
        crate::compaction::bounded_excerpt(objective, PERMISSION_REVIEW_ENTRY_MAX_BYTES),
    )
}

pub(super) fn permission_review_context_entry(
    item: &CompactionHistoryItem<'_>,
) -> PermissionReviewContextEntry {
    match &item.kind {
        CompactionHistoryItemKind::User { text, .. } => PermissionReviewContextEntry::new(
            "user",
            crate::compaction::bounded_excerpt(text, PERMISSION_REVIEW_ENTRY_MAX_BYTES),
        ),
        CompactionHistoryItemKind::Assistant { text, .. } => PermissionReviewContextEntry::new(
            "assistant",
            crate::compaction::bounded_excerpt(text, PERMISSION_REVIEW_ENTRY_MAX_BYTES),
        ),
        CompactionHistoryItemKind::ToolExchange {
            call,
            result,
            content,
            ..
        } => {
            let arguments_json = serde_json::to_string(call.arguments().as_object())
                .unwrap_or_else(|_| "<unserializable arguments>".to_owned());
            let arguments_preview = crate::compaction::bounded_excerpt(
                &arguments_json,
                PERMISSION_REVIEW_TOOL_ARGS_MAX_BYTES,
            );
            let content_limit = match result.status() {
                merry_core::ToolCallResultStatus::Failed => {
                    PERMISSION_REVIEW_FAILED_TOOL_CONTENT_MAX_BYTES
                }
                merry_core::ToolCallResultStatus::Succeeded => {
                    PERMISSION_REVIEW_SUCCEEDED_TOOL_CONTENT_MAX_BYTES
                }
            };
            let text = format!(
                "tool_call:{} arguments:{} result_status:{} content:{}",
                call.name(),
                arguments_preview,
                tool_call_result_status_label(result.status()),
                crate::compaction::bounded_excerpt(content.as_str(), content_limit),
            );
            PermissionReviewContextEntry::new(
                "tool",
                crate::compaction::bounded_excerpt(&text, PERMISSION_REVIEW_ENTRY_MAX_BYTES),
            )
        }
    }
}

/// Text the compaction payload carries for one tool result.
fn compaction_tool_result_text<'a>(
    result: &ToolCallResult,
    content: &'a ToolOutput,
    use_notice: bool,
) -> (&'static str, Cow<'a, str>) {
    if use_notice {
        (
            "json",
            Cow::Owned(collapsed_tool_result_notice_json(
                result.status(),
                result.call_id(),
            )),
        )
    } else {
        let content_kind = match content.kind() {
            ToolOutputKind::Text => "text",
            ToolOutputKind::Json => "json",
        };
        (content_kind, Cow::Borrowed(content.as_str()))
    }
}

pub(crate) fn format_media_descriptor(s: &MediaSummary) -> String {
    let mut out = String::new();
    if let Some(id) = &s.artifact_id {
        let _ = write!(out, "artifact_id={id} ");
    }
    let _ = write!(out, "kind={} label={}", s.kind.as_str(), s.label);
    if let Some(f) = s.filename.as_deref().filter(|f| *f != s.label) {
        let _ = write!(out, " filename={f}");
    }
    let _ = write!(out, " mime={} bytes={}", s.mime_type, s.byte_len);
    if let (Some(w), Some(h)) = (s.width, s.height) {
        let _ = write!(out, " dims={w}x{h}");
    }
    if let Some(p) = s.page_count {
        let _ = write!(out, " pages={p}");
    }
    if let Some(ms) = s.duration_ms {
        let _ = write!(out, " duration_ms={ms}");
    }
    out
}

pub(crate) fn append_media_placeholders(text: &str, media: &[StoredMediaRef]) -> String {
    if media.is_empty() {
        return text.to_owned();
    }
    let mut out = text.to_owned();
    for m in media {
        let _ = write!(out, "\n[media {}]", format_media_descriptor(&m.summary));
    }
    out
}

fn tool_call_result_status_label(status: merry_core::ToolCallResultStatus) -> &'static str {
    match status {
        merry_core::ToolCallResultStatus::Succeeded => "succeeded",
        merry_core::ToolCallResultStatus::Failed => "failed",
    }
}
