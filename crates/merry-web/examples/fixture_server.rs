//! Synthetic local fixture server for interactive E2E and visual testing of the
//! Merry Web trajectory viewer.
//!
//! Usage:
//! ```text
//! cargo run --locked -p merry-web --example fixture_server -- --port 0 --live-interval-ms 350
//! ```

use futures_util::{FutureExt, StreamExt, future::BoxFuture, stream::BoxStream};
use merry_core::{
    ErrorInfo, SessionId, ToolCallArguments, ToolCallId, ToolInputSchema, ToolName, ToolOutputKind,
    ToolSpec, TrajectoryEvent, TrajectoryLane, TrajectoryPayload, TrajectoryPayloadKind,
    TrajectoryPromptBlock, TrajectoryRecord, TrajectoryRecordId, TrajectoryRecordKind,
    TrajectoryRecordStatus, TrajectorySnapshot, TrajectoryTurnId,
};
use merry_web::{WebBackend, WebBackendError, WebServerConfig, WebSessionSummary, WebToolOutput};
use serde_json::{Value, json};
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

struct SessionFixture {
    snapshot: TrajectorySnapshot,
    tool_outputs: BTreeMap<String, WebToolOutput>,
    live_events: Vec<TrajectoryEvent>,
}

struct FixtureBackend {
    sessions: Arc<BTreeMap<String, SessionFixture>>,
    live_interval: Duration,
}

impl FixtureBackend {
    fn new(live_interval_ms: u64) -> Self {
        let sessions = BTreeMap::from([
            ("sess-showcase".to_owned(), build_showcase_session()),
            ("sess-live".to_owned(), build_live_session()),
            ("sess-large".to_owned(), build_large_session()),
        ]);
        Self {
            sessions: Arc::new(sessions),
            live_interval: Duration::from_millis(live_interval_ms),
        }
    }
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
            let initial = TrajectoryEvent::Snapshot {
                snapshot: fixture.snapshot.clone(),
            };
            let queued = fixture.live_events.clone();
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
            Ok(first.chain(rest).boxed())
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

fn rec_id(id: &str) -> TrajectoryRecordId {
    TrajectoryRecordId::new(id).expect("valid record id")
}

fn turn_id(turn: u64) -> Option<TrajectoryTurnId> {
    Some(TrajectoryTurnId::new(turn).expect("valid turn"))
}

fn with_timing(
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

fn msg_rec(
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

struct ToolRec(TrajectoryRecord, Option<u64>, Option<u64>);

impl ToolRec {
    fn new(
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

    fn summary(mut self, text: impl Into<String>) -> Self {
        self.0.set_summary(Some(text.into()));
        self
    }

    fn order(mut self, seq_order: u32) -> Self {
        self.0.set_sequence_order(seq_order);
        self
    }

    fn out(mut self, kind: TrajectoryPayloadKind, content: String, truncated: bool) -> Self {
        self.0
            .set_tool_output(Some(TrajectoryPayload::new(kind, content, truncated)));
        self
    }

    fn ok(mut self, end_seq: u64) -> Self {
        self.0.finish(TrajectoryRecordStatus::Succeeded, end_seq);
        self
    }

    fn fail(mut self, end_seq: u64, code: &str, msg: &str) -> Self {
        self.0
            .fail(ErrorInfo::new(code, msg).expect("valid error"), end_seq);
        self
    }

    fn times(mut self, started: u64, finished: Option<u64>) -> Self {
        self.1 = Some(started);
        self.2 = finished;
        self
    }

    fn build(self) -> TrajectoryRecord {
        with_timing(self.0, self.1, self.2)
    }
}

fn parse_json(raw: &str) -> Value {
    serde_json::from_str(raw).expect("valid fixture JSON")
}

struct SessionBuilder {
    snapshot: TrajectorySnapshot,
    outputs: BTreeMap<String, WebToolOutput>,
}

impl SessionBuilder {
    fn new(id: &str) -> Self {
        Self {
            snapshot: new_seeded_snapshot(id),
            outputs: BTreeMap::new(),
        }
    }

    fn user(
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

    fn assistant(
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

    fn system(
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

    fn register_output(&mut self, call_id: &str, kind: ToolOutputKind, content: String) {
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

    fn finish(
        mut self,
        latest_seq: u64,
        closed: bool,
        live_events: Vec<TrajectoryEvent>,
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
        }
    }
}

fn new_seeded_snapshot(id: &str) -> TrajectorySnapshot {
    let mut snapshot = TrajectorySnapshot::new(SessionId::new(id).expect("valid session id"));
    let specs = [
        ("read_file", "Read a UTF-8 file from the active workspace with optional line range.", r#"{"type":"object","properties":{"path":{"type":"string"},"start_line":{"type":"integer","minimum":1},"end_line":{"type":"integer","minimum":1}},"required":["path"],"additionalProperties":false}"#, true),
        ("apply_patch", "Apply a structured multi-file patch in Merry patch format.", r#"{"type":"object","properties":{"patch":{"type":"string"}},"required":["patch"],"additionalProperties":false}"#, true),
        ("search_files", "Search workspace files by regex pattern and optional glob filter.", r#"{"type":"object","properties":{"pattern":{"type":"string"},"path":{"type":"string"}},"required":["pattern"],"additionalProperties":false}"#, true),
        ("run_process", "Execute a bounded command inside the workspace sandbox.", r#"{"type":"object","properties":{"program":{"type":"string"},"args":{"type":"array","items":{"type":"string"}}},"required":["program"]}"#, false),
        ("spawn_subagents", "Delegate parallel read-only or scoped coding subtasks to subagents.", r#"{"type":"object","properties":{"tasks":{"type":"array","items":{"type":"object","properties":{"role":{"type":"string"},"prompt":{"type":"string"}},"required":["role","prompt"]}}},"required":["tasks"]}"#, false),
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

fn build_showcase_session() -> SessionFixture {
    let mut s = SessionBuilder::new("sess-showcase");
    let t0 = 1_740_000_000_000u64;

    // Turn 1: Rich Markdown prompt + 3 parallel tool calls + Markdown table/code reply.
    let u1 = s.user(
        "showcase-u1",
        (1, 1),
        "Audit merry-web asset embedding and upgrade trajectory viewer interaction",
        "## Objective\n\nAudit `crates/merry-web` and upgrade the trajectory viewer.\n\n\
         Checklist:\n- [x] Verify `merry-core` boundary\n- [ ] Replace hardcoded `/assets/*` routes with a dynamic manifest\n\
         - [ ] Add inline full tool-output loading & raw downloads\n\nReference: [Merry Web Spec](https://example.com/merry-web-spec)",
        (t0, t0 + 40),
    );

    let search_json = r#"{"matches":[{"path":"crates/merry-web/build.rs","line":3,"text":"const ASSETS: &[&str] = &["},{"path":"crates/merry-web/src/assets.rs","line":8,"text":"pub(crate) async fn app_shell()"},{"path":"crates/merry-web/src/server.rs","line":175,"text":".route(\"/assets/app.js\", get(assets::app_js))"}],"total":3}"#;
    let build_excerpt =
        "const ASSETS: &[&str] = &[\n  \"index.html\",\n  \"app.js\",\n  \"app.css\",\n];\n";
    let assets_excerpt = "pub(crate) async fn app_js() -> impl IntoResponse {\n  include_str!(concat!(env!(\"OUT_DIR\"), \"/app.js\"))\n}\n";
    let t1_batch = [
        (
            "showcase-t1",
            "call-search-1",
            "search_files",
            "search_files(\"ASSETS|app_shell\")",
            r#"{"pattern":"ASSETS|app_shell","path":"crates/merry-web"}"#,
            TrajectoryPayloadKind::Json,
            search_json,
            (t0 + 120, t0 + 260),
        ),
        (
            "showcase-t2",
            "call-read-1",
            "read_file",
            "crates/merry-web/build.rs",
            r#"{"path":"crates/merry-web/build.rs","start_line":1,"end_line":40}"#,
            TrajectoryPayloadKind::Text,
            build_excerpt,
            (t0 + 125, t0 + 290),
        ),
        (
            "showcase-t3",
            "call-read-2",
            "read_file",
            "crates/merry-web/src/assets.rs",
            r#"{"path":"crates/merry-web/src/assets.rs","start_line":1,"end_line":60}"#,
            TrajectoryPayloadKind::Text,
            assets_excerpt,
            (t0 + 130, t0 + 310),
        ),
    ];
    for (idx, (rid, cid, tool, summary, args_raw, kind, body, (start, end))) in
        t1_batch.into_iter().enumerate()
    {
        let out_kind = if kind == TrajectoryPayloadKind::Json {
            ToolOutputKind::Json
        } else {
            ToolOutputKind::Text
        };
        s.register_output(cid, out_kind, body.to_owned());
        s.snapshot.upsert_record(
            ToolRec::new((rid, cid), tool, (1, 2), &u1, parse_json(args_raw))
                .summary(summary)
                .order(idx as u32)
                .out(kind, body.to_owned(), false)
                .ok(3)
                .times(start, Some(end))
                .build(),
        );
    }

    s.assistant(
        "showcase-a1",
        (1, 4),
        &u1,
        "Found hardcoded asset manifest across build.rs, assets.rs, and server.rs.",
        "### Audit Summary\n\nAll static assets are currently hardcoded in three Rust files:\n\n\
         | File | Current Behavior | Proposed Change |\n| --- | --- | --- |\n\
         | `build.rs` | Flat `ASSETS` slice | Recursive walk -> `$OUT_DIR/embedded_assets.rs` |\n\
         | `assets.rs` | 9 handler fns | Single binary-searched `/assets/{*path}` lookup |\n\
         | `server.rs` | 8 static routes | Redirect `/` -> `/app`, add `/api/v1/sessions` |\n\n\
         ```rust\npub(crate) const EMBEDDED_ASSETS: &[(&str, &str, &[u8])] = &[\n    (\"app.css\", \"text/css; charset=utf-8\", include_bytes!(...)),\n];\n```\n\n\
         > **Security note**: Never embed symlinks; validate POSIX path segments at build and request time.",
        (t0 + 350, t0 + 1_150),
    );

    // Turn 2: apply_patch diff, failed tool + diagnostic, lifecycle retry, >4KiB truncated output, compaction.
    let u2 = s.user(
        "showcase-u2",
        (2, 5),
        "Implement the dynamic asset pipeline, patch frontend types, and run tests.",
        "Implement the dynamic asset pipeline, add `web/src/model/types.ts`, and run the full test suite.",
        (t0 + 1_500, t0 + 1_520),
    );

    let patch_body = "*** Begin Patch\n*** Update File: crates/merry-web/src/assets.rs\n@@\n\
        -pub(crate) async fn app_js() -> impl IntoResponse {\n-    include_str!(concat!(env!(\"OUT_DIR\"), \"/app.js\"))\n\
        +pub(crate) async fn static_asset(Path(path): Path<String>) -> Response {\n+    let Some((mime, body)) = resolve_static_asset(EMBEDDED_ASSETS, &path) else {\n\
        +        return StatusCode::NOT_FOUND.into_response();\n+    };\n+    asset_response(mime, body)\n }\n\
        *** Add File: web/src/model/types.ts\n+export type DensityMode = \"compact\" | \"comfortable\";\n\
        +export type ThemeMode = \"light\" | \"dark\";\n+export type TimelineScaleMode = \"sequence\" | \"time\";\n\
        *** Delete File: web/src/legacy-compat.ts\n-export const LEGACY_FLAG = true;\n*** End Patch";
    let patch_env = r#"{"ok":true,"summary":"Applied 3 file operations (+8 / -3)","changes":[{"path":"crates/merry-web/src/assets.rs","action":"update","added":5,"removed":2},{"path":"web/src/model/types.ts","action":"add","added":3,"removed":0},{"path":"web/src/legacy-compat.ts","action":"delete","added":0,"removed":1}]}"#;
    s.register_output("call-patch-1", ToolOutputKind::Json, patch_env.to_owned());
    s.snapshot.upsert_record(
        ToolRec::new(
            ("showcase-t4", "call-patch-1"),
            "apply_patch",
            (2, 6),
            &u2,
            json!({ "patch": patch_body }),
        )
        .summary("Update assets.rs, add types.ts, delete legacy-compat.ts")
        .out(TrajectoryPayloadKind::Json, patch_env.to_owned(), false)
        .ok(7)
        .times(t0 + 1_650, Some(t0 + 1_980))
        .build(),
    );

    let failed_out = "error[E0432]: unresolved import `axum::routing::missing`\n --> crates/merry-web/src/server.rs:8:5\n";
    s.register_output("call-fail-1", ToolOutputKind::Text, failed_out.to_owned());
    s.snapshot.upsert_record(
        ToolRec::new(("showcase-t5", "call-fail-1"), "run_process", (2, 8), &u2, parse_json(r#"{"program":"cargo","args":["clippy","--locked","-p","merry-web","--","-D","warnings"]}"#))
            .summary("cargo clippy --locked -p merry-web -- -D warnings")
            .out(TrajectoryPayloadKind::Text, failed_out.to_owned(), false)
            .fail(9, "tool_execution_failed", "command exited with status 101: unresolved import in crates/merry-web/src/server.rs")
            .times(t0 + 2_050, Some(t0 + 3_120)).build(),
    );

    s.system(
        "showcase-lifecycle-1",
        (TrajectoryRecordKind::Lifecycle, "Model retry"),
        (2, 10),
        &u2,
        "Recovered from transient HTTP 503 on provider attempt 1/3 (backoff 500ms)",
        (t0 + 3_200, t0 + 3_700),
    );

    let mut full_log = String::from("running 220 verification checks for merry-web\n");
    for idx in 1..=220 {
        full_log.push_str(&format!(
            "test merry_web::suite::case_{idx:03}_verified_asset_and_api_contract ... ok ({}ms)\n",
            (idx % 9) + 1
        ));
    }
    full_log.push_str(
        "\ntest result: ok. 220 passed; 0 failed; 0 ignored\nEND_OF_FULL_TOOL_OUTPUT_16KB\n",
    );
    let preview_end = full_log
        .char_indices()
        .take_while(|(i, _)| *i < 4096)
        .last()
        .map_or(full_log.len(), |(i, c)| i + c.len_utf8());
    let truncated_preview = full_log[..preview_end].to_owned();
    s.register_output("call-test-full", ToolOutputKind::Text, full_log);
    s.snapshot.upsert_record(
        ToolRec::new(("showcase-t6", "call-test-full"), "run_process", (2, 11), &u2, parse_json(r#"{"program":"cargo","args":["test","--locked","-p","merry-web","--","--nocapture"]}"#))
            .summary("cargo test --locked -p merry-web -- --nocapture")
            .out(TrajectoryPayloadKind::Text, truncated_preview, true).ok(12).times(t0 + 3_800, Some(t0 + 5_450)).build(),
    );

    s.system(
        "showcase-compaction-1",
        (TrajectoryRecordKind::Compaction, "Compaction"),
        (2, 13),
        &u2,
        "Context checkpoint installed: ckpt-001 (18 history items)",
        (t0 + 5_500, t0 + 5_690),
    );
    s.assistant(
        "showcase-a2",
        (2, 14),
        &u2,
        "Dynamic asset pipeline landed and all 220 checks pass after fixing the import.",
        "### Verification Results\n\n- [x] Dynamic embedded asset manifest generated in `build.rs`\n\
         - [x] `cargo clippy` warning resolved\n- [x] Full test output (>16 KiB) preserved via `/output` endpoint\n\n\
         ```bash\ncargo test --locked -p merry-web\n```",
        (t0 + 5_750, t0 + 6_400),
    );

    // Turn 3: Nested JSON subagent delegation + wrap-up.
    let u3 = s.user(
        "showcase-u3",
        (3, 15),
        "Run parallel subagent verification on accessibility and CSP headers.",
        "Delegate accessibility contrast verification and CSP header verification to subagents.",
        (t0 + 7_000, t0 + 7_020),
    );
    let subagent_out = r#"{"results":[{"role":"a11y-auditor","status":"passed","checks":{"wcag_aa_light":true,"wcag_aa_dark":true,"keyboard_nav":true}},{"role":"security-auditor","status":"passed","checks":{"csp_no_unsafe_eval":true,"nosniff":true,"loopback_only":true}}],"elapsed_ms":842}"#;
    s.register_output(
        "call-subagent-1",
        ToolOutputKind::Json,
        subagent_out.to_owned(),
    );
    s.snapshot.upsert_record(
        ToolRec::new(("showcase-t7", "call-subagent-1"), "spawn_subagents", (3, 16), &u3, parse_json(r#"{"tasks":[{"role":"a11y-auditor","prompt":"Verify light & dark contrast ratios >= 4.5:1."},{"role":"security-auditor","prompt":"Verify strict CSP and path traversal defenses."}]}"#))
            .summary("2 subagents: a11y-auditor, security-auditor")
            .out(TrajectoryPayloadKind::Json, subagent_out.to_owned(), false).ok(17).times(t0 + 7_100, Some(t0 + 7_942)).build(),
    );
    s.assistant(
        "showcase-a3",
        (3, 18),
        &u3,
        "All accessibility and CSP security checks passed; ready for review.",
        "Both `a11y-auditor` and `security-auditor` passed with zero findings. Ready to merge.",
        (t0 + 8_000, t0 + 8_420),
    );
    s.finish(18, true, Vec::new())
}

fn build_live_session() -> SessionFixture {
    let mut s = SessionBuilder::new("sess-live");
    let t0 = 1_740_000_100_000u64;

    let u1 = s.user(
        "live-u1",
        (1, 1),
        "Stream live workspace diagnostics and verify SSE follow",
        "Run live workspace diagnostics and stream updates so we can verify auto-follow and unread indicators.",
        (t0, t0 + 30),
    );
    let t1_args = parse_json(r#"{"program":"cargo","args":["check","--locked","-p","merry-web"]}"#);
    s.snapshot.upsert_record(
        ToolRec::new(
            ("live-t1", "call-live-1"),
            "run_process",
            (1, 2),
            &u1,
            t1_args.clone(),
        )
        .summary("cargo check --locked -p merry-web")
        .times(t0 + 100, None)
        .build(),
    );

    let t1_out = r#"{"status":"ok","warnings":0,"duration_ms":480}"#;
    let index_html = "<!doctype html>\n<html lang=\"en\"><body><div id=\"app\"></div><script type=\"module\" src=\"/assets/app.js\"></script></body></html>\n";
    let search_none = r#"{"matches":[],"total":0}"#;
    s.register_output("call-live-1", ToolOutputKind::Json, t1_out.to_owned());
    s.register_output("call-live-2a", ToolOutputKind::Text, index_html.to_owned());
    s.register_output("call-live-2b", ToolOutputKind::Json, search_none.to_owned());

    let u2 = rec_id("live-u2");
    let t2a_args = parse_json(r#"{"path":"web/index.html"}"#);
    let t2b_args = parse_json(r#"{"pattern":"onclick=","path":"web/src"}"#);
    let upsert = |rev, seq, rec| TrajectoryEvent::RecordUpsert {
        revision: rev,
        latest_sequence: seq,
        record: Box::new(rec),
    };
    let live_events = vec![
        upsert(
            2,
            3,
            ToolRec::new(
                ("live-t1", "call-live-1"),
                "run_process",
                (1, 2),
                &u1,
                t1_args,
            )
            .summary("cargo check --locked -p merry-web")
            .out(TrajectoryPayloadKind::Json, t1_out.to_owned(), false)
            .ok(3)
            .times(t0 + 100, Some(t0 + 580))
            .build(),
        ),
        upsert(
            3,
            4,
            msg_rec(
                "live-a1",
                TrajectoryLane::Model,
                (1, 4),
                Some(&u1),
                (
                    "Workspace check succeeded with zero warnings.",
                    "Initial `cargo check` passed with **0 warnings**. Proceeding to Turn 2 checks.",
                ),
                (t0 + 620, t0 + 910),
            ),
        ),
        upsert(
            4,
            5,
            msg_rec(
                "live-u2",
                TrajectoryLane::Input,
                (2, 5),
                None,
                (
                    "Inspect web/index.html and search for inline scripts",
                    "Inspect `web/index.html` and search `web/src` to confirm zero inline event handlers.",
                ),
                (t0 + 1_100, t0 + 1_120),
            ),
        ),
        upsert(
            5,
            6,
            ToolRec::new(
                ("live-t2a", "call-live-2a"),
                "read_file",
                (2, 6),
                &u2,
                t2a_args.clone(),
            )
            .summary("web/index.html")
            .order(0)
            .times(t0 + 1_200, None)
            .build(),
        ),
        upsert(
            6,
            6,
            ToolRec::new(
                ("live-t2b", "call-live-2b"),
                "search_files",
                (2, 6),
                &u2,
                t2b_args.clone(),
            )
            .summary("search_files(\"onclick=\")")
            .order(1)
            .times(t0 + 1_205, None)
            .build(),
        ),
        upsert(
            7,
            7,
            ToolRec::new(
                ("live-t2a", "call-live-2a"),
                "read_file",
                (2, 6),
                &u2,
                t2a_args,
            )
            .summary("web/index.html")
            .order(0)
            .out(TrajectoryPayloadKind::Text, index_html.to_owned(), false)
            .ok(7)
            .times(t0 + 1_200, Some(t0 + 1_410))
            .build(),
        ),
        upsert(
            8,
            8,
            ToolRec::new(
                ("live-t2b", "call-live-2b"),
                "search_files",
                (2, 6),
                &u2,
                t2b_args,
            )
            .summary("search_files(\"onclick=\")")
            .order(1)
            .out(TrajectoryPayloadKind::Json, search_none.to_owned(), false)
            .ok(8)
            .times(t0 + 1_205, Some(t0 + 1_450))
            .build(),
        ),
        upsert(
            9,
            9,
            msg_rec(
                "live-a2",
                TrajectoryLane::Model,
                (2, 9),
                Some(&u2),
                (
                    "Confirmed strict CSP compliance; closing live session.",
                    "Verified `web/index.html` uses an external ES module and zero inline `onclick=` handlers exist.",
                ),
                (t0 + 1_500, t0 + 1_820),
            ),
        ),
        TrajectoryEvent::SessionClosed {
            revision: 10,
            latest_sequence: 9,
        },
    ];
    s.finish(2, false, live_events)
}

fn build_large_session() -> SessionFixture {
    let mut s = SessionBuilder::new("sess-large");
    let mut seq = 0u64;
    let mut now_ms = 1_740_001_000_000u64;

    for turn in 1u64..=25 {
        seq += 1;
        let user_id = s.user(
            &format!("large-t{turn:02}-u"),
            (turn, seq),
            &format!("Turn {turn}: Inspect module group {turn:02} and verify invariants"),
            &format!("Turn {turn}: Inspect `crates/module_{turn:02}`, run batch checks, and record findings."),
            (now_ms, now_ms + 25),
        );
        now_ms += 60;

        // 7 parallel batches x 3 tool calls = 21 tool calls/turn (625 records across 25 turns).
        for batch in 0u32..7 {
            seq += 1;
            let batch_seq = seq;
            for slot in 0u32..3 {
                let idx = batch * 3 + slot;
                let rid = format!("large-t{turn:02}-tool-{idx:02}");
                let cid = format!("call-large-{turn:02}-{idx:02}");
                let is_failed = turn % 5 == 0 && batch == 6 && slot == 2;
                let (tool, args, summary, kind, out_body) = match (idx % 4, is_failed) {
                    (_, true) => ("run_process", json!({ "program": "cargo", "args": ["test", format!("module_{turn:02}")] }), format!("cargo test module_{turn:02} (failed)"), TrajectoryPayloadKind::Text, format!("assertion failed in module_{turn:02}::test_case_{idx}")),
                    (0, false) => ("search_files", json!({ "pattern": format!("fn check_{turn:02}"), "path": "crates" }), format!("search_files(\"fn check_{turn:02}\")"), TrajectoryPayloadKind::Json, json!({ "matches": idx + 1, "turn": turn }).to_string()),
                    (1, false) => ("read_file", json!({ "path": format!("crates/module_{turn:02}/src/part_{slot}.rs") }), format!("crates/module_{turn:02}/src/part_{slot}.rs"), TrajectoryPayloadKind::Text, format!("// module_{turn:02} part_{slot}\npub fn ok() -> bool {{ true }}\n")),
                    (2, false) => ("run_process", json!({ "program": "cargo", "args": ["check", "-p", format!("pkg-{turn:02}")] }), format!("cargo check -p pkg-{turn:02}"), TrajectoryPayloadKind::Text, format!("Finished dev check for pkg-{turn:02} in 0.14s\n")),
                    _ => ("apply_patch", json!({ "patch": format!("*** Begin Patch\n*** Update File: crates/module_{turn:02}/src/lib.rs\n@@\n-pub const V: u32 = {turn};\n+pub const V: u32 = {};\n*** End Patch", turn + 1) }), format!("Update module_{turn:02}/src/lib.rs"), TrajectoryPayloadKind::Json, json!({ "ok": true, "changes": [{ "path": format!("crates/module_{turn:02}/src/lib.rs"), "action": "update", "added": 1, "removed": 1 }] }).to_string()),
                };

                if batch == 0 && slot == 0 {
                    let out_kind = if kind == TrajectoryPayloadKind::Json {
                        ToolOutputKind::Json
                    } else {
                        ToolOutputKind::Text
                    };
                    s.register_output(&cid, out_kind, out_body.clone());
                }

                let start = now_ms + u64::from(slot) * 10;
                let end = now_ms + 45 + u64::from(slot) * 30 + u64::from(batch) * 10;
                let b = ToolRec::new((&rid, &cid), tool, (turn, batch_seq), &user_id, args)
                    .summary(summary)
                    .order(slot)
                    .out(kind, out_body, false)
                    .times(start, Some(end));
                let rec = if is_failed {
                    b.fail(
                        batch_seq + 1,
                        "tool_execution_failed",
                        &format!("module_{turn:02} check exited with code 101"),
                    )
                    .build()
                } else {
                    b.ok(batch_seq + 1).build()
                };
                s.snapshot.upsert_record(rec);
            }
            seq += 1;
            now_ms += 180;
        }

        seq += 1;
        s.assistant(
            &format!("large-t{turn:02}-a1"),
            (turn, seq),
            &user_id,
            &format!("Turn {turn}: completed 7 parallel tool batches"),
            &format!("Completed 21 tool calls for module group `{turn:02}`."),
            (now_ms, now_ms + 90),
        );
        now_ms += 110;

        seq += 1;
        let is_ckpt = turn % 8 == 0;
        s.system(
            &format!("large-t{turn:02}-sys"),
            if is_ckpt {
                (TrajectoryRecordKind::Compaction, "Compaction")
            } else {
                (TrajectoryRecordKind::Lifecycle, "Step checkpoint")
            },
            (turn, seq),
            &user_id,
            &if is_ckpt {
                format!(
                    "Context checkpoint installed: ckpt-{turn:02} ({} history items)",
                    turn * 25
                )
            } else {
                format!("Turn {turn} step lifecycle verified")
            },
            (now_ms, now_ms + 40),
        );
        now_ms += 60;

        seq += 1;
        s.assistant(
            &format!("large-t{turn:02}-a2"),
            (turn, seq),
            &user_id,
            &format!("Turn {turn} finished cleanly."),
            &format!("Turn {turn} summary: verified all targets across module group `{turn:02}`."),
            (now_ms, now_ms + 120),
        );
        now_ms += 200;
    }

    s.finish(seq, true, Vec::new())
}
