use super::{
    ModelTurnId, ModelTurnStatus, PreparedCompactionInstall, PromptHistoryProjection, SessionState,
    TrackedStoreKey,
    checkpoint_window::ArchivedRefManifest,
    journal::{
        JournalAppendInput, JournalCursor, JournalImageFile, PreparedJournalAppend,
        PreparedJournalRotation, ReplayedJournal, collect_transcript_image_ids,
        collect_unflushed_images_from_items, journal_file_has_header, prepare_journal_append,
        prepare_journal_rotation, session_from_journal, upload_journal_images,
    },
    transcript::{
        ToolCallPromptProjection, ToolResultPromptProjection, Transcript, TranscriptItem,
    },
};
use crate::{
    RuntimeError, SessionStore, SessionStoreError, UserMessageInput,
    context::{CompactedCheckpoint, ContextCompiler, SessionContextSnapshot},
    plan::PlanSessionState,
    session_store::JOURNAL_FILE_NAME,
    todo::TodoListState,
};
use merry_core::{PendingToolCall, SessionId, ToolCallId};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

/// Bytes that append one durable journal commit, plus the cursor to adopt after
/// that append is durable.
#[derive(Debug)]
pub(crate) struct PersistableSessionBundle {
    pub(crate) session_id: SessionId,
    pub(crate) header_bytes: Vec<u8>,
    pub(crate) document_bytes: Vec<u8>,
    pub(crate) images: Vec<JournalImageFile>,
    pub(crate) cursor: JournalCursor,
    pub(crate) search_user_text: Option<String>,
    pub(crate) rotation: Option<PreparedJournalRotation>,
}

struct PersistableSessionView<'a> {
    transcript: &'a Transcript,
    prompt_history_projection: PromptHistoryProjection,
    compacted_checkpoint: Option<&'a CompactedCheckpoint>,
    archived_ref_manifest: &'a ArchivedRefManifest,
    next_sequence: u64,
    session_started: bool,
    pending_tool_calls: &'a [PendingToolCall],
    resolved_tool_calls: &'a BTreeSet<ToolCallId>,
    plan_state: &'a PlanSessionState,
    todo_list: &'a TodoListState,
}

impl SessionState {
    #[cfg(test)]
    pub(crate) async fn save_to(
        &mut self,
        store: &dyn SessionStore,
    ) -> Result<(), SessionStoreError> {
        // `save_to` adopts the destination, so this store becomes the tracked one.
        let has_header = journal_destination_has_header(store, &self.session_id).await?;
        let cursor = self.cursor_for_destination(true, has_header);
        let bundle = self.persistable_bundle_with_cursor(&cursor)?;
        let outcome = write_session_bundle(store, &bundle).await?;
        self.adopt_journal_cursor(bundle.cursor);
        if let Some(tracked) = TrackedStoreKey::from_ref(store) {
            self.set_tracked_store(tracked);
        }
        outcome.into_result()
    }

    pub(crate) async fn load_from(
        store: &dyn SessionStore,
        session_id: &SessionId,
    ) -> Result<Self, SessionStoreError> {
        let journal_path = local_journal_path(store, session_id);
        let bytes = store.read_journal(session_id).await?.ok_or_else(|| {
            SessionStoreError::SessionNotFound {
                session_id: session_id.clone(),
                path: journal_path.clone(),
            }
        })?;
        let ReplayedJournal {
            mut session,
            truncate_to_len,
        } = session_from_journal(session_id, journal_path.as_deref(), &bytes, store).await?;
        if let Some(tracked) = TrackedStoreKey::from_ref(store) {
            session.set_tracked_store(tracked);
        }
        if let Some(valid_len) = truncate_to_len
            && let Err(error) = store.truncate_journal_tail(session_id, valid_len).await
        {
            tracing::warn!(
                session_id = %session_id,
                error = %error,
                "could not truncate incomplete trailing journal line"
            );
        }
        Ok(session)
    }

    pub(crate) fn persistable_bundle(&self) -> Result<PersistableSessionBundle, SessionStoreError> {
        self.persistable_bundle_with_cursor(&self.journal_cursor)
    }

    /// The cursor tracks one store. A destination with no header needs a
    /// complete journal, even when this process already flushed a commit
    /// somewhere else.
    pub(crate) fn cursor_for_destination(
        &self,
        tracked_store: bool,
        destination_has_header: bool,
    ) -> JournalCursor {
        if tracked_store && destination_has_header {
            self.journal_cursor.clone()
        } else {
            JournalCursor::untracked()
        }
    }

    pub(crate) fn persistable_bundle_with_cursor(
        &self,
        cursor: &JournalCursor,
    ) -> Result<PersistableSessionBundle, SessionStoreError> {
        self.persistable_bundle_for(
            PersistableSessionView {
                transcript: &self.transcript,
                prompt_history_projection: self.prompt_history_projection,
                compacted_checkpoint: self.compacted_checkpoint.as_ref(),
                archived_ref_manifest: &self.archived_ref_manifest,
                next_sequence: self.next_sequence,
                session_started: self.session_started,
                pending_tool_calls: &self.pending_tool_calls,
                resolved_tool_calls: &self.resolved_tool_calls,
                plan_state: &self.plan_state,
                todo_list: &self.todo_list,
            },
            cursor,
        )
    }

    /// Validates persistability for `prepared` and collects only image blobs not
    /// already present in `journal_cursor.flushed_image_ids()`.
    pub(crate) fn pending_images_for_compaction(
        &self,
        prepared: &PreparedCompactionInstall,
        retention: &crate::HistoryRetention,
    ) -> Result<Vec<JournalImageFile>, SessionStoreError> {
        let view = PersistableSessionView {
            transcript: prepared.transcript(),
            prompt_history_projection: prepared.prompt_history_projection(),
            compacted_checkpoint: prepared.compacted_checkpoint(),
            archived_ref_manifest: prepared.archived_ref_manifest(),
            next_sequence: self.next_sequence,
            session_started: self.session_started,
            pending_tool_calls: &self.pending_tool_calls,
            resolved_tool_calls: &self.resolved_tool_calls,
            plan_state: &self.plan_state,
            todo_list: &self.todo_list,
        };
        self.validate_persistable_view(&view)?;

        let mut seen_ids = self.journal_cursor.flushed_image_ids().clone();
        let mut pending = Vec::new();
        collect_unflushed_images_from_items(
            prepared.transcript().items(),
            &mut seen_ids,
            &mut pending,
        );
        if let Some(pruned) = prepared.pruned_segment()
            && retention.archive_config().is_some()
        {
            collect_unflushed_images_from_items(&pruned.pruned_items, &mut seen_ids, &mut pending);
        }
        Ok(pending)
    }

    pub(crate) fn persistable_bundle_with_compaction(
        &self,
        prepared: &PreparedCompactionInstall,
        retention: &crate::HistoryRetention,
        uploaded_image_ids: &BTreeSet<String>,
    ) -> Result<PersistableSessionBundle, SessionStoreError> {
        let mut known_flushed_images = self.journal_cursor.flushed_image_ids().clone();
        known_flushed_images.extend(uploaded_image_ids.iter().cloned());

        let (cursor, rotation) = match prepared.pruned_segment() {
            Some(pruned) => (
                JournalCursor::for_tracked_rotation(known_flushed_images),
                Some(prepare_journal_rotation(
                    &self.session_id,
                    pruned,
                    retention,
                )?),
            ),
            None => {
                let mut append_cursor = self.journal_cursor.clone();
                append_cursor.extend_flushed_image_ids(uploaded_image_ids.iter().cloned());
                (append_cursor, None)
            }
        };
        let mut bundle = self.persistable_bundle_for(
            PersistableSessionView {
                transcript: prepared.transcript(),
                prompt_history_projection: prepared.prompt_history_projection(),
                compacted_checkpoint: prepared.compacted_checkpoint(),
                archived_ref_manifest: prepared.archived_ref_manifest(),
                next_sequence: self.next_sequence,
                session_started: self.session_started,
                pending_tool_calls: &self.pending_tool_calls,
                resolved_tool_calls: &self.resolved_tool_calls,
                plan_state: &self.plan_state,
                todo_list: &self.todo_list,
            },
            &cursor,
        )?;
        if rotation.is_some() {
            // Only retained live-transcript images are guaranteed to survive post-commit
            // orphan image GC; pruned-only images must be re-uploaded if sent again later.
            bundle
                .cursor
                .set_flushed_image_ids(collect_transcript_image_ids(prepared.transcript()));
        }
        bundle.rotation = rotation;
        Ok(bundle)
    }

    fn validate_persistable_view(
        &self,
        view: &PersistableSessionView<'_>,
    ) -> Result<(), SessionStoreError> {
        if !view.pending_tool_calls.is_empty() {
            return Err(SessionStoreError::UnsafePendingToolCalls {
                session_id: self.session_id.clone(),
                pending_count: view.pending_tool_calls.len(),
            });
        }
        self.validate_persisted_transcript_for(
            view.transcript,
            view.prompt_history_projection,
            view.compacted_checkpoint,
            view.resolved_tool_calls,
        )?;
        self.validate_persisted_context_entries_with_checkpoint(view.compacted_checkpoint)?;
        self.validate_archived_ref_manifest_for(
            view.transcript,
            view.prompt_history_projection,
            view.archived_ref_manifest,
        )
        .map_err(runtime_error_to_invalid_document)?;
        Ok(())
    }

    fn persistable_bundle_for(
        &self,
        view: PersistableSessionView<'_>,
        cursor: &JournalCursor,
    ) -> Result<PersistableSessionBundle, SessionStoreError> {
        self.validate_persistable_view(&view)?;

        let persisted_context_entries = self
            .context_entries
            .iter()
            .filter(|entry| {
                !self
                    .construction_context_ids
                    .contains(entry.as_summary().id())
            })
            .collect::<Vec<_>>();
        let PreparedJournalAppend {
            header_bytes,
            commit_bytes,
            images,
            cursor,
            search_user_text,
        } = prepare_journal_append(JournalAppendInput {
            session_id: &self.session_id,
            cursor,
            transcript: view.transcript,
            prompt_history_projection: view.prompt_history_projection,
            compacted_checkpoint: view.compacted_checkpoint,
            next_sequence: view.next_sequence,
            session_started: view.session_started,
            plan_state: view.plan_state,
            todo_list: view.todo_list,
            usage: self.usage.as_ref(),
            request_token_calibration: self.request_token_calibration.as_ref(),
            task_anchor: self.task_anchor.as_ref(),
            context_entries: &persisted_context_entries,
            topic: self.topic.as_deref(),
            subagents: &self.persisted_subagents,
        })?;
        Ok(PersistableSessionBundle {
            session_id: self.session_id.clone(),
            header_bytes,
            document_bytes: commit_bytes,
            images,
            cursor,
            search_user_text,
            rotation: None,
        })
    }

    pub(crate) fn persistable_bundle_if_resume_safe(
        &self,
    ) -> Result<Option<PersistableSessionBundle>, SessionStoreError> {
        let has_open_turn = self
            .transcript
            .model_turn_statuses()
            .values()
            .any(|status| status.is_open());
        if self.pending_tool_calls.is_empty() && !has_open_turn {
            self.persistable_bundle().map(Some)
        } else {
            Ok(None)
        }
    }

    pub(super) fn validate_persisted_context_entries_with_checkpoint(
        &self,
        compacted_checkpoint: Option<&CompactedCheckpoint>,
    ) -> Result<(), SessionStoreError> {
        let snapshot = SessionContextSnapshot::new(
            self.context_entries.clone(),
            Vec::new(),
            compacted_checkpoint.cloned(),
        );
        ContextCompiler::new()
            .compile(&snapshot)
            .map(|_| ())
            .map_err(|_| invalid_document("stored context entry is invalid"))
    }

    pub(super) fn validate_persisted_transcript_for(
        &self,
        transcript: &Transcript,
        prompt_history_projection: PromptHistoryProjection,
        compacted_checkpoint: Option<&CompactedCheckpoint>,
        resolved_tool_calls: &BTreeSet<ToolCallId>,
    ) -> Result<(), SessionStoreError> {
        transcript
            .model_turns()
            .map_err(runtime_error_to_invalid_document)?;
        prompt_history_projection
            .validate(transcript, compacted_checkpoint)
            .map_err(runtime_error_to_invalid_document)?;
        let mut calls_by_turn =
            BTreeMap::<ModelTurnId, BTreeMap<ToolCallId, ToolCallPromptProjection>>::new();
        let mut results_by_turn =
            BTreeMap::<ModelTurnId, BTreeMap<ToolCallId, ToolResultPromptProjection>>::new();

        for item in transcript.items() {
            match item {
                TranscriptItem::UserMessage { text, images, .. } => {
                    UserMessageInput::new(text.as_ref(), images.clone()).map_err(|_| {
                        invalid_document("stored user transcript message is invalid")
                    })?;
                }
                TranscriptItem::AssistantText { .. } => {}
                TranscriptItem::AssistantReasoning { text, .. } => {
                    if text.trim().is_empty() {
                        return Err(invalid_document("stored assistant reasoning is blank"));
                    }
                }
                TranscriptItem::ToolCall {
                    model_turn_id,
                    call,
                    prompt_projection,
                    ..
                } => {
                    calls_by_turn
                        .entry(*model_turn_id)
                        .or_default()
                        .insert(call.id().clone(), *prompt_projection);
                }
                TranscriptItem::ToolResult {
                    model_turn_id,
                    call_id,
                    result,
                    payload,
                    prompt_projection,
                    ..
                } => {
                    if result.call_id() != call_id {
                        return Err(invalid_document(
                            "stored transcript tool result identity is inconsistent",
                        ));
                    }
                    if payload.full().as_str().trim().is_empty() {
                        return Err(invalid_document(
                            "stored transcript tool result output is blank",
                        ));
                    }
                    if let Some(model) = payload.model()
                        && model.as_str().trim().is_empty()
                    {
                        return Err(invalid_document("stored model tool result output is blank"));
                    }
                    if !resolved_tool_calls.contains(call_id) {
                        return Err(invalid_document(
                            "stored transcript tool result is not marked resolved",
                        ));
                    }
                    if results_by_turn
                        .entry(*model_turn_id)
                        .or_default()
                        .insert(call_id.clone(), *prompt_projection)
                        .is_some()
                    {
                        return Err(invalid_document(
                            "stored transcript contains duplicate tool results",
                        ));
                    }
                }
            }
        }

        for (&turn_id, &status) in transcript.model_turn_statuses() {
            let calls = calls_by_turn.get(&turn_id);
            let results = results_by_turn.get(&turn_id);
            match status {
                ModelTurnStatus::InProgress | ModelTurnStatus::AwaitingToolResults => {
                    return Err(invalid_document(
                        "stored transcript contains a nonterminal model turn",
                    ));
                }
                ModelTurnStatus::Completed => {
                    let projections_are_consistent = match (calls, results) {
                        (None, None) => true,
                        (Some(calls), Some(results)) if calls.keys().eq(results.keys()) => {
                            calls.iter().all(|(call_id, call_projection)| {
                                let result_projection = results
                                    .get(call_id)
                                    .expect("completed call/result key sets were compared");
                                matches!(
                                    (call_projection, result_projection),
                                    (
                                        ToolCallPromptProjection::Full,
                                        ToolResultPromptProjection::Full
                                            | ToolResultPromptProjection::Collapsed
                                    ) | (
                                        ToolCallPromptProjection::Hidden,
                                        ToolResultPromptProjection::Hidden
                                    )
                                )
                            })
                        }
                        (Some(_), None) | (None, Some(_)) | (Some(_), Some(_)) => false,
                    };
                    if !projections_are_consistent {
                        return Err(invalid_document(
                            "stored completed model turn has unresolved calls or inconsistent projections",
                        ));
                    }
                }
                ModelTurnStatus::Aborted => {
                    if calls.is_some_and(|calls| !calls.is_empty())
                        || results.is_some_and(|results| !results.is_empty())
                    {
                        return Err(invalid_document(
                            "stored aborted model turn contains tool exchange state",
                        ));
                    }
                }
            }
        }

        Ok(())
    }

    pub(crate) fn session_id(&self) -> &SessionId {
        &self.session_id
    }
}

/// Outcome of committing a non-rotation journal bundle to a [`SessionStore`].
#[derive(Debug)]
#[must_use = "session bundle write outcomes must be checked for directory durability"]
pub(crate) enum BundleWriteOutcome {
    NoOp,
    Durable,
    CommittedButNotSynced(SessionStoreError),
}

impl BundleWriteOutcome {
    pub(crate) fn into_result(self) -> Result<(), SessionStoreError> {
        match self {
            Self::NoOp | Self::Durable => Ok(()),
            Self::CommittedButNotSynced(error) => Err(error),
        }
    }
}

/// Centralized non-rotation store write helper.
///
/// Enforces that `append_journal` is never called with empty commit bytes,
/// uploads any newly introduced content-addressed images first, invokes
/// best-effort `on_user_text_committed`, and surfaces `CommittedButNotSynced`
/// without discarding cursor advancement.
pub(crate) async fn write_session_bundle(
    store: &dyn SessionStore,
    bundle: &PersistableSessionBundle,
) -> Result<BundleWriteOutcome, SessionStoreError> {
    if bundle.document_bytes.is_empty() {
        return Ok(BundleWriteOutcome::NoOp);
    }
    upload_journal_images(store, &bundle.session_id, &bundle.images).await?;
    let outcome = match store
        .append_journal(
            &bundle.session_id,
            &bundle.header_bytes,
            &bundle.document_bytes,
        )
        .await
    {
        Ok(()) => BundleWriteOutcome::Durable,
        Err(error @ SessionStoreError::CommittedButNotSynced { .. }) => {
            BundleWriteOutcome::CommittedButNotSynced(error)
        }
        Err(error) => return Err(error),
    };
    if let Some(user_text) = bundle.search_user_text.as_deref() {
        store
            .on_user_text_committed(&bundle.session_id, user_text)
            .await;
    }
    Ok(outcome)
}

pub(crate) async fn journal_destination_has_header(
    store: &dyn SessionStore,
    session_id: &SessionId,
) -> Result<bool, SessionStoreError> {
    let journal_path = local_journal_path(store, session_id);
    match store.read_journal(session_id).await? {
        Some(bytes) => journal_file_has_header(&bytes, session_id, journal_path.as_deref()),
        None => Ok(false),
    }
}

pub(crate) fn local_journal_path(
    store: &dyn SessionStore,
    session_id: &SessionId,
) -> Option<PathBuf> {
    if !store
        .store_identity()
        .as_deref()
        .is_some_and(|id| id.starts_with("file:"))
    {
        return None;
    }
    store.local_archive_dir(session_id).and_then(|archive_dir| {
        (archive_dir.file_name() == Some(std::ffi::OsStr::new("archive")))
            .then(|| archive_dir.parent().map(|dir| dir.join(JOURNAL_FILE_NAME)))
            .flatten()
    })
}

pub(super) fn invalid_document(reason: &'static str) -> SessionStoreError {
    SessionStoreError::InvalidDocument { path: None, reason }
}

pub(super) fn runtime_error_to_invalid_document(_error: RuntimeError) -> SessionStoreError {
    invalid_document("stored transcript is invalid")
}
