use crate::{AgentFixture, SessionBuilder, ToolRec};
use merry_core::{
    ModelUsage, SessionId, SubagentId, SubagentStatus, ToolOutputKind, TrajectoryPayloadKind,
};
use merry_web::{WebAgentNode, WebAgentTree, WebAgentUsage};
use serde_json::json;
use std::collections::BTreeMap;

pub(crate) fn build_showcase_agents(t0: u64) -> (WebAgentTree, BTreeMap<String, AgentFixture>) {
    let id1 = SubagentId::new("agent-1").expect("valid id");
    let id1_1 = SubagentId::new("agent-1.1").expect("valid id");
    let id2 = SubagentId::new("agent-2").expect("valid id");
    let id3 = SubagentId::new("agent-3").expect("valid id");

    let mut agents = BTreeMap::new();
    agents.insert("agent-1".to_owned(), build_agent_1(t0 + 7_150));
    agents.insert("agent-1.1".to_owned(), build_agent_1_1(t0 + 7_520));
    agents.insert("agent-2".to_owned(), build_agent_2(t0 + 7_180));
    agents.insert("agent-3".to_owned(), build_agent_3(t0 + 7_220));

    let tree = WebAgentTree::new(
        SessionId::new("sess-showcase").expect("valid session id"),
        vec![
            WebAgentNode {
                agent_id: id1.clone(),
                parent_agent_id: None,
                depth: 1,
                display_name: Some("researcher".to_owned()),
                role: Some("explore".to_owned()),
                model: Some("gpt-5.4-mini".to_owned()),
                status: SubagentStatus::Completed,
                summary: "Audited route boundaries and coordinated nested CSP auditor agent-1.1."
                    .to_owned(),
                turns_used: 3,
                tool_calls: 3,
                failed_tool_calls: 0,
                elapsed_ms: 1_740,
                active_children: 0,
                changed_paths: Vec::new(),
                usage: Some(WebAgentUsage::from(ModelUsage::with_details(
                    4_200,
                    Some(1_600),
                    890,
                    Some(310),
                    5_090,
                ))),
                diagnostic: None,
                children: vec![WebAgentNode {
                    agent_id: id1_1,
                    parent_agent_id: Some(id1),
                    depth: 2,
                    display_name: Some("auditor".to_owned()),
                    role: Some("review".to_owned()),
                    model: Some("gpt-5.4-mini".to_owned()),
                    status: SubagentStatus::Completed,
                    summary: "Verified strict CSP headers and traversal rejection rules."
                        .to_owned(),
                    turns_used: 2,
                    tool_calls: 2,
                    failed_tool_calls: 0,
                    elapsed_ms: 680,
                    active_children: 0,
                    changed_paths: Vec::new(),
                    usage: Some(WebAgentUsage::from(ModelUsage::with_details(
                        1_950,
                        Some(640),
                        410,
                        None,
                        2_360,
                    ))),
                    diagnostic: None,
                    children: Vec::new(),
                }],
            },
            WebAgentNode {
                agent_id: id2,
                parent_agent_id: None,
                depth: 1,
                display_name: Some("implementer".to_owned()),
                role: Some("coder".to_owned()),
                model: Some("gpt-5.4".to_owned()),
                status: SubagentStatus::Completed,
                summary:
                    "Added agent tree & trajectory endpoints with strict parse_agent_id validation."
                        .to_owned(),
                turns_used: 4,
                tool_calls: 3,
                failed_tool_calls: 0,
                elapsed_ms: 3_020,
                active_children: 0,
                changed_paths: vec![
                    "crates/merry-web/src/backend.rs".to_owned(),
                    "crates/merry-web/src/server.rs".to_owned(),
                ],
                usage: Some(WebAgentUsage::from(ModelUsage::with_details(
                    7_840,
                    Some(3_100),
                    1_920,
                    Some(640),
                    9_760,
                ))),
                diagnostic: None,
                children: Vec::new(),
            },
            WebAgentNode {
                agent_id: id3,
                parent_agent_id: None,
                depth: 1,
                display_name: Some("verifier".to_owned()),
                role: Some("review".to_owned()),
                model: Some("gpt-5.4-mini".to_owned()),
                status: SubagentStatus::Completed,
                summary:
                    "Recovered from initial clippy error; clippy and dependency_boundary pass."
                        .to_owned(),
                turns_used: 3,
                tool_calls: 3,
                failed_tool_calls: 1,
                elapsed_ms: 5_340,
                active_children: 0,
                changed_paths: Vec::new(),
                usage: Some(WebAgentUsage::from(ModelUsage::with_details(
                    5_120,
                    Some(2_048),
                    980,
                    Some(290),
                    6_100,
                ))),
                diagnostic: None,
                children: Vec::new(),
            },
        ],
    );

    (tree, agents)
}

fn build_agent_1(t0: u64) -> AgentFixture {
    let mut s = SessionBuilder::new("agent-1");
    let u1 = s.user(
        "a1-u1",
        (1, 1),
        "Audit route security boundaries and delegate CSP audit.",
        "Audit route security boundaries in `crates/merry-web` and spawn a focused auditor child for CSP/path-traversal checks.",
        (t0, t0 + 20),
    );
    let rg_out = r#"{"matches":[{"path":"crates/merry-web/src/server.rs","line":195,"text":"pub(crate) fn router"}],"total":1}"#;
    s.register_output("a1-call-search", ToolOutputKind::Json, rg_out.to_owned());
    s.snapshot.upsert_record(
        ToolRec::new(
            ("a1-t1", "a1-call-search"),
            "search_files",
            (1, 2),
            &u1,
            json!({ "pattern": "app_shell|static_asset", "path": "crates/merry-web/src" }),
        )
        .summary("search_files(\"app_shell|static_asset\")")
        .out(TrajectoryPayloadKind::Json, rg_out.to_owned(), false)
        .ok(3)
        .times(t0 + 60, Some(t0 + 240))
        .build(),
    );

    let nested_spawn_args = json!({
        "tasks": [
            {
                "name": "auditor",
                "role": "review",
                "task": "Verify CSP headers, nosniff, and path traversal defenses in crates/merry-web/src/assets.rs.",
                "working_dir": "crates/merry-web"
            }
        ],
        "wait": "all"
    });
    let nested_spawn_out = json!({
        "spawned": [
            { "agent_id": "agent-1.1", "name": "auditor", "role": "review", "status": "running" }
        ],
        "rejected": [],
        "wait_result": {
            "terminal": true,
            "timed_out": false,
            "agents": [
                {
                    "agent_id": "agent-1.1",
                    "name": "auditor",
                    "role": "review",
                    "status": "completed",
                    "conclusion": "Confirmed strict CSP (script-src 'self', connect-src 'self'), nosniff, and traversal rejection."
                }
            ]
        }
    })
    .to_string();
    s.register_output(
        "a1-call-spawn",
        ToolOutputKind::Json,
        nested_spawn_out.clone(),
    );
    s.snapshot.upsert_record(
        ToolRec::new(
            ("a1-t2", "a1-call-spawn"),
            "spawn_subagents",
            (1, 4),
            &u1,
            nested_spawn_args,
        )
        .summary("spawn nested auditor agent-1.1 (wait=all)")
        .out(TrajectoryPayloadKind::Json, nested_spawn_out, false)
        .ok(5)
        .times(t0 + 340, Some(t0 + 1_120))
        .build(),
    );

    s.assistant(
        "a1-a1",
        (1, 6),
        &u1,
        "Route boundaries verified with nested auditor sign-off.",
        "Audited `crates/merry-web/src/server.rs` and confirmed with nested child `agent-1.1` (`auditor`) that CSP, `nosniff`, and traversal defenses hold.",
        (t0 + 1_200, t0 + 1_680),
    );
    s.finish_agent(6, true)
}

fn build_agent_1_1(t0: u64) -> AgentFixture {
    let mut s = SessionBuilder::new("agent-1.1");
    let u1 = s.user(
        "a11-u1",
        (1, 1),
        "Verify CSP headers and path traversal defenses in assets.rs.",
        "Verify CSP headers, `X-Content-Type-Options: nosniff`, and path-traversal rejection in `crates/merry-web/src/assets.rs`.",
        (t0, t0 + 15),
    );
    let assets_src = "const CSP: &str = \"default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'\";\n";
    s.register_output("a11-call-read", ToolOutputKind::Text, assets_src.to_owned());
    s.snapshot.upsert_record(
        ToolRec::new(
            ("a11-t1", "a11-call-read"),
            "read_file",
            (1, 2),
            &u1,
            json!({ "path": "crates/merry-web/src/assets.rs", "start_line": 1, "end_line": 45 }),
        )
        .summary("crates/merry-web/src/assets.rs")
        .out(TrajectoryPayloadKind::Text, assets_src.to_owned(), false)
        .ok(3)
        .times(t0 + 50, Some(t0 + 260))
        .build(),
    );

    let grep_out = r#"{"matches":[],"total":0}"#;
    s.register_output("a11-call-grep", ToolOutputKind::Json, grep_out.to_owned());
    s.snapshot.upsert_record(
        ToolRec::new(
            ("a11-t2", "a11-call-grep"),
            "search_files",
            (1, 4),
            &u1,
            json!({ "pattern": "unsafe-inline|unsafe-eval", "path": "crates/merry-web" }),
        )
        .summary("search_files(\"unsafe-inline|unsafe-eval\") -> 0 matches")
        .out(TrajectoryPayloadKind::Json, grep_out.to_owned(), false)
        .ok(5)
        .times(t0 + 290, Some(t0 + 470))
        .build(),
    );

    s.assistant(
        "a11-a1",
        (1, 6),
        &u1,
        "Zero CSP or path-traversal findings.",
        "Confirmed strict CSP with zero `unsafe-inline`/`unsafe-eval` directives and clean segment validation in `assets.rs`.",
        (t0 + 500, t0 + 680),
    );
    s.finish_agent(6, true)
}

fn build_agent_2(t0: u64) -> AgentFixture {
    let mut s = SessionBuilder::new("agent-2");
    let u1 = s.user(
        "a2-u1",
        (1, 1),
        "Implement /agents tree and per-agent trajectory endpoints.",
        "Implement `/api/v1/sessions/{session_id}/agents` and per-agent trajectory, SSE, and tool-output endpoints in `crates/merry-web`.",
        (t0, t0 + 20),
    );
    let patch_1 = "*** Begin Patch\n*** Update File: crates/merry-web/src/backend.rs\n@@\n+pub struct WebAgentTree { ... }\n+pub struct WebAgentNode { ... }\n*** End Patch";
    let patch_out = r#"{"ok":true,"summary":"Updated crates/merry-web/src/backend.rs (+96 / -2)"}"#;
    s.register_output("a2-call-patch1", ToolOutputKind::Json, patch_out.to_owned());
    s.snapshot.upsert_record(
        ToolRec::new(
            ("a2-t1", "a2-call-patch1"),
            "apply_patch",
            (1, 2),
            &u1,
            json!({ "patch": patch_1 }),
        )
        .summary("Add WebAgentTree & WebAgentNode to backend.rs")
        .out(TrajectoryPayloadKind::Json, patch_out.to_owned(), false)
        .ok(3)
        .times(t0 + 180, Some(t0 + 940))
        .build(),
    );

    let u2 = s.user(
        "a2-u2",
        (2, 4),
        "Parent steer: harden parse_agent_id validation",
        "Ensure parse_agent_id rejects leading/trailing dots and '..' while permitting nested IDs like agent-1.1.",
        (t0 + 1_820, t0 + 1_830),
    );
    let patch_2 = "*** Begin Patch\n*** Update File: crates/merry-web/src/server.rs\n@@\n+fn parse_agent_id(raw: String) -> Result<SubagentId, ApiError> {\n+    if raw.starts_with('.') || raw.ends_with('.') || raw.contains(\"..\") {\n+        return Err(ApiError::InvalidAgentId);\n+    }\n+    SubagentId::new(&raw).map_err(|_| ApiError::InvalidAgentId)\n+}\n*** End Patch";
    let patch2_out = r#"{"ok":true,"summary":"Updated crates/merry-web/src/server.rs (+24 / -1)"}"#;
    s.register_output(
        "a2-call-patch2",
        ToolOutputKind::Json,
        patch2_out.to_owned(),
    );
    s.snapshot.upsert_record(
        ToolRec::new(
            ("a2-t2", "a2-call-patch2"),
            "apply_patch",
            (2, 5),
            &u2,
            json!({ "patch": patch_2 }),
        )
        .summary("Add strict parse_agent_id validation in server.rs")
        .out(TrajectoryPayloadKind::Json, patch2_out.to_owned(), false)
        .ok(6)
        .times(t0 + 1_880, Some(t0 + 2_250))
        .build(),
    );

    let test_out = "running 10 tests\ntest server::tests::agent_tree_and_nested_agent_endpoints_serve_and_validate_ids ... ok\ntest result: ok. 10 passed; 0 failed\n";
    s.register_output("a2-call-test", ToolOutputKind::Text, test_out.to_owned());
    s.snapshot.upsert_record(
        ToolRec::new(
            ("a2-t3", "a2-call-test"),
            "run_process",
            (2, 7),
            &u2,
            json!({ "program": "cargo", "args": ["test", "--locked", "-p", "merry-web"] }),
        )
        .summary("cargo test --locked -p merry-web")
        .out(TrajectoryPayloadKind::Text, test_out.to_owned(), false)
        .ok(8)
        .times(t0 + 2_300, Some(t0 + 2_820))
        .build(),
    );

    s.assistant(
        "a2-a1",
        (2, 9),
        &u2,
        "Agent-tree API and parse_agent_id tests passing.",
        "Implemented `WebAgentTree`, `WebAgentNode`, 4 agent routes, and hardened `parse_agent_id`; `cargo test -p merry-web` passed.",
        (t0 + 2_860, t0 + 3_020),
    );
    s.finish_agent(9, true)
}

fn build_agent_3(t0: u64) -> AgentFixture {
    let mut s = SessionBuilder::new("agent-3");
    let u1 = s.user(
        "a3-u1",
        (1, 1),
        "Run clippy, merry-web tests, and dependency_boundary checks.",
        "Verify `crates/merry-web` compiles cleanly with `-D warnings` and passes `dependency_boundary`.",
        (t0, t0 + 20),
    );
    let fail_out = "error: unused import: `StatusCode`\n --> crates/merry-web/src/server.rs:7:32\n  = note: `-D warnings` implied by `-D warnings`\n";
    s.register_output(
        "a3-call-clippy-fail",
        ToolOutputKind::Text,
        fail_out.to_owned(),
    );
    s.snapshot.upsert_record(
        ToolRec::new(
            ("a3-t1", "a3-call-clippy-fail"),
            "run_process",
            (1, 2),
            &u1,
            json!({ "program": "cargo", "args": ["clippy", "--locked", "-p", "merry-web", "--all-targets", "--", "-D", "warnings"] }),
        )
        .summary("cargo clippy --locked -p merry-web --all-targets -- -D warnings")
        .out(TrajectoryPayloadKind::Text, fail_out.to_owned(), false)
        .fail(
            3,
            "tool_execution_failed",
            "clippy exited with status 101: unused import in server.rs",
        )
        .times(t0 + 200, Some(t0 + 1_900))
        .build(),
    );

    let u2 = s.user(
        "a3-u2",
        (2, 4),
        "Parent wake: re-run clippy and dependency_boundary",
        "Re-run clippy and dependency_boundary now that implementer updated server.rs.",
        (t0 + 3_800, t0 + 3_815),
    );
    let mut full_clippy = String::from("Checking merry-web v0.2.1\n");
    for i in 1..=90 {
        full_clippy.push_str(&format!(
            "verified lint target check_{i:02}: clean (0 warnings)\n"
        ));
    }
    full_clippy.push_str("Finished `dev` profile [unoptimized + debuginfo] target(s) in 1.12s\n");
    let clippy_preview = crate::truncate_utf8_preview(&full_clippy, 4096);
    s.register_output("a3-call-clippy-ok", ToolOutputKind::Text, full_clippy);
    s.snapshot.upsert_record(
        ToolRec::new(
            ("a3-t2", "a3-call-clippy-ok"),
            "run_process",
            (2, 5),
            &u2,
            json!({ "program": "cargo", "args": ["clippy", "--locked", "-p", "merry-web", "--all-targets", "--", "-D", "warnings"] }),
        )
        .summary("cargo clippy --locked -p merry-web --all-targets -- -D warnings")
        .out(TrajectoryPayloadKind::Text, clippy_preview, true)
        .ok(6)
        .times(t0 + 3_860, Some(t0 + 4_620))
        .build(),
    );

    let boundary_out = "running 1 test\ntest workspace_dependency_boundaries_and_lower_triangular_layer_order ... ok\ntest result: ok. 1 passed; 0 failed\n";
    s.register_output(
        "a3-call-boundary",
        ToolOutputKind::Text,
        boundary_out.to_owned(),
    );
    s.snapshot.upsert_record(
        ToolRec::new(
            ("a3-t3", "a3-call-boundary"),
            "run_process",
            (2, 7),
            &u2,
            json!({ "program": "cargo", "args": ["test", "--locked", "-p", "merry-cli", "--test", "dependency_boundary"] }),
        )
        .summary("cargo test --locked -p merry-cli --test dependency_boundary")
        .out(TrajectoryPayloadKind::Text, boundary_out.to_owned(), false)
        .ok(8)
        .times(t0 + 4_660, Some(t0 + 5_100))
        .build(),
    );

    s.assistant(
        "a3-a1",
        (2, 9),
        &u2,
        "Clippy and dependency_boundary checks pass cleanly.",
        "Recovered from the initial clippy error after wake; `cargo clippy --all-targets -- -D warnings` and `dependency_boundary` both pass.",
        (t0 + 5_140, t0 + 5_340),
    );
    s.finish_agent(9, true)
}
