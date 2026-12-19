use crate::tui::{
    keymap::Keymap,
    projector::TuiProjector,
    render::{render_to_buffer, render_to_text},
    state::{TimelineItem, TuiState},
    tests::{find_cell_color, pending_batch, pending_call, pending_call_with_args, source},
    theme::TuiTheme,
};
use merry::events::{ErrorInfo, RuntimeEvent, ToolCallId, ToolCallResult, ToolOutput};
use merry::tools::APPLY_PATCH_TOOL;
use serde_json::json;

#[test]
fn projector_keeps_successful_non_patch_tool_compact_and_expands_patch_tool() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call("call-read", "read_file"),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new("call-read").unwrap()),
            output: Some(ToolOutput::Text {
                text: "file contents".to_owned(),
            }),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call("call-patch", APPLY_PATCH_TOOL),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new("call-patch").unwrap()),
            output: Some(ToolOutput::Text {
                text: "--- a/src/lib.rs\n+++ b/src/lib.rs\n+new line".to_owned(),
            }),
            source: source(),
        },
        &mut state,
    );

    assert_eq!(state.timeline().len(), 2);
    let collapsed = render_to_text(&state, 120, 24);
    assert!(collapsed.contains("Read    read_file"), "{collapsed}");
    assert!(collapsed.contains('▸'), "{collapsed}");
    assert!(!collapsed.contains("file contents"), "{collapsed}");
    state.toggle_command_expanded(0);
    let rendered = render_to_text(&state, 120, 24);
    assert!(rendered.contains("file contents"));
    assert!(matches!(state.timeline()[1], TimelineItem::Expanded { .. }));
}

#[test]
fn projector_shows_the_specific_schema_violation_for_failed_tool_input() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call("call-read-plan", "read_plan"),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::failed(
                ToolCallId::new("call-read-plan").unwrap(),
                ErrorInfo::new(
                    "tool_input_schema_invalid",
                    "tool arguments did not match the registered input schema",
                )
                .unwrap(),
            ),
            output: Some(ToolOutput::Json {
                json: json!({
                    "ok": false,
                    "tool": "read_plan",
                    "error": {
                        "code": "tool_input_schema_invalid",
                        "message": "tool arguments did not match the registered input schema",
                        "violations": [{
                            "path": "$",
                            "schema_path": "/additionalProperties",
                            "message": "Additional properties are not allowed ('include_leases' was unexpected)"
                        }]
                    },
                    "retry": {
                        "instruction": "Remove unsupported fields and call read_plan again."
                    }
                })
                .to_string(),
            }),
            source: source(),
        },
        &mut state,
    );

    let TimelineItem::Diagnostic { title, body } =
        state.timeline().last().expect("failed tool exists")
    else {
        panic!("schema failure should replace the pending row with a diagnostic");
    };
    assert_eq!(title, "Plan read active plan -> failed");
    assert!(body.contains("include_leases"));
    assert!(body.contains("Remove unsupported fields"));
}

#[test]
fn projector_describes_runtime_control_tools() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "call-subagents",
                "spawn_subagents",
                json!({
                    "tasks": [
                        {"task": "inspect runtime"},
                        {"task": "inspect TUI"}
                    ],
                    "wait": "all"
                }),
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "call-wait",
                "wait_subagents",
                json!({"agent_ids": ["a1", "a2"], "mode": "all", "timeout_secs": 30}),
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "call-cancel",
                "cancel_subagents",
                json!({"agent_ids": ["a1", "a2"]}),
            ),
            source: source(),
        },
        &mut state,
    );

    assert_eq!(state.timeline().len(), 2);
    let TimelineItem::SubagentCrew(crew) = &state.timeline()[0] else {
        panic!(
            "spawn_subagents should project into SubagentCrew, got {:?}",
            state.timeline()[0]
        );
    };
    assert_eq!(crew.pending_labels.len(), 2);
    let TimelineItem::ToolRunning {
        title,
        detail,
        expanded,
        ..
    } = &state.timeline()[1]
    else {
        panic!(
            "cancel_subagents should remain ToolRunning while wait_subagents is silently absorbed, got {:?}",
            state.timeline()[1]
        );
    };
    assert!(!expanded, "active tools start collapsed");
    assert_eq!(
        (title.as_str(), detail.as_str()),
        ("Cancelled", "cancel_subagents agent_ids=[\"a1\",\"a2\"]")
    );
}

#[test]
fn projector_keeps_the_real_name_for_unknown_tools() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "call-custom",
                "custom_lookup",
                json!({"source": "docs", "limit": 2}),
            ),
            source: source(),
        },
        &mut state,
    );

    assert_eq!(state.timeline().len(), 1);
    let TimelineItem::ToolRunning {
        title,
        detail,
        expanded,
        ..
    } = &state.timeline()[0]
    else {
        panic!("unknown active tool should render as ToolRunning");
    };
    assert_eq!(title, "Tool");
    assert_eq!(detail, "custom_lookup limit=2 source=docs");
    assert!(!expanded);
}

#[test]
fn projector_renders_generic_tool_arguments_and_completed_result() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "call-custom",
                "custom_lookup",
                json!({"source": "docs", "limit": 2}),
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new("call-custom").unwrap()),
            output: Some(ToolOutput::Text {
                text: "2 matching documents".to_owned(),
            }),
            source: source(),
        },
        &mut state,
    );

    let TimelineItem::Expanded {
        title,
        body,
        expanded,
    } = &state.timeline()[0]
    else {
        panic!("generic tool result should replace its pending row");
    };
    assert!(!expanded, "finished generic tool should start collapsed");
    assert!(title.contains("custom_lookup"));
    assert!(title.contains("source=docs"));
    assert!(title.contains("limit=2"));
    assert!(body.contains("2 matching documents"));
}

#[test]
fn projector_expands_tool_batches_in_model_order() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::ToolCallBatchStarted {
            batch: pending_batch(
                "batch-1",
                vec![
                    pending_call_with_args("call-first", "read_file", json!({"path": "first.rs"})),
                    pending_call_with_args(
                        "call-second",
                        "run_process",
                        json!({"command": "rg --files", "cwd": "src"}),
                    ),
                ],
            ),
            source: source(),
        },
        &mut state,
    );

    assert_eq!(state.timeline().len(), 1);
    let TimelineItem::ToolBatch(batch) = &state.timeline()[0] else {
        panic!("2-call batch should project into TimelineItem::ToolBatch");
    };
    assert_eq!(batch.children.len(), 2);
    let rendered = render_to_text(&state, 120, 24);
    let read_position = rendered.find("first.rs").expect("read call is visible");
    let process_position = rendered
        .find("rg --files")
        .expect("process call is visible");
    assert!(read_position < process_position, "{rendered}");
    assert!(
        rendered.contains("rg --files") && rendered.contains("in src"),
        "{rendered}"
    );
    assert!(!rendered.contains("Run "));
}

#[test]
fn renderer_shows_tool_result_preview_below_tool_call() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.push_timeline_item(TimelineItem::Expanded {
        title: "Tool custom_lookup source=docs limit=2 -> succeeded".to_owned(),
        body: "2 matching documents".to_owned(),
        expanded: true,
    });

    let rendered = render_to_text(&state, 120, 24);

    assert!(rendered.contains("custom_lookup"));
    assert!(rendered.contains("source=docs"));
    assert!(rendered.contains("2 matching documents"));
}

#[test]
fn renderer_limits_tool_result_preview_to_five_lines() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.push_timeline_item(TimelineItem::Expanded {
        title: "Tool custom_lookup source=docs -> succeeded".to_owned(),
        body:
            "first result\nsecond result\nthird result\nfourth result\nfifth result\nsixth result"
                .to_owned(),
        expanded: true,
    });

    let rendered = render_to_text(&state, 120, 24);

    assert!(rendered.contains("first result"));
    assert!(rendered.contains("second result"));
    assert!(rendered.contains("third result"));
    assert!(rendered.contains("fourth result"));
    assert!(rendered.contains("fifth result"));
    assert!(!rendered.contains("sixth result"));
}

#[test]
fn projector_renders_mcp_tools_with_server_and_tool_label() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "call-mcp-search",
                "mcp_openaiDeveloperDocs_search_openai_docs",
                json!({ "query": "Responses API streaming" }),
            ),
            source: source(),
        },
        &mut state,
    );

    assert_eq!(state.timeline().len(), 1);
    let TimelineItem::ToolRunning {
        title,
        detail,
        expanded,
        ..
    } = &state.timeline()[0]
    else {
        panic!("MCP tool call should render as an active ToolRunning line");
    };
    assert_eq!(title, "MCP");
    assert_eq!(
        detail,
        "openaiDeveloperDocs · search_openai_docs  \"Responses API streaming\""
    );
    assert!(!expanded);
}

#[test]
fn projector_renders_dynamic_mcp_meta_tools_with_target_details() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "call-mcp-meta-search",
                merry::mcp::MCP_SEARCH_TOOL,
                json!({ "query": "responses api", "server": "docs", "refresh": true }),
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "call-mcp-meta-call",
                merry::mcp::MCP_CALL_TOOL,
                json!({
                    "server": "openaiDeveloperDocs",
                    "tool": "search_openai_docs",
                    "arguments": { "query": "Responses API streaming" }
                }),
            ),
            source: source(),
        },
        &mut state,
    );

    assert_eq!(state.timeline().len(), 2);
    let TimelineItem::ToolRunning { title, detail, .. } = &state.timeline()[0] else {
        panic!("mcp_search should render as ToolRunning");
    };
    assert_eq!(title, "MCP");
    assert_eq!(detail, "refreshing docs · \"responses api\"");

    let TimelineItem::ToolRunning { title, detail, .. } = &state.timeline()[1] else {
        panic!("mcp_call should render as ToolRunning");
    };
    assert_eq!(title, "MCP");
    assert_eq!(
        detail,
        "openaiDeveloperDocs · search_openai_docs  \"Responses API streaming\""
    );

    // Finish both MCP calls and verify clean single-line folding, no `-> succeeded`,
    // no raw JSON dumps, and semantic styling.
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(
                ToolCallId::new("call-mcp-meta-search").expect("valid call id"),
            ),
            output: Some(ToolOutput::Json {
                json: json!({
                    "servers": [
                        {
                            "server": "docs",
                            "status": "ready",
                            "tool_count": 2,
                            "tools": ["search_openai_docs", "read_page"]
                        },
                        {
                            "server": "offline",
                            "status": "unavailable",
                            "error": "HTTP 503",
                            "tool_count": 0,
                            "tools": []
                        }
                    ],
                    "tools": [
                        {
                            "server": "docs",
                            "tool": "search_openai_docs",
                            "description": "Search OpenAI developer documentation"
                        }
                    ],
                    "total_matches": 1
                })
                .to_string(),
            }),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(
                ToolCallId::new("call-mcp-meta-call").expect("valid call id"),
            ),
            output: Some(ToolOutput::Json {
                json: json!({
                    "structuredContent": { "hits": 3, "top": "streaming" },
                    "content": [{ "type": "text", "text": "Found 3 matching sections" }]
                })
                .to_string(),
            }),
            source: source(),
        },
        &mut state,
    );

    let collapsed = render_to_text(&state, 120, 24);
    assert!(
        collapsed.lines().any(
            |line| line.contains("MCP     refreshed docs · \"responses api\"")
                && line.contains("(1 tool, 1 offline)")
        ),
        "{collapsed}"
    );
    assert!(
        collapsed.contains(
            "MCP     openaiDeveloperDocs · search_openai_docs  \"Responses API streaming\""
        ),
        "{collapsed}"
    );
    assert!(!collapsed.contains("-> succeeded"), "{collapsed}");
    assert!(collapsed.contains('▸'), "{collapsed}");
    assert!(
        !collapsed.contains("Found 3 matching sections"),
        "{collapsed}"
    );

    let buffer = render_to_buffer(&state, 120, 24);
    let theme = TuiTheme::default();
    assert_eq!(
        find_cell_color(&buffer, "MCP"),
        theme.color(crate::tui::theme::SemanticColor::ToolKeyword)
    );
    assert_eq!(
        find_cell_color(&buffer, "search_openai_docs"),
        theme.color(crate::tui::theme::SemanticColor::Command)
    );
    assert_eq!(
        find_cell_color(&buffer, " · "),
        theme.color(crate::tui::theme::SemanticColor::Muted)
    );
    assert_eq!(
        find_cell_color(&buffer, "\"Responses API streaming\""),
        theme.color(crate::tui::theme::SemanticColor::Assistant)
    );

    // Expanding shows clean structured lines instead of raw minified JSON.
    state.toggle_command_expanded(0);
    state.toggle_command_expanded(1);
    let expanded = render_to_text(&state, 120, 24);
    assert!(expanded.contains('▾'), "{expanded}");
    assert!(
        expanded.contains("offline · unavailable (HTTP 503)"),
        "{expanded}"
    );
    assert!(
        expanded.contains("docs/search_openai_docs — Search OpenAI developer documentation"),
        "{expanded}"
    );
    assert!(expanded.contains("Found 3 matching sections"), "{expanded}");
    assert!(!expanded.contains("\"structuredContent\""), "{expanded}");
}

#[test]
fn projector_compacts_failed_tool_result_without_raw_artifact_json() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "call-permission",
                "request_permissions",
                json!({
                    "requested": { "network": true },
                    "for_action": { "command": "cargo test", "cwd": null }
                }),
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::failed(
                ToolCallId::new("call-permission").unwrap(),
                ErrorInfo::new(
                    "permission_review_failed",
                    "permission review failed: provider stream Protocol: stream line must start with data:",
                )
                .unwrap(),
            ),
            output: Some(ToolOutput::Json {
                json: r#"{"error":{"code":"permission_review_failed","message":"permission review failed: provider stream Protocol: stream line must start with data:"},"review":{"source":"model","risk":"unknown","user_authorization":"unknown","rationale":"The approval reviewer could not establish a trustworthy decision."},"guidance":{"kind":"permission_review_failed","message":"Do not assume the requested capability was granted."},"status":"review_failed","tool_call_id":"call-permission"}"#.to_owned(),
            }),
            source: source(),
        },
        &mut state,
    );

    assert_eq!(state.timeline().len(), 1);
    let TimelineItem::Diagnostic { title, body } = &state.timeline()[0] else {
        panic!("failed tool should replace its pending row with a compact diagnostic");
    };
    assert!(title.contains("-> failed"));
    assert!(body.contains("permission_review_failed"));
    assert!(body.contains("The approval reviewer could not establish a trustworthy decision."));
    assert!(body.contains("Do not assume the requested capability was granted."));
    assert!(!body.contains("\"tool_call_id\""));
    assert!(!body.contains("call-permission"));
}

#[test]
fn projector_replaces_pending_row_with_failed_result_instead_of_leaving_stale_row() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "call-custom",
                "custom_lookup",
                json!({"source": "docs", "limit": 2}),
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::failed(
                ToolCallId::new("call-custom").unwrap(),
                ErrorInfo::new("custom_lookup_failed", "no matching documents found").unwrap(),
            ),
            output: Some(ToolOutput::Text {
                text: "no matching documents found".to_owned(),
            }),
            source: source(),
        },
        &mut state,
    );

    assert_eq!(
        state.timeline().len(),
        1,
        "failed generic tool should replace its pending row, not leave a stale row"
    );
    let TimelineItem::Diagnostic { title, body } = &state.timeline()[0] else {
        panic!("failed generic tool should replace the pending row with a diagnostic");
    };
    assert_eq!(title, "Tool custom_lookup limit=2 source=docs -> failed");
    assert!(body.contains("custom_lookup_failed"));
    assert!(body.contains("no matching documents found"));

    let buffer = render_to_buffer(&state, 120, 24);
    assert_eq!(
        find_cell_color(&buffer, "Error"),
        TuiTheme::default().color(crate::tui::theme::SemanticColor::Error)
    );
}

#[test]
fn renderer_colors_ran_title_and_shows_process_preview() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.push_timeline_item(TimelineItem::Expanded {
        title: "Ran python3 hello_world.py (.)".to_owned(),
        body: "hello world".to_owned(),
        expanded: true,
    });

    let text = render_to_text(&state, 79, 16);
    assert!(
        text.contains("Run     python3 hello_world.py") && !text.contains("(.)"),
        "{text}"
    );
    assert!(text.contains("hello world"));

    let buffer = render_to_buffer(&state, 79, 16);
    let theme = TuiTheme::default();
    assert_eq!(
        find_cell_color(&buffer, "Run"),
        theme.color(crate::tui::theme::SemanticColor::ToolKeyword)
    );
    assert_eq!(
        find_cell_color(&buffer, "python3"),
        theme.color(crate::tui::theme::SemanticColor::Command)
    );
}

#[test]
fn renderer_highlights_shell_syntax_in_ran_titles() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.push_timeline_item(TimelineItem::Expanded {
        title: "Ran git status --short --branch && git diff --check (.)".to_owned(),
        body: "  clean".to_owned(),
        expanded: true,
    });

    let buffer = render_to_buffer(&state, 120, 16);
    let theme = TuiTheme::default();
    let executable = find_cell_color(&buffer, "git").expect("shell executable should render");
    let option = find_cell_color(&buffer, "--short").expect("shell option should render");
    let operator = find_cell_color(&buffer, "&&").expect("shell operator should render");

    assert_eq!(
        Some(executable),
        theme.color(crate::tui::theme::SemanticColor::Command)
    );
    assert_eq!(
        Some(option),
        theme.color(crate::tui::theme::SemanticColor::Focus)
    );
    assert_eq!(
        Some(operator),
        theme.color(crate::tui::theme::SemanticColor::ToolKeyword)
    );
    assert!(!render_to_text(&state, 120, 16).contains("(.)"));
}

#[test]
fn renderer_colors_common_tool_title_keywords() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.push_timeline_item(TimelineItem::Muted {
        title: "Searched".to_owned(),
        detail: "query=hello_world.py".to_owned(),
    });
    state.push_timeline_item(TimelineItem::Expanded {
        title: "Ran .".to_owned(),
        body: "Cargo.toml".to_owned(),
        expanded: true,
    });

    let buffer = render_to_buffer(&state, 79, 18);
    let theme = TuiTheme::default();

    assert_eq!(
        find_cell_color(&buffer, "Searched"),
        theme.color(crate::tui::theme::SemanticColor::ToolKeyword)
    );
    assert_eq!(
        find_cell_color(&buffer, "Run"),
        theme.color(crate::tui::theme::SemanticColor::ToolKeyword)
    );
    assert_eq!(
        find_cell_color(&buffer, "query=hello_world.py"),
        theme.color(crate::tui::theme::SemanticColor::Assistant)
    );
}

#[test]
fn projector_formats_plan_and_todo_tools_without_raw_payload_dumps() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "call-write-plan",
                "write_plan",
                json!({
                    "title": "Auth Refactor",
                    "content": "## Context\nLine 2\nLine 3",
                    "create_new": true
                }),
            ),
            source: source(),
        },
        &mut state,
    );
    match state.timeline().last() {
        Some(TimelineItem::ToolRunning { title, detail, .. }) => {
            assert_eq!(title, "Plan");
            assert_eq!(detail, "new \"Auth Refactor\" (3 lines)");
            assert!(!detail.contains("content="));
        }
        other => panic!("expected running Plan tool row, got {other:?}"),
    }

    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(
                ToolCallId::new("call-write-plan").expect("valid call id"),
            ),
            output: Some(ToolOutput::Json {
                json: json!({
                    "ok": true,
                    "plan_id": "plan-1",
                    "title": "Auth Refactor",
                    "file_name": "001-auth-refactor.md",
                    "file_path": "/tmp/plans/001-auth-refactor.md",
                    "status": "draft",
                    "revision": 1
                })
                .to_string(),
            }),
            source: source(),
        },
        &mut state,
    );
    match state.timeline().last() {
        Some(TimelineItem::Expanded { title, body, .. }) => {
            assert_eq!(
                title,
                "Plan saved \"Auth Refactor\" (001-auth-refactor.md, v1)"
            );
            assert_eq!(body, "plan-1 · /tmp/plans/001-auth-refactor.md");
        }
        other => panic!("expected formatted Plan saved row, got {other:?}"),
    }

    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "call-todos",
                "update_todos",
                json!({
                    "merge": true,
                    "todos": [
                        {"id": "1", "content": "Inspect", "status": "completed"},
                        {"id": "2", "content": "Ship", "status": "in_progress"}
                    ]
                }),
            ),
            source: source(),
        },
        &mut state,
    );
    match state.timeline().last() {
        Some(TimelineItem::ToolRunning { title, detail, .. }) => {
            assert_eq!(title, "Todos");
            assert_eq!(detail, "update 2 items");
        }
        other => panic!("expected running Todos tool row, got {other:?}"),
    }

    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(
                ToolCallId::new("call-todos").expect("valid call id"),
            ),
            output: Some(ToolOutput::Json {
                json: json!({
                    "ok": true,
                    "count": 2,
                    "summary": "- [completed] 1: Inspect\n- [in_progress] 2: Ship\n"
                })
                .to_string(),
            }),
            source: source(),
        },
        &mut state,
    );
    match state.timeline().last() {
        Some(TimelineItem::Expanded { title, body, .. }) => {
            assert_eq!(title, "Todos updated (2 items)");
            assert!(body.contains("[completed] 1: Inspect"));
        }
        other => panic!("expected formatted Todos updated row, got {other:?}"),
    }
}
