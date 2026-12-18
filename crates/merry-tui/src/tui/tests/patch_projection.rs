use crate::tui::{
    keymap::Keymap,
    projector::TuiProjector,
    render::render_to_text,
    state::{PatchChangeView, PatchLineView, PatchOperationView, TimelineItem, TuiState},
    tests::{pending_call, pending_call_with_args, source},
    theme::TuiTheme,
};
use merry::events::{ErrorInfo, RuntimeEvent, ToolCallId, ToolCallResult, ToolOutput};
use merry::tools::APPLY_PATCH_TOOL;
use serde_json::json;

#[test]
fn projector_projects_apply_patch_using_patch_tool_format() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();
    let patch = "\
*** Begin Patch
*** Update File: crates/merry-cli/src/tui/render.rs
     let old = true;
-    lines.push(old);
+    lines.push(new);
*** End Patch";

    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args("call-patch", APPLY_PATCH_TOOL, json!({ "patch": patch })),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new("call-patch").unwrap()),
            output: Some(ToolOutput::Json {
                json: r#"{"ok":true,"tool":"apply_patch","changes":[{"path":"crates/merry-cli/src/tui/render.rs","op":"update","hunks":1,"lines_before":20,"lines_after":20,"bytes_before":120,"bytes_after":121,"lines":[{"kind":"context","old_line":10,"new_line":10,"text":"    let old = true;"},{"kind":"remove","old_line":11,"text":"    lines.push(old);"},{"kind":"add","new_line":11,"text":"    lines.push(new);"}]}]}"#.to_owned(),
            }),
            source: source(),
        },
        &mut state,
    );

    assert_eq!(state.timeline().len(), 1);
    let TimelineItem::Patch { changes, expanded } = &state.timeline()[0] else {
        panic!("workspace patch result should render as a patch view");
    };
    assert!(!expanded, "patch should start collapsed by default");
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].path, "crates/merry-cli/src/tui/render.rs");
    assert_eq!(changes[0].added, 1);
    assert_eq!(changes[0].removed, 1);
    assert_eq!(changes[0].operation, PatchOperationView::Update);
    assert_eq!(changes[0].lines_before, 20);
    assert_eq!(changes[0].lines_after, 20);
    assert_eq!(
        changes[0].lines,
        vec![
            PatchLineView::context("    let old = true;", Some(10)),
            PatchLineView::remove("    lines.push(old);", Some(11)),
            PatchLineView::add("    lines.push(new);", Some(11)),
        ]
    );
}

#[test]
fn projector_projects_apply_patch_add_file_line_numbers() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();
    let patch = "*** Begin Workspace Patch\n*** Add File: hello.txt\n+hello\n+world\n*** End Workspace Patch";
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "call-add-file",
                APPLY_PATCH_TOOL,
                json!({ "patch": patch }),
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new("call-add-file").unwrap()),
            output: Some(ToolOutput::Json {
                json: r#"{"ok":true,"tool":"apply_patch","changes":[{"path":"hello.txt","op":"add","hunks":1,"lines_before":0,"lines_after":2,"bytes_before":0,"bytes_after":12}]}"#.to_owned(),
            }),
            source: source(),
        },
        &mut state,
    );

    let TimelineItem::Patch { changes, .. } = &state.timeline()[0] else {
        panic!("workspace add patch should render as a patch view");
    };
    assert_eq!(
        changes[0].lines,
        vec![
            PatchLineView::add("hello", Some(1)),
            PatchLineView::add("world", Some(2)),
        ]
    );
}

#[test]
fn projector_reads_delete_and_line_counts_from_the_envelope() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();
    let patch = "*** Begin Patch\n*** Delete File: notes/old.md\n*** End Patch";

    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "call-delete-file",
                APPLY_PATCH_TOOL,
                json!({ "patch": patch }),
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new("call-delete-file").unwrap()),
            output: Some(ToolOutput::Json {
                json: r#"{"ok":true,"tool":"apply_patch","changes":[{"path":"notes/old.md","op":"delete","hunks":0,"lines_before":4,"lines_after":0,"bytes_before":30,"bytes_after":0,"lines":[]}]}"#.to_owned(),
            }),
            source: source(),
        },
        &mut state,
    );

    let TimelineItem::Patch { changes, .. } = &state.timeline()[0] else {
        panic!("workspace delete patch should render as a patch view");
    };
    assert_eq!(changes[0].operation, PatchOperationView::Delete);
    assert_eq!(changes[0].added, 0);
    assert_eq!(
        changes[0].removed, 4,
        "a delete removes the whole file, so its line count is the removal count"
    );
    assert_eq!(changes[0].lines_before, 4);
    assert_eq!(changes[0].lines_after, 0);

    let collapsed = render_to_text(&state, 180, 32);
    assert!(
        collapsed.lines().any(|line| line.contains("Patch")
            && line.contains("notes/old.md")
            && line.contains("-4")),
        "{collapsed}"
    );
    assert!(!collapsed.contains("4 -> 0 lines, 30 -> 0 bytes"));

    state.toggle_command_expanded(0);
    let text = render_to_text(&state, 180, 32);
    assert!(
        text.lines().any(|line| line.contains("Patch")
            && line.contains("notes/old.md")
            && line.contains("-4")),
        "{text}"
    );
    assert!(
        text.contains("Deleted · 4 -> 0 lines, 30 -> 0 bytes"),
        "{text}"
    );
}

#[test]
fn projector_derives_patch_line_numbers_from_hunk_headers() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();
    let patch = "\
*** Begin Patch
*** Update File: hello_world.py
@@ -4,2 +4,2 @@
 def build_message():
-    return \"hello   world\"
+    return \"hello world\"
*** End Patch";

    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "call-numbered-patch",
                APPLY_PATCH_TOOL,
                json!({ "patch": patch }),
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new("call-numbered-patch").unwrap()),
            output: Some(ToolOutput::Json {
                json: r#"{"ok":true,"tool":"apply_patch","changes":[{"path":"hello_world.py","op":"update","hunks":1,"lines_before":6,"lines_after":6,"bytes_before":209,"bytes_after":222}]}"#.to_owned(),
            }),
            source: source(),
        },
        &mut state,
    );

    let TimelineItem::Patch { changes, .. } = &state.timeline()[0] else {
        panic!("workspace patch result should render as a patch view");
    };
    assert_eq!(
        changes[0].lines,
        vec![
            PatchLineView::context("def build_message():", Some(4)),
            PatchLineView::remove("    return \"hello   world\"", Some(5)),
            PatchLineView::add("    return \"hello world\"", Some(5)),
        ]
    );
}

#[test]
fn projector_replaces_failed_patch_row_without_leaving_stale_pending_row() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();
    let patch = "\
*** Begin Patch
*** Update File: crates/merry-cli/src/tui/render.rs
-    lines.push(old);
+    lines.push(new);
*** End Patch";

    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "call-patch-fail",
                APPLY_PATCH_TOOL,
                json!({ "patch": patch }),
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::failed(
                ToolCallId::new("call-patch-fail").unwrap(),
                ErrorInfo::new(
                    "apply_patch_preimage_mismatch",
                    "preimage text was not found in the target file",
                )
                .unwrap(),
            ),
            output: Some(ToolOutput::Json {
                json: json!({
                    "ok": false,
                    "tool": "apply_patch",
                    "error": {
                        "code": "apply_patch_preimage_mismatch",
                        "message": "preimage text was not found in the target file"
                    },
                    "recovery": {
                        "instruction": "Read the current file content and retry with a matching preimage."
                    }
                })
                .to_string(),
            }),
            source: source(),
        },
        &mut state,
    );

    assert_eq!(
        state.timeline().len(),
        1,
        "failed patch tool should replace its pending row, not leave a stale row"
    );
    let TimelineItem::Diagnostic { title, body } = &state.timeline()[0] else {
        panic!("failed patch tool should replace the pending row with a diagnostic");
    };
    assert!(title.starts_with("Patch "));
    assert!(title.contains("crates/merry-cli/src/tui/render.rs"));
    assert!(title.ends_with("-> failed"));
    assert!(body.contains("apply_patch_preimage_mismatch"));
    assert!(body.contains("preimage text was not found"));
    assert!(body.contains("Read the current file content and retry"));
    assert!(
        !body.contains("*** Begin Patch"),
        "failed patch body must not leak the full patch payload"
    );
}

#[test]
fn renderer_shows_apply_patch_as_edited_block() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.push_timeline_item(TimelineItem::Patch {
        changes: vec![PatchChangeView {
            path: "crates/merry-cli/src/tui/render.rs".to_owned(),
            operation: PatchOperationView::Update,
            added: 1,
            removed: 1,
            hunks: 1,
            lines_before: 810,
            lines_after: 911,
            bytes_before: 120,
            bytes_after: 121,
            lines: vec![
                PatchLineView::context("    let old = true;", Some(20)),
                PatchLineView::remove("    lines.push(old);", Some(21)),
                PatchLineView::add("    lines.push(new);", Some(21)),
            ],
            omitted_lines: 0,
        }],
        expanded: false,
    });
    let collapsed = render_to_text(&state, 180, 16);

    assert!(
        collapsed.lines().any(
            |line| line.contains("Patch   crates/merry-cli/src/tui/render.rs")
                && line.contains("+1 -1")
        ),
        "{collapsed}"
    );
    assert!(collapsed.contains('▸'), "{collapsed}");
    assert!(!collapsed.contains("lines.push(old);"));
    assert!(!collapsed.contains("120 -> 121 bytes"));
    assert!(!collapsed.contains("\"changes\""));

    state.toggle_command_expanded(0);
    let expanded = render_to_text(&state, 180, 16);
    assert!(expanded.contains('▾'), "{expanded}");
    assert!(expanded.contains("Edited · 1 hunk(s), 810 -> 911 lines, 120 -> 121 bytes"));
    assert!(expanded.contains("-     lines.push(old);"));
    assert!(expanded.contains("+     lines.push(new);"));
}

#[test]
fn projector_expands_apply_patch_by_tool_name() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();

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
            output: Some(ToolOutput::Json {
                json: r#"{"tool":"apply_patch","status":"applied"}"#.to_owned(),
            }),
            source: source(),
        },
        &mut state,
    );

    assert_eq!(state.timeline().len(), 1);
    assert!(matches!(state.timeline()[0], TimelineItem::Expanded { .. }));
}

#[test]
fn projector_keeps_diff_like_non_patch_output_as_a_read_preview() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    )
    .with_successful_command_output(true);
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
                text: "--- a/src/lib.rs\n+++ b/src/lib.rs\n+not a patch result".to_owned(),
            }),
            source: source(),
        },
        &mut state,
    );

    assert_eq!(state.timeline().len(), 1);
    assert!(!matches!(state.timeline()[0], TimelineItem::Patch { .. }));
    let collapsed = render_to_text(&state, 120, 24);
    assert!(collapsed.contains("Read    read_file"), "{collapsed}");
    assert!(collapsed.contains('▸'), "{collapsed}");
    assert!(!collapsed.contains("+not a patch result"));
    state.toggle_command_expanded(0);
    let rendered = render_to_text(&state, 120, 24);
    assert!(rendered.contains("+not a patch result"));
}

#[test]
fn renderer_shows_patch_summary_and_colored_diff_when_expanded() {
    use crate::tui::{render::render_to_buffer, tests::find_cell_style, theme::SemanticColor};

    let mut state = TuiState::new(
        "/repo/merry".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.push_timeline_item(TimelineItem::Patch {
        changes: vec![PatchChangeView {
            path: "hello_world.py".to_owned(),
            operation: PatchOperationView::Update,
            added: 1,
            removed: 1,
            hunks: 1,
            lines_before: 6,
            lines_after: 6,
            bytes_before: 20,
            bytes_after: 21,
            lines: vec![
                PatchLineView::remove("print('old')", Some(7)),
                PatchLineView::add("print('new')", Some(7)),
            ],
            omitted_lines: 0,
        }],
        expanded: false,
    });
    let collapsed = render_to_text(&state, 180, 32);
    assert!(
        collapsed
            .lines()
            .any(|line| line.contains("Patch   hello_world.py") && line.contains("+1 -1")),
        "{collapsed}"
    );
    assert!(collapsed.contains('▸'), "{collapsed}");
    assert!(!collapsed.contains("print('old')"));

    state.toggle_command_expanded(0);
    let buffer = render_to_buffer(&state, 180, 32);
    let text = render_to_text(&state, 180, 32);
    assert!(text.contains("Edited · 1 hunk(s), 6 -> 6 lines, 20 -> 21 bytes"));
    assert!(text.contains("- print('old')"));
    assert!(text.contains("+ print('new')"));

    let del_style = find_cell_style(&buffer, "print('old')").expect("removed line should render");
    let add_style = find_cell_style(&buffer, "print('new')").expect("added line should render");
    let theme = TuiTheme::default();
    assert_eq!(del_style.fg, theme.color(SemanticColor::DiffDelete));
    assert_eq!(add_style.fg, theme.color(SemanticColor::DiffAdd));
    assert_eq!(
        del_style.bg,
        theme.bg_color(SemanticColor::DiffDeleteBackground)
    );
    assert_eq!(
        add_style.bg,
        theme.bg_color(SemanticColor::DiffAddBackground)
    );
}

#[test]
fn renderer_names_created_and_deleted_files_instead_of_edits() {
    let mut state = TuiState::new(
        "/repo/merry".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.push_timeline_item(TimelineItem::Patch {
        changes: vec![
            PatchChangeView {
                path: "notes/new.md".to_owned(),
                operation: PatchOperationView::Add,
                added: 3,
                removed: 0,
                hunks: 1,
                lines_before: 0,
                lines_after: 3,
                bytes_before: 0,
                bytes_after: 24,
                lines: vec![PatchLineView::add("new", Some(1))],
                omitted_lines: 0,
            },
            PatchChangeView {
                path: "notes/old.md".to_owned(),
                operation: PatchOperationView::Delete,
                added: 0,
                removed: 4,
                hunks: 0,
                lines_before: 4,
                lines_after: 0,
                bytes_before: 30,
                bytes_after: 0,
                lines: vec![],
                omitted_lines: 0,
            },
        ],
        expanded: true,
    });
    let text = render_to_text(&state, 180, 32);

    assert!(
        text.lines()
            .any(|line| line.contains("Patch   notes/new.md") && line.contains("+3")),
        "{text}"
    );
    assert!(
        text.contains("Created · 0 -> 3 lines, 0 -> 24 bytes"),
        "{text}"
    );
    assert!(
        text.lines()
            .any(|line| line.contains("Patch   notes/old.md") && line.contains("-4")),
        "{text}"
    );
    assert!(
        text.contains("Deleted · 4 -> 0 lines, 30 -> 0 bytes"),
        "{text}"
    );
    assert!(
        !text.contains("hunk(s)"),
        "add and delete changes have no hunks to count: {text}"
    );
}

#[test]
fn projector_truncates_large_patch_lines_while_preserving_counts_and_omitted_footer() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();
    let total_added = 120;
    let patch_body = (1..=total_added)
        .map(|n| format!("+line_{n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let patch = format!("*** Begin Patch\n*** Add File: big.txt\n{patch_body}\n*** End Patch");
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "call-big-patch",
                APPLY_PATCH_TOOL,
                json!({ "patch": patch }),
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(
                ToolCallId::new("call-big-patch").expect("valid tool call id"),
            ),
            output: Some(ToolOutput::Json {
                json: r#"{"ok":true,"tool":"apply_patch","changes":[{"path":"big.txt","op":"add","hunks":1,"lines_before":0,"lines_after":120,"bytes_before":0,"bytes_after":960}]}"#.to_owned(),
            }),
            source: source(),
        },
        &mut state,
    );

    let TimelineItem::Patch { changes, .. } = &state.timeline()[0] else {
        panic!("expected patch item");
    };
    assert_eq!(changes[0].added, total_added);
    assert_eq!(
        changes[0].lines.len(),
        crate::tui::state::MAX_EXPANDED_PATCH_LINES
    );
    assert_eq!(
        changes[0].omitted_lines,
        total_added - crate::tui::state::MAX_EXPANDED_PATCH_LINES
    );

    state.toggle_command_expanded(0);
    let rendered = render_to_text(&state, 120, 80);
    assert!(
        rendered
            .lines()
            .any(|line| line.contains("Patch   big.txt") && line.contains("+120")),
        "{rendered}"
    );
    assert!(
        rendered.contains("Created · 0 -> 120 lines, 0 -> 960 bytes"),
        "{rendered}"
    );
    assert!(rendered.contains("… (+60 more lines)"));
}
