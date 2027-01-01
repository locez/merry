//! Incremental journal commit preparation and cursor tracking.
//!
//! Reads directly from borrowed runtime state without cloning previously flushed
//! transcript items or unchanging catalogs.

use super::{
    media::{JournalMediaFile, collect_media_files},
    wire::{
        FieldPatch, JournalCompaction, JournalContextEntry, JournalItem, JournalModelTurn,
        JournalRecord, JournalStateDelta, JournalTaskAnchor, encode_header_line,
        encode_record_line,
    },
};
use crate::{
    ContextEntry, SessionBlobKey, SessionStoreError, StoredMediaRef, TaskAnchor,
    plan::{PersistedPlanModeState, PlanSessionState},
    session::{
        ModelTurnId, ModelTurnStatus, PromptHistoryProjection, SessionState,
        transcript::{ToolResultPromptProjection, Transcript, TranscriptItem},
    },
    todo::TodoListState,
    token_estimate::RequestTokenCalibration,
};
use merry_core::{ArtifactId, SessionId, SessionUsage, TodoItem, ToolCallId, ToolOutput};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FlushedModelTurn {
    status: ModelTurnStatus,
    sequence: Option<u64>,
    started_at_epoch_secs: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct JournalCursor {
    committed_any: bool,
    flushed_item_ids: BTreeSet<u64>,
    flushed_image_ids: BTreeSet<String>,
    flushed_collapsed: BTreeSet<ToolCallId>,
    flushed_summary: Option<String>,
    flushed_compacted_through: Option<ModelTurnId>,
    flushed_next_sequence: u64,
    flushed_session_started: Option<bool>,
    flushed_usage: Option<SessionUsage>,
    flushed_calibration: Option<RequestTokenCalibration>,
    flushed_task_anchor: Option<String>,
    flushed_plan_mode: Option<PersistedPlanModeState>,
    flushed_todos: Vec<TodoItem>,
    flushed_context_entries: Vec<JournalContextEntry>,
    flushed_next_item_id: Option<u64>,
    flushed_model_turns: BTreeMap<ModelTurnId, FlushedModelTurn>,
    flushed_next_model_turn_id: Option<u64>,
    flushed_topic: Option<String>,
    flushed_subagents: Vec<crate::subagent::PersistedSubagentRecord>,
    flushed_user_message_count: usize,
    flushed_pruned_through: Option<ModelTurnId>,
    flushed_pruned_external_turns: u32,
    flushed_media_artifact_ids: BTreeSet<ArtifactId>,
}

impl JournalCursor {
    /// Fresh cursor for a destination this process is not incrementally tracking.
    ///
    /// Leaving every flushed set empty produces a complete commit. Header
    /// deduplication is enforced atomically at file append time, and replay
    /// deduplicates repeated ids/orders.
    pub(crate) fn untracked() -> Self {
        Self::default()
    }

    pub(crate) fn for_tracked_rotation(flushed_image_ids: BTreeSet<String>) -> Self {
        Self {
            flushed_image_ids,
            ..Self::default()
        }
    }
    pub(crate) fn flushed_image_ids(&self) -> &BTreeSet<String> {
        &self.flushed_image_ids
    }
    pub(crate) fn set_flushed_image_ids(&mut self, ids: BTreeSet<String>) {
        self.flushed_image_ids = ids;
    }
    pub(crate) fn extend_flushed_image_ids(&mut self, ids: impl IntoIterator<Item = String>) {
        self.flushed_image_ids.extend(ids);
    }

    /// Monotonically folds a newly durable commit cursor into this session's
    /// cursor so overlapping in-flight saves can never regress flushed progress.
    pub(crate) fn merge_committed(&mut self, committed: Self) {
        self.committed_any |= committed.committed_any;
        self.flushed_item_ids.extend(committed.flushed_item_ids);
        self.flushed_image_ids.extend(committed.flushed_image_ids);
        self.flushed_collapsed.extend(committed.flushed_collapsed);
        if committed.flushed_summary.is_some() {
            self.flushed_summary = committed.flushed_summary;
        }
        if committed.flushed_compacted_through > self.flushed_compacted_through {
            self.flushed_compacted_through = committed.flushed_compacted_through;
        }
        self.flushed_next_sequence = self
            .flushed_next_sequence
            .max(committed.flushed_next_sequence);
        self.flushed_session_started = match (
            self.flushed_session_started,
            committed.flushed_session_started,
        ) {
            (Some(true), _) | (_, Some(true)) => Some(true),
            (left, right) => right.or(left),
        };
        self.flushed_usage = committed.flushed_usage;
        self.flushed_calibration = committed.flushed_calibration;
        self.flushed_task_anchor = committed.flushed_task_anchor;
        self.flushed_plan_mode = committed.flushed_plan_mode;
        self.flushed_todos = committed.flushed_todos;
        self.flushed_context_entries = committed.flushed_context_entries;
        self.flushed_next_item_id = self
            .flushed_next_item_id
            .max(committed.flushed_next_item_id);
        for (turn_id, state) in committed.flushed_model_turns {
            self.flushed_model_turns.insert(turn_id, state);
        }
        self.flushed_next_model_turn_id = self
            .flushed_next_model_turn_id
            .max(committed.flushed_next_model_turn_id);
        if committed.flushed_topic.is_some() {
            self.flushed_topic = committed.flushed_topic;
        }
        if !committed.flushed_subagents.is_empty() {
            self.flushed_subagents = committed.flushed_subagents;
        }
        self.flushed_user_message_count = self
            .flushed_user_message_count
            .max(committed.flushed_user_message_count);
        if committed.flushed_pruned_through > self.flushed_pruned_through {
            self.flushed_pruned_through = committed.flushed_pruned_through;
        }
        self.flushed_pruned_external_turns = self
            .flushed_pruned_external_turns
            .max(committed.flushed_pruned_external_turns);
        self.flushed_media_artifact_ids
            .extend(committed.flushed_media_artifact_ids);
    }
}

#[derive(Debug)]
pub(crate) struct PreparedJournalAppend {
    pub(crate) header_bytes: Vec<u8>,
    pub(crate) commit_bytes: Vec<u8>,
    pub(crate) media: Vec<JournalMediaFile>,
    pub(crate) cursor: JournalCursor,
    pub(crate) search_user_text: Option<String>,
}

pub(crate) struct JournalAppendInput<'a> {
    pub(crate) session_id: &'a SessionId,
    pub(crate) cursor: &'a JournalCursor,
    pub(crate) transcript: &'a Transcript,
    pub(crate) prompt_history_projection: PromptHistoryProjection,
    pub(crate) compacted_checkpoint: Option<&'a crate::CompactedCheckpoint>,
    pub(crate) next_sequence: u64,
    pub(crate) session_started: bool,
    pub(crate) plan_state: &'a PlanSessionState,
    pub(crate) todo_list: &'a TodoListState,
    pub(crate) usage: Option<&'a SessionUsage>,
    pub(crate) request_token_calibration: Option<&'a RequestTokenCalibration>,
    pub(crate) task_anchor: Option<&'a TaskAnchor>,
    pub(crate) context_entries: &'a [&'a ContextEntry],
    pub(crate) topic: Option<&'a str>,
    pub(crate) subagents: &'a [crate::subagent::PersistedSubagentRecord],
    pub(crate) media_artifacts: &'a [StoredMediaRef],
}

pub(crate) fn prepare_journal_append(
    input: JournalAppendInput<'_>,
) -> Result<PreparedJournalAppend, SessionStoreError> {
    let cursor = input.cursor;
    let mut media = Vec::new();
    let mut items = Vec::new();
    let mut flushed_item_ids = cursor.flushed_item_ids.clone();
    let mut flushed_image_ids = cursor.flushed_image_ids.clone();
    let mut user_message_count = 0usize;

    for item in input.transcript.items() {
        if matches!(item, TranscriptItem::UserMessage { .. }) {
            user_message_count += 1;
        }
        let id = item.id().as_u64();
        if !flushed_item_ids.insert(id) {
            continue;
        }
        items.push(journal_item_from_transcript(item, &mut media));
    }
    collect_media_files(input.media_artifacts, &mut media);
    media.retain(|file| flushed_image_ids.insert(file.key.as_str().to_owned()));

    let summary = input
        .compacted_checkpoint
        .map(crate::CompactedCheckpoint::text)
        .map(str::to_owned);
    let compacted_through = input.prompt_history_projection.compacted_through();
    let collapsed = collapsed_call_ids(input.transcript);
    let archived_tool_call_ids = collapsed
        .iter()
        .filter(|call_id| !cursor.flushed_collapsed.contains(call_id))
        .cloned()
        .collect::<Vec<_>>();
    let summary_changed = summary != cursor.flushed_summary;
    let through_changed = compacted_through != cursor.flushed_compacted_through;
    let compaction = if archived_tool_call_ids.is_empty() && !summary_changed && !through_changed {
        None
    } else {
        Some(JournalCompaction {
            summary: summary_changed.then(|| summary.clone()).flatten(),
            compacted_through: through_changed.then_some(compacted_through).flatten(),
            archived_tool_call_ids,
        })
    };

    let (delta, next_cursor) = build_state_delta(
        &input,
        flushed_item_ids,
        flushed_image_ids,
        collapsed,
        summary,
        compacted_through,
        user_message_count,
    );

    let changed =
        !cursor.committed_any || !items.is_empty() || compaction.is_some() || !delta.is_empty();
    let header_bytes = encode_header_line(input.session_id)?;
    let commit_bytes = if changed {
        encode_record_line(&JournalRecord::Commit {
            items,
            compaction,
            state: Box::new(delta),
        })?
    } else {
        Vec::new()
    };

    let search_user_text = (user_message_count > cursor.flushed_user_message_count)
        .then(|| user_search_text(input.transcript));

    Ok(PreparedJournalAppend {
        header_bytes,
        commit_bytes,
        media,
        cursor: next_cursor,
        search_user_text,
    })
}

pub(super) fn cursor_after_load(session: &SessionState) -> JournalCursor {
    let summary = session
        .compacted_checkpoint
        .as_ref()
        .map(crate::CompactedCheckpoint::text)
        .map(str::to_owned);
    let mut flushed_item_ids = BTreeSet::new();
    let mut flushed_image_ids = BTreeSet::new();
    let mut user_message_count = 0usize;
    for item in session.transcript.items() {
        flushed_item_ids.insert(item.id().as_u64());
        if matches!(item, TranscriptItem::UserMessage { .. }) {
            user_message_count += 1;
        }
        flushed_image_ids.extend(item_media(item).iter().filter_map(|m| m.blob_key.clone()));
    }
    let flushed_media_artifact_ids: BTreeSet<ArtifactId> =
        session.media_artifacts.keys().cloned().collect();
    let art_blobs = session
        .media_artifacts
        .values()
        .filter_map(|m| m.blob_key.clone());
    flushed_image_ids.extend(art_blobs);
    JournalCursor {
        committed_any: true,
        flushed_item_ids,
        flushed_image_ids,
        flushed_collapsed: collapsed_call_ids(&session.transcript),
        flushed_summary: summary,
        flushed_compacted_through: session.prompt_history_projection.compacted_through(),
        flushed_next_sequence: session.next_sequence,
        flushed_session_started: Some(session.session_started),
        flushed_usage: session.usage.clone(),
        flushed_calibration: session.request_token_calibration.clone(),
        flushed_task_anchor: session
            .task_anchor
            .as_ref()
            .map(|anchor| anchor.objective().to_owned()),
        flushed_plan_mode: session.plan_state.persisted(),
        flushed_todos: session.todo_list.items().to_vec(),
        flushed_context_entries: session
            .context_entries
            .iter()
            .map(journal_context_entry)
            .collect(),
        flushed_next_item_id: Some(session.transcript.next_id().as_u64()),
        flushed_model_turns: snapshot_model_turns(&session.transcript),
        flushed_next_model_turn_id: Some(session.transcript.next_model_turn_id().as_u64()),
        flushed_topic: session.topic.clone(),
        flushed_subagents: session.persisted_subagents.clone(),
        flushed_user_message_count: user_message_count,
        flushed_pruned_through: session.transcript.pruned_through(),
        flushed_pruned_external_turns: session.transcript.pruned_external_turns(),
        flushed_media_artifact_ids,
    }
}

fn build_state_delta(
    input: &JournalAppendInput<'_>,
    flushed_item_ids: BTreeSet<u64>,
    flushed_image_ids: BTreeSet<String>,
    flushed_collapsed: BTreeSet<ToolCallId>,
    flushed_summary: Option<String>,
    flushed_compacted_through: Option<ModelTurnId>,
    user_message_count: usize,
) -> (JournalStateDelta, JournalCursor) {
    let cursor = input.cursor;
    let next_sequence =
        (cursor.flushed_next_sequence != input.next_sequence).then_some(input.next_sequence);
    let derived_started = input.next_sequence > 0 || !input.transcript.items().is_empty();
    let session_started = (input.session_started != derived_started
        && cursor.flushed_session_started != Some(input.session_started))
    .then_some(input.session_started);

    let usage_current = input.usage.cloned();
    let usage = optional_patch(&cursor.flushed_usage, &usage_current);

    let calibration_current = input.request_token_calibration.cloned();
    let request_token_calibration =
        optional_patch(&cursor.flushed_calibration, &calibration_current);

    let anchor_current = input
        .task_anchor
        .map(|anchor| anchor.objective().to_owned());
    let task_anchor =
        optional_patch(&cursor.flushed_task_anchor, &anchor_current).map(|patch| match patch {
            FieldPatch::Set(objective) => FieldPatch::Set(JournalTaskAnchor { objective }),
            FieldPatch::Clear => FieldPatch::Clear,
        });

    let plan_mode_current = input.plan_state.persisted();
    let plan_mode = optional_patch(&cursor.flushed_plan_mode, &plan_mode_current);

    let todos_current = input.todo_list.items().to_vec();
    let todos = (cursor.flushed_todos != todos_current).then(|| todos_current.clone());

    let context_entries_current = input
        .context_entries
        .iter()
        .map(|entry| journal_context_entry(entry))
        .collect::<Vec<_>>();
    let context_entries = (cursor.flushed_context_entries != context_entries_current)
        .then(|| context_entries_current.clone());

    let derived_next_item_id = input
        .transcript
        .items()
        .iter()
        .map(|item| item.id().as_u64() + 1)
        .max()
        .unwrap_or(0);
    let next_item_id_val = input.transcript.next_id().as_u64();
    let next_item_id = (next_item_id_val != derived_next_item_id
        && cursor.flushed_next_item_id != Some(next_item_id_val))
    .then_some(next_item_id_val);

    let current_model_turns = snapshot_model_turns(input.transcript);
    let model_turns = current_model_turns
        .iter()
        .filter(|(id, state)| cursor.flushed_model_turns.get(id) != Some(*state))
        .map(|(id, turn)| JournalModelTurn {
            id: *id,
            status: turn.status,
            sequence: turn.sequence,
            started_at_epoch_secs: turn.started_at_epoch_secs,
        })
        .collect::<Vec<_>>();

    let derived_next_turn_id = current_model_turns
        .keys()
        .map(|id| id.as_u64() + 1)
        .max()
        .unwrap_or_else(|| {
            input
                .transcript
                .pruned_through()
                .map_or(1, |id| id.as_u64() + 1)
        });
    let next_model_turn_id_val = input.transcript.next_model_turn_id().as_u64();
    let next_model_turn_id = (next_model_turn_id_val != derived_next_turn_id
        && cursor.flushed_next_model_turn_id != Some(next_model_turn_id_val))
    .then_some(next_model_turn_id_val);

    let topic_current = input.topic.map(str::to_owned);
    let topic = optional_patch(&cursor.flushed_topic, &topic_current);

    let subagents_current = input.subagents.to_vec();
    let subagents =
        (cursor.flushed_subagents != subagents_current).then(|| subagents_current.clone());

    let pruned_through_current = input.transcript.pruned_through();
    let pruned_through = (pruned_through_current != cursor.flushed_pruned_through)
        .then_some(pruned_through_current)
        .flatten();
    let pruned_external_turns_current = input.transcript.pruned_external_turns();
    let pruned_external_turns = (pruned_external_turns_current
        != cursor.flushed_pruned_external_turns)
        .then_some(pruned_external_turns_current);

    let mut flushed_media_artifact_ids = cursor.flushed_media_artifact_ids.clone();
    let added_media_artifacts = input
        .media_artifacts
        .iter()
        .filter(|m| {
            m.summary
                .artifact_id
                .as_ref()
                .is_some_and(|id| flushed_media_artifact_ids.insert(id.clone()))
        })
        .cloned()
        .collect::<Vec<_>>();

    let delta = JournalStateDelta {
        next_sequence,
        session_started,
        usage,
        request_token_calibration,
        task_anchor,
        plan_mode,
        todos,
        context_entries,
        next_item_id,
        model_turns,
        next_model_turn_id,
        topic,
        subagents,
        pruned_through,
        pruned_external_turns,
        media_artifacts: None,
        added_media_artifacts,
    };

    let next_cursor = JournalCursor {
        committed_any: true,
        flushed_item_ids,
        flushed_image_ids,
        flushed_collapsed,
        flushed_summary,
        flushed_compacted_through,
        flushed_next_sequence: input.next_sequence,
        flushed_session_started: Some(input.session_started),
        flushed_usage: usage_current,
        flushed_calibration: calibration_current,
        flushed_task_anchor: anchor_current,
        flushed_plan_mode: plan_mode_current,
        flushed_todos: todos_current,
        flushed_context_entries: context_entries_current,
        flushed_next_item_id: Some(next_item_id_val),
        flushed_model_turns: current_model_turns,
        flushed_next_model_turn_id: Some(next_model_turn_id_val),
        flushed_topic: topic_current,
        flushed_subagents: subagents_current,
        flushed_user_message_count: user_message_count,
        flushed_pruned_through: pruned_through_current,
        flushed_pruned_external_turns: pruned_external_turns_current,
        flushed_media_artifact_ids,
    };

    (delta, next_cursor)
}

fn optional_patch<T: Clone + PartialEq>(
    previous: &Option<T>,
    current: &Option<T>,
) -> Option<FieldPatch<T>> {
    if previous == current {
        return None;
    }
    match current {
        Some(value) => Some(FieldPatch::Set(value.clone())),
        None => Some(FieldPatch::Clear),
    }
}

fn snapshot_model_turns(transcript: &Transcript) -> BTreeMap<ModelTurnId, FlushedModelTurn> {
    let sequences = transcript.model_turn_sequences();
    let timestamps = transcript.model_turn_timestamps();
    transcript
        .model_turn_statuses()
        .iter()
        .map(|(id, status)| {
            (
                *id,
                FlushedModelTurn {
                    status: *status,
                    sequence: sequences.get(id).copied(),
                    started_at_epoch_secs: timestamps.get(id).copied(),
                },
            )
        })
        .collect()
}

fn journal_context_entry(entry: &ContextEntry) -> JournalContextEntry {
    let summary = entry.as_summary();
    JournalContextEntry::Summary {
        id: summary.id().to_owned(),
        text: summary.text().to_owned(),
    }
}

pub(super) fn encode_pruned_segment_journal(
    session_id: &SessionId,
    pruned_items: &[TranscriptItem],
    compacted_through: ModelTurnId,
    summary: &str,
) -> Result<Vec<u8>, SessionStoreError> {
    let mut images = Vec::new();
    let items = pruned_items
        .iter()
        .map(|item| journal_item_from_transcript(item, &mut images))
        .collect::<Vec<_>>();
    let mut bytes = encode_header_line(session_id)?;
    let commit = encode_record_line(&JournalRecord::Commit {
        items,
        compaction: Some(JournalCompaction {
            summary: Some(summary.to_owned()),
            compacted_through: Some(compacted_through),
            archived_tool_call_ids: Vec::new(),
        }),
        state: Box::default(),
    })?;
    bytes.extend_from_slice(&commit);
    Ok(bytes)
}

pub(crate) fn collect_transcript_media_keys(transcript: &Transcript) -> BTreeSet<String> {
    transcript
        .items()
        .iter()
        .flat_map(item_media)
        .filter_map(|m| m.blob_key.clone())
        .collect()
}

pub(crate) fn collect_unflushed_media_from_items(
    items: &[TranscriptItem],
    seen_keys: &mut BTreeSet<String>,
    out: &mut Vec<JournalMediaFile>,
) {
    for m in items.iter().flat_map(item_media) {
        if let Some(k) = &m.blob_key
            && seen_keys.insert(k.clone())
            && let Ok(key) = SessionBlobKey::new(k.clone())
        {
            out.push(JournalMediaFile {
                key,
                bytes: m.inline_bytes.clone(),
            });
        }
    }
}

fn item_media(item: &TranscriptItem) -> &[StoredMediaRef] {
    match item {
        TranscriptItem::UserMessage { media, .. } | TranscriptItem::AssistantText { media, .. } => {
            media
        }
        TranscriptItem::ToolResult { payload, .. } => payload.media(),
        _ => &[],
    }
}

fn journal_item_from_transcript(
    item: &TranscriptItem,
    media_files: &mut Vec<JournalMediaFile>,
) -> JournalItem {
    match item {
        TranscriptItem::UserMessage {
            id,
            model_turn_id,
            text,
            media,
            origin,
        } => {
            collect_media_files(media, media_files);
            JournalItem::UserMessage {
                id: id.as_u64(),
                model_turn_id: *model_turn_id,
                text: text.to_string(),
                images: Vec::new(),
                media: media.clone(),
                origin: (*origin).into(),
            }
        }
        TranscriptItem::AssistantText {
            id,
            model_turn_id,
            text,
            media,
        } => {
            collect_media_files(media, media_files);
            JournalItem::AssistantText {
                id: id.as_u64(),
                model_turn_id: *model_turn_id,
                text: text.to_string(),
                media: media.clone(),
            }
        }
        TranscriptItem::AssistantReasoning {
            id,
            model_turn_id,
            text,
            replay_blocks,
        } => JournalItem::AssistantReasoning {
            id: id.as_u64(),
            model_turn_id: *model_turn_id,
            text: text.to_string(),
            replay_blocks: replay_blocks.clone(),
        },
        TranscriptItem::ToolCall {
            id,
            model_turn_id,
            call,
            ..
        } => JournalItem::ToolCall {
            id: id.as_u64(),
            model_turn_id: *model_turn_id,
            call: call.clone(),
        },
        TranscriptItem::ToolResult {
            id,
            model_turn_id,
            call_id,
            result,
            payload,
            prompt_projection,
        } => {
            let full_output = crate::process::sanitize_process_output_for_journal(payload.full());
            let model_output = retained_model_output(&full_output, payload.model());
            collect_media_files(payload.media(), media_files);
            JournalItem::ToolResult {
                id: id.as_u64(),
                model_turn_id: *model_turn_id,
                call_id: call_id.clone(),
                status: result.status(),
                diagnostic: result.diagnostic().cloned(),
                full_output,
                model_output,
                images: Vec::new(),
                media: payload.media().to_vec(),
                artifacts: payload.artifacts().to_vec(),
                final_output: matches!(prompt_projection, ToolResultPromptProjection::Hidden),
            }
        }
    }
}

fn retained_model_output(full: &ToolOutput, model: Option<&ToolOutput>) -> Option<ToolOutput> {
    let model = model?;
    if model == full {
        return None;
    }
    if crate::process::derived_process_model_text(full.as_str()).as_deref() == Some(model.as_str())
    {
        return None;
    }
    Some(model.clone())
}

fn collapsed_call_ids(transcript: &Transcript) -> BTreeSet<ToolCallId> {
    transcript
        .items()
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::ToolResult {
                call_id,
                prompt_projection: ToolResultPromptProjection::Collapsed,
                ..
            } => Some(call_id.clone()),
            _ => None,
        })
        .collect()
}

fn user_search_text(transcript: &Transcript) -> String {
    transcript
        .items()
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::UserMessage { text, .. } => Some(text.as_ref()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}
