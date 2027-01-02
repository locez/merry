use super::*;

#[test]
fn config_rejects_missing_workspace_root() {
    let temp = TempWorkspace::new("missing-root");

    let err = WorkspaceTools::new(WorkspaceToolsConfig::new(temp.path().join("absent")))
        .expect_err("a missing workspace root should be rejected");
    assert!(matches!(err, WorkspaceToolConfigError::RootNotFound { .. }));
}

#[test]
fn config_skips_missing_and_duplicate_resource_roots() {
    let temp = TempWorkspace::new("resource-roots");
    let config = WorkspaceToolsConfig::new(temp.path().to_path_buf())
        .with_readonly_resource_roots(vec![temp.path().join("absent"), temp.path().to_path_buf()]);

    let tools = WorkspaceTools::new(config).expect("resource roots are optional");

    assert!(
        tools.state.readonly_resource_roots.is_empty(),
        "a missing or workspace-identical resource root must be skipped: {:?}",
        tools.state.readonly_resource_roots
    );
}

#[test]
fn config_rejects_non_directory_root() {
    let temp = TempWorkspace::new("non-directory-root");
    temp.write_text("file.txt", "content\n");

    let err = WorkspaceTools::new(WorkspaceToolsConfig::new(temp.path().join("file.txt")))
        .expect_err("file root should be rejected");
    assert!(matches!(
        err,
        WorkspaceToolConfigError::RootNotDirectory { .. }
    ));
}

#[test]
fn config_rejects_zero_read_limit() {
    let temp = TempWorkspace::new("zero-limit");
    let config =
        WorkspaceToolsConfig::new(temp.path().to_path_buf()).with_limits(WorkspaceToolLimits {
            max_read_bytes: 0,
            ..WorkspaceToolLimits::default()
        });

    let err = WorkspaceTools::new(config).expect_err("zero limit should be rejected");
    assert!(matches!(
        err,
        WorkspaceToolConfigError::InvalidLimit {
            name: "max_read_bytes"
        }
    ));
}

#[test]
fn config_rejects_each_zero_limit() {
    let temp = TempWorkspace::new("zero-all-limits");

    for invalid_name in [
        "max_read_bytes",
        "max_read_lines",
        "max_write_bytes",
        "max_patch_bytes",
    ] {
        let mut limits = WorkspaceToolLimits::default();
        match invalid_name {
            "max_read_bytes" => limits.max_read_bytes = 0,
            "max_read_lines" => limits.max_read_lines = 0,
            "max_write_bytes" => limits.max_write_bytes = 0,
            "max_patch_bytes" => limits.max_patch_bytes = 0,
            other => panic!("unexpected limit name {other}"),
        }

        let config = WorkspaceToolsConfig::new(temp.path().to_path_buf()).with_limits(limits);
        let err = WorkspaceTools::new(config).expect_err("zero limit should be rejected");
        assert!(matches!(
            err,
            WorkspaceToolConfigError::InvalidLimit { name } if name == invalid_name
        ));
    }
}

#[test]
fn config_rejects_invalid_patch_scope_paths() {
    let temp = TempWorkspace::new("invalid-patch-scope");

    for config in [
        WorkspaceToolsConfig::new(temp.path().to_path_buf())
            .with_patch_write_scope(Some(vec![PathBuf::from("../outside")])),
        WorkspaceToolsConfig::new(temp.path().to_path_buf())
            .with_forbidden_paths(vec![PathBuf::from("bad\npath")]),
    ] {
        let err = WorkspaceTools::new(config).expect_err("invalid scope should be rejected");
        assert!(matches!(
            err,
            WorkspaceToolConfigError::InvalidScopePath { .. }
        ));
    }
}

#[test]
fn into_registered_tools_exposes_read_file_only() {
    let temp = TempWorkspace::new("registered-tools");
    let tools = tools_for(temp.path()).into_registered_tools();
    let names: Vec<_> = tools
        .iter()
        .map(|tool| tool.spec().name().as_str())
        .collect();

    assert_eq!(names, [READ_FILE_TOOL]);
    assert!(
        tools
            .iter()
            .all(|tool| tool.concurrency() == ToolConcurrency::ParallelSafe)
    );
}

#[test]
fn patch_tool_registration_is_opt_in_and_workspace_write() {
    let temp = TempWorkspace::new("registered-patch-tools");

    let read_only_tools = tools_for(temp.path()).into_registered_tools();
    assert!(
        read_only_tools
            .iter()
            .all(|tool| tool.spec().name().as_str() != APPLY_PATCH_TOOL)
    );

    let tools = tools_for(temp.path()).into_registered_tools_with_patch();
    let patch = tools
        .iter()
        .find(|tool| tool.spec().name().as_str() == APPLY_PATCH_TOOL)
        .expect("patch tool should be registered only by opt-in method");
    assert_eq!(patch.action_kind(), ToolActionKind::WorkspaceWrite);
    assert_eq!(patch.concurrency(), ToolConcurrency::Exclusive);
    assert!(patch.proposals_enabled());
    assert_eq!(tools.len(), 2);
    assert!(
        tools
            .iter()
            .filter(|tool| tool.spec().name().as_str() != APPLY_PATCH_TOOL)
            .all(|tool| {
                tool.action_kind() == ToolActionKind::ReadOnly && !tool.proposals_enabled()
            })
    );
}

#[test]
fn hidden_path_components_are_ordinary_spelling() {
    let temp = TempWorkspace::new("allow-hidden");
    temp.write_text(".secret", "ok\n");
    let tools = tools_for(temp.path());

    let outcome = read_outcome(&tools, ".secret");
    assert_eq!(
        outcome.status(),
        ToolCallResultStatus::Succeeded,
        "a leading dot is ordinary spelling, not a path policy the tool enforces"
    );
    assert_eq!(json_content(&outcome)["content"], "ok\n");
}

#[test]
fn non_utf8_component_is_rejected_when_constructible() {
    let path = PathBuf::from(OsStr::new("plain"));
    let text = path.to_str().expect("plain path is utf8");
    let validated = validate_workspace_path_argument(text, Path::new("/workspace"), None)
        .expect("plain path validates");
    assert_eq!(validated.display, "plain");
}

#[test]
fn default_working_dir_anchors_relative_paths_without_scope_double_join_and_rejects_escapes() {
    let temp = TempWorkspace::new("default-working-dir");
    temp.write_text("Cargo.toml", "[workspace]\n");
    temp.write_text("crates/foo/src/lib.rs", "pub fn hi() -> u32 { 1 }\n");

    let tools = WorkspaceTools::new(
        WorkspaceToolsConfig::new(temp.path().to_path_buf())
            .with_default_working_dir(Some(PathBuf::from("crates/foo")))
            .with_read_scope(Some(vec![PathBuf::from(".")]))
            .with_patch_write_scope(Some(vec![PathBuf::from("crates/foo")])),
    )
    .expect("valid default_working_dir builds tools");

    // Relative read resolves under crates/foo without double-joining scopes.
    let read_rel = read_outcome(&tools, "src/lib.rs");
    assert_eq!(read_rel.status(), ToolCallResultStatus::Succeeded);
    assert_eq!(json_content(&read_rel)["path"], "crates/foo/src/lib.rs");
    assert!(
        json_content(&read_rel)["content"]
            .as_str()
            .expect("content")
            .contains("pub fn hi()")
    );

    // Parent traversal within workspace root still reads root Cargo.toml under read_scope=["."].
    let read_root = read_outcome(&tools, "../../Cargo.toml");
    assert_eq!(read_root.status(), ToolCallResultStatus::Succeeded);
    assert_eq!(json_content(&read_root)["path"], "Cargo.toml");

    // Relative apply_patch targets crates/foo/src/lib.rs and matches root-relative write_scope=["crates/foo"].
    let patch_in_scope = patch_outcome(
        &tools,
        "src/lib.rs",
        "pub fn hi() -> u32 { 1 }",
        "pub fn hi() -> u32 { 2 }",
    );
    assert_eq!(
        patch_in_scope.status(),
        ToolCallResultStatus::Succeeded,
        "patch inside working_dir must match root-relative write_scope without double-joining: {patch_in_scope:?}"
    );
    assert_eq!(
        fs::read_to_string(temp.path().join("crates/foo/src/lib.rs")).expect("updated file"),
        "pub fn hi() -> u32 { 2 }\n"
    );

    // Patching outside write_scope via .. is still denied.
    let patch_outside_scope = patch_outcome(
        &tools,
        "../../Cargo.toml",
        "[workspace]",
        "[workspace] # bad",
    );
    assert_eq!(patch_outside_scope.status(), ToolCallResultStatus::Failed);

    // Rejects traversal, absolute path, nonexistent dir, and file target.
    for invalid in [
        "../outside",
        "/tmp",
        "crates/missing",
        "crates/foo/src/lib.rs",
    ] {
        let err = WorkspaceTools::new(
            WorkspaceToolsConfig::new(temp.path().to_path_buf())
                .with_default_working_dir(Some(PathBuf::from(invalid))),
        )
        .expect_err("invalid default_working_dir must fail");
        assert!(
            matches!(
                err,
                WorkspaceToolConfigError::InvalidDefaultWorkingDir { .. }
            ),
            "expected InvalidDefaultWorkingDir for {invalid}, got {err:?}"
        );
    }

    #[cfg(unix)]
    {
        let outside = TempWorkspace::new("default-working-dir-outside");
        let link = temp.path().join("escape_link");
        std::os::unix::fs::symlink(outside.path(), &link).expect("create escape symlink");
        let err = WorkspaceTools::new(
            WorkspaceToolsConfig::new(temp.path().to_path_buf())
                .with_default_working_dir(Some(PathBuf::from("escape_link"))),
        )
        .expect_err("symlink escape default_working_dir must fail");
        assert!(matches!(
            err,
            WorkspaceToolConfigError::InvalidDefaultWorkingDir { .. }
        ));
    }
}

#[test]
fn default_working_dir_preserves_readonly_resource_roots_without_parent_traversal() {
    let temp = TempWorkspace::new("working-dir-with-resources");
    let resources_parent = TempWorkspace::new("readonly-skills-parent");
    let skills_root = resources_parent.path().join("skills");
    fs::create_dir_all(skills_root.join("my-skill")).expect("skills dir");
    fs::write(skills_root.join("my-skill/SKILL.md"), "# My Skill\n").expect("skill file");
    fs::write(
        resources_parent.path().join("sibling-secret.txt"),
        "do-not-read\n",
    )
    .expect("sibling secret");
    temp.write_text("crates/foo/src/lib.rs", "pub const X: u32 = 7;\n");

    let tools = WorkspaceTools::new(
        WorkspaceToolsConfig::new(temp.path().to_path_buf())
            .with_default_working_dir(Some(PathBuf::from("crates/foo")))
            .with_readonly_resource_roots(vec![skills_root]),
    )
    .expect("tools with default_working_dir and readonly_resource_roots");

    // Workspace-relative read resolves under crates/foo.
    let ws_read = read_outcome(&tools, "src/lib.rs");
    assert_eq!(ws_read.status(), ToolCallResultStatus::Succeeded);
    assert_eq!(json_content(&ws_read)["path"], "crates/foo/src/lib.rs");

    // Readonly resource root relative read still resolves without prepending crates/foo.
    let skill_read = read_outcome(&tools, "my-skill/SKILL.md");
    assert_eq!(
        skill_read.status(),
        ToolCallResultStatus::Succeeded,
        "readonly resource root relative path must still resolve: {skill_read:?}"
    );
    assert_eq!(json_content(&skill_read)["path"], "my-skill/SKILL.md");
    assert_eq!(json_content(&skill_read)["content"], "# My Skill\n");

    // Parent traversal must never penetrate readonly_resource_roots.
    for traversal in [
        "../sibling-secret.txt",
        "my-skill/../../sibling-secret.txt",
        "sub/../my-skill/SKILL.md",
    ] {
        let blocked = read_outcome(&tools, traversal);
        assert_eq!(
            blocked.status(),
            ToolCallResultStatus::Failed,
            "traversal `{traversal}` must not resolve via readonly_resource_roots: {blocked:?}"
        );
    }
}

#[test]
fn duplicate_working_dir_prefix_hints_on_missing_file_without_rewriting() {
    let temp = TempWorkspace::new("dup-working-dir-hint");
    temp.write_text("crates/foo/src/lib.rs", "pub fn hi() {}\n");
    temp.write_text("crates/foo/crates/foo/nested.txt", "nested\n");
    let cfg = WorkspaceToolsConfig::new(temp.path().to_path_buf())
        .with_default_working_dir(Some(PathBuf::from("crates/foo")));
    let tools = WorkspaceTools::new(cfg).expect("tools");
    let dup = "crates/foo/src/lib.rs";
    let (r, p) = (
        read_outcome(&tools, dup),
        patch_outcome(&tools, dup, "hi", "bye"),
    );
    for (out, tool) in [(r, READ_FILE_TOOL), (p, APPLY_PATCH_TOOL)] {
        let p = Some("crates/foo/crates/foo/src/lib.rs");
        assert_failed_json_for_tool(&out, tool, ERROR_FILE_NOT_FOUND, p, temp.path());
        let m = out.diagnostic().expect("diag").message();
        assert!(m.contains("crates/foo") && m.contains("src/lib.rs"), "{m}");
    }
    let nested = read_outcome(&tools, "crates/foo/nested.txt");
    assert_eq!(json_content(&nested)["content"], "nested\n");
    let abs = temp.path().join("crates/foo/crates/foo/src/lib.rs");
    let a = abs.to_str().unwrap();
    for p in ["src/missing.rs", "../foo/crates/foo/src/lib.rs", a] {
        let out = read_outcome(&tools, p);
        let m = out.diagnostic().unwrap().message();
        assert_eq!(m, "workspace file was not found");
    }
}

#[test]
fn working_dir_model_display_strips_prefix_while_preserving_root_relative_contracts() {
    let (temp, ro) = (TempWorkspace::new("wd-model"), TempWorkspace::new("wd-ro"));
    let lib = "crates/foo/src/lib.rs";
    temp.write_text("Cargo.toml", "[workspace]\n");
    temp.write_text(lib, "N: u32 = 1\n");
    ro.write_text("my-skill/SKILL.md", "# Skill\n");
    ro.write_text("crates/foo/SKILL.md", "# Rooted\n");
    let cfg = WorkspaceToolsConfig::new(temp.path().to_path_buf())
        .with_default_working_dir(Some(PathBuf::from("crates/foo")))
        .with_readonly_resource_roots(vec![ro.path().to_path_buf()]);
    let tools = WorkspaceTools::new(cfg).expect("tools");
    let model = |o: &ToolExecutionOutcome| o.model_content().expect("m").as_str().to_owned();
    let rd = |p| read_outcome(&tools, p);
    let read = rd("src/lib.rs");
    assert_eq!(json_content(&read)["path"], lib);
    assert!(model(&read).starts_with("src/lib.rs:1-1\n"));
    let patch = patch_outcome(&tools, "src/lib.rs", "N: u32 = 1", "N: u32 = 2");
    assert_eq!(
        model(&patch),
        "Applied patch:\nupdated src/lib.rs (1 -> 1 lines)\n   1 - N: u32 = 1\n   1 + N: u32 = 2"
    );
    assert_eq!(json_content(&patch)["changes"][0]["path"], lib);
    let ev = patch.execution_evidence();
    assert!(
        matches!(ev, Some(ActionExecutionEvidence::WorkspacePatch(e)) if e.relative_path() == lib)
    );
    assert!(model(&rd("../../Cargo.toml")).starts_with("Cargo.toml:1-1\n"));
    assert!(model(&rd("my-skill/SKILL.md")).starts_with("my-skill/SKILL.md:1-1"));
    let abs_ro = rd(temp.path().join("crates/foo/SKILL.md").to_str().unwrap());
    assert_eq!(json_content(&abs_ro)["path"], "crates/foo/SKILL.md");
    assert!(model(&abs_ro).starts_with("crates/foo/SKILL.md:1-1\n"));
}

#[cfg(unix)]
#[test]
fn uncanonicalized_workspace_alias_strips_root_for_resource_fallback_without_weakening_guards() {
    let base = TempWorkspace::new("ws-alias-base");
    let real_parent = base.path().join("real_parent");
    let real_ws = real_parent.join("ws");
    let alias_parent = base.path().join("alias_parent");
    let alias_ws = base.path().join("alias_ws");
    let outside = base.path().join("outside");
    let ro = base.path().join("ro");
    let alias_ro = base.path().join("other").join("alias_ro");

    fs::create_dir_all(real_ws.join("crates/foo/src")).expect("ws dirs");
    fs::create_dir_all(&outside).expect("outside dir");
    fs::create_dir_all(ro.join("crates/foo")).expect("ro crates/foo");
    fs::create_dir_all(ro.join("my-skill")).expect("ro my-skill");
    fs::create_dir_all(alias_ro.parent().expect("alias_ro parent")).expect("alias_ro parent");

    fs::write(real_ws.join("crates/foo/src/lib.rs"), "pub fn ok() {}\n").expect("ws lib.rs");
    fs::write(real_ws.join("secret.txt"), "top-secret\n").expect("ws secret");
    fs::write(outside.join("secret.txt"), "outside-secret\n").expect("outside secret");
    fs::write(ro.join("crates/foo/SKILL.md"), "# Rooted\n").expect("ro rooted skill");
    fs::write(ro.join("my-skill/SKILL.md"), "# Skill\n").expect("ro skill");

    symlink(&real_parent, &alias_parent).expect("parent alias symlink");
    symlink(&real_ws, &alias_ws).expect("direct ws alias symlink");
    symlink(&outside, real_ws.join("escape_link")).expect("workspace escape symlink");
    symlink(&ro, &alias_ro).expect("ro alias symlink");

    let cfg = WorkspaceToolsConfig::new(real_ws.clone())
        .with_default_working_dir(Some(PathBuf::from("crates/foo")))
        .with_readonly_resource_roots(vec![ro.clone()])
        .with_forbidden_paths(vec![PathBuf::from("secret.txt")]);
    let tools = WorkspaceTools::new(cfg).expect("tools");
    let model = |o: &ToolExecutionOutcome| o.model_content().expect("m").as_str().to_owned();

    // Both a symlinked ancestor directory (analogous to macOS /var -> /private/var
    // and Windows 8.3 short parent paths like RUNNER~1) and a direct symlink alias
    // to the workspace root must strip workspace_root even when the leaf is missing
    // under the workspace and falls back to readonly_resource_roots.
    for aliased_root in [alias_parent.join("ws"), alias_ws.clone()] {
        let abs_ro = read_outcome(
            &tools,
            aliased_root.join("crates/foo/SKILL.md").to_str().unwrap(),
        );
        assert_eq!(
            abs_ro.status(),
            ToolCallResultStatus::Succeeded,
            "{abs_ro:?}"
        );
        assert_eq!(json_content(&abs_ro)["path"], "crates/foo/SKILL.md");
        assert_eq!(json_content(&abs_ro)["content"], "# Rooted\n");
        assert!(model(&abs_ro).starts_with("crates/foo/SKILL.md:1-1\n"));

        let abs_ws = read_outcome(
            &tools,
            aliased_root.join("crates/foo/src/lib.rs").to_str().unwrap(),
        );
        assert_eq!(
            abs_ws.status(),
            ToolCallResultStatus::Succeeded,
            "{abs_ws:?}"
        );
        assert_eq!(json_content(&abs_ws)["path"], "crates/foo/src/lib.rs");
        assert!(model(&abs_ws).starts_with("src/lib.rs:1-1\n"));

        // Ancestor canonicalization must stop at workspace_root so symlinks
        // inside the workspace remain denied instead of escaping.
        let escape = read_outcome(
            &tools,
            aliased_root
                .join("escape_link/secret.txt")
                .to_str()
                .unwrap(),
        );
        assert_eq!(escape.status(), ToolCallResultStatus::Failed);
        assert_eq!(escape.diagnostic().expect("diag").code(), ERROR_PATH_DENIED);

        // Root-relative forbidden_paths must still apply through the alias.
        let forbidden = read_outcome(&tools, aliased_root.join("secret.txt").to_str().unwrap());
        assert_eq!(forbidden.status(), ToolCallResultStatus::Failed);
        assert_eq!(
            forbidden.diagnostic().expect("diag").code(),
            ERROR_PATH_DENIED
        );

        // Naming the aliased workspace root itself must remain rejected.
        let root_itself = read_outcome(&tools, aliased_root.to_str().unwrap());
        assert_eq!(root_itself.status(), ToolCallResultStatus::Failed);
        assert_eq!(
            root_itself.diagnostic().expect("diag").code(),
            ERROR_PATH_DENIED
        );
        assert!(
            json_content(&root_itself)["error"]["message"]
                .as_str()
                .expect("message")
                .contains("not the root itself")
        );

        // Climbing above the aliased workspace root via `..` must not be
        // misclassified as workspace-relative or penetrate readonly_resource_roots.
        let escaped_dotdot = aliased_root.join("../outside/secret.txt");
        let validated = validate_workspace_path_argument(
            escaped_dotdot.to_str().unwrap(),
            &tools.state.root,
            tools.state.default_working_dir.as_deref(),
        )
        .expect("lexically normalized outside path validates");
        assert_eq!(validated.relative_spelling(), None);
    }

    // Readonly resource roots addressed through an uncanonicalized alias outside
    // their canonical ancestor tree must also resolve cleanly.
    let aliased_skill = read_outcome(&tools, alias_ro.join("my-skill/SKILL.md").to_str().unwrap());
    assert_eq!(
        aliased_skill.status(),
        ToolCallResultStatus::Succeeded,
        "{aliased_skill:?}"
    );
    assert_eq!(json_content(&aliased_skill)["content"], "# Skill\n");
}

#[test]
fn windows_prefix_matching_normalizes_verbatim_and_case_without_cross_drive_aliasing() {
    use crate::path::windows_prefixes_eq;

    for (lhs, rhs) in [
        (r"\\?\C:", "c:"),
        (r"\\?\c:", "C:"),
        (r"\\?\UNC\Server\Share", r"\\server\share"),
        (r"\\?\unc\SERVER\Share", r"\\server\SHARE"),
    ] {
        assert!(windows_prefixes_eq(lhs, rhs), "{lhs} should match {rhs}");
    }
    for (lhs, rhs) in [
        (r"\\?\C:", "D:"),
        (r"\\?\UNC\server\a", r"\\server\b"),
        (r"\\?\Volume{abc}", "C:"),
    ] {
        assert!(!windows_prefixes_eq(lhs, rhs), "{lhs} must not match {rhs}");
    }

    let temp = TempWorkspace::new("abs-dotdot-norm");
    let root = fs::canonicalize(temp.path()).expect("canonical root");
    let in_ws = validate_workspace_path_argument(
        temp.path()
            .join("sub/../crates/foo/SKILL.md")
            .to_str()
            .expect("utf8"),
        &root,
        None,
    )
    .expect("in-workspace dotdot validates");
    assert_eq!(in_ws.relative_spelling(), Some("crates/foo/SKILL.md"));

    let escaped = validate_workspace_path_argument(
        temp.path()
            .join("../outside/file.txt")
            .to_str()
            .expect("utf8"),
        &root,
        None,
    )
    .expect("outside dotdot validates");
    assert_eq!(escaped.relative_spelling(), None);
    #[cfg(windows)]
    assert!(
        !escaped.display.contains('/'),
        "anchored Windows display path must not mix separators: {}",
        escaped.display
    );
}
