//! Synthetic local fixture server for interactive E2E and visual testing of the
//! Merry Web trajectory viewer.
//!
//! Usage:
//! ```text
//! cargo run --locked -p merry-web --example fixture_server -- --port 0 --live-interval-ms 350
//! ```

mod sessions;
mod showcase;
mod showcase_agents;

use futures_util::{FutureExt, StreamExt, future::BoxFuture, stream::BoxStream};
use merry_core::{
    ErrorInfo, SessionId, SubagentId, ToolCallArguments, ToolCallId, ToolInputSchema, ToolName,
    ToolOutputKind, ToolSpec, TrajectoryEvent, TrajectoryLane, TrajectoryPayload,
    TrajectoryPayloadKind, TrajectoryPromptBlock, TrajectoryRecord, TrajectoryRecordId,
    TrajectoryRecordKind, TrajectoryRecordStatus, TrajectorySnapshot, TrajectoryTurnId,
};
use merry_web::{
    WebAgentTree, WebBackend, WebBackendError, WebServerConfig, WebSessionSummary, WebToolOutput,
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    env,
    io::{self, Write},
    net::{IpAddr, Ipv4Addr},
    sync::Arc,
    time::Duration,
};

struct CliArgs {
    port: u16,
    live_interval_ms: u64,
}

fn parse_args() -> Result<CliArgs, String> {
    let mut port = 0u16;
    let mut live_interval_ms = 350u64;
    let mut args = env::args().skip(1);
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--port" => {
                let raw = args.next().ok_or("--port requires a numeric argument")?;
                port = raw
                    .parse::<u16>()
                    .map_err(|e| format!("invalid --port {raw:?}: {e}"))?;
            }
            "--live-interval-ms" => {
                let raw = args
                    .next()
                    .ok_or("--live-interval-ms requires a numeric argument")?;
                live_interval_ms = raw
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --live-interval-ms {raw:?}: {e}"))?;
            }
            "-h" | "--help" => {
                println!(
                    "Usage: fixture_server [--port <u16>] [--live-interval-ms <u64>]\n\
                     Hosts synthetic sessions: sess-showcase, sess-live, sess-large."
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(CliArgs {
        port,
        live_interval_ms,
    })
}

pub(crate) struct AgentFixture {
    pub(crate) snapshot: TrajectorySnapshot,
    pub(crate) tool_outputs: BTreeMap<String, WebToolOutput>,
    pub(crate) live_events: Vec<TrajectoryEvent>,
}

pub(crate) struct SessionFixture {
    pub(crate) snapshot: TrajectorySnapshot,
    pub(crate) tool_outputs: BTreeMap<String, WebToolOutput>,
    pub(crate) live_events: Vec<TrajectoryEvent>,
    pub(crate) agent_tree: WebAgentTree,
    pub(crate) agents: BTreeMap<String, AgentFixture>,
}

struct FixtureBackend {
    sessions: Arc<BTreeMap<String, SessionFixture>>,
    live_interval: Duration,
}

impl FixtureBackend {
    fn new(live_interval_ms: u64) -> Self {
        let sessions = BTreeMap::from([
            (
                "sess-showcase".to_owned(),
                showcase::build_showcase_session(),
            ),
            ("sess-live".to_owned(), sessions::build_live_session()),
            ("sess-large".to_owned(), sessions::build_large_session()),
        ]);
        Self {
            sessions: Arc::new(sessions),
            live_interval: Duration::from_millis(live_interval_ms),
        }
    }
}

fn fixture_event_stream(
    snapshot: TrajectorySnapshot,
    queued: Vec<TrajectoryEvent>,
    interval: Duration,
) -> BoxStream<'static, Result<TrajectoryEvent, WebBackendError>> {
    let initial = TrajectoryEvent::Snapshot { snapshot };
    let first = futures_util::stream::once(async move { Ok(initial) });
    let rest = futures_util::stream::unfold(
        (queued.into_iter(), interval),
        |(mut iter, delay)| async move {
            let event = iter.next()?;
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            Some((Ok(event), (iter, delay)))
        },
    );
    first.chain(rest).boxed()
}

impl WebBackend for FixtureBackend {
    fn list_sessions(&self) -> BoxFuture<'_, Result<Vec<WebSessionSummary>, WebBackendError>> {
        let sessions = Arc::clone(&self.sessions);
        async move {
            Ok(["sess-showcase", "sess-live", "sess-large"]
                .iter()
                .filter_map(|id| sessions.get(*id))
                .map(|fixture| WebSessionSummary::from_snapshot(&fixture.snapshot))
                .collect())
        }
        .boxed()
    }

    fn trajectory_snapshot(
        &self,
        session_id: &SessionId,
    ) -> BoxFuture<'_, Result<TrajectorySnapshot, WebBackendError>> {
        let sessions = Arc::clone(&self.sessions);
        let id = session_id.as_str().to_owned();
        async move {
            sessions
                .get(&id)
                .map(|fixture| fixture.snapshot.clone())
                .ok_or(WebBackendError::SessionUnavailable)
        }
        .boxed()
    }

    fn trajectory_stream(
        &self,
        session_id: &SessionId,
    ) -> BoxFuture<
        '_,
        Result<BoxStream<'static, Result<TrajectoryEvent, WebBackendError>>, WebBackendError>,
    > {
        let sessions = Arc::clone(&self.sessions);
        let id = session_id.as_str().to_owned();
        let interval = self.live_interval;
        async move {
            let Some(fixture) = sessions.get(&id) else {
                return Err(WebBackendError::SessionUnavailable);
            };
            Ok(fixture_event_stream(
                fixture.snapshot.clone(),
                fixture.live_events.clone(),
                interval,
            ))
        }
        .boxed()
    }

    fn tool_output(
        &self,
        session_id: &SessionId,
        call_id: &ToolCallId,
    ) -> BoxFuture<'_, Result<Option<WebToolOutput>, WebBackendError>> {
        let sessions = Arc::clone(&self.sessions);
        let id = session_id.as_str().to_owned();
        let call = call_id.as_str().to_owned();
        async move {
            let Some(fixture) = sessions.get(&id) else {
                return Err(WebBackendError::SessionUnavailable);
            };
            Ok(fixture.tool_outputs.get(&call).cloned())
        }
        .boxed()
    }

    fn agent_tree(
        &self,
        session_id: &SessionId,
    ) -> BoxFuture<'_, Result<WebAgentTree, WebBackendError>> {
        let sessions = Arc::clone(&self.sessions);
        let id = session_id.as_str().to_owned();
        async move {
            sessions
                .get(&id)
                .map(|fixture| fixture.agent_tree.clone())
                .ok_or(WebBackendError::SessionUnavailable)
        }
        .boxed()
    }

    fn agent_trajectory_snapshot(
        &self,
        session_id: &SessionId,
        agent_id: &SubagentId,
    ) -> BoxFuture<'_, Result<TrajectorySnapshot, WebBackendError>> {
        let sessions = Arc::clone(&self.sessions);
        let sid = session_id.as_str().to_owned();
        let aid = agent_id.as_str().to_owned();
        async move {
            let Some(session) = sessions.get(&sid) else {
                return Err(WebBackendError::SessionUnavailable);
            };
            session
                .agents
                .get(&aid)
                .map(|agent| agent.snapshot.clone())
                .ok_or(WebBackendError::AgentUnavailable)
        }
        .boxed()
    }

    fn agent_trajectory_stream(
        &self,
        session_id: &SessionId,
        agent_id: &SubagentId,
    ) -> BoxFuture<
        '_,
        Result<BoxStream<'static, Result<TrajectoryEvent, WebBackendError>>, WebBackendError>,
    > {
        let sessions = Arc::clone(&self.sessions);
        let sid = session_id.as_str().to_owned();
        let aid = agent_id.as_str().to_owned();
        let interval = self.live_interval;
        async move {
            let Some(session) = sessions.get(&sid) else {
                return Err(WebBackendError::SessionUnavailable);
            };
            let Some(agent) = session.agents.get(&aid) else {
                return Err(WebBackendError::AgentUnavailable);
            };
            Ok(fixture_event_stream(
                agent.snapshot.clone(),
                agent.live_events.clone(),
                interval,
            ))
        }
        .boxed()
    }

    fn agent_tool_output(
        &self,
        session_id: &SessionId,
        agent_id: &SubagentId,
        call_id: &ToolCallId,
    ) -> BoxFuture<'_, Result<Option<WebToolOutput>, WebBackendError>> {
        let sessions = Arc::clone(&self.sessions);
        let sid = session_id.as_str().to_owned();
        let aid = agent_id.as_str().to_owned();
        let call = call_id.as_str().to_owned();
        async move {
            let Some(session) = sessions.get(&sid) else {
                return Err(WebBackendError::SessionUnavailable);
            };
            let Some(agent) = session.agents.get(&aid) else {
                return Err(WebBackendError::AgentUnavailable);
            };
            Ok(agent.tool_outputs.get(&call).cloned())
        }
        .boxed()
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args = parse_args().unwrap_or_else(|error| {
        eprintln!("error: {error}");
        std::process::exit(2);
    });
    let config = WebServerConfig::new(IpAddr::V4(Ipv4Addr::LOCALHOST), args.port);
    let handle = merry_web::start(FixtureBackend::new(args.live_interval_ms), config)
        .await
        .unwrap_or_else(|error| {
            eprintln!("failed to start fixture_server: {error}");
            std::process::exit(1);
        });

    println!("LISTENING {}", handle.base_url());
    let _ = io::stdout().flush();
    std::future::pending::<()>().await;
}

pub(crate) fn rec_id(id: &str) -> TrajectoryRecordId {
    TrajectoryRecordId::new(id).expect("valid record id")
}

pub(crate) fn turn_id(turn: u64) -> Option<TrajectoryTurnId> {
    Some(TrajectoryTurnId::new(turn).expect("valid turn"))
}

pub(crate) fn with_timing(
    record: TrajectoryRecord,
    started_at_ms: Option<u64>,
    finished_at_ms: Option<u64>,
) -> TrajectoryRecord {
    let mut value = serde_json::to_value(&record).expect("record serializes");
    let obj = value.as_object_mut().expect("record is object");
    obj.insert(
        "started_at_ms".to_owned(),
        started_at_ms.map_or(Value::Null, |ms| Value::String(ms.to_string())),
    );
    obj.insert(
        "finished_at_ms".to_owned(),
        finished_at_ms.map_or(Value::Null, |ms| Value::String(ms.to_string())),
    );
    serde_json::from_value(value).expect("record deserializes with timing")
}

pub(crate) fn msg_rec(
    id: &str,
    lane: TrajectoryLane,
    pos: (u64, u64),
    parent: Option<&TrajectoryRecordId>,
    text: (&str, &str),
    timing: (u64, u64),
) -> TrajectoryRecord {
    let (kind, label, status) = match lane {
        TrajectoryLane::Input => (
            TrajectoryRecordKind::UserInput,
            "User input",
            TrajectoryRecordStatus::Completed,
        ),
        _ => (
            TrajectoryRecordKind::AssistantMessage,
            "Assistant message",
            TrajectoryRecordStatus::Succeeded,
        ),
    };
    let mut rec = TrajectoryRecord::new(rec_id(id), lane, kind, label.to_owned(), status, pos.1);
    rec.set_turn_id(turn_id(pos.0));
    if let Some(p) = parent {
        rec.set_relationship(Some(p.clone()), None);
    }
    rec.set_summary(Some(text.0.to_owned()));
    rec.set_message_details(text.1.to_owned());
    rec.finish(status, pos.1);
    with_timing(rec, Some(timing.0), Some(timing.1))
}

pub(crate) struct ToolRec(TrajectoryRecord, Option<u64>, Option<u64>);

impl ToolRec {
    pub(crate) fn new(
        ids: (&str, &str),
        tool: &str,
        pos: (u64, u64),
        parent: &TrajectoryRecordId,
        args: Value,
    ) -> Self {
        let mut rec = TrajectoryRecord::new(
            rec_id(ids.0),
            TrajectoryLane::Tools,
            TrajectoryRecordKind::ToolCall,
            tool.to_owned(),
            TrajectoryRecordStatus::Running,
            pos.1,
        );
        rec.set_turn_id(turn_id(pos.0));
        rec.set_relationship(
            Some(parent.clone()),
            Some(ToolCallId::new(ids.1).expect("valid call id")),
        );
        rec.set_tool_details(
            Some(ToolName::new(tool).expect("valid tool name")),
            ToolCallArguments::try_from(args).expect("valid tool args"),
        );
        Self(rec, None, None)
    }

    pub(crate) fn summary(mut self, text: impl Into<String>) -> Self {
        self.0.set_summary(Some(text.into()));
        self
    }

    pub(crate) fn order(mut self, seq_order: u32) -> Self {
        self.0.set_sequence_order(seq_order);
        self
    }

    pub(crate) fn out(
        mut self,
        kind: TrajectoryPayloadKind,
        content: String,
        truncated: bool,
    ) -> Self {
        self.0
            .set_tool_output(Some(TrajectoryPayload::new(kind, content, truncated)));
        self
    }

    pub(crate) fn ok(mut self, end_seq: u64) -> Self {
        self.0.finish(TrajectoryRecordStatus::Succeeded, end_seq);
        self
    }

    pub(crate) fn fail(mut self, end_seq: u64, code: &str, msg: &str) -> Self {
        self.0
            .fail(ErrorInfo::new(code, msg).expect("valid error"), end_seq);
        self
    }

    pub(crate) fn times(mut self, started: u64, finished: Option<u64>) -> Self {
        self.1 = Some(started);
        self.2 = finished;
        self
    }

    pub(crate) fn build(self) -> TrajectoryRecord {
        with_timing(self.0, self.1, self.2)
    }
}

pub(crate) fn parse_json(raw: &str) -> Value {
    serde_json::from_str(raw).expect("valid fixture JSON")
}

pub(crate) fn truncate_utf8_preview(text: &str, max_bytes: usize) -> String {
    let preview_end = text
        .char_indices()
        .take_while(|(i, _)| *i < max_bytes)
        .last()
        .map_or(text.len(), |(i, c)| i + c.len_utf8());
    text[..preview_end].to_owned()
}

pub(crate) struct SessionBuilder {
    pub(crate) snapshot: TrajectorySnapshot,
    pub(crate) outputs: BTreeMap<String, WebToolOutput>,
}

impl SessionBuilder {
    pub(crate) fn new(id: &str) -> Self {
        Self {
            snapshot: new_seeded_snapshot(id),
            outputs: BTreeMap::new(),
        }
    }

    pub(crate) fn user(
        &mut self,
        id: &str,
        pos: (u64, u64),
        summary: &str,
        body: &str,
        timing: (u64, u64),
    ) -> TrajectoryRecordId {
        let rid = rec_id(id);
        self.snapshot.upsert_record(msg_rec(
            id,
            TrajectoryLane::Input,
            pos,
            None,
            (summary, body),
            timing,
        ));
        rid
    }

    pub(crate) fn assistant(
        &mut self,
        id: &str,
        pos: (u64, u64),
        parent: &TrajectoryRecordId,
        summary: &str,
        body: &str,
        timing: (u64, u64),
    ) {
        self.snapshot.upsert_record(msg_rec(
            id,
            TrajectoryLane::Model,
            pos,
            Some(parent),
            (summary, body),
            timing,
        ));
    }

    pub(crate) fn system(
        &mut self,
        id: &str,
        kind_label: (TrajectoryRecordKind, &str),
        pos: (u64, u64),
        parent: &TrajectoryRecordId,
        summary: &str,
        timing: (u64, u64),
    ) {
        let mut rec = TrajectoryRecord::new(
            rec_id(id),
            TrajectoryLane::System,
            kind_label.0,
            kind_label.1.to_owned(),
            TrajectoryRecordStatus::Completed,
            pos.1,
        );
        rec.set_turn_id(turn_id(pos.0));
        rec.set_relationship(Some(parent.clone()), None);
        rec.set_summary(Some(summary.to_owned()));
        rec.finish(TrajectoryRecordStatus::Completed, pos.1);
        self.snapshot
            .upsert_record(with_timing(rec, Some(timing.0), Some(timing.1)));
    }

    pub(crate) fn register_output(&mut self, call_id: &str, kind: ToolOutputKind, content: String) {
        let len = content.len() as u64;
        self.outputs.insert(
            call_id.to_owned(),
            WebToolOutput::new(
                ToolCallId::new(call_id).expect("valid call id"),
                kind,
                content,
                false,
                len,
            ),
        );
    }

    pub(crate) fn finish_agent(mut self, latest_seq: u64, closed: bool) -> AgentFixture {
        self.snapshot.advance_latest_sequence(latest_seq);
        self.snapshot.advance_revision();
        if closed {
            self.snapshot.mark_closed();
        }
        AgentFixture {
            snapshot: self.snapshot,
            tool_outputs: self.outputs,
            live_events: Vec::new(),
        }
    }

    pub(crate) fn finish(
        self,
        latest_seq: u64,
        closed: bool,
        live_events: Vec<TrajectoryEvent>,
    ) -> SessionFixture {
        let session_id = self.snapshot.session_id().clone();
        self.finish_with_agents(
            latest_seq,
            closed,
            live_events,
            WebAgentTree::new(session_id, Vec::new()),
            BTreeMap::new(),
        )
    }

    pub(crate) fn finish_with_agents(
        mut self,
        latest_seq: u64,
        closed: bool,
        live_events: Vec<TrajectoryEvent>,
        agent_tree: WebAgentTree,
        agents: BTreeMap<String, AgentFixture>,
    ) -> SessionFixture {
        self.snapshot.advance_latest_sequence(latest_seq);
        self.snapshot.advance_revision();
        if closed {
            self.snapshot.mark_closed();
        }
        SessionFixture {
            snapshot: self.snapshot,
            tool_outputs: self.outputs,
            live_events,
            agent_tree,
            agents,
        }
    }
}

pub(crate) fn new_seeded_snapshot(id: &str) -> TrajectorySnapshot {
    let mut snapshot = TrajectorySnapshot::new(SessionId::new(id).expect("valid session id"));
    let specs = [
        ("read_file", "Read a UTF-8 file from the active workspace with optional line range.", r#"{"type":"object","properties":{"path":{"type":"string"},"start_line":{"type":"integer","minimum":1},"end_line":{"type":"integer","minimum":1}},"required":["path"],"additionalProperties":false}"#, true),
        ("apply_patch", "Apply a structured multi-file patch in Merry patch format.", r#"{"type":"object","properties":{"patch":{"type":"string"}},"required":["patch"],"additionalProperties":false}"#, true),
        ("search_files", "Search workspace files by regex pattern and optional glob filter.", r#"{"type":"object","properties":{"pattern":{"type":"string"},"path":{"type":"string"}},"required":["pattern"],"additionalProperties":false}"#, true),
        ("run_process", "Execute a bounded command inside the workspace sandbox.", r#"{"type":"object","properties":{"program":{"type":"string"},"args":{"type":"array","items":{"type":"string"}}},"required":["program"]}"#, false),
        ("spawn_subagents", "Spawn bounded child agents for parallel delegated tasks.", r#"{"type":"object","properties":{"tasks":{"type":"array","items":{"type":"object","properties":{"task":{"type":"string"},"name":{"type":"string"},"role":{"type":"string"},"working_dir":{"type":"string"},"reasoning_effort":{"type":"string"}},"required":["task"]}},"wait":{"type":"string","enum":["none","all","any"]}},"required":["tasks"]}"#, false),
        ("send_subagent_message", "Send a follow-up instruction to a running child agent or wake a finished/blocked child with its prior context intact.", r#"{"type":"object","properties":{"agent_id":{"type":"string"},"message":{"type":"string"},"delivery":{"type":"string","enum":["steer","queue","interrupt"]},"wait":{"type":"boolean"}},"required":["agent_id","message"]}"#, false),
        ("wait_subagents", "Inspect or wait for child agent statuses and compact results.", r#"{"type":"object","properties":{"agent_ids":{"type":"array","items":{"type":"string"}},"mode":{"type":"string","enum":["any","all"]},"timeout_secs":{"type":"integer","minimum":0},"include_settled":{"type":"boolean"}}}"#, false),
        ("cancel_subagents", "Cancel selected child agents.", r#"{"type":"object","properties":{"agent_ids":{"type":"array","items":{"type":"string"}}},"required":["agent_ids"]}"#, false),
    ]
    .into_iter()
    .map(|(name, desc, schema_str, strict)| {
        let input_schema: ToolInputSchema = serde_json::from_str(schema_str).expect("valid schema");
        ToolSpec::new(ToolName::new(name).expect("valid name"), desc, input_schema)
            .expect("valid spec")
            .with_strict(strict)
    })
    .collect();
    snapshot.set_tool_specs(specs);
    for (block_id, order, content) in [
        (
            "prompt-base",
            0,
            "You are Merry, a runtime-first coding agent operating inside the user's repository. Prefer structured evidence, concise edits, and verifiable checks.",
        ),
        (
            "prompt-global",
            1,
            "<merry_global_instructions>\n- Keep diffs focused and delete dead code immediately.\n- Prefer deterministic tests over arbitrary sleeps.\n</merry_global_instructions>",
        ),
        (
            "prompt-project",
            2,
            "<merry_project_rules>\n- crates/merry-web depends only on merry-core among workspace crates.\n- Escape all untrusted text before rendering HTML in web/.\n- Keep Rust files under 1000 lines with unsafe_code = \"deny\".\n</merry_project_rules>",
        ),
        (
            "prompt-skills",
            3,
            "<merry_skill_catalog>\n- web-audit: Audit embedded web assets, CSP headers, and trajectory rendering.\n- patch-verify: Inspect apply_patch diffs and run cargo clippy + node:test.\n</merry_skill_catalog>",
        ),
    ] {
        snapshot.upsert_prompt_block(TrajectoryPromptBlock::new(
            rec_id(block_id),
            order,
            content.to_owned(),
        ));
    }
    snapshot.add_dynamic_context(4, 12);
    snapshot
}
