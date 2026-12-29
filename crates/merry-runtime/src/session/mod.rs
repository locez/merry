//! Runtime session state and state-before-event helpers.

use crate::{
    SessionStore, StoredMediaRef,
    context::{CompactedCheckpoint, ContextEntry, GlobalInstructions, ProjectRules, TaskAnchor},
    plan::PlanSessionState,
    skill::SkillCatalog,
    todo::TodoListState,
};
use merry_core::{ArtifactId, MediaSummary, PendingToolCall, SessionId, ToolCallId};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Weak},
};

mod checkpoint_window;
mod context_state;
mod events;
mod history;
mod journal;
mod messages;
mod model_turns;
mod persistence;
mod recording;
mod tool_calls;
mod transcript;
mod usage;

pub(crate) use self::checkpoint_window::PreparedCompactionInstall;
pub(crate) use self::history::{append_media_placeholders, format_media_descriptor};
pub(crate) use self::journal::{
    JournalCursor, JournalMediaFile, PreparedArchiveCommit, PrunedCompactionSegment,
    civil_utc_from_epoch_secs, extract_search_snapshot, extract_session_preview,
    list_archived_segment_numbers, read_archived_segment_transcript, read_archived_tool_output,
    run_post_commit_rotation_cleanup, upload_journal_media, write_pre_commit_archive_segment,
};
pub use self::journal::{SessionPreview, SessionPreviewMessage, SessionPreviewRole};
pub(crate) use self::{
    model_turns::{ModelTurn, ModelTurnId, ModelTurnStatus, PromptHistoryProjection},
    persistence::{journal_destination_has_header, write_session_bundle},
    transcript::{Transcript, TranscriptItem, TranscriptItemSnapshot, UserInputOrigin},
};

#[cfg(test)]
pub(crate) use self::journal::{collect_journal_media_keys, last_commit_json};

/// Explicit turn-boundary phase owned by [`SessionState`].
///
/// Serves as the single transaction barrier governing whether a provider step
/// or checkpoint compaction may start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionTurnPhase {
    /// No pending tool calls; safe to start a provider step or compact history.
    Ready,
    /// Waiting on unresolved tool calls; blocks provider steps and compaction.
    AwaitingToolResults,
}

/// Identifies the backing [`SessionStore`] tracked by `journal_cursor` without raw-ptr ABA.
#[derive(Clone)]
pub(crate) enum TrackedStoreKey {
    Identity(String),
    Handle(Weak<dyn SessionStore>),
}

impl std::fmt::Debug for TrackedStoreKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Identity(id) => f.debug_tuple("Identity").field(id).finish(),
            Self::Handle(w) => f
                .debug_tuple("Handle")
                .field(&w.as_ptr().cast::<()>())
                .finish(),
        }
    }
}

impl TrackedStoreKey {
    pub(crate) fn from_arc(store: &Arc<dyn SessionStore>) -> Self {
        match store.store_identity() {
            Some(id) => Self::Identity(id),
            None => Self::Handle(Arc::downgrade(store)),
        }
    }

    pub(crate) fn from_ref(store: &dyn SessionStore) -> Option<Self> {
        store.store_identity().map(Self::Identity)
    }

    pub(crate) fn matches_arc(&self, store: &Arc<dyn SessionStore>) -> bool {
        self.matches_key(&Self::from_arc(store))
    }

    pub(crate) fn matches_key(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Identity(a), Self::Identity(b)) => a == b,
            (Self::Handle(a), Self::Handle(b)) => a
                .upgrade()
                .zip(b.upgrade())
                .is_some_and(|(x, y)| Arc::ptr_eq(&x, &y)),
            _ => false,
        }
    }
}

/// Mutable runtime state for one session.
#[derive(Debug)]
pub(crate) struct SessionState {
    session_id: SessionId,
    next_sequence: u64,
    session_started: bool,
    skill_catalog: Option<SkillCatalog>,
    global_instructions: Option<GlobalInstructions>,
    project_rules: Option<ProjectRules>,
    task_anchor: Option<TaskAnchor>,
    compacted_checkpoint: Option<CompactedCheckpoint>,
    archived_ref_manifest: checkpoint_window::ArchivedRefManifest,
    prompt_history_projection: PromptHistoryProjection,
    context_entries: Vec<ContextEntry>,
    /// Context summary ids seeded by runtime construction; rebuilt on resume and not persisted.
    construction_context_ids: BTreeSet<String>,
    plan_state: PlanSessionState,
    todo_list: TodoListState,
    transcript: Transcript,
    pending_tool_calls: Vec<PendingToolCall>,
    resolved_tool_calls: BTreeSet<ToolCallId>,
    usage: Option<merry_core::SessionUsage>,
    request_token_calibration: Option<crate::token_estimate::RequestTokenCalibration>,
    external_tool_catalog: merry_core::SessionToolCatalog,
    /// Model-written list label. Empty until the first-turn side call succeeds.
    topic: Option<String>,
    /// In-flight topic call. Not persisted; aborted on drop.
    topic_task: Option<crate::runtime::TopicTask>,
    /// Durable subagent summaries persisted alongside the parent journal.
    persisted_subagents: Vec<crate::subagent::PersistedSubagentRecord>,
    /// Session-scoped detached media artifact registry (`MediaHandle::ingest`).
    media_artifacts: BTreeMap<ArtifactId, StoredMediaRef>,
    /// Backing store that `journal_cursor` is currently tracking incrementally.
    tracked_store: Option<TrackedStoreKey>,
    journal_cursor: journal::JournalCursor,
}

impl SessionState {
    #[cfg(test)]
    pub(crate) fn new(session_id: SessionId) -> Self {
        Self::with_external_tool_catalog(session_id, merry_core::SessionToolCatalog::default())
    }

    pub(crate) fn with_external_tool_catalog(
        session_id: SessionId,
        external_tool_catalog: merry_core::SessionToolCatalog,
    ) -> Self {
        Self {
            session_id,
            next_sequence: 0,
            session_started: false,
            skill_catalog: None,
            global_instructions: None,
            project_rules: None,
            task_anchor: None,
            compacted_checkpoint: None,
            archived_ref_manifest: checkpoint_window::ArchivedRefManifest::default(),
            prompt_history_projection: PromptHistoryProjection::new(),
            context_entries: Vec::new(),
            construction_context_ids: BTreeSet::new(),
            plan_state: PlanSessionState::default(),
            todo_list: TodoListState::default(),
            transcript: Transcript::new(),
            pending_tool_calls: Vec::new(),
            resolved_tool_calls: BTreeSet::new(),
            usage: None,
            request_token_calibration: None,
            external_tool_catalog,
            topic: None,
            topic_task: None,
            persisted_subagents: Vec::new(),
            media_artifacts: BTreeMap::new(),
            tracked_store: None,
            journal_cursor: journal::JournalCursor::default(),
        }
    }

    pub(crate) fn turn_phase(&self) -> SessionTurnPhase {
        if self.pending_tool_calls.is_empty() {
            SessionTurnPhase::Ready
        } else {
            SessionTurnPhase::AwaitingToolResults
        }
    }

    pub(crate) fn ensure_ready_for_compaction(&self) -> Result<(), crate::CompactionError> {
        match self.turn_phase() {
            SessionTurnPhase::Ready => Ok(()),
            SessionTurnPhase::AwaitingToolResults => Err(crate::CompactionError::PendingToolCalls),
        }
    }

    pub(crate) fn persisted_subagents(&self) -> &[crate::subagent::PersistedSubagentRecord] {
        &self.persisted_subagents
    }

    pub(crate) fn upsert_persisted_subagent(
        &mut self,
        record: crate::subagent::PersistedSubagentRecord,
    ) {
        if let Some(existing) = self
            .persisted_subagents
            .iter_mut()
            .find(|entry| entry.agent_id == record.agent_id)
        {
            *existing = record;
        } else {
            self.persisted_subagents.push(record);
        }
    }

    pub(crate) fn tracked_store(&self) -> Option<&TrackedStoreKey> {
        self.tracked_store.as_ref()
    }

    pub(crate) fn set_tracked_store(&mut self, store: TrackedStoreKey) {
        self.tracked_store = Some(store);
    }

    pub(crate) fn topic(&self) -> Option<&str> {
        self.topic.as_deref()
    }

    pub(crate) fn set_generated_topic(&mut self, topic: String) {
        if self.topic.is_none() {
            self.topic = Some(topic);
        }
    }

    pub(crate) fn clear_topic(&mut self) {
        self.topic = None;
    }

    pub(crate) fn set_topic_task(&mut self, task: crate::runtime::TopicTask) {
        self.topic_task = Some(task);
    }

    pub(crate) fn take_topic_task(&mut self) -> Option<crate::runtime::TopicTask> {
        self.topic_task.take()
    }

    pub(crate) fn user_message_count(&self) -> usize {
        self.transcript
            .items()
            .iter()
            .filter(|item| matches!(item, transcript::TranscriptItem::UserMessage { .. }))
            .count()
    }

    pub(crate) fn first_user_message_text(&self) -> Option<String> {
        self.transcript.items().iter().find_map(|item| match item {
            transcript::TranscriptItem::UserMessage { text, .. } => Some(text.to_string()),
            _ => None,
        })
    }

    pub(crate) fn transcript(&self) -> &Transcript {
        &self.transcript
    }

    pub(crate) const fn pruned_external_turns(&self) -> u32 {
        self.transcript.pruned_external_turns()
    }

    pub(crate) fn register_media_artifact(&mut self, media: StoredMediaRef) {
        if let Some(id) = media.summary.artifact_id.clone() {
            self.media_artifacts.insert(id, media);
        }
    }

    fn transcript_media(&self) -> impl Iterator<Item = &StoredMediaRef> {
        self.transcript.items().iter().flat_map(|item| match item {
            TranscriptItem::UserMessage { media, .. }
            | TranscriptItem::AssistantText { media, .. } => media.as_slice(),
            TranscriptItem::ToolResult { payload, .. } => payload.media(),
            _ => &[],
        })
    }

    pub(crate) fn find_media_artifact(&self, id: &ArtifactId) -> Option<StoredMediaRef> {
        self.media_artifacts.get(id).cloned().or_else(|| {
            self.transcript_media()
                .find(|m| m.summary.artifact_id.as_ref() == Some(id))
                .cloned()
        })
    }

    pub(crate) fn list_media_summaries(&self) -> Vec<MediaSummary> {
        let mut out: Vec<_> = self
            .media_artifacts
            .values()
            .map(StoredMediaRef::summary)
            .collect();
        for m in self.transcript_media() {
            if !m
                .summary
                .artifact_id
                .as_ref()
                .is_some_and(|id| self.media_artifacts.contains_key(id))
            {
                out.push(m.summary());
            }
        }
        out
    }

    pub(crate) fn external_tool_catalog(&self) -> &merry_core::SessionToolCatalog {
        &self.external_tool_catalog
    }

    pub(crate) fn set_external_tool_catalog(&mut self, catalog: merry_core::SessionToolCatalog) {
        self.external_tool_catalog = catalog;
    }

    pub(crate) fn plan_state(&self) -> &PlanSessionState {
        &self.plan_state
    }

    pub(crate) fn plan_state_mut(&mut self) -> &mut PlanSessionState {
        &mut self.plan_state
    }

    pub(crate) fn todo_list(&self) -> &TodoListState {
        &self.todo_list
    }

    pub(crate) fn todo_list_mut(&mut self) -> &mut TodoListState {
        &mut self.todo_list
    }

    /// Renders optional dynamic Plan Mode and Todo context placed after the stable prefix.
    ///
    /// Returns `None` during normal inactive turns with no open todos so prompt
    /// and KV cache stability incur zero overhead.
    pub(crate) fn dynamic_plan_and_todo_context(&self, workspace_writable: bool) -> Option<String> {
        let mut sections = Vec::new();
        if let Some(plan) = self.plan_state.dynamic_prompt_reminder(workspace_writable) {
            sections.push(plan);
        }
        if let Some(todos) = self.todo_list.dynamic_prompt_context() {
            sections.push(todos);
        }
        (!sections.is_empty()).then(|| sections.join("\n\n"))
    }

    #[cfg(test)]
    pub(crate) fn transcript_items_for_tests(&self) -> Vec<String> {
        self.transcript
            .items()
            .iter()
            .map(|item| match item {
                transcript::TranscriptItem::UserMessage { text, .. } => {
                    format!("user:{text}")
                }
                transcript::TranscriptItem::AssistantText { text, .. } => {
                    format!("assistant:{text}")
                }
                transcript::TranscriptItem::AssistantReasoning { text, .. } => {
                    format!("reasoning:{text}")
                }
                transcript::TranscriptItem::ToolCall { call, .. } => {
                    format!("tool_call:{}", call.id().as_str())
                }
                transcript::TranscriptItem::ToolResult {
                    call_id, payload, ..
                } => {
                    format!(
                        "tool_result:{}:{}",
                        call_id.as_str(),
                        payload.full().as_str()
                    )
                }
            })
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn transcript_model_turn_ids_for_tests(&self) -> Vec<ModelTurnId> {
        self.transcript
            .items()
            .iter()
            .map(transcript::TranscriptItem::model_turn_id)
            .collect()
    }
}

#[cfg(test)]
mod tests;
