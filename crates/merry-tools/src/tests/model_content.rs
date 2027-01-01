use super::read::read_text_range_outcome;
use super::*;
use crate::patch::envelope::{MAX_PATCH_MODEL_DIFF_CHARS, WorkspacePatchSuccess};

fn model_body(outcome: &ToolExecutionOutcome) -> &str {
    outcome.model_content().expect("model body").as_str()
}

#[test]
fn read_model_body_preserves_whitespace_range_and_truncation() {
    let temp = TempWorkspace::new("model-read");
    temp.write_text("note.txt", "one\n  two\r\nthree\nfour\n");
    let tools = tools_for(temp.path());
    let outcome = read_text_range_outcome(&tools, "note.txt", 2, 2);
    assert_eq!(
        model_body(&outcome),
        "note.txt:2-3\n  two\r\nthree\n[truncated: more file content remains; read from line 4]"
    );
    assert_eq!(json_content(&outcome)["content"], "  two\r\nthree\n");
    let tail = read_text_range_outcome(&tools, "note.txt", 4, 2);
    assert_eq!(model_body(&tail), "note.txt:4-4\nfour\n");
}

#[test]
fn empty_and_out_of_range_reads_report_the_requested_start_without_inventing_lines() {
    let temp = TempWorkspace::new("model-read-empty");
    temp.write_text("empty.txt", "");
    temp.write_text("short.txt", "one\n");
    let tools = tools_for(temp.path());
    assert_eq!(
        model_body(&read_outcome(&tools, "empty.txt")),
        "empty.txt: empty file"
    );
    assert_eq!(
        model_body(&read_text_range_outcome(&tools, "short.txt", 10, 2)),
        "short.txt: no lines returned from line 10 (past end of file)"
    );
}

#[test]
fn patch_model_body_reports_actual_operations_without_echoing_the_patch() {
    let temp = TempWorkspace::new("model-patch");
    temp.write_text("update.txt", "old\n");
    temp.write_text("delete.txt", "remove\n");
    let tools = tools_for(temp.path());
    let outcome = patch_text_outcome(
        &tools,
        "*** Begin Patch\n*** Add File: add.txt\n+new\n*** Update File: update.txt\n@@\n-old\n+replacement\n*** Delete File: delete.txt\n*** End Patch",
    );
    assert_eq!(outcome.status(), ToolCallResultStatus::Succeeded);
    assert_eq!(
        model_body(&outcome),
        "Applied patch:\nadded add.txt (0 -> 1 lines)\n   1 + new\nupdated update.txt (1 -> 1 lines)\n   1 - old\n   1 + replacement\ndeleted delete.txt (1 -> 0 lines)"
    );
    assert_eq!(read_text(&temp.path().join("add.txt")), "new\n");
    assert_eq!(read_text(&temp.path().join("update.txt")), "replacement\n");
    assert!(!temp.path().join("delete.txt").exists());
    assert!(outcome.content().as_str().contains("replacement"));
    assert!(model_body(&outcome).len() * 2 < outcome.content().as_str().len());
}

#[test]
fn patch_model_body_keeps_ignored_hunk_warning() {
    let temp = TempWorkspace::new("model-patch-context");
    temp.write_text("note.txt", "one\nold\n");
    let tools = tools_for(temp.path());
    let outcome = patch_text_outcome(
        &tools,
        "*** Begin Patch\n*** Update File: note.txt\n@@\n-old\n+new\n@@\n one\n*** End Patch",
    );
    assert_eq!(outcome.status(), ToolCallResultStatus::Succeeded);
    assert_eq!(
        model_body(&outcome),
        "Applied patch:\nupdated note.txt (2 -> 2 lines) (ignored 1 context-only hunks)\n   2 - old\n   2 + new"
    );
}

#[test]
fn patch_model_body_shows_line_numbered_single_hunk_diff() {
    let temp = TempWorkspace::new("model-patch-single-hunk");
    temp.write_text("note.txt", "one\nold\nthree\n");
    let tools = tools_for(temp.path());
    let outcome = patch_text_outcome(
        &tools,
        "*** Begin Patch\n*** Update File: note.txt\n@@\n one\n-old\n+new\n three\n*** End Patch",
    );
    assert_eq!(outcome.status(), ToolCallResultStatus::Succeeded);
    assert_eq!(
        model_body(&outcome),
        "Applied patch:\nupdated note.txt (3 -> 3 lines)\n   1  one\n   2 - old\n   2 + new\n   3  three"
    );
}

#[test]
fn patch_model_body_inserts_separator_between_non_contiguous_hunks() {
    let temp = TempWorkspace::new("model-patch-multi-hunk");
    temp.write_text("multi.txt", "l1\nold1\nl3\nl4\nl5\nold2\nl7\n");
    let tools = tools_for(temp.path());
    let outcome = patch_text_outcome(
        &tools,
        "*** Begin Patch\n*** Update File: multi.txt\n@@\n l1\n-old1\n+new1a\n+new1b\n l3\n@@\n-old2\n+new2\n*** End Patch",
    );
    assert_eq!(outcome.status(), ToolCallResultStatus::Succeeded);
    assert_eq!(
        model_body(&outcome),
        "Applied patch:\nupdated multi.txt (7 -> 8 lines)\n   1  l1\n   2 - old1\n   2 + new1a\n   3 + new1b\n   4  l3\n---\n   6 - old2\n   7 + new2"
    );
}

#[test]
fn patch_model_body_delete_shows_header_without_diff_body() {
    let temp = TempWorkspace::new("model-patch-delete-only");
    temp.write_text("gone.txt", "alpha\nbeta\n");
    let tools = tools_for(temp.path());
    let outcome = patch_text_outcome(
        &tools,
        "*** Begin Patch\n*** Delete File: gone.txt\n*** End Patch",
    );
    assert_eq!(outcome.status(), ToolCallResultStatus::Succeeded);
    assert_eq!(
        model_body(&outcome),
        "Applied patch:\ndeleted gone.txt (2 -> 0 lines)"
    );
}

#[test]
fn patch_model_body_truncates_large_multi_file_patch_at_budget() {
    let temp = TempWorkspace::new("model-patch-budget");
    temp.write_text("second.txt", "keep\nold\n");
    let tools = tools_for(temp.path());
    let mut patch = String::from("*** Begin Patch\n*** Add File: big.txt\n");
    for i in 1..=80 {
        patch.push_str(&format!("+line-{i:03}-{}", "x".repeat(45)));
        patch.push('\n');
    }
    patch.push_str("*** Update File: second.txt\n@@\n-old\n+new\n*** End Patch");

    let outcome = patch_text_outcome(&tools, &patch);
    assert_eq!(outcome.status(), ToolCallResultStatus::Succeeded);
    let body = model_body(&outcome);
    assert!(
        body.chars().count() <= MAX_PATCH_MODEL_DIFF_CHARS,
        "model_text exceeded {MAX_PATCH_MODEL_DIFF_CHARS} chars: {}",
        body.chars().count()
    );
    assert!(body.contains("added big.txt (0 -> 80 lines)"));
    assert!(body.contains("updated second.txt (2 -> 2 lines)"));
    assert!(body.contains(&format!("   1 + line-001-{}", "x".repeat(45))));

    let lines: Vec<&str> = body.lines().collect();
    let notice = lines.last().copied().unwrap_or_default();
    let omitted: usize = notice
        .strip_prefix("... (+")
        .and_then(|s| s.strip_suffix(" more diff lines omitted)"))
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("expected omission notice, got: {notice}"));
    let shown_diff_lines = lines
        .iter()
        .filter(|line| line.contains(" + line-"))
        .count();
    assert!(shown_diff_lines > 0);
    assert_eq!(shown_diff_lines + omitted, 82);
    for diff_line in lines.iter().filter(|line| line.contains(" + line-")) {
        assert!(
            diff_line.ends_with(&"x".repeat(45)),
            "diff line truncated mid-line: {diff_line}"
        );
    }
}

#[test]
fn patch_success_artifact_json_shape_remains_unchanged() {
    let temp = TempWorkspace::new("model-patch-artifact-json");
    temp.write_text("note.txt", "one\nold\n");
    let tools = tools_for(temp.path());
    let outcome = patch_text_outcome(
        &tools,
        "*** Begin Patch\n*** Update File: note.txt\n@@\n one\n-old\n+new\n*** End Patch",
    );
    assert_eq!(outcome.status(), ToolCallResultStatus::Succeeded);
    let envelope: WorkspacePatchSuccess =
        serde_json::from_str(outcome.content().as_str()).expect("artifact JSON deserializes");
    assert_eq!(
        json_content(&outcome),
        serde_json::json!({
            "ok": true,
            "tool": APPLY_PATCH_TOOL,
            "changes": [{
                "path": "note.txt",
                "op": "update",
                "hunks": 1,
                "lines_before": 2,
                "lines_after": 2,
                "bytes_before": 8,
                "bytes_after": 8,
                "lines": [
                    {"kind": "context", "old_line": 1, "new_line": 1, "text": "one"},
                    {"kind": "remove", "old_line": 2, "text": "old"},
                    {"kind": "add", "new_line": 2, "text": "new"}
                ]
            }]
        })
    );
    assert_eq!(envelope.changes.len(), 1);
}

#[test]
fn patch_model_body_renders_moved_files_with_and_without_diff_lines() {
    let temp = TempWorkspace::new("model-patch-move");
    temp.write_text("pure.txt", "one\ntwo\n");
    temp.write_text("edit.txt", "one\nold\nthree\n");
    let tools = tools_for(temp.path());
    let outcome = patch_text_outcome(
        &tools,
        "*** Begin Patch\n*** Update File: pure.txt\n*** Move to: dir/pure_moved.txt\n*** Update File: edit.txt\n*** Move to: dir/edit_moved.txt\n@@\n-old\n+new\n*** End Patch",
    );
    assert_eq!(outcome.status(), ToolCallResultStatus::Succeeded);
    assert_eq!(
        model_body(&outcome),
        "Applied patch:\nmoved pure.txt -> dir/pure_moved.txt (2 -> 2 lines)\nmoved edit.txt -> dir/edit_moved.txt (3 -> 3 lines)\n   2 - old\n   2 + new"
    );
    let payload = json_content(&outcome);
    assert_eq!(payload["changes"][0]["moved_to"], "dir/pure_moved.txt");
    assert_eq!(payload["changes"][1]["moved_to"], "dir/edit_moved.txt");
}

#[test]
fn failed_model_body_preserves_exact_error_path_and_applicable_guidance() {
    let temp = TempWorkspace::new("model-failure");
    temp.write_text("note.txt", "current\n");
    let tools = tools_for(temp.path());
    let outcomes = [
        read_outcome(&tools, "missing.txt"),
        patch_text_outcome(
            &tools,
            "*** Begin Patch\n*** Update File: note.txt\n@@\n-stale\n+new\n*** End Patch",
        ),
    ];
    for outcome in outcomes {
        assert_eq!(outcome.status(), ToolCallResultStatus::Failed);
        let full = json_content(&outcome);
        let model: Value = serde_json::from_str(model_body(&outcome)).expect("model JSON");
        assert_eq!(model["error"], full["error"]);
        assert_eq!(model["path"], full["path"]);
        assert_eq!(model["guidance"], full["guidance"]["message"]);
        assert!(model.get("recovery").is_none());
        assert!(model.get("tool").is_none());
    }
}
