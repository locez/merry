//! Parent-session event sink and persisted subagent record contracts.
//!
//! Bridges `SubagentManager` lifecycle transitions and usage rollups back into
//! the parent session's durable journal and live broadcast stream without
//! creating a circular dependency on `Runtime`.

use super::manager::{ManagedSubagent, SubagentInspectSession, SubagentManager};
use super::protocol::{
    SubagentPersistencePolicy, SubagentResultView, SubagentStatusLabel, SubagentStatusView,
};
use super::spec::SubagentTaskSpec;
use crate::{
    FinalOutputContract, LoadedSession, Runtime, RuntimeError, SessionStore, SessionTranscriptItem,
    StructuredOutputConfig, TaskAnchor, session::SessionState, trajectory::RuntimeObservability,
};
use merry_core::{
    ErrorInfo, ModelUsage, RuntimeJournalEvent, RuntimeJournalPayload, SessionId, SubagentId,
    SubagentStatus, SubagentTaskId, ToolInputSchema, ToolName,
};
use merry_llm::ReasoningEffort;
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::{Mutex, broadcast, watch};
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) context_window_tokens: Option<u64>,
    pub(crate) status: SubagentStatusLabel,
    pub(crate) summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) conclusion: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) structured_output: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) changed_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) commands_run: Vec<super::SubagentCommandSummary>,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub(crate) failed_tool_calls: u32,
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
    pub(crate) writable: Option<bool>,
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
    // TODO(0.3): drop after 0.2.x journal compatibility window
    #[serde(
        default,
        rename = "read_scope",
        skip_serializing,
        deserialize_with = "deserialize_ignored_field"
    )]
    pub(crate) legacy_read_scope: (),
    // TODO(0.3): drop after 0.2.x journal compatibility window
    #[serde(
        default,
        rename = "write_scope",
        skip_serializing,
        deserialize_with = "deserialize_ignored_field"
    )]
    pub(crate) legacy_write_scope: (),
    // TODO(0.3): drop after 0.2.x journal compatibility window
    #[serde(
        default,
        rename = "forbidden_paths",
        skip_serializing,
        deserialize_with = "deserialize_ignored_field"
    )]
    pub(crate) legacy_forbidden_paths: (),
    // TODO(0.3): drop after 0.1.x journal compatibility window
    #[serde(
        default,
        rename = "worktree",
        skip_serializing,
        deserialize_with = "deserialize_legacy_worktree_present"
    )]
    pub(crate) legacy_worktree: bool,
}

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

fn deserialize_ignored_field<'de, D>(deserializer: D) -> Result<(), D::Error>
where
    D: serde::Deserializer<'de>,
{
    let _ = Option::<serde::de::IgnoredAny>::deserialize(deserializer)?;
    Ok(())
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
        let (conclusion, structured_output) =
            SubagentStatusView::completed_result_parts(&view.status, view.result);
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
            model: view.model,
            context_window_tokens: view.context_window_tokens,
            status: view.status,
            summary: view.summary,
            conclusion,
            structured_output,
            changed_paths: view.changed_paths,
            commands_run: view.commands_run,
            failed_tool_calls: view.failed_tool_calls,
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
            writable: Some(t.writable()),
            working_dir: t.working_dir().map(Path::to_path_buf),
            timeout_secs: t.timeout_secs(),
            max_total_tokens: t.max_total_tokens(),
            // Persist only explicit per-task reasoning effort so cold-wake resumes
            // still inherit live parent/role settings rather than pinning stale values.
            reasoning_effort: t.reasoning_effort().cloned(),
            persistence: Some(t.persistence()),
            final_output_contract,
            legacy_read_scope: (),
            legacy_write_scope: (),
            legacy_forbidden_paths: (),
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
    session_store: Option<Arc<dyn SessionStore>>,
    write_lock: Arc<Mutex<()>>,
    trajectory: Arc<RuntimeObservability>,
    lifecycle_tx: broadcast::Sender<RuntimeJournalEvent>,
    usage_tx: watch::Sender<Option<RuntimeJournalEvent>>,
}

impl SubagentEventSink {
    pub(crate) fn new(
        session: Arc<Mutex<SessionState>>,
        session_store: Option<Arc<dyn SessionStore>>,
        write_lock: Arc<Mutex<()>>,
        trajectory: Arc<RuntimeObservability>,
        capacity: usize,
    ) -> Self {
        let (lifecycle_tx, _) = broadcast::channel(capacity.max(256));
        let (usage_tx, _) = watch::channel(None);
        Self {
            session,
            session_store,
            write_lock,
            trajectory,
            lifecycle_tx,
            usage_tx,
        }
    }

    /// Subscribes to low-frequency live lifecycle journal events emitted by managed subagents.
    pub(crate) fn subscribe(&self) -> broadcast::Receiver<RuntimeJournalEvent> {
        self.lifecycle_tx.subscribe()
    }

    /// Subscribes to latest-value overwrite `SessionUsageUpdated` telemetry from subagents.
    pub(crate) fn subscribe_usage(&self) -> watch::Receiver<Option<RuntimeJournalEvent>> {
        let mut rx = self.usage_tx.subscribe();
        rx.borrow_and_update();
        rx
    }

    /// Appends one lifecycle journal payload onto the parent session and broadcasts it live.
    pub(crate) async fn emit_journal_payload(
        &self,
        payload: RuntimeJournalPayload,
    ) -> RuntimeJournalEvent {
        let event = {
            let mut session = self.session.lock().await;
            session.record_event(payload)
        };
        self.trajectory.observe_journal_event(&event);
        let _ = self.lifecycle_tx.send(event.clone());
        event
    }

    /// Folds incremental subagent token usage into the parent session's usage ledger
    /// and publishes the latest `SessionUsageUpdated` event over the overwrite `watch` channel.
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
                self.usage_tx.send_replace(Some(event.clone()));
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
    /// and flushes a resume-safe savepoint when the parent has a `SessionStore`.
    pub(crate) async fn upsert_persisted_subagent(&self, record: PersistedSubagentRecord) {
        self.upsert_persisted_subagents(vec![record]).await;
    }

    /// Coalesces a batch of persisted subagent snapshots into a single parent savepoint flush.
    pub(crate) async fn upsert_persisted_subagents(&self, records: Vec<PersistedSubagentRecord>) {
        if records.is_empty() {
            return;
        }
        let Some(store) = self.session_store.as_ref() else {
            let mut session = self.session.lock().await;
            for record in records {
                session.upsert_persisted_subagent(record);
            }
            return;
        };
        let _write_guard = self.write_lock.lock().await;
        let prepared = {
            let mut session = self.session.lock().await;
            for record in records {
                session.upsert_persisted_subagent(record);
            }
            session.persistable_bundle_if_resume_safe()
        };
        let Ok(Some(bundle)) = prepared else {
            return;
        };
        match crate::session::write_session_bundle(store.as_ref(), None, &bundle).await {
            Ok(sync_err) => {
                self.session
                    .lock()
                    .await
                    .adopt_journal_cursor(bundle.cursor);
                if let Some(error) = sync_err {
                    tracing::warn!(%error, "parent savepoint after subagent update landed without directory sync");
                }
            }
            Err(error) => {
                tracing::warn!(%error, "failed to flush parent session savepoint after subagent state update");
            }
        }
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
    let sub_opt =
        |cur: Option<u64>, old: Option<u64>| cur.map(|c| c.saturating_sub(old.unwrap_or(0)));
    let cached_input_tokens = sub_opt(current.cached_input_tokens, prev.cached_input_tokens);
    let cache_creation_input_tokens = sub_opt(
        current.cache_creation_input_tokens,
        prev.cache_creation_input_tokens,
    );
    let reasoning_output_tokens = sub_opt(
        current.reasoning_output_tokens,
        prev.reasoning_output_tokens,
    );
    if input_tokens == 0 && output_tokens == 0 && total_tokens == 0 {
        return None;
    }
    Some(
        ModelUsage::with_details(
            input_tokens,
            cached_input_tokens,
            output_tokens,
            reasoning_output_tokens,
            total_tokens,
        )
        .with_cache_creation_input_tokens(cache_creation_input_tokens),
    )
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
        SubagentStatusLabel::Blocked
        | SubagentStatusLabel::Queued
        | SubagentStatusLabel::Running => RuntimeJournalPayload::SubagentStatusChanged {
            agent_id: view.agent_id.clone(),
            task_id: view.task_id.clone(),
            status: to_public_subagent_status(&view.status),
        },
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
    mut reported_usage: Option<ModelUsage>,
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
    if let Some(final_total) = final_usage {
        fold_incremental_child_usage(sink, &mut reported_usage, final_total).await;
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
            let local_seq = record
                .agent_id
                .as_str()
                .rsplit_once('.')
                .map(|(_, suffix)| suffix)
                .or_else(|| {
                    record
                        .agent_id
                        .as_str()
                        .strip_prefix("agent-")
                        .or_else(|| record.agent_id.as_str().strip_prefix("subagent-"))
                })
                .and_then(|suffix| suffix.parse::<u64>().ok());
            if let Some(num) = local_seq {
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
            // Fail-closed: legacy 0.1.x / 0.2.0 records omitting `writable` (including
            // legacy `worktree`, `read_scope`, `write_scope`, and `forbidden_paths`
            // records) hydrate as read-only so waking them can never widen write access.
            task_spec = task_spec.with_writable(record.writable.unwrap_or(false));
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
            let _ = (
                record.legacy_read_scope,
                record.legacy_write_scope,
                record.legacy_forbidden_paths,
                record.legacy_worktree,
            );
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
            let mut managed = ManagedSubagent::new(
                record.agent_id,
                record.task_id,
                task_spec,
                task_anchor,
                status,
                CancellationToken::new(),
            );
            managed.summary = summary;
            managed.result = result;
            managed.changed_paths = record.changed_paths;
            managed.commands_run = super::receipt::bounded_commands_run(record.commands_run);
            managed.failed_tool_calls = record.failed_tool_calls;
            managed.diagnostics = diagnostics;
            managed.completion_notification_acknowledged = true;
            managed.turns_used = record.turns_used;
            managed.tool_calls = record.tool_calls;
            managed.elapsed_ms = record.elapsed_ms;
            managed.usage = record.usage;
            managed.resolved_model = record
                .model
                .and_then(|value| merry_llm::ModelName::new(&value).ok());
            managed.context_window_tokens = record.context_window_tokens;
            hydrated.push(managed);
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
        Ok(())
    }

    /// Returns a lazy transcript snapshot and live event subscription for one subagent.
    pub async fn inspect(&self, agent_id: &SubagentId) -> Option<SubagentInspectSession> {
        let (mut status, task, child_agent, persistence, events) = {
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
        if let Some(child_mgr) = child_agent
            .as_ref()
            .and_then(|child| child.runtime().subagent_manager())
        {
            status.active_children = child_mgr.active_descendant_count().await;
        }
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

    /// Lazily loads a persisted child's transcript from the child-scoped session store.
    pub(super) async fn lazy_load_child_transcript(
        &self,
        agent_id: &SubagentId,
    ) -> Vec<SessionTranscriptItem> {
        let Some(store) = self.attached_child_session_store() else {
            return Vec::new();
        };
        let session_id = child_session_id_for_agent(agent_id);
        match LoadedSession::load(store.as_ref(), &session_id).await {
            Ok(loaded) => loaded.transcript_items(),
            Err(_) => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::usage_delta;
    use merry_core::ModelUsage;

    #[test]
    fn usage_delta_propagates_incremental_cache_creation_tokens() {
        let turn1 = ModelUsage::with_details(1_000, None, 100, None, 1_100)
            .with_cache_creation_input_tokens(Some(800));
        let first_delta = usage_delta(None, turn1).expect("first turn produces delta");
        assert_eq!(first_delta, turn1);

        let turn2_total = turn1
            .checked_add(
                ModelUsage::with_details(1_200, Some(800), 150, Some(40), 1_350)
                    .with_cache_creation_input_tokens(Some(250)),
            )
            .expect("cumulative usage adds cleanly");
        let second_delta =
            usage_delta(Some(turn1), turn2_total).expect("second turn produces delta");
        assert_eq!(second_delta.input_tokens(), 1_200);
        assert_eq!(second_delta.cached_input_tokens(), Some(800));
        assert_eq!(second_delta.cache_creation_input_tokens(), Some(250));
        assert_eq!(second_delta.reasoning_output_tokens(), Some(40));
        assert_eq!(second_delta.total_tokens(), 1_350);

        let none_prev = ModelUsage::new(100, 20);
        let none_curr = ModelUsage::new(200, 40);
        let none_delta = usage_delta(Some(none_prev), none_curr).expect("delta present");
        assert_eq!(none_delta.cache_creation_input_tokens(), None);
    }
}
