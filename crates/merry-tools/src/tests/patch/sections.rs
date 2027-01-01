//! Coverage for a file named by several sections: merged updates, rejected repeats, multi-file envelopes, atomic failure, and dropped context-only files.

use super::*;

#[test]
fn apply_patch_executor_combines_add_and_update_operations() {
    let temp = TempWorkspace::new("patch-add-update");
    temp.write_text("existing.txt", "old\n");
    let tools = tools_for(temp.path());
    let patch = r#"*** Begin Workspace Patch
*** Add File: new.txt
+created
*** Update File: existing.txt
-old
+updated
*** End Workspace Patch"#;

    let outcome = patch_text_outcome(&tools, patch);

    assert_eq!(outcome.status(), ToolCallResultStatus::Succeeded);
    assert_eq!(read_text(&temp.path().join("new.txt")), "created\n");
    assert_eq!(read_text(&temp.path().join("existing.txt")), "updated\n");
    assert_eq!(
        json_content(&outcome)["changes"].as_array().map(Vec::len),
        Some(2)
    );
}

#[test]
fn apply_patch_executor_applies_multi_file_patch_and_records_each_change() {
    let temp = TempWorkspace::new("patch-multi-file-success");
    temp.write_text("src/lib.rs", "alpha\nold lib\nomega\n");
    temp.write_text("tests/smoke.rs", "alpha\nold test\nomega\n");
    let tools = tools_for(temp.path());
    let patch = "\
*** Begin Workspace Patch
*** Update File: src/lib.rs
-old lib
+new lib
*** Update File: tests/smoke.rs
-old test
+new test
*** End Workspace Patch";

    let outcome = patch_text_outcome(&tools, patch);

    assert_eq!(outcome.status(), ToolCallResultStatus::Succeeded);
    assert_eq!(
        read_text(&temp.path().join("src/lib.rs")),
        "alpha\nnew lib\nomega\n"
    );
    assert_eq!(
        read_text(&temp.path().join("tests/smoke.rs")),
        "alpha\nnew test\nomega\n"
    );
    let payload = json_content(&outcome);
    assert_eq!(payload["tool"], APPLY_PATCH_TOOL);
    assert_eq!(
        payload["changes"]
            .as_array()
            .expect("changes should be an array")
            .len(),
        2
    );
    let evidence = match outcome
        .execution_evidence()
        .expect("successful patch should include internal execution evidence")
    {
        ActionExecutionEvidence::WorkspacePatch(evidence) => evidence,
        ActionExecutionEvidence::ProcessAction(_) => {
            panic!("workspace patch execution must not produce process action evidence")
        }
    };
    assert_eq!(evidence.changes().len(), 2);
    assert_eq!(evidence.changes()[0].relative_path(), "src/lib.rs");
    assert_eq!(evidence.changes()[1].relative_path(), "tests/smoke.rs");
}

#[test]
fn apply_patch_merges_repeated_update_sections_for_one_file() {
    let temp = TempWorkspace::new("patch-merged-sections");
    temp.write_text("note.txt", "one\ntwo\nthree\nfour\n");
    let tools = tools_for(temp.path());
    let patch = "*** Begin Patch
*** Update File: note.txt
@@
-one
+ONE
*** Update File: note.txt
@@
-four
+FOUR
*** End Patch";

    let outcome = patch_text_outcome(&tools, patch);

    assert_eq!(outcome.status(), ToolCallResultStatus::Succeeded);
    assert_eq!(
        read_text(&temp.path().join("note.txt")),
        "ONE\ntwo\nthree\nFOUR\n"
    );
    let payload = json_content(&outcome);
    assert_eq!(payload["changes"].as_array().map(Vec::len), Some(1));
    assert_eq!(payload["changes"][0]["op"], "update");
    assert_eq!(payload["changes"][0]["hunks"], 2);
}

#[test]
fn apply_patch_rejects_repeated_add_sections_for_one_file() {
    let temp = TempWorkspace::new("patch-repeated-add");
    let tools = tools_for(temp.path());
    let patch = "*** Begin Patch
*** Add File: new.txt
+first
*** Add File: new.txt
+second
*** End Patch";

    let outcome = patch_text_outcome(&tools, patch);

    assert_failed_json_for_tool(
        &outcome,
        APPLY_PATCH_TOOL,
        ERROR_PATCH_SYNTAX,
        Some("new.txt"),
        temp.path(),
    );
    assert!(
        outcome
            .diagnostic()
            .expect("diagnostic")
            .message()
            .contains("more than once")
    );
    assert!(!temp.path().join("new.txt").exists());
}

#[test]
fn apply_patch_rejects_mixed_sections_for_one_file() {
    let temp = TempWorkspace::new("patch-mixed-sections");
    temp.write_text("note.txt", "alpha\nold\nomega\n");
    let tools = tools_for(temp.path());
    let patch = "*** Begin Patch
*** Update File: note.txt
@@
-old
+new
*** Delete File: note.txt
*** End Patch";

    let outcome = patch_text_outcome(&tools, patch);

    assert_failed_json_for_tool(
        &outcome,
        APPLY_PATCH_TOOL,
        ERROR_PATCH_SYNTAX,
        Some("note.txt"),
        temp.path(),
    );
    assert!(
        outcome
            .diagnostic()
            .expect("diagnostic")
            .message()
            .contains("mixes")
    );
    assert_eq!(
        read_text(&temp.path().join("note.txt")),
        "alpha\nold\nomega\n"
    );
}

#[test]
fn apply_patch_drops_a_context_only_file_next_to_edits() {
    let temp = TempWorkspace::new("patch-context-only-file");
    temp.write_text("edited.txt", "alpha\nold\n");
    temp.write_text("anchors.txt", "alpha\nold\n");
    let tools = tools_for(temp.path());
    let patch = "*** Begin Patch
*** Update File: edited.txt
@@
-old
+new
*** Update File: anchors.txt
@@
 alpha
*** End Patch";

    let outcome = patch_text_outcome(&tools, patch);

    assert_eq!(outcome.status(), ToolCallResultStatus::Succeeded);
    assert_eq!(read_text(&temp.path().join("edited.txt")), "alpha\nnew\n");
    assert_eq!(read_text(&temp.path().join("anchors.txt")), "alpha\nold\n");
    let payload = json_content(&outcome);
    assert_eq!(payload["changes"].as_array().map(Vec::len), Some(1));
    assert_eq!(payload["changes"][0]["path"], "edited.txt");
}

#[test]
fn apply_patch_merged_sections_fail_atomically_when_one_hunk_misses() {
    let temp = TempWorkspace::new("patch-merged-atomic");
    temp.write_text("note.txt", "one\ntwo\n");
    let tools = tools_for(temp.path());
    let patch = "*** Begin Patch
*** Update File: note.txt
@@
-one
+ONE
*** Update File: note.txt
@@
-missing
+MISSING
*** End Patch";

    let outcome = patch_text_outcome(&tools, patch);

    assert_failed_json_for_tool(
        &outcome,
        APPLY_PATCH_TOOL,
        ERROR_PREIMAGE_ABSENT,
        Some("note.txt"),
        temp.path(),
    );
    assert_eq!(
        read_text(&temp.path().join("note.txt")),
        "one\ntwo\n",
        "a merged section must not write when any hunk misses"
    );
}

#[test]
fn apply_patch_move_to_renames_creates_parents_edits_and_matches_dual_evidence() {
    let temp = TempWorkspace::new("patch-move-success");
    temp.write_text("plain.txt", "keep\r\nexact\r\n");
    temp.write_text("src.txt", "alpha\nold\nomega\n");
    let tools = tools_for(temp.path());

    // Move-only: creates missing parents, preserves exact bytes, deletes source.
    let move_only = patch_text_outcome(
        &tools,
        "*** Begin Patch\n*** Update File: plain.txt\n*** Move to: nested/dir/moved.txt\n*** End Patch",
    );
    assert_eq!(move_only.status(), ToolCallResultStatus::Succeeded);
    assert!(!temp.path().join("plain.txt").exists());
    assert_eq!(
        fs::read(temp.path().join("nested/dir/moved.txt")).expect("moved bytes"),
        b"keep\r\nexact\r\n"
    );
    assert_eq!(
        json_content(&move_only)["changes"][0]["moved_to"],
        "nested/dir/moved.txt"
    );
    assert_eq!(json_content(&move_only)["changes"][0]["hunks"], 0);

    // Move + edit hunks with proposal preflight and dual WorkspacePatchChangeEvidence.
    let move_edit = "*** Begin Patch\n*** Update File: src.txt\n*** Move to: dst/edited.txt\n@@\n-old\n+new\n*** End Patch";
    let call = pending_call_for(APPLY_PATCH_TOOL, json!({ "patch": move_edit }));
    let ToolActionPreflight::Proposal(proposal) = propose_apply_patch_blocking_checked(
        &tools.state,
        ApplyPatchInput {
            patch: move_edit.to_owned(),
        },
        &call,
        &[],
        &|| false,
    )
    .expect("proposal should succeed") else {
        panic!("expected proposal for move+edit");
    };
    let ActionProposalEvidence::WorkspacePatch(proposed) = proposal.evidence() else {
        panic!("expected workspace patch proposal");
    };
    assert_eq!(proposed.changes().len(), 2);
    assert_eq!(proposed.changes()[0].relative_path(), "src.txt");
    assert_eq!(proposed.changes()[0].file_bytes_after(), 0);
    assert_eq!(proposed.changes()[1].relative_path(), "dst/edited.txt");
    assert_eq!(proposed.changes()[1].file_bytes_before(), 0);
    assert_eq!(
        proposed.changes()[1].file_fingerprint_after(),
        &stable_content_fingerprint(b"alpha\nnew\nomega\n")
    );

    let executed = apply_patch_blocking_checked(
        &tools.state,
        ApplyPatchInput {
            patch: move_edit.to_owned(),
        },
        Some(proposed),
        &[],
        &|| false,
    )
    .expect("approved move+edit should run");
    assert_eq!(executed.status(), ToolCallResultStatus::Succeeded);
    assert!(!temp.path().join("src.txt").exists());
    assert_eq!(
        read_text(&temp.path().join("dst/edited.txt")),
        "alpha\nnew\nomega\n"
    );
    let ActionExecutionEvidence::WorkspacePatch(ev) =
        executed.execution_evidence().expect("execution evidence")
    else {
        panic!("expected workspace patch execution evidence");
    };
    assert_eq!(ev.changes(), proposed.changes());
}

#[test]
fn apply_patch_move_to_rejects_existing_scoped_symlink_and_external_destinations() {
    use merry_runtime::{
        CapabilityPolicy, LivePolicyBaseline, LivePolicyHandle, NetworkAccessPolicy,
        WorkspaceAccessPolicy,
    };

    let temp = TempWorkspace::new("patch-move-reject");
    let external = TempWorkspace::new("patch-move-external");
    temp.write_text("allowed/src.txt", "body\n");
    temp.write_text("allowed/taken.txt", "keep\n");
    let tools = WorkspaceTools::new(
        WorkspaceToolsConfig::new(temp.path().to_path_buf())
            .with_patch_write_scope(Some(vec![PathBuf::from("allowed")]))
            .with_forbidden_paths(vec![PathBuf::from("allowed/secret.txt")]),
    )
    .expect("scoped tools");

    let run = |dest: &str| {
        patch_text_outcome(
            &tools,
            &format!(
                "*** Begin Patch\n*** Update File: allowed/src.txt\n*** Move to: {dest}\n*** End Patch"
            ),
        )
    };
    assert_failed_json_for_tool(
        &run("allowed/taken.txt"),
        APPLY_PATCH_TOOL,
        ERROR_FILE_ALREADY_EXISTS,
        Some("allowed/taken.txt"),
        temp.path(),
    );
    assert_failed_json_for_tool(
        &run("outside/dest.txt"),
        APPLY_PATCH_TOOL,
        ERROR_PATH_DENIED,
        Some("outside/dest.txt"),
        temp.path(),
    );
    assert_failed_json_for_tool(
        &run("allowed/secret.txt"),
        APPLY_PATCH_TOOL,
        ERROR_PATH_DENIED,
        Some("allowed/secret.txt"),
        temp.path(),
    );

    #[cfg(unix)]
    {
        fs::create_dir(temp.path().join("allowed/real")).expect("real dir");
        symlink(
            temp.path().join("allowed/real"),
            temp.path().join("allowed/link-dir"),
        )
        .expect("dir symlink");
        symlink(
            temp.path().join("allowed/taken.txt"),
            temp.path().join("allowed/link-file"),
        )
        .expect("file symlink");
        assert_failed_json_for_tool(
            &run("allowed/link-dir/out.txt"),
            APPLY_PATCH_TOOL,
            ERROR_PATH_DENIED,
            Some("allowed/link-dir/out.txt"),
            temp.path(),
        );
        assert_failed_json_for_tool(
            &run("allowed/link-file"),
            APPLY_PATCH_TOOL,
            ERROR_PATH_DENIED,
            Some("allowed/link-file"),
            temp.path(),
        );
        assert!(!temp.path().join("allowed/real/out.txt").exists());
    }

    assert_eq!(read_text(&temp.path().join("allowed/src.txt")), "body\n");
    assert_eq!(read_text(&temp.path().join("allowed/taken.txt")), "keep\n");

    // Runtime permission review must gate external Move to: destinations.
    let handle = LivePolicyHandle::new(LivePolicyBaseline::new(
        true,
        Some(WorkspaceAccessPolicy::new(temp.path(), true)),
        Vec::new(),
        NetworkAccessPolicy::new(CapabilityPolicy::Ask, true),
    ));
    let reviewed = WorkspaceTools::new(
        WorkspaceToolsConfig::new(temp.path().to_path_buf()).with_live_access_policy(handle),
    )
    .expect("reviewed tools");
    let ext_dest = external.path().join("moved.txt");
    let err = apply_patch_blocking_checked(
        &reviewed.state,
        ApplyPatchInput {
            patch: format!(
                "*** Begin Patch\n*** Update File: allowed/src.txt\n*** Move to: {}\n*** End Patch",
                ext_dest.display()
            ),
        },
        None,
        &[],
        &|| false,
    )
    .expect_err("external move destination must require permission review");
    assert!(matches!(err, ToolExecutionError::PermissionRequired(_)));
    assert!(temp.path().join("allowed/src.txt").exists());
    assert!(!ext_dest.exists());
}
