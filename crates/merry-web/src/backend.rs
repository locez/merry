//! Runtime-neutral backend contracts for the local Web service.

use futures_util::future::BoxFuture;
use merry_core::{
    ErrorInfo, ModelUsage, SessionId, SubagentId, SubagentStatus, ToolCallId, ToolOutputKind,
    TrajectoryEvent, TrajectoryRecordDetails, TrajectoryRecordKind, TrajectoryRecordStatus,
    TrajectorySnapshot, TrajectoryTurnId,
};
use serde::{Serialize, Serializer};
use std::{collections::BTreeSet, fmt::Debug};
use thiserror::Error;

const MAX_SESSION_PREVIEW_CHARS: usize = 160;

/// Backend failures exposed by the Web adapter without leaking internal state.
#[derive(Debug, Clone, Error)]
pub enum WebBackendError {
    /// The requested session is not owned by this Web service instance.
    #[error("session is not available")]
    SessionUnavailable,
    /// The requested subagent is not available in this session.
    #[error("subagent is not available")]
    AgentUnavailable,
    /// The backend could not provide a read-model response.
    #[error("Web backend is temporarily unavailable")]
    Unavailable,
    /// The subscriber fell behind and must reconnect from a fresh snapshot.
    #[error("trajectory subscriber requires a fresh snapshot")]
    ResyncRequired,
}

/// Bounded tool output returned by the optional inspection endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WebToolOutput {
    /// Stable tool call identifier.
    call_id: ToolCallId,
    /// Provider-neutral tool output kind.
    kind: ToolOutputKind,
    /// Bounded UTF-8 preview for the stored tool output.
    content: String,
    /// Whether the response was bounded by the Web response limit.
    truncated: bool,
    /// Exact byte length of the stored tool output.
    #[serde(serialize_with = "serialize_u64_as_string")]
    byte_length: u64,
}

/// Compact session summary exposed by the session discovery endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WebSessionSummary {
    /// Stable session identifier.
    session_id: SessionId,
    /// Whether the session has emitted its terminal close event.
    closed: bool,
    /// Current trajectory projection revision.
    #[serde(serialize_with = "serialize_u64_as_string")]
    revision: u64,
    /// Highest observed runtime journal sequence.
    #[serde(serialize_with = "serialize_u64_as_string")]
    latest_sequence: u64,
    /// Total trajectory records in this session.
    record_count: usize,
    /// Distinct logical conversation turns observed in this session.
    turn_count: usize,
    /// Number of tool call records in this session.
    tool_call_count: usize,
    /// Number of failed records in this session.
    failed_count: usize,
    /// Number of currently running records in this session.
    running_count: usize,
    /// Bounded single-line preview of the opening user prompt or message.
    preview: Option<String>,
    /// Earliest known wall-clock start timestamp across records, if recorded.
    #[serde(serialize_with = "serialize_optional_u64_as_string")]
    started_at_ms: Option<u64>,
    /// Latest known wall-clock finish timestamp across records, if recorded.
    #[serde(serialize_with = "serialize_optional_u64_as_string")]
    finished_at_ms: Option<u64>,
}

/// Lossless token usage summary exposed for one subagent node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WebAgentUsage {
    /// Prompt/input token count.
    #[serde(serialize_with = "serialize_u64_as_string")]
    pub input_tokens: u64,
    /// Cached prompt token count, if reported.
    #[serde(serialize_with = "serialize_optional_u64_as_string")]
    pub cached_input_tokens: Option<u64>,
    /// Cache-creation prompt token count, if reported.
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_optional_u64_as_string"
    )]
    pub cache_creation_input_tokens: Option<u64>,
    /// Output token count.
    #[serde(serialize_with = "serialize_u64_as_string")]
    pub output_tokens: u64,
    /// Reasoning output token count, if reported.
    #[serde(serialize_with = "serialize_optional_u64_as_string")]
    pub reasoning_output_tokens: Option<u64>,
    /// Total token count.
    #[serde(serialize_with = "serialize_u64_as_string")]
    pub total_tokens: u64,
}

impl From<ModelUsage> for WebAgentUsage {
    fn from(usage: ModelUsage) -> Self {
        Self {
            input_tokens: usage.input_tokens,
            cached_input_tokens: usage.cached_input_tokens,
            cache_creation_input_tokens: usage.cache_creation_input_tokens,
            output_tokens: usage.output_tokens,
            reasoning_output_tokens: usage.reasoning_output_tokens,
            total_tokens: usage.total_tokens,
        }
    }
}

/// Compact recursive status node for one subagent in a session tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WebAgentNode {
    /// Runtime-owned hierarchical subagent identifier (`agent-1`, `agent-1.1`).
    pub agent_id: SubagentId,
    /// Immediate parent subagent identifier (`None` for direct children of root).
    pub parent_agent_id: Option<SubagentId>,
    /// 1-based delegation depth beneath the root session.
    pub depth: usize,
    /// Optional short human label.
    pub display_name: Option<String>,
    /// Optional specialist role name.
    pub role: Option<String>,
    /// Resolved model name, when known.
    pub model: Option<String>,
    /// Compact subagent lifecycle status.
    pub status: SubagentStatus,
    /// Compact progress or completion summary.
    pub summary: String,
    /// Cumulative model turns executed by this subagent.
    pub turns_used: u32,
    /// Cumulative tool calls resolved by this subagent.
    pub tool_calls: u32,
    /// Count of failed tool calls executed by this subagent.
    pub failed_tool_calls: u32,
    /// Wall-clock elapsed execution time in milliseconds.
    #[serde(serialize_with = "serialize_u64_as_string")]
    pub elapsed_ms: u64,
    /// Count of currently active (non-terminal) descendants owned by this subagent.
    pub active_children: usize,
    /// Shared-workspace paths changed by this subagent.
    pub changed_paths: Vec<String>,
    /// Cumulative token usage reported by this subagent, when available.
    pub usage: Option<WebAgentUsage>,
    /// Compact failure or cancellation diagnostic, when present.
    pub diagnostic: Option<ErrorInfo>,
    /// Nested descendant subagent nodes.
    pub children: Vec<WebAgentNode>,
}

/// Recursive subagent tree exposed by `GET /api/v1/sessions/{session_id}/agents`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WebAgentTree {
    /// Owning root session identifier.
    session_id: SessionId,
    /// Total subagent nodes across all nesting levels.
    total_agents: usize,
    /// Total non-terminal (`queued` | `running`) subagents across all levels.
    active_agents: usize,
    /// Direct child subagents with nested descendants under `children`.
    agents: Vec<WebAgentNode>,
}

impl WebAgentTree {
    /// Builds a tree summary from a session id and its direct child nodes.
    #[must_use]
    pub fn new(session_id: SessionId, agents: Vec<WebAgentNode>) -> Self {
        let (total_agents, active_agents) = count_agent_nodes(&agents);
        Self {
            session_id,
            total_agents,
            active_agents,
            agents,
        }
    }

    /// Borrows the owning root session identifier.
    #[must_use]
    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    /// Returns total descendant agent count across all nesting levels.
    #[must_use]
    pub fn total_agents(&self) -> usize {
        self.total_agents
    }

    /// Returns total non-terminal agent count across all nesting levels.
    #[must_use]
    pub fn active_agents(&self) -> usize {
        self.active_agents
    }

    /// Borrows the top-level child agent nodes.
    #[must_use]
    pub fn agents(&self) -> &[WebAgentNode] {
        &self.agents
    }
}

fn count_agent_nodes(nodes: &[WebAgentNode]) -> (usize, usize) {
    nodes.iter().fold((0, 0), |(total, active), node| {
        let self_active = usize::from(matches!(
            node.status,
            SubagentStatus::Queued | SubagentStatus::Running
        ));
        let (child_total, child_active) = count_agent_nodes(&node.children);
        (
            total.saturating_add(1).saturating_add(child_total),
            active
                .saturating_add(self_active)
                .saturating_add(child_active),
        )
    })
}

fn serialize_u64_as_string<S>(value: &u64, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.collect_str(value)
}

fn serialize_optional_u64_as_string<S>(
    value: &Option<u64>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match value {
        Some(number) => serializer.collect_str(number),
        None => serializer.serialize_none(),
    }
}

impl WebToolOutput {
    /// Creates a bounded tool output response for the HTTP adapter.
    #[must_use]
    pub fn new(
        call_id: ToolCallId,
        kind: ToolOutputKind,
        content: String,
        truncated: bool,
        byte_length: u64,
    ) -> Self {
        Self {
            call_id,
            kind,
            content,
            truncated,
            byte_length,
        }
    }

    /// Borrows the stable tool call identifier.
    #[must_use]
    pub fn call_id(&self) -> &ToolCallId {
        &self.call_id
    }

    /// Returns the provider-neutral tool output kind.
    #[must_use]
    pub fn kind(&self) -> ToolOutputKind {
        self.kind
    }

    /// Borrows the bounded UTF-8 tool output content.
    #[must_use]
    pub fn content(&self) -> &str {
        &self.content
    }

    /// Returns whether the response was bounded.
    #[must_use]
    pub fn truncated(&self) -> bool {
        self.truncated
    }

    /// Returns the byte length of the stored tool output.
    #[must_use]
    pub fn byte_length(&self) -> u64 {
        self.byte_length
    }
}

impl WebSessionSummary {
    /// Derives a compact session summary from a trajectory snapshot.
    #[must_use]
    pub fn from_snapshot(snapshot: &TrajectorySnapshot) -> Self {
        let records = snapshot.records();
        let mut distinct_turns: BTreeSet<TrajectoryTurnId> = BTreeSet::new();
        let mut user_input_count = 0usize;
        let mut tool_call_count = 0usize;
        let mut failed_count = 0usize;
        let mut running_count = 0usize;
        let mut started_at_ms: Option<u64> = None;
        let mut finished_at_ms: Option<u64> = None;

        for record in records {
            if let Some(turn_id) = record.turn_id() {
                distinct_turns.insert(turn_id);
            }
            match record.kind() {
                TrajectoryRecordKind::UserInput => user_input_count += 1,
                TrajectoryRecordKind::ToolCall => tool_call_count += 1,
                TrajectoryRecordKind::AssistantMessage
                | TrajectoryRecordKind::Compaction
                | TrajectoryRecordKind::Lifecycle => {}
            }
            match record.status() {
                TrajectoryRecordStatus::Failed => failed_count += 1,
                TrajectoryRecordStatus::Running => running_count += 1,
                TrajectoryRecordStatus::Pending
                | TrajectoryRecordStatus::Succeeded
                | TrajectoryRecordStatus::Cancelled
                | TrajectoryRecordStatus::Completed => {}
            }
            if let Some(started) = record.started_at_ms() {
                started_at_ms = Some(started_at_ms.map_or(started, |cur| cur.min(started)));
            }
            if let Some(finished) = record.finished_at_ms() {
                finished_at_ms = Some(finished_at_ms.map_or(finished, |cur| cur.max(finished)));
            }
        }

        let turn_count = if distinct_turns.is_empty() {
            user_input_count
        } else {
            distinct_turns.len()
        };

        Self {
            session_id: snapshot.session_id().clone(),
            closed: snapshot.is_closed(),
            revision: snapshot.revision(),
            latest_sequence: snapshot.latest_sequence(),
            record_count: records.len(),
            turn_count,
            tool_call_count,
            failed_count,
            running_count,
            preview: extract_session_preview(records),
            started_at_ms,
            finished_at_ms,
        }
    }

    /// Borrows the stable session identifier.
    #[must_use]
    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    /// Returns whether the session is closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Returns the projection revision.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Returns the highest observed journal sequence.
    #[must_use]
    pub fn latest_sequence(&self) -> u64 {
        self.latest_sequence
    }

    /// Returns the total number of trajectory records.
    #[must_use]
    pub fn record_count(&self) -> usize {
        self.record_count
    }

    /// Returns the number of distinct turns in the session.
    #[must_use]
    pub fn turn_count(&self) -> usize {
        self.turn_count
    }

    /// Returns the number of tool calls in the session.
    #[must_use]
    pub fn tool_call_count(&self) -> usize {
        self.tool_call_count
    }

    /// Returns the number of failed records in the session.
    #[must_use]
    pub fn failed_count(&self) -> usize {
        self.failed_count
    }

    /// Returns the number of running records in the session.
    #[must_use]
    pub fn running_count(&self) -> usize {
        self.running_count
    }

    /// Borrows the bounded opening preview text, if available.
    #[must_use]
    pub fn preview(&self) -> Option<&str> {
        self.preview.as_deref()
    }

    /// Returns the earliest recorded start timestamp, if any.
    #[must_use]
    pub fn started_at_ms(&self) -> Option<u64> {
        self.started_at_ms
    }

    /// Returns the latest recorded finish timestamp, if any.
    #[must_use]
    pub fn finished_at_ms(&self) -> Option<u64> {
        self.finished_at_ms
    }
}

fn extract_session_preview(records: &[merry_core::TrajectoryRecord]) -> Option<String> {
    let candidate = records
        .iter()
        .find(|record| record.kind() == TrajectoryRecordKind::UserInput)
        .or_else(|| {
            records
                .iter()
                .find(|record| record.kind() == TrajectoryRecordKind::AssistantMessage)
        })
        .or_else(|| records.first())?;

    let raw = match candidate.details() {
        TrajectoryRecordDetails::Message { content } if !content.trim().is_empty() => {
            content.as_str()
        }
        _ => candidate.summary()?,
    };
    truncate_preview(raw)
}

fn truncate_preview(raw: &str) -> Option<String> {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let mut chars = collapsed.chars();
    let head: String = chars.by_ref().take(MAX_SESSION_PREVIEW_CHARS).collect();
    if chars.next().is_some() {
        Some(format!("{head}…"))
    } else {
        Some(head)
    }
}

/// Runtime-neutral data adapter consumed by the HTTP service.
pub trait WebBackend: Send + Sync + 'static {
    /// Lists sessions currently available through this Web service instance.
    fn list_sessions(&self) -> BoxFuture<'_, Result<Vec<WebSessionSummary>, WebBackendError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Reads the current trajectory snapshot for one session.
    fn trajectory_snapshot(
        &self,
        session_id: &SessionId,
    ) -> BoxFuture<'_, Result<TrajectorySnapshot, WebBackendError>>;

    /// Creates a stream whose first item is a snapshot followed by updates.
    fn trajectory_stream(
        &self,
        session_id: &SessionId,
    ) -> BoxFuture<
        '_,
        Result<
            futures_util::stream::BoxStream<'static, Result<TrajectoryEvent, WebBackendError>>,
            WebBackendError,
        >,
    >;

    /// Reads a bounded session-owned tool output preview for an inspector request.
    fn tool_output(
        &self,
        session_id: &SessionId,
        call_id: &ToolCallId,
    ) -> BoxFuture<'_, Result<Option<WebToolOutput>, WebBackendError>>;

    /// Lists the recursive subagent tree owned by one session.
    fn agent_tree(
        &self,
        session_id: &SessionId,
    ) -> BoxFuture<'_, Result<WebAgentTree, WebBackendError>> {
        let session_id = session_id.clone();
        Box::pin(async move { Ok(WebAgentTree::new(session_id, Vec::new())) })
    }

    /// Reads the current trajectory snapshot for one subagent within a session.
    fn agent_trajectory_snapshot(
        &self,
        _session_id: &SessionId,
        _agent_id: &SubagentId,
    ) -> BoxFuture<'_, Result<TrajectorySnapshot, WebBackendError>> {
        Box::pin(async { Err(WebBackendError::AgentUnavailable) })
    }

    /// Creates a trajectory event stream for one subagent within a session.
    fn agent_trajectory_stream(
        &self,
        _session_id: &SessionId,
        _agent_id: &SubagentId,
    ) -> BoxFuture<
        '_,
        Result<
            futures_util::stream::BoxStream<'static, Result<TrajectoryEvent, WebBackendError>>,
            WebBackendError,
        >,
    > {
        Box::pin(async { Err(WebBackendError::AgentUnavailable) })
    }

    /// Reads a bounded tool output preview for one tool call executed by a subagent.
    fn agent_tool_output(
        &self,
        _session_id: &SessionId,
        _agent_id: &SubagentId,
        _call_id: &ToolCallId,
    ) -> BoxFuture<'_, Result<Option<WebToolOutput>, WebBackendError>> {
        Box::pin(async { Err(WebBackendError::AgentUnavailable) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use merry_core::{TrajectoryLane, TrajectoryRecord, TrajectoryRecordId};

    fn with_timing(
        record: TrajectoryRecord,
        started_at_ms: Option<u64>,
        finished_at_ms: Option<u64>,
    ) -> TrajectoryRecord {
        let mut value = serde_json::to_value(&record).expect("record serializes");
        let object = value.as_object_mut().expect("record is JSON object");
        object.insert(
            "started_at_ms".to_owned(),
            started_at_ms
                .map(|value| serde_json::Value::String(value.to_string()))
                .unwrap_or(serde_json::Value::Null),
        );
        object.insert(
            "finished_at_ms".to_owned(),
            finished_at_ms
                .map(|value| serde_json::Value::String(value.to_string()))
                .unwrap_or(serde_json::Value::Null),
        );
        serde_json::from_value(value).expect("record deserializes with timing")
    }

    #[test]
    fn session_summary_computes_counts_preview_and_lossless_wire_fields() {
        let session_id = SessionId::new("summary-session").expect("valid session id");
        let mut snapshot = TrajectorySnapshot::new(session_id);

        let long_prompt = format!("  Investigate\n\t{}  ", "a".repeat(200));
        let mut user = TrajectoryRecord::new(
            TrajectoryRecordId::new("rec-user-1").expect("valid id"),
            TrajectoryLane::Input,
            TrajectoryRecordKind::UserInput,
            "User input".to_owned(),
            TrajectoryRecordStatus::Completed,
            1,
        );
        user.set_turn_id(Some(TrajectoryTurnId::new(1).expect("turn 1")));
        user.set_message_details(long_prompt);
        let user = with_timing(user, Some(1_700_000_000_000), Some(1_700_000_000_100));

        let mut failed_tool = TrajectoryRecord::new(
            TrajectoryRecordId::new("rec-tool-1").expect("valid id"),
            TrajectoryLane::Tools,
            TrajectoryRecordKind::ToolCall,
            "run_process".to_owned(),
            TrajectoryRecordStatus::Failed,
            2,
        );
        failed_tool.set_turn_id(Some(TrajectoryTurnId::new(1).expect("turn 1")));
        let failed_tool = with_timing(
            failed_tool,
            Some(1_700_000_000_200),
            Some(1_700_000_001_500),
        );

        let mut running_tool = TrajectoryRecord::new(
            TrajectoryRecordId::new("rec-tool-2").expect("valid id"),
            TrajectoryLane::Tools,
            TrajectoryRecordKind::ToolCall,
            "read_file".to_owned(),
            TrajectoryRecordStatus::Running,
            3,
        );
        running_tool.set_turn_id(Some(TrajectoryTurnId::new(2).expect("turn 2")));
        let running_tool = with_timing(running_tool, Some(1_700_000_002_000), None);

        snapshot.upsert_record(user);
        snapshot.upsert_record(failed_tool);
        snapshot.upsert_record(running_tool);
        snapshot.advance_latest_sequence(9_007_199_254_740_993);
        snapshot.advance_revision();
        snapshot.mark_closed();

        let summary = WebSessionSummary::from_snapshot(&snapshot);
        assert_eq!(summary.session_id().as_str(), "summary-session");
        assert!(summary.is_closed());
        assert_eq!(summary.revision(), 1);
        assert_eq!(summary.latest_sequence(), 9_007_199_254_740_993);
        assert_eq!(summary.record_count(), 3);
        assert_eq!(summary.turn_count(), 2);
        assert_eq!(summary.tool_call_count(), 2);
        assert_eq!(summary.failed_count(), 1);
        assert_eq!(summary.running_count(), 1);
        assert_eq!(summary.started_at_ms(), Some(1_700_000_000_000));
        assert_eq!(summary.finished_at_ms(), Some(1_700_000_001_500));

        let preview = summary.preview().expect("preview present");
        assert!(preview.starts_with("Investigate "));
        assert!(preview.ends_with('…'));
        assert_eq!(preview.chars().count(), MAX_SESSION_PREVIEW_CHARS + 1);

        let wire = serde_json::to_value(&summary).expect("summary serializes");
        assert_eq!(wire["session_id"], "summary-session");
        assert_eq!(wire["closed"], true);
        assert_eq!(wire["revision"], "1");
        assert_eq!(wire["latest_sequence"], "9007199254740993");
        assert_eq!(wire["record_count"], 3);
        assert_eq!(wire["turn_count"], 2);
        assert_eq!(wire["tool_call_count"], 2);
        assert_eq!(wire["failed_count"], 1);
        assert_eq!(wire["running_count"], 1);
        assert_eq!(wire["started_at_ms"], "1700000000000");
        assert_eq!(wire["finished_at_ms"], "1700000001500");
    }

    #[test]
    fn agent_tree_counts_nested_nodes_and_serializes_lossless_wire_fields() {
        let session_id = SessionId::new("sess-tree").expect("valid session id");
        let child_id = SubagentId::new("agent-1").expect("valid agent id");
        let grandchild_id = SubagentId::new("agent-1.1").expect("valid agent id");
        let tree = WebAgentTree::new(
            session_id,
            vec![WebAgentNode {
                agent_id: child_id.clone(),
                parent_agent_id: None,
                depth: 1,
                display_name: Some("researcher".to_owned()),
                role: Some("explore".to_owned()),
                model: Some("gpt-5.4-mini".to_owned()),
                status: SubagentStatus::Completed,
                summary: "audited assets".to_owned(),
                turns_used: 3,
                tool_calls: 5,
                failed_tool_calls: 0,
                elapsed_ms: 9_007_199_254_740_993,
                active_children: 1,
                changed_paths: vec![],
                usage: Some(WebAgentUsage::from(ModelUsage::with_details(
                    1_200,
                    Some(400),
                    300,
                    Some(80),
                    1_500,
                ))),
                diagnostic: None,
                children: vec![WebAgentNode {
                    agent_id: grandchild_id,
                    parent_agent_id: Some(child_id),
                    depth: 2,
                    display_name: Some("auditor".to_owned()),
                    role: Some("review".to_owned()),
                    model: None,
                    status: SubagentStatus::Running,
                    summary: "checking csp".to_owned(),
                    turns_used: 1,
                    tool_calls: 2,
                    failed_tool_calls: 0,
                    elapsed_ms: 420,
                    active_children: 0,
                    changed_paths: vec!["crates/merry-web/src/server.rs".to_owned()],
                    usage: None,
                    diagnostic: None,
                    children: vec![],
                }],
            }],
        );
        assert_eq!(tree.total_agents(), 2);
        assert_eq!(tree.active_agents(), 1);
        let wire = serde_json::to_value(&tree).expect("tree serializes");
        assert_eq!(wire["session_id"], "sess-tree");
        assert_eq!(wire["total_agents"], 2);
        assert_eq!(wire["active_agents"], 1);
        assert_eq!(wire["agents"][0]["elapsed_ms"], "9007199254740993");
        assert_eq!(wire["agents"][0]["usage"]["total_tokens"], "1500");
        assert!(
            wire["agents"][0]["usage"]
                .get("cache_creation_input_tokens")
                .is_none()
        );
        assert_eq!(
            wire["agents"][0]["children"][0]["parent_agent_id"],
            "agent-1"
        );
        assert_eq!(wire["agents"][0]["children"][0]["depth"], 2);

        let with_cache_write = serde_json::to_value(WebAgentUsage::from(
            ModelUsage::with_details(1_200, Some(400), 300, None, 1_500)
                .with_cache_creation_input_tokens(Some(9_007_199_254_740_993)),
        ))
        .expect("usage serializes");
        assert_eq!(
            with_cache_write["cache_creation_input_tokens"],
            "9007199254740993"
        );
    }
}
