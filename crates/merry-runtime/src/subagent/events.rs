//! Parent-session event sink and persisted subagent record contracts.
//!
//! Bridges `SubagentManager` lifecycle transitions and usage rollups back into
//! the parent session's durable journal and live broadcast stream without
//! creating a circular dependency on `Runtime`.

use super::manager::{
    ManagedSubagent, SUBAGENT_EVENT_CHANNEL_CAPACITY, SubagentInspectSession, SubagentManager,
};
use super::protocol::{
    SubagentPersistencePolicy, SubagentResultView, SubagentStatusLabel, SubagentStatusView,
};
use super::spec::SubagentTaskSpec;
use crate::{
    FileSessionStore, FinalOutputContract, LoadedSession, Runtime, RuntimeError,
    SessionTranscriptItem, StructuredOutputConfig, TaskAnchor, session::SessionState,
    trajectory::RuntimeObservability,
};
use merry_core::{
    ErrorInfo, ModelUsage, RuntimeJournalEvent, RuntimeJournalPayload, SessionId, SubagentId,
    SubagentStatus, SubagentTaskId, ToolInputSchema, ToolName,
};
use merry_llm::ReasoningEffort;
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::{Mutex, broadcast};
use tokio_util::sync::CancellationToken;

/// Durable representation of a child's [`FinalOutputContract`] persisted inside
/// the parent session journal so cold-woken children preserve structured output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PersistedFinalOutputContract {
    pub(crate) schema: serde_json::Value,
    pub(crate) config: StructuredOutputConfig,
}

impl PersistedFinalOutputContract {
    fn into_contract(self, agent_id: &SubagentId) -> Result<FinalOutputContract, RuntimeError> {
        let map_err = |error: &dyn std::fmt::Display| RuntimeError::ChildRuntimeBuild {
            message: format!("invalid persisted final_output_contract for {agent_id}: {error}"),
        };
        let schema = schemars::Schema::try_from(self.schema).map_err(|e| map_err(&e))?;
        let tool_schema = ToolInputSchema::new(schema).map_err(|e| map_err(&e))?;
        FinalOutputContract::with_config(tool_schema, self.config).map_err(|e| map_err(&e))
    }
}

/// Compact, durable record of one subagent persisted inside the parent's `journal.jsonl`.
///
/// Restored on parent session resume so TUI/CLI/SDK surfaces immediately display
/// historical subagent cards and can lazily load or wake each child from
/// `<sessions_dir>/<parent_id>/subagents/<agent_id>/journal.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PersistedSubagentRecord {
    pub(crate) agent_id: SubagentId,
    pub(crate) task_id: SubagentTaskId,
    pub(crate) task: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) role: Option<String>,
    pub(crate) status: SubagentStatusLabel,
    pub(crate) summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) conclusion: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) structured_output: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) output_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) changed_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) diagnostic: Option<ErrorInfo>,
    #[serde(default)]
    pub(crate) turns_used: u32,
    #[serde(default)]
    pub(crate) tool_calls: u32,
    #[serde(default)]
    pub(crate) elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) usage: Option<ModelUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) max_model_turns: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) allowed_tools: Option<Vec<ToolName>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) read_scope: Option<Vec<PathBuf>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) write_scope: Option<Vec<PathBuf>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) forbidden_paths: Option<Vec<PathBuf>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) working_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) max_total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) persistence: Option<SubagentPersistencePolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) final_output_contract: Option<PersistedFinalOutputContract>,
    // TODO(0.3): drop after 0.1.x journal compatibility window
    #[serde(
        default,
        rename = "worktree",
        skip_serializing,
        deserialize_with = "deserialize_legacy_worktree_present"
    )]
    pub(crate) legacy_worktree: bool,
}

fn deserialize_legacy_worktree_present<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<serde::de::IgnoredAny>::deserialize(deserializer)?.is_some())
}

impl PersistedSubagentRecord {
    pub(super) fn from_managed(agent: &ManagedSubagent) -> Self {
        let view = agent.status_view();
        let (conclusion, structured_output) = if view.status == SubagentStatusLabel::Completed {
            match view.result {
                Some(res) => (
                    (!res.conclusion.trim().is_empty()).then_some(res.conclusion),
                    res.structured_output,
                ),
                None => (None, None),
            }
        } else {
            (None, None)
        };
        let t = &agent.task;
        let final_output_contract =
            t.final_output_contract()
                .map(|contract| PersistedFinalOutputContract {
                    schema: contract
                        .tool_spec()
                        .input_schema()
                        .as_schema()
                        .as_value()
                        .clone(),
                    config: contract.config(),
                });
        Self {
            agent_id: view.agent_id,
            task_id: view.task_id,
            task: t.task().to_owned(),
            display_name: view.display_name,
            role: view.role,
            status: view.status,
            summary: view.summary,
            conclusion,
            structured_output,
            output_paths: view.output_paths,
            changed_paths: view.changed_paths,
            diagnostic: view.diagnostics,
            turns_used: view.turns_used,
            tool_calls: view.tool_calls,
            elapsed_ms: view.elapsed_ms,
            usage: view.usage,
            max_model_turns: t
                .max_model_turns_is_explicit()
                .then(|| t.max_model_turns())
                .flatten(),
            allowed_tools: t
                .allowed_tools_are_explicit()
                .then(|| t.allowed_tools().to_vec()),
            read_scope: t.read_scope_is_explicit().then(|| t.read_scope().to_vec()),
            write_scope: t
                .write_scope_is_explicit()
                .then(|| t.write_scope().to_vec()),
            forbidden_paths: t
                .forbidden_paths_are_explicit()
                .then(|| t.forbidden_paths().to_vec()),
            working_dir: t.working_dir().map(Path::to_path_buf),
            timeout_secs: t.timeout_secs(),
            max_total_tokens: t.max_total_tokens(),
            reasoning_effort: t.reasoning_effort().cloned(),
            persistence: Some(t.persistence()),
            final_output_contract,
            legacy_worktree: false,
        }
    }
}

/// Converts internal runtime subagent status label into public [`SubagentStatus`].
pub(crate) fn to_public_subagent_status(status: &SubagentStatusLabel) -> SubagentStatus {
    match status {
        SubagentStatusLabel::Queued => SubagentStatus::Queued,
        SubagentStatusLabel::Running => SubagentStatus::Running,
        SubagentStatusLabel::Completed => SubagentStatus::Completed,
        SubagentStatusLabel::Failed => SubagentStatus::Failed,
        SubagentStatusLabel::Cancelled => SubagentStatus::Cancelled,
        SubagentStatusLabel::Blocked => SubagentStatus::Blocked,
    }
}

/// Lightweight parent-owned event and persistence sink injected into [`super::SubagentManager`].
#[derive(Clone)]
pub(crate) struct SubagentEventSink {
    session: Arc<Mutex<SessionState>>,
    session_store: Option<FileSessionStore>,
    trajectory: Arc<RuntimeObservability>,
    event_tx: broadcast::Sender<RuntimeJournalEvent>,
}

impl SubagentEventSink {
    pub(crate) fn new(
        session: Arc<Mutex<SessionState>>,
        session_store: Option<FileSessionStore>,
        trajectory: Arc<RuntimeObservability>,
        capacity: usize,
    ) -> Self {
        let (event_tx, _) = broadcast::channel(capacity.max(64));
        Self {
            session,
            session_store,
            trajectory,
            event_tx,
        }
    }

    /// Subscribes to live journal events emitted asynchronously by managed subagents.
    pub(crate) fn subscribe(&self) -> broadcast::Receiver<RuntimeJournalEvent> {
        self.event_tx.subscribe()
    }

    /// Appends one journal payload onto the parent session and broadcasts it live.
    pub(crate) async fn emit_journal_payload(
        &self,
        payload: RuntimeJournalPayload,
    ) -> RuntimeJournalEvent {
        let event = {
            let mut session = self.session.lock().await;
            session.record_event(payload)
        };
        self.trajectory.observe_journal_event(&event);
        let _ = self.event_tx.send(event.clone());
        event
    }

    /// Folds incremental subagent token usage into the parent session's usage ledger
    /// and broadcasts the updated `SessionUsageUpdated` event.
    pub(crate) async fn record_subagent_usage(
        &self,
        delta: ModelUsage,
    ) -> Option<RuntimeJournalEvent> {
        if delta.input_tokens == 0 && delta.output_tokens == 0 && delta.total_tokens == 0 {
            return None;
        }
        let recorded = {
            let mut session = self.session.lock().await;
            session.record_subagent_usage(delta)
        };
        match recorded {
            Ok(event) => {
                self.trajectory.observe_journal_event(&event);
                let _ = self.event_tx.send(event.clone());
                Some(event)
            }
            Err(diagnostic) => {
                tracing::warn!(
                    code = diagnostic.code(),
                    message = diagnostic.message(),
                    "failed to fold subagent usage into parent session"
                );
                None
            }
        }
    }

    /// Records or updates one persisted subagent snapshot in parent `SessionState`
    /// and flushes a resume-safe savepoint when the parent has a `FileSessionStore`.
    pub(crate) async fn upsert_persisted_subagent(&self, record: PersistedSubagentRecord) {
        let prepared = {
            let mut session = self.session.lock().await;
            session.upsert_persisted_subagent(record);
            self.session_store
                .as_ref()
                .map(|_| session.persistable_bundle_if_resume_safe())
        };
        let (Some(store), Some(Ok(Some(bundle)))) = (self.session_store.as_ref(), prepared) else {
            return;
        };
        let cursor = bundle.cursor.clone();
        if let Err(error) = store.write_bundle(bundle).await {
            tracing::warn!(
                error = %error,
                "failed to flush parent session savepoint after subagent state update"
            );
            return;
        }
        self.session.lock().await.adopt_journal_cursor(cursor);
    }
}

/// Computes the positive token usage delta between a previous cumulative child
/// `ModelUsage` snapshot and a newer cumulative snapshot.
pub(crate) fn usage_delta(previous: Option<ModelUsage>, current: ModelUsage) -> Option<ModelUsage> {
    let Some(prev) = previous else {
        return (current.input_tokens > 0 || current.output_tokens > 0 || current.total_tokens > 0)
            .then_some(current);
    };
    let input_tokens = current.input_tokens.saturating_sub(prev.input_tokens);
    let output_tokens = current.output_tokens.saturating_sub(prev.output_tokens);
    let total_tokens = current.total_tokens.saturating_sub(prev.total_tokens);
    let cached_input_tokens = match (current.cached_input_tokens, prev.cached_input_tokens) {
        (Some(cur), Some(old)) => Some(cur.saturating_sub(old)),
        (Some(cur), None) => Some(cur),
        (None, _) => None,
    };
    let reasoning_output_tokens = match (
        current.reasoning_output_tokens,
        prev.reasoning_output_tokens,
    ) {
        (Some(cur), Some(old)) => Some(cur.saturating_sub(old)),
        (Some(cur), None) => Some(cur),
        (None, _) => None,
    };
    if input_tokens == 0 && output_tokens == 0 && total_tokens == 0 {
        return None;
    }
    Some(ModelUsage::with_details(
        input_tokens,
        cached_input_tokens,
        output_tokens,
        reasoning_output_tokens,
        total_tokens,
    ))
}

/// Persists the final subagent snapshot into the parent session store before
/// committing observable terminal state.
pub(crate) async fn persist_terminal_record(
    sink: Option<&SubagentEventSink>,
    record: PersistedSubagentRecord,
) {
    let Some(sink) = sink else {
        return;
    };
    sink.upsert_persisted_subagent(record).await;
}

/// Emits the terminal `RuntimeJournalPayload::Subagent*` event for a claimed
/// terminal subagent status.
pub(crate) async fn emit_terminal_journal_event(
    sink: Option<&SubagentEventSink>,
    view: &SubagentStatusView,
) {
    let Some(sink) = sink else {
        return;
    };
    let payload = match view.status {
        SubagentStatusLabel::Completed => RuntimeJournalPayload::SubagentCompleted {
            agent_id: view.agent_id.clone(),
            task_id: view.task_id.clone(),
            summary: view.summary.clone(),
            output_paths: view.output_paths.clone(),
            changed_paths: view.changed_paths.clone(),
            usage: view.usage,
        },
        SubagentStatusLabel::Failed => RuntimeJournalPayload::SubagentFailed {
            agent_id: view.agent_id.clone(),
            task_id: view.task_id.clone(),
            diagnostic: view.diagnostics.clone().unwrap_or_else(|| {
                ErrorInfo::new("subagent_failed", &view.summary)
                    .expect("static diagnostic code is valid")
            }),
        },
        SubagentStatusLabel::Cancelled => RuntimeJournalPayload::SubagentCancelled {
            agent_id: view.agent_id.clone(),
            task_id: view.task_id.clone(),
            diagnostic: view.diagnostics.clone().unwrap_or_else(|| {
                ErrorInfo::new("subagent_cancelled", &view.summary)
                    .expect("static diagnostic code is valid")
            }),
        },
        SubagentStatusLabel::Blocked => RuntimeJournalPayload::SubagentStatusChanged {
            agent_id: view.agent_id.clone(),
            task_id: view.task_id.clone(),
            status: SubagentStatus::Blocked,
        },
        SubagentStatusLabel::Queued | SubagentStatusLabel::Running => {
            RuntimeJournalPayload::SubagentStatusChanged {
                agent_id: view.agent_id.clone(),
                task_id: view.task_id.clone(),
                status: to_public_subagent_status(&view.status),
            }
        }
    };
    sink.emit_journal_payload(payload).await;
}

/// Timeout for flushing a child's durable session journal during teardown.
const CHILD_FLUSH_TIMEOUT: Duration = Duration::from_secs(5);
/// Timeout for folding subagent token usage into the parent session during teardown.
const CHILD_USAGE_ROLLUP_TIMEOUT: Duration = Duration::from_secs(2);

/// Executes pre-terminal child teardown while the child is still non-terminal:
/// 1. Flush child durable session store (bounded timeout)
/// 2. Reconcile any remaining unreported token usage into parent (bounded timeout + fallback)
/// 3. Clean up any surviving background processes owned by the child
pub(crate) async fn flush_and_teardown_child_runtime(
    sink: Option<&SubagentEventSink>,
    agent_id: &SubagentId,
    child_runtime: &Runtime,
    reported_usage: Option<ModelUsage>,
    final_usage: Option<ModelUsage>,
) {
    // Step 1: Flush child journal so immediate wake/inspect/cancel sees all turns on disk.
    match tokio::time::timeout(
        CHILD_FLUSH_TIMEOUT,
        child_runtime.flush_attached_session_store(),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::warn!(
                subagent_id = %agent_id,
                error = %error,
                "failed to flush child session store during teardown"
            );
        }
        Err(_) => {
            tracing::warn!(
                subagent_id = %agent_id,
                timeout_secs = CHILD_FLUSH_TIMEOUT.as_secs(),
                "timed out flushing child session store during teardown"
            );
        }
    }

    // Step 2: Reconcile any un-reported usage delta with bounded timeout + fallback.
    if let (Some(sink), Some(final_total)) = (sink, final_usage)
        && let Some(delta) = usage_delta(reported_usage, final_total)
        && tokio::time::timeout(
            CHILD_USAGE_ROLLUP_TIMEOUT,
            sink.record_subagent_usage(delta),
        )
        .await
        .is_err()
    {
        tracing::warn!(
            subagent_id = %agent_id,
            timeout_secs = CHILD_USAGE_ROLLUP_TIMEOUT.as_secs(),
            "timed out folding subagent token usage into parent session; continuing teardown"
        );
    }

    // Step 3: Stop any surviving background processes spawned by the child.
    child_runtime.shutdown_background_processes();
}

/// Folds one incremental child usage delta into the parent session with bounded timeout.
pub(crate) async fn fold_incremental_child_usage(
    sink: Option<&SubagentEventSink>,
    reported_usage: &mut Option<ModelUsage>,
    current_total: ModelUsage,
) {
    let Some(delta) = usage_delta(*reported_usage, current_total) else {
        return;
    };
    *reported_usage = Some(current_total);
    if let Some(sink) = sink
        && tokio::time::timeout(
            CHILD_USAGE_ROLLUP_TIMEOUT,
            sink.record_subagent_usage(delta),
        )
        .await
        .is_err()
    {
        tracing::warn!(
            timeout_secs = CHILD_USAGE_ROLLUP_TIMEOUT.as_secs(),
            "timed out recording incremental subagent token usage"
        );
    }
}

/// Returns the deterministic child [`SessionId`] used to store the child's
/// journal at `<sessions_dir>/<parent_id>/subagents/<agent_id>/journal.jsonl`.
pub(crate) fn child_session_id_for_agent(agent_id: &SubagentId) -> SessionId {
    SessionId::new(agent_id.as_str()).expect("valid SubagentId is always a valid SessionId")
}

impl SubagentManager {
    /// Hydrates historical subagent entries persisted in the parent's `journal.jsonl`
    /// when resuming a session, advancing `next_id` past all restored numeric suffixes.
    ///
    /// Fails explicitly on state lock contention instead of silently skipping
    /// hydration. Legacy `0.1.x` records omitting newer scope fields hydrate
    /// fail-closed (never widening permissions).
    pub(crate) fn hydrate_persisted(
        &self,
        records: Vec<PersistedSubagentRecord>,
    ) -> Result<(), RuntimeError> {
        if records.is_empty() {
            return Ok(());
        }
        let mut max_numeric_id: u64 = 0;
        let mut state =
            self.inner
                .state
                .try_lock()
                .map_err(|_| RuntimeError::SubagentStateContention {
                    operation: "hydrate_persisted",
                })?;
        let mut hydrated = Vec::with_capacity(records.len());
        let mut seen_ids = std::collections::HashSet::with_capacity(records.len());
        for record in records {
            if let Some(num) = record
                .agent_id
                .as_str()
                .strip_prefix("agent-")
                .or_else(|| record.agent_id.as_str().strip_prefix("subagent-"))
                .and_then(|suffix| suffix.parse::<u64>().ok())
            {
                max_numeric_id = max_numeric_id.max(num);
            }
            if state.agents.contains_key(&record.agent_id)
                || !seen_ids.insert(record.agent_id.clone())
            {
                continue;
            }
            let (status, summary, diagnostics) = if record.status.is_terminal() {
                (record.status, record.summary, record.diagnostic)
            } else {
                (
                    SubagentStatusLabel::Cancelled,
                    "interrupted by previous session exit".to_owned(),
                    Some(
                        ErrorInfo::new(
                            "subagent_interrupted",
                            "subagent was still active when the previous session exited; send a message to resume",
                        )
                        .expect("static diagnostic code is valid"),
                    ),
                )
            };
            let task_text = if record.task.trim().is_empty() {
                summary.clone()
            } else {
                record.task
            };
            let explicit_max_turns = record.max_model_turns.filter(|turns| *turns > 0);
            let mut task_spec = SubagentTaskSpec::new(task_text.clone(), explicit_max_turns)
                .unwrap_or_else(|_| {
                    SubagentTaskSpec::new("resumed subagent task", explicit_max_turns)
                        .expect("static task is valid")
                })
                .with_max_model_turns_explicit(explicit_max_turns.is_some())
                .with_display_name(record.display_name)
                .with_max_total_tokens(record.max_total_tokens)
                .with_reasoning_effort(record.reasoning_effort);
            if let Some(role) = record.role
                && let Ok(updated) = task_spec.clone().with_role(Some(role))
            {
                task_spec = updated;
            }
            // Preserve explicit tool lists; fail-closed for legacy 0.1.x records
            // (where both `allowed_tools` and `persistence` are absent); keep
            // `allowed_tools_explicit = false` for 0.2 role-default records.
            if let Some(allowed_tools) = record.allowed_tools {
                task_spec = task_spec.with_allowed_tools(allowed_tools);
            } else if record.persistence.is_none() {
                task_spec = task_spec.with_allowed_tools(Vec::new());
            }
            task_spec = task_spec
                .clone()
                .with_read_scope(record.read_scope.unwrap_or_default())
                .unwrap_or_else(|_| {
                    task_spec
                        .clone()
                        .with_read_scope(Vec::<PathBuf>::new())
                        .expect("empty read scope is always valid")
                });
            // Fail-closed: legacy 0.1.x records without `write_scope` (including
            // legacy `worktree` records) hydrate with an explicit empty write scope
            // so waking them can never widen write access on the main workspace.
            task_spec = task_spec
                .clone()
                .with_write_scope(record.write_scope.unwrap_or_default())
                .unwrap_or_else(|_| {
                    task_spec
                        .clone()
                        .with_write_scope(Vec::<PathBuf>::new())
                        .expect("empty write scope is always valid")
                });
            if let Some(forbidden_paths) = record.forbidden_paths {
                match task_spec.clone().with_forbidden_paths(forbidden_paths) {
                    Ok(updated) => task_spec = updated,
                    Err(_) => {
                        // Fail-closed: never silently drop invalid forbidden_paths.
                        task_spec = task_spec
                            .with_read_scope(Vec::<PathBuf>::new())
                            .expect("empty read scope is always valid")
                            .with_write_scope(Vec::<PathBuf>::new())
                            .expect("empty write scope is always valid")
                            .with_forbidden_paths([PathBuf::from(".")])
                            .expect("root forbidden path is always valid");
                    }
                }
            }
            if let Some(working_dir) = record.working_dir
                && let Ok(updated) = task_spec.clone().with_working_dir(Some(working_dir))
            {
                task_spec = updated;
            }
            if let Some(timeout_secs) = record.timeout_secs
                && let Ok(updated) = task_spec.clone().with_timeout_secs(Some(timeout_secs))
            {
                task_spec = updated;
            }
            if let Some(persistence) = record.persistence {
                task_spec = task_spec.with_persistence(persistence);
            }
            if let Some(persisted_contract) = record.final_output_contract {
                let contract = persisted_contract.into_contract(&record.agent_id)?;
                task_spec = task_spec.with_final_output_contract(Some(contract));
            }
            let _ = record.legacy_worktree;
            let task_anchor = TaskAnchor::new(&task_text)
                .unwrap_or_else(|_| TaskAnchor::new("resumed subagent task").expect("valid"));
            let result = (status == SubagentStatusLabel::Completed)
                .then(|| {
                    SubagentResultView::from_parts(
                        record.conclusion.as_deref(),
                        record.structured_output,
                    )
                })
                .flatten();
            let (event_tx, _) = broadcast::channel(SUBAGENT_EVENT_CHANNEL_CAPACITY);
            hydrated.push(ManagedSubagent {
                batch_id: 0,
                agent_id: record.agent_id,
                task_id: record.task_id,
                task: task_spec,
                task_anchor,
                status,
                summary,
                result,
                output_paths: record.output_paths,
                changed_paths: record.changed_paths,
                diagnostics,
                cancellation_token: CancellationToken::new(),
                completion_notification_acknowledged: true,
                agent: None,
                run_state: super::manager::ChildRunState::PendingStart,
                generation_config: None,
                inherits_parent_primary_model: true,
                pinned_reasoning_effort: None,
                synced_parent_settings_epoch: 0,
                event_tx,
                pending_queued_messages: VecDeque::new(),
                started_at: None,
                turns_used: record.turns_used,
                tool_calls: record.tool_calls,
                elapsed_ms: record.elapsed_ms,
                usage: record.usage,
                raw_output_bytes: 0,
                run_epoch: 1,
            });
        }
        for managed in hydrated {
            state.agents.insert(managed.agent_id.clone(), managed);
        }
        if max_numeric_id > 0 {
            self.inner.next_id.fetch_max(
                max_numeric_id.saturating_add(1),
                std::sync::atomic::Ordering::AcqRel,
            );
        }
        self.inner.has_agents.store(
            !state.agents.is_empty(),
            std::sync::atomic::Ordering::Release,
        );
        Ok(())
    }

    /// Returns a lazy transcript snapshot and live event subscription for one subagent.
    pub async fn inspect(&self, agent_id: &SubagentId) -> Option<SubagentInspectSession> {
        let (status, task, child_agent, persistence, events) = {
            let state = self.inner.state.lock().await;
            let agent = state.agents.get(agent_id)?;
            (
                agent.status_view(),
                agent.task.task().to_owned(),
                agent.agent.clone(),
                agent.task.persistence(),
                agent.event_tx.subscribe(),
            )
        };
        let transcript = match child_agent {
            Some(child_agent) => child_agent
                .runtime()
                .session_transcript()
                .await
                .unwrap_or_default(),
            None if persistence == SubagentPersistencePolicy::Ephemeral => Vec::new(),
            None => self.lazy_load_child_transcript(agent_id).await,
        };
        Some(SubagentInspectSession {
            status,
            task,
            transcript,
            events,
        })
    }

    /// Lazily loads a persisted child's transcript from `<sessions_dir>/<parent_id>/subagents/<agent_id>/journal.jsonl`.
    pub(super) async fn lazy_load_child_transcript(
        &self,
        agent_id: &SubagentId,
    ) -> Vec<SessionTranscriptItem> {
        let Some(store) = self.attached_child_session_store() else {
            return Vec::new();
        };
        let session_id = child_session_id_for_agent(agent_id);
        match LoadedSession::load(&store, &session_id).await {
            Ok(loaded) => loaded.transcript_items(),
            Err(_) => Vec::new(),
        }
    }

    /// Recursively cancels all non-terminal children and stops their background
    /// processes without cancelling `self.inner.session_token`, so this manager
    /// remains wakeable if its owning runtime is resumed later.
    pub(crate) async fn cancel_active_children(&self) {
        let cancelled_diag = super::manager_helpers::error_info(
            "subagent_cancelled",
            "child cancellation cascaded from parent",
        );
        // Phase 1: Transition live targets to `Draining` while keeping `status` non-terminal so
        // graceful supervisors can settle and preserve authoritative disk records.
        let (candidates, handles, running_controls, child_runtimes) = {
            let mut state = self.inner.state.lock().await;
            let mut candidates = Vec::new();
            let mut handles = Vec::new();
            let mut running_controls = Vec::new();
            let mut child_runtimes = Vec::new();
            let non_terminal_ids: Vec<SubagentId> = state
                .agents
                .values()
                .filter(|agent| !agent.status.is_terminal())
                .map(|agent| agent.agent_id.clone())
                .collect();
            for agent_id in &non_terminal_ids {
                if let Some(handle) = state.handles.remove(agent_id) {
                    handles.push((agent_id.clone(), handle));
                }
            }
            for agent in state.agents.values_mut() {
                if let Some(child_agent) = agent.agent.as_ref() {
                    child_runtimes.push(child_agent.runtime().clone());
                }
                if agent.status.is_terminal() {
                    continue;
                }
                if let super::manager::ChildRunState::Active(active_run) = &agent.run_state {
                    running_controls.push(active_run.control.clone());
                }
                if !matches!(
                    agent.run_state,
                    super::manager::ChildRunState::CommittingTerminal
                ) {
                    agent.run_state = super::manager::ChildRunState::Draining;
                }
                agent.cancellation_token.cancel();
                agent.completion_notification_acknowledged = true;
                candidates.push((agent.agent_id.clone(), agent.run_epoch));
            }
            (candidates, handles, running_controls, child_runtimes)
        };

        // Phase 2: Bounded cancellation, handle unwind, and cascade cleanup BEFORE building any
        // fallback preview record (prevents overwriting records already persisted by graceful settle).
        const CASCADE_GRACE: Duration = Duration::from_secs(2);
        const ABORT_UNWIND_TIMEOUT: Duration = Duration::from_millis(200);
        let deadline = tokio::time::Instant::now() + CASCADE_GRACE;
        if !running_controls.is_empty() {
            let _ = tokio::time::timeout_at(
                deadline,
                futures_util::future::join_all(running_controls.into_iter().map(
                    |control| async move {
                        let _ = control.cancel().await;
                    },
                )),
            )
            .await;
        }
        let mut aborted_ids = std::collections::HashSet::new();
        if !handles.is_empty() {
            let mut aborted_handles = Vec::new();
            for (agent_id, mut handle) in handles {
                if tokio::time::timeout_at(deadline, &mut handle)
                    .await
                    .is_err()
                {
                    handle.abort();
                    aborted_ids.insert(agent_id);
                    aborted_handles.push(handle);
                }
            }
            if !aborted_handles.is_empty() {
                let _ = tokio::time::timeout(
                    ABORT_UNWIND_TIMEOUT,
                    futures_util::future::join_all(aborted_handles),
                )
                .await;
            }
        }
        for child_runtime in child_runtimes {
            if let Some(child_manager) = child_runtime.subagent_manager() {
                Box::pin(child_manager.cancel_active_children()).await;
            }
            child_runtime.shutdown_background_processes();
        }

        // Phase 2b: Claim exclusive `CommittingTerminal` and persist ONLY targets still non-terminal.
        let targets = {
            let mut state = self.inner.state.lock().await;
            let mut targets = Vec::new();
            for (agent_id, expected_epoch) in &candidates {
                if let Some(agent) = state.agents.get_mut(agent_id)
                    && agent.run_epoch == *expected_epoch
                    && !agent.status.is_terminal()
                    && (!matches!(
                        agent.run_state,
                        super::manager::ChildRunState::CommittingTerminal
                    ) || aborted_ids.contains(agent_id))
                {
                    agent.run_state = super::manager::ChildRunState::CommittingTerminal;
                    let elapsed_ms = agent
                        .started_at
                        .map(|s| u64::try_from(s.elapsed().as_millis()).unwrap_or(u64::MAX))
                        .unwrap_or(agent.elapsed_ms);
                    let mut preview = agent.clone();
                    preview.elapsed_ms = elapsed_ms;
                    preview.status = SubagentStatusLabel::Cancelled;
                    preview.summary = "child cancelled by parent".to_owned();
                    preview.diagnostics = Some(cancelled_diag.clone());
                    targets.push((
                        agent_id.clone(),
                        *expected_epoch,
                        elapsed_ms,
                        PersistedSubagentRecord::from_managed(&preview),
                    ));
                }
            }
            targets
        };
        let sink = self.attached_event_sink();
        for (_, _, _, record) in &targets {
            persist_terminal_record(sink.as_ref(), record.clone()).await;
        }

        // Phase 3: Atomically commit `Cancelled` under canonical lock order, mark acknowledged,
        // and purge any stale queued notifications for every cancelled candidate.
        let (claimed_activities, claimed_views) = {
            let mut notifications = self.inner.completion_notifications.lock().await;
            let mut state = self.inner.state.lock().await;
            for (agent_id, expected_epoch) in &candidates {
                if let Some(agent) = state.agents.get_mut(agent_id)
                    && agent.run_epoch == *expected_epoch
                {
                    agent.completion_notification_acknowledged = true;
                    notifications.retain(|status| status.agent_id != *agent_id);
                }
            }
            let mut claimed_activities = Vec::new();
            let mut claimed_views = Vec::new();
            for (agent_id, expected_epoch, elapsed_ms, _) in targets {
                if let Some(agent) = state.agents.get_mut(&agent_id)
                    && agent.run_epoch == expected_epoch
                    && !agent.status.is_terminal()
                {
                    agent.run_state = super::manager::ChildRunState::PendingStart;
                    agent.pending_queued_messages.clear();
                    agent.elapsed_ms = elapsed_ms;
                    agent.status = SubagentStatusLabel::Cancelled;
                    agent.summary = "child cancelled by parent".to_owned();
                    agent.diagnostics = Some(cancelled_diag.clone());
                    claimed_activities.push((
                        agent.agent_id.clone(),
                        agent.task_id.clone(),
                        agent.run_epoch,
                        merry_core::SubagentActivityPhase::Cancelled,
                        agent.summary.clone(),
                    ));
                    claimed_views.push(agent.status_view());
                }
            }
            (claimed_activities, claimed_views)
        };

        // Phase 4: Emit real-time journal events, activity snapshots, and wake waiters for claimed items.
        let activity_hub = self.attached_activity_hub();
        for (agent_id, task_id, run_epoch, phase, summary) in claimed_activities {
            super::child::publish_terminal_activity_snapshot(
                activity_hub.clone(),
                agent_id,
                task_id,
                run_epoch,
                phase,
                &summary,
            );
        }
        for view in &claimed_views {
            emit_terminal_journal_event(sink.as_ref(), view).await;
        }
        if !claimed_views.is_empty() {
            self.inner.completion_notify.notify_waiters();
            self.inner.notify.notify_waiters();
        }
    }

    /// Cancels all live children owned by this manager, awaits their task
    /// handles up to a bounded shutdown timeout, and recursively closes all
    /// retained descendant runtimes.
    pub async fn shutdown(&self) {
        self.inner.session_token.cancel();
        let handles = {
            let mut state = self.inner.state.lock().await;
            for agent in state.agents.values_mut() {
                if !agent.status.is_terminal() {
                    agent.run_state = super::manager::ChildRunState::PendingStart;
                    agent.pending_queued_messages.clear();
                    agent.cancellation_token.cancel();
                    agent.status = SubagentStatusLabel::Cancelled;
                    agent.summary = "child cancelled during parent shutdown".to_owned();
                    agent.diagnostics = Some(super::manager_helpers::error_info(
                        "subagent_cancelled",
                        "child cancelled during parent session shutdown",
                    ));
                }
            }
            std::mem::take(&mut state.handles)
                .into_values()
                .collect::<Vec<_>>()
        };
        self.inner.notify.notify_waiters();
        self.inner.completion_notify.notify_waiters();

        const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
        const ABORT_UNWIND_TIMEOUT: Duration = Duration::from_millis(200);
        let deadline = tokio::time::Instant::now() + SHUTDOWN_TIMEOUT;
        let mut aborted_handles = Vec::new();
        for mut handle in handles {
            if tokio::time::timeout_at(deadline, &mut handle)
                .await
                .is_err()
            {
                handle.abort();
                aborted_handles.push(handle);
            }
        }
        if !aborted_handles.is_empty() {
            let _ = tokio::time::timeout(
                ABORT_UNWIND_TIMEOUT,
                futures_util::future::join_all(aborted_handles),
            )
            .await;
        }

        let child_agents = {
            let state = self.inner.state.lock().await;
            state
                .agents
                .values()
                .filter_map(|agent| agent.agent.clone())
                .collect::<Vec<_>>()
        };
        for child_agent in child_agents {
            if Box::pin(child_agent.close()).await.is_err() {
                Box::pin(child_agent.runtime().shutdown_subagents()).await;
                child_agent.runtime().shutdown_background_processes();
            }
        }
    }
}
