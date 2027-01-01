//! Runtime builder and step execution skeleton.
//!
//! [`Runtime`] is the MVP facade for session-owned state. Step execution and
//! direct mutation APIs admit one active operation at a time, record durable
//! session state before returning observable events where applicable, and keep
//! provider wire details behind the `merry-llm` provider boundary.

use crate::{
    CitationCompactionInput, CitationCompactionPolicy, CompactedCheckpointSummary, CompactionError,
    CompactionOutcome, FileSessionStore, IntoSessionStore, RuntimeCapabilities, RuntimeError,
    SessionStore,
    events::{
        ActiveStepPermit, RuntimeEventProjector, RuntimeEventStream, RuntimeJournalEventStream,
    },
    session::{TrackedStoreKey, write_session_bundle},
    step::{StepContext, StepInput},
    tool::ToolExecutionContext,
};
use merry_core::{
    PendingToolCall, QueuedInputView, RuntimeEvent, RuntimeJournalEvent, SessionId, ToolCallId,
};
use std::sync::{Arc, atomic::Ordering};
use tokio_util::sync::CancellationToken;

mod admission;
mod auto_compaction;
mod builder;
mod config;
mod diagnostics;
mod handoff_tool_execution;
mod interactive_settings;
mod journal_emission;
mod journal_persistence;
mod memory_maintenance;
mod model_output;
mod model_turn_lifecycle;
mod output_rate;
mod permission_execution;
mod plan_api;
mod plan_approval_execution;
mod plan_tool_execution;
mod process_execution;
mod provider_request;
mod provider_step;
pub(crate) use self::provider_step::LengthTruncationNotice;
mod provider_stream;
mod session_access;
mod session_topic;
pub(crate) use self::session_topic::TopicTask;
mod state;
mod step;
mod subagent_access;
mod todo_tool_execution;
mod tool_batch;
mod tool_execution;
mod wait_tracker;

pub(crate) use self::wait_tracker::{
    ExternalWaitGuard, ExternalWaitTracker, sync_retry_wait_guard,
};

use self::auto_compaction::{
    compact_context_once_inner, compaction_input_for_policy,
    install_summary_compaction_transactionally,
};
pub use self::builder::RuntimeBuilder;
pub use self::config::{ArchiveConfig, CompactionConfig, HistoryRetention};
pub(crate) use self::diagnostics::diagnostic_from_text;
use self::diagnostics::{
    DIAGNOSTIC_TOOL_ACTION_POLICY_DENIED, DIAGNOSTIC_TOOL_CALL_RESULT_REQUIRED,
    DIAGNOSTIC_TOOL_NOT_REGISTERED, TOOL_ACTION_POLICY_DENIED_MESSAGE, runtime_error_message,
};
#[cfg(test)]
use self::journal_emission::send_cancelled_event;
#[cfg(test)]
use self::provider_request::{request_context_budget, step_usage_context_snapshot};
pub(crate) use self::state::RuntimeInner;
#[cfg(test)]
use self::tool_execution::admit_action_to_generic_executor;

/// Merry runtime handle for one session.
///
/// A cloned handle points at the same session-owned state. [`Runtime::step`]
/// and direct mutation APIs such as [`Runtime::record_artifact`],
/// [`Runtime::record_context_entry`], [`Runtime::submit_tool_result`], and
/// [`Runtime::execute_tool_call`] acquire the active-step permit.
#[derive(Clone)]
pub struct Runtime {
    pub(crate) inner: Arc<RuntimeInner>,
}

impl Runtime {
    /// Creates a runtime builder for the provided session.
    ///
    /// The session id defines the ownership boundary for transcript state,
    /// context, pending tool calls, and emitted runtime events.
    #[must_use]
    pub fn builder(session_id: SessionId) -> RuntimeBuilder {
        RuntimeBuilder::new(session_id)
    }

    /// Resumes a session from the default XDG state store.
    pub async fn resume(session_id: SessionId) -> Result<Self, RuntimeError> {
        let store = FileSessionStore::default_store()?;
        Self::builder(session_id).resume_from_store(store).await
    }

    /// Starts a runtime step and returns its event stream.
    ///
    /// Only one step or direct mutation may own the runtime at a time. The
    /// step producer owns the initial active-step permit. Dropping the returned
    /// [`RuntimeJournalEventStream`] cancels and aborts the producer; the runtime
    /// becomes available after the producer and any in-flight persistence
    /// transaction have dropped their permit handles.
    ///
    /// All events emitted by the step are provider-neutral [`RuntimeJournalEvent`]
    /// values. The runtime records session transcript and pending-tool state
    /// before the corresponding event becomes observable.
    ///
    /// Cancellation records a cancelled event when the producer reaches a
    /// cancellation checkpoint. Pending tool calls remain pending unless a
    /// durable result has already been recorded. If compaction persistence is
    /// already in flight, its transaction keeps the active-step permit until
    /// the staged state is discarded or durably installed.
    pub fn step(
        &self,
        input: StepInput,
        context: StepContext,
    ) -> Result<RuntimeJournalEventStream, RuntimeError> {
        let active_permit = self.acquire_active_step_permit()?;

        self.step_with_active_permit(input, context, active_permit, None)
    }

    /// Starts a runtime step and returns the raw ordered journal stream.
    ///
    /// This is the explicit low-level alias for [`Runtime::step`]. Runtime
    /// internals, debugging tools, and replay inspection should use this API
    /// when they need exact journal payloads rather than SDK-facing projection.
    pub fn journal_stream(
        &self,
        input: StepInput,
        context: StepContext,
    ) -> Result<RuntimeJournalEventStream, RuntimeError> {
        self.step(input, context)
    }

    /// Starts a runtime step and returns SDK-facing public events.
    ///
    /// Public events are projected from the internal journal after the
    /// corresponding session state is recorded. They expose assistant text and
    /// tool activity directly while omitting internal bridge handoff details.
    pub fn stream(
        &self,
        input: StepInput,
        context: StepContext,
    ) -> Result<RuntimeEventStream, RuntimeError> {
        let journal_stream = self.step(input, context)?;
        Ok(RuntimeEventStream::new(
            journal_stream,
            self.clone(),
            self.inner.event_buffer_size.get(),
        ))
    }

    /// Projects raw ordered journal events into SDK-facing public events.
    ///
    /// This helper is read-only and is intended for SDK bindings that need to
    /// return public events for a completed run while preserving raw journal
    /// evidence inside Rust runtime results.
    pub async fn project_journal_events(
        &self,
        events: &[RuntimeJournalEvent],
    ) -> Result<Vec<RuntimeEvent>, RuntimeError> {
        let mut projector = RuntimeEventProjector::new();
        let mut projected = Vec::new();
        for event in events {
            if let Some(event) = projector.project(event.clone(), self).await? {
                projected.push(event);
            }
        }
        Ok(projected)
    }

    /// Returns the latest authoritative session usage snapshot.
    pub async fn usage(&self) -> Option<merry_core::SessionUsage> {
        let session = self.inner.session.lock().await;
        session.usage()
    }

    pub(crate) fn acquire_active_step_permit(&self) -> Result<ActiveStepPermit, RuntimeError> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(RuntimeError::SessionClosed {
                session_id: self.inner.session_id.clone(),
            });
        }
        let permit = ActiveStepPermit::acquire(
            Arc::clone(&self.inner.active_step),
            #[cfg(test)]
            Arc::clone(&self.inner.active_step_released),
        )
        .ok_or_else(|| RuntimeError::StepAlreadyActive {
            session_id: self.inner.session_id.clone(),
        })?;
        // Re-check after acquiring the permit to close any race with `Runtime::close`.
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(RuntimeError::SessionClosed {
                session_id: self.inner.session_id.clone(),
            });
        }
        Ok(permit)
    }

    #[cfg(test)]
    pub(crate) async fn wait_until_idle(&self) {
        loop {
            let notified = self.inner.active_step_released.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.inner.active_step.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    pub(crate) fn wait_tracker(&self) -> Arc<ExternalWaitTracker> {
        Arc::clone(&self.inner.wait_tracker)
    }

    pub fn session_id(&self) -> &SessionId {
        &self.inner.session_id
    }

    /// Returns the scoped session media handle (`ingest`, `list`, `read_bytes`, `export`).
    #[must_use]
    pub fn media(&self) -> crate::MediaHandle {
        crate::MediaHandle {
            inner: Arc::clone(&self.inner),
        }
    }

    /// Returns the model-written session topic, waiting briefly for the
    /// first-turn side call when it is still running.
    pub async fn session_topic(&self) -> Option<String> {
        self::session_topic::topic(&self.inner).await
    }

    /// Returns the already-recorded session topic without waiting on an
    /// in-flight background topic generation call.
    pub async fn cached_session_topic(&self) -> Option<String> {
        self.inner.session.lock().await.topic().map(str::to_owned)
    }

    #[cfg(test)]
    pub(crate) fn session_for_tests(
        &self,
    ) -> &Arc<tokio::sync::Mutex<crate::session::SessionState>> {
        &self.inner.session
    }

    pub(crate) fn schedule_memory_maintenance(&self) {
        self::memory_maintenance::schedule(&self.inner);
    }

    pub(crate) fn record_queued_input_accepted(&self, inputs: &[QueuedInputView]) {
        self.inner.trajectory.record_queued_input_accepted(inputs);
    }

    pub(crate) fn close_trajectory(&self) {
        self.inner.trajectory.close();
    }

    /// Saves the current resume-safe session state to the provided store.
    ///
    /// The in-memory cursor tracks the runtime's configured store. Another
    /// store is written as a complete journal (including all live images), and
    /// that write does not move the cursor.
    pub async fn save_session_to(&self, store: impl IntoSessionStore) -> Result<(), RuntimeError> {
        let active_permit = self.acquire_active_step_permit()?;
        self.save_session_to_with_active_permit(store.into_session_store(), &active_permit)
            .await
    }

    pub(crate) async fn save_session_to_with_active_permit(
        &self,
        store: Arc<dyn SessionStore>,
        _active_permit: &ActiveStepPermit,
    ) -> Result<(), RuntimeError> {
        let _write_guard = self.inner.persistence.write_lock.lock().await;
        let has_header =
            crate::session::journal_destination_has_header(store.as_ref(), &self.inner.session_id)
                .await?;
        let (bundle, tracked, adopt_destination) = {
            let session = self.inner.session.lock().await;
            let tracked_key = self
                .inner
                .persistence
                .store
                .as_ref()
                .map(TrackedStoreKey::from_arc)
                .or_else(|| session.tracked_store().cloned());
            let adopt_destination = tracked_key.is_none();
            let tracked = adopt_destination || tracked_key.is_some_and(|k| k.matches_arc(&store));
            let cursor = session.cursor_for_destination(tracked, has_header);
            let bundle = session.persistable_bundle_with_cursor(&cursor)?;
            (bundle, tracked, adopt_destination)
        };
        let sync_err = write_session_bundle(
            store.as_ref(),
            Some(self.inner.media.blob_store.as_ref()),
            &bundle,
        )
        .await?;
        if tracked {
            let mut session = self.inner.session.lock().await;
            if adopt_destination {
                session.set_tracked_store(TrackedStoreKey::from_arc(&store));
            }
            session.adopt_journal_cursor(bundle.cursor);
        }
        if let Some(error) = sync_err {
            return Err(error.into());
        }
        Ok(())
    }

    /// Saves the current resume-safe session state to the configured store.
    pub async fn save_session(&self) -> Result<(), RuntimeError> {
        let active_permit = self.acquire_active_step_permit()?;
        self.save_session_with_active_permit(&active_permit).await
    }

    pub(crate) async fn save_session_with_active_permit(
        &self,
        active_permit: &ActiveStepPermit,
    ) -> Result<(), RuntimeError> {
        let store: Arc<dyn SessionStore> = match self.inner.persistence.store.clone() {
            Some(store) => store,
            None => Arc::new(FileSessionStore::default_store()?),
        };
        self.save_session_to_with_active_permit(store, active_permit)
            .await
    }

    /// Lists background processes retained by this session.
    #[must_use]
    pub fn background_processes(&self) -> Vec<crate::BackgroundProcessSummary> {
        self.inner
            .background_control
            .as_ref()
            .map(|control| control.list())
            .unwrap_or_default()
    }

    /// Reads a bounded output window for one retained background process.
    pub async fn read_background_process_window(
        &self,
        id: &crate::BackgroundProcessId,
        query: crate::BackgroundReadQuery,
        cancel: CancellationToken,
    ) -> Result<crate::BackgroundReadResult, crate::BackgroundProcessLookupError> {
        match &self.inner.background_control {
            Some(control) => control.read_window(id, query, cancel).await,
            None => Err(crate::BackgroundProcessLookupError::new(
                id.clone(),
                Vec::new(),
            )),
        }
    }

    /// Reads the latest bounded stdout and stderr tail snapshot for one retained background process.
    pub async fn read_background_process_tail(
        &self,
        id: &crate::BackgroundProcessId,
        max_bytes: usize,
    ) -> Result<crate::BackgroundReadResult, crate::BackgroundProcessLookupError> {
        self.read_background_process_window(
            id,
            crate::BackgroundReadQuery {
                stream: crate::BackgroundReadStream::Both,
                range: crate::BackgroundReadRange::Tail,
                max_bytes,
                wait_timeout: std::time::Duration::ZERO,
                wait_for_exit: false,
                coalesce_window: std::time::Duration::ZERO,
            },
            CancellationToken::new(),
        )
        .await
    }

    /// Stops one retained background process group.
    pub fn stop_background_process(
        &self,
        id: &crate::BackgroundProcessId,
    ) -> Result<crate::BackgroundProcessStop, crate::BackgroundProcessLookupError> {
        match &self.inner.background_control {
            Some(control) => control.stop(id),
            None => Err(crate::BackgroundProcessLookupError::new(
                id.clone(),
                Vec::new(),
            )),
        }
    }

    /// Returns a point-in-time snapshot of all active session-scoped permission
    /// grants and user-authored session review guidance notes.
    #[must_use]
    pub fn active_permission_grants(&self) -> crate::ActivePermissionGrants {
        let grants = self
            .inner
            .permissions
            .session_permissions
            .grants()
            .unwrap_or_default();
        let review_guidance = self.inner.permissions.review_guidance_snapshot();
        crate::ActivePermissionGrants::new(grants, review_guidance)
    }

    /// Revokes one active session-scoped permission grant by its stable ID.
    ///
    /// Returns `Ok(true)` when a matching grant was removed, or `Ok(false)` if
    /// no active grant had that ID. Subsequent `read_file`, `apply_patch`, and
    /// `run_process` calls immediately re-evaluate against the remaining grants.
    pub fn revoke_session_grant(
        &self,
        id: crate::SessionGrantId,
    ) -> Result<bool, crate::ProcessRunnerError> {
        self.inner.permissions.session_permissions.revoke(id)
    }

    /// Clears all active session-scoped permission grants immediately.
    pub fn clear_session_grants(&self) -> Result<(), crate::ProcessRunnerError> {
        self.inner.permissions.session_permissions.clear()
    }

    /// Revokes one session-scoped human review guidance note by its stable ID.
    ///
    /// Returns `true` when the note was found and removed.
    #[must_use]
    pub fn revoke_review_guidance(&self, id: crate::ReviewGuidanceId) -> bool {
        self.inner
            .permissions
            .governance
            .review_guidance()
            .revoke(id)
    }

    /// Replaces the live workspace-scoped AI review guidance notes observed by
    /// this runtime and its managed subagents.
    pub fn set_workspace_review_notes(&self, notes: Vec<String>) {
        self.inner
            .permissions
            .governance
            .workspace_review_notes()
            .replace(notes);
    }

    pub(crate) async fn flush_attached_session_store(&self) -> Result<(), RuntimeError> {
        let Some(store) = self.inner.persistence.store.clone() else {
            return Ok(());
        };
        let _write_guard = self.inner.persistence.write_lock.lock().await;
        let prepared = {
            let session = self.inner.session.lock().await;
            session.persistable_bundle_if_resume_safe()?
        };
        if let Some(bundle) = prepared {
            let sync_err = write_session_bundle(
                store.as_ref(),
                Some(self.inner.media.blob_store.as_ref()),
                &bundle,
            )
            .await?;
            self.inner
                .session
                .lock()
                .await
                .adopt_journal_cursor(bundle.cursor);
            if let Some(error) = sync_err {
                return Err(error.into());
            }
        }
        Ok(())
    }

    pub(crate) fn shutdown_background_processes(&self) {
        let Some(control) = self.inner.background_control.as_ref() else {
            return;
        };
        for process in control.list() {
            if matches!(
                process.state(),
                crate::BackgroundProcessState::Running { .. }
            ) {
                let _ = control.stop(process.id());
            }
        }
    }

    /// Returns the current checklist items for this session.
    pub async fn todo_items(&self) -> Vec<merry_core::TodoItem> {
        self.inner.session.lock().await.todo_list().items().to_vec()
    }

    /// Returns the low-level Merry-managed capabilities configured for this runtime.
    #[must_use]
    pub fn capabilities(&self) -> &RuntimeCapabilities {
        &self.inner.capabilities
    }

    /// Returns the current runtime-owned trajectory projection.
    pub async fn trajectory_snapshot(
        &self,
    ) -> Result<merry_core::TrajectorySnapshot, RuntimeError> {
        Ok(self.inner.trajectory.snapshot())
    }

    /// Subscribes to trajectory changes and returns an atomic initial snapshot.
    pub async fn trajectory_subscription(
        &self,
    ) -> Result<
        (
            merry_core::TrajectorySnapshot,
            tokio::sync::broadcast::Receiver<merry_core::TrajectoryEvent>,
        ),
        RuntimeError,
    > {
        Ok(self.inner.trajectory.subscribe_with_snapshot())
    }

    /// Returns the configured skill metadata for UI/SDK discovery.
    ///
    /// This exposes only metadata already stored in the session. Skill bodies
    /// remain on disk and do not enter prompt context through this accessor.
    pub async fn skills(&self) -> Vec<crate::SkillMetadata> {
        let session = self.inner.session.lock().await;
        session
            .skill_catalog()
            .map(|catalog| catalog.skills().to_vec())
            .unwrap_or_default()
    }

    /// Finds one configured skill by exact metadata name.
    pub async fn find_skill(&self, name: &str) -> Option<crate::SkillMetadata> {
        self.skills()
            .await
            .into_iter()
            .find(|skill| skill.name() == name)
    }

    /// Returns whether this runtime asks the model for tool-progress commentary.
    #[must_use]
    pub fn progress_commentary(&self) -> bool {
        self.inner.models.progress_commentary
    }

    /// Executes one pending tool call through a runtime-registered executor.
    ///
    /// Runtime code owns the resulting artifact id and `ToolCallResult`.
    /// Executor infrastructure errors and cancellation leave the call pending.
    /// Tool-domain failures should be returned as failed outcomes so the
    /// runtime can still record a durable result and emit `ToolCallResolved`.
    ///
    /// This method acquires the active-step permit while the executor runs. The
    /// executor receives provider-neutral pending call data and returns
    /// provider-neutral artifact content; provider-specific tool wire formats do
    /// not enter runtime state.
    pub async fn execute_tool_call(
        &self,
        call_id: &ToolCallId,
        context: ToolExecutionContext,
    ) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
        let _active_permit = self.acquire_active_step_permit()?;

        self.execute_tool_call_with_active_permit(call_id, context, &_active_permit)
            .await
    }

    pub(crate) async fn execute_tool_call_with_active_permit(
        &self,
        call_id: &ToolCallId,
        context: ToolExecutionContext,
        _active_permit: &ActiveStepPermit,
    ) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
        let result =
            tool_execution::execute_tool_call_with_active_permit(&self.inner, call_id, context)
                .await;
        if let Ok(events) = &result {
            self.inner.commit_journal_events(events).await;
        }
        result
    }

    pub(crate) async fn execute_tool_call_batch_streaming_with_active_permit(
        &self,
        calls: Vec<PendingToolCall>,
        context: ToolExecutionContext,
        event_tx: tokio::sync::mpsc::Sender<Vec<RuntimeJournalEvent>>,
        _active_permit: &ActiveStepPermit,
    ) -> Option<RuntimeError> {
        let error = tool_batch::execute_tool_call_batch_streaming_with_active_permit(
            &self.inner,
            calls,
            context,
            event_tx,
        )
        .await;
        if error.is_none() {
            self.inner.refresh_resume_savepoint().await;
        }
        error
    }

    /// Payload-free summary of the installed compacted checkpoint, if any.
    pub async fn compacted_checkpoint_summary(&self) -> Option<CompactedCheckpointSummary> {
        let session = self.inner.session.lock().await;
        session.compacted_checkpoint_summary()
    }

    /// Builds a model-facing citation compaction input for the compressible history prefix.
    pub async fn citation_compaction_input(
        &self,
        policy: CitationCompactionPolicy,
    ) -> Result<Option<CitationCompactionInput>, RuntimeError> {
        let _active_permit = self.acquire_active_step_permit()?;
        compaction_input_for_policy(&self.inner, policy).await
    }

    /// Installs a prose compaction summary and drops the covered history from the prompt.
    pub async fn install_summary_compaction(
        &self,
        input: CitationCompactionInput,
        summary: &str,
    ) -> Result<CompactionOutcome, RuntimeError> {
        let active_permit = self.acquire_active_step_permit()?;
        install_summary_compaction_transactionally(
            Arc::clone(&self.inner),
            input,
            summary,
            CancellationToken::new(),
            active_permit,
        )
        .await
    }

    /// Reduces history toward the destination budget, using bounded rolling passes if needed.
    /// Returns aggregate coverage and the final checkpoint. Each pass installs durably;
    /// cancellation or a later failure preserves any previously installed checkpoint.
    pub async fn compact_context_once(
        &self,
        policy: CitationCompactionPolicy,
        context: StepContext,
    ) -> Result<Option<CompactionOutcome>, RuntimeError> {
        self.compact_context_once_with_focus(policy, None, context)
            .await
    }

    /// Reduces history toward the destination budget while incorporating optional
    /// user-supplied `focus` instructions into the summary directive.
    pub async fn compact_context_once_with_focus(
        &self,
        policy: CitationCompactionPolicy,
        focus: Option<String>,
        context: StepContext,
    ) -> Result<Option<CompactionOutcome>, RuntimeError> {
        let active_permit = self.acquire_active_step_permit()?;

        let (token, _, _, _, _) = context.into_parts();
        if token.is_cancelled() {
            return Err(RuntimeError::Compaction {
                source: CompactionError::InvalidModelResponseShape {
                    reason: "compaction cancelled before input build",
                },
            });
        }

        compact_context_once_inner(&self.inner, policy, focus, token, active_permit, None, None)
            .await
    }

    /// Reduces history toward the destination budget using either an explicit
    /// `policy` override or the runtime's configured compaction policy, while
    /// incorporating optional user-supplied `focus` instructions.
    pub async fn compact_context(
        &self,
        policy: Option<CitationCompactionPolicy>,
        focus: Option<String>,
        context: StepContext,
    ) -> Result<Option<CompactionOutcome>, RuntimeError> {
        let resolved_policy = match policy {
            Some(policy) => policy,
            None => self.inner.models.automatic_compaction.read().await.policy(),
        };
        self.compact_context_once_with_focus(resolved_policy, focus, context)
            .await
    }

    pub(crate) async fn compact_context_with_active_permit(
        &self,
        policy_override: Option<CitationCompactionPolicy>,
        focus: Option<String>,
        token: CancellationToken,
        active_permit: ActiveStepPermit,
        started_notify: tokio::sync::oneshot::Sender<()>,
        retry_events: Option<tokio::sync::mpsc::Sender<merry_llm::ModelRetryEvent>>,
    ) -> Result<Option<CompactionOutcome>, RuntimeError> {
        let policy = match policy_override {
            Some(policy) => policy,
            None => self.inner.models.automatic_compaction.read().await.policy(),
        };
        compact_context_once_inner(
            &self.inner,
            policy,
            focus,
            token,
            active_permit,
            Some(started_notify),
            retry_events,
        )
        .await
    }

    pub(crate) async fn record_compaction_started(&self) -> merry_core::RuntimeJournalEvent {
        let event = {
            let mut session = self.inner.session.lock().await;
            session.record_compaction_started()
        };
        self.inner
            .commit_journal_events(std::slice::from_ref(&event))
            .await;
        event
    }

    pub(crate) async fn record_compaction_completed(
        &self,
        outcome: &CompactionOutcome,
    ) -> merry_core::RuntimeJournalEvent {
        let event = {
            let mut session = self.inner.session.lock().await;
            session.record_compaction_completed(
                outcome.checkpoint_id().as_str().to_owned(),
                outcome.covered_history_item_count(),
            )
        };
        self.inner
            .commit_journal_events(std::slice::from_ref(&event))
            .await;
        event
    }

    pub(crate) async fn record_manual_compaction_cancelled(
        &self,
        message: &str,
    ) -> merry_core::RuntimeJournalEvent {
        let diagnostic = diagnostic_from_text("manual_compaction_cancelled", message);
        let event = {
            let mut session = self.inner.session.lock().await;
            session.record_cancelled(diagnostic)
        };
        self.inner
            .commit_journal_events(std::slice::from_ref(&event))
            .await;
        event
    }

    pub(crate) async fn record_manual_compaction_failed(
        &self,
        message: &str,
    ) -> merry_core::RuntimeJournalEvent {
        let diagnostic = diagnostic_from_text("manual_compaction", message);
        let event = {
            let mut session = self.inner.session.lock().await;
            session.record_failed(diagnostic)
        };
        self.inner
            .commit_journal_events(std::slice::from_ref(&event))
            .await;
        event
    }
}

#[cfg(test)]
mod tests;
