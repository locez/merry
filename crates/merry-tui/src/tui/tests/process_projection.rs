use crate::tui::{
    keymap::Keymap,
    process_output::{CapturedOutput, process_output_preview},
    projector::TuiProjector,
    render::render_to_text,
    state::{CommandView, TimelineItem, TuiState},
    tests::{pending_call_with_args, source},
    theme::TuiTheme,
};
use merry::events::{ErrorInfo, RuntimeEvent, ToolCallId, ToolCallResult, ToolOutput};
use serde_json::json;

#[test]
fn malformed_process_streams_remain_inspectable_as_raw_output() {
    for stream in [
        json!({}),
        json!({"content": "must not disappear"}),
        json!({"text": 7}),
    ] {
        for name in ["stdout", "stderr"] {
            let mut value = json!({"kind": "process_action"});
            value[name] = stream.clone();
            let output = value.to_string();
            assert!(process_output_preview(&output).is_none());
            let captured = CapturedOutput::from_tool_output(ToolOutput::json(&output));
            assert_eq!(captured, CapturedOutput::Text(output.clone()));
            assert_eq!(captured.copy_text(), output);
        }
    }
}

#[test]
fn projector_renders_process_calls_as_ran_with_preview() {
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
            call: pending_call_with_args(
                "call-process",
                "run_process",
                json!({ "command": "python3 hello_world.py", "cwd": "." }),
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new("call-process").unwrap()),
            output: Some(ToolOutput::Json {
                json: r#"{"kind":"process_action","status":{"kind":"exited","code":0},"stdout":{"text":"hello world\n","bytes":12,"truncated":false},"stderr":{"text":"","bytes":0,"truncated":false}}"#.to_owned(),
            }),
            source: source(),
        },
        &mut state,
    );

    assert_eq!(state.timeline().len(), 1);
    state.toggle_command_expanded(0);
    let rendered = render_to_text(&state, 120, 24);
    assert!(
        rendered.contains("Run     python3 hello_world.py"),
        "{rendered}"
    );
    assert!(!rendered.contains("(.)"), "{rendered}");
    assert!(rendered.contains("  hello world"));
    assert!(!rendered.contains("process_action"));
}

#[test]
fn projector_renders_nonzero_process_exit_as_command_result() {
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
                "call-process",
                "run_process",
                json!({ "command": "cargo test -p merry-cli", "cwd": "." }),
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::failed(
                ToolCallId::new("call-process").unwrap(),
                ErrorInfo::new("process_action_failed", "process exited with code 101")
                    .unwrap(),
            ),
            output: Some(ToolOutput::Json {
                json: r#"{"kind":"process_action","status":{"kind":"exited","code":101},"stdout":{"text":"","bytes":0,"truncated":false},"stderr":{"text":"error: test failed\nrerun with --exact\n","bytes":38,"truncated":false}}"#.to_owned(),
            }),
            source: source(),
        },
        &mut state,
    );

    assert_eq!(state.timeline().len(), 1);
    state.toggle_command_expanded(0);
    let rendered = render_to_text(&state, 120, 24);
    assert!(
        rendered
            .lines()
            .any(|line| line.contains("Run     cargo test -p merry-cli")
                && line.contains("-> 101")
                && !line.contains("(.)")),
        "{rendered}"
    );
    assert!(rendered.contains("  error: test failed"));
    assert!(rendered.contains("  rerun with --exact"));
    assert!(!rendered.contains("process_action_failed"));
    assert!(!rendered.contains("! Error"));
}

#[test]
fn projector_keeps_process_start_failure_as_diagnostic() {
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
                "call-process-start-failure",
                "run_process",
                json!({ "command": "missing-command", "cwd": "." }),
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::failed(
                ToolCallId::new("call-process-start-failure").unwrap(),
                ErrorInfo::new("process_action_failed", "failed to start process").unwrap(),
            ),
            output: Some(ToolOutput::Json {
                json: r#"{"kind":"process_action","status":{"kind":"failed_to_start"},"stdout":{"text":"","bytes":0,"truncated":false},"stderr":{"text":"","bytes":0,"truncated":false}}"#.to_owned(),
            }),
            source: source(),
        },
        &mut state,
    );

    state.toggle_command_expanded(0);
    let rendered = render_to_text(&state, 120, 24);
    assert!(
        rendered
            .lines()
            .any(|line| line.contains("Run     missing-command")
                && line.contains("-> failed")
                && !line.contains("(.)")),
        "{rendered}"
    );
    assert!(rendered.contains("process_action_failed"));
    assert!(rendered.contains("failed to start process"));
    assert!(matches!(
        crate::tui::controller::handle_key_action(
            crate::tui::keymap::KeyAction::OpenCommandDetails,
            &mut state
        ),
        crate::tui::controller::ControllerEffect::LoadCommandOutput(_)
    ));
}

#[test]
fn projector_shows_permission_allow_rationale_on_success() {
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
                "call-permission-success",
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
            result: ToolCallResult::succeeded(ToolCallId::new("call-permission-success").unwrap()),
            output: Some(ToolOutput::Json {
                json: r#"{"ok":true,"kind":"process_action","permission_profile_id":"process.permission_request.approved","permission_review":{"source":"model","risk":"low","user_authorization":"high","rationale":"The exact command is grounded in the user's task."}}"#.to_owned(),
            }),
            source: source(),
        },
        &mut state,
    );

    let TimelineItem::Expanded { body, .. } = &state.timeline()[0] else {
        panic!("successful permission call should show an expanded admission result");
    };
    assert!(body.contains("allowed: The exact command is grounded in the user's task."));
    assert!(body.contains("profile: process.permission_request.approved"));
}

#[test]
fn projector_keeps_process_preview_lines_intact() {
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
                "call-process",
                "run_process",
                json!({ "command": "cargo test", "cwd": "." }),
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new("call-process").unwrap()),
            output: Some(ToolOutput::Json {
                json: format!(
                    r#"{{"kind":"process_action","status":{{"kind":"exited","code":0}},"stdout":{{"text":"{}\n","bytes":160,"truncated":false}},"stderr":{{"text":"","bytes":0,"truncated":false}}}}"#,
                    "x".repeat(150)
                ),
            }),
            source: source(),
        },
        &mut state,
    );

    let TimelineItem::Command {
        view: CommandView::Finished { preview, .. },
    } = &state.timeline()[0]
    else {
        panic!("process call should expand with output preview");
    };
    assert_eq!(preview.lines, ["x".repeat(150)]);
    assert!(!preview.truncated);
}

#[test]
fn projector_limits_process_preview_to_five_output_lines() {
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
                "call-process-five-lines",
                "run_process",
                json!({ "command": "printf output", "cwd": "." }),
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new("call-process-five-lines").unwrap()),
            output: Some(ToolOutput::Json {
                json: r#"{"kind":"process_action","status":{"kind":"exited","code":0},"stdout":{"text":"one\ntwo\nthree\nfour\nfive\nsix\n","bytes":28,"truncated":false},"stderr":{"text":"stderr should not be previewed\n","bytes":28,"truncated":false}}"#.to_owned(),
            }),
            source: source(),
        },
        &mut state,
    );

    let TimelineItem::Command {
        view: CommandView::Finished { preview, .. },
    } = &state.timeline()[0]
    else {
        panic!("process call should expand with output preview");
    };
    assert_eq!(preview.lines, ["one", "two", "three", "four", "five"]);
    assert!(preview.truncated);
}

#[test]
fn folded_process_output_renders_and_copies_head_omitted_tail_log_path_and_propagates_tail_utf8() {
    let payload = json!({
        "kind": "process_action",
        "status": {"kind": "exited", "code": 1},
        "stdout": {
            "text": "build header\n",
            "bytes": 40,
            "total_bytes": 100_000,
            "truncated": true,
            "utf8": true,
            "tail_text": "final summary\n",
            "omitted_range": [13, 99_986],
            "tail_utf8": false,
            "log_path": "/tmp/merry-logs-1/p1-stdout.log",
            "log_rotated": true
        },
        "stderr": {
            "text": "stderr head\n",
            "bytes": 24,
            "total_bytes": 80_000,
            "truncated": true,
            "utf8": true,
            "tail_text": "error: boom\n",
            "omitted_range": [12, 79_988],
            "tail_utf8": true,
            "log_path": "/tmp/merry-logs-1/p1-stderr.log"
        }
    })
    .to_string();

    let captured = CapturedOutput::from_tool_output(ToolOutput::json(payload));
    let CapturedOutput::Process { stdout, stderr } = &captured else {
        panic!("expected structured process output");
    };
    assert!(stdout.truncated);
    assert_eq!(
        stdout.utf8,
        Some(false),
        "tail_utf8=false must propagate onto CapturedStream::utf8 even when head is UTF-8"
    );
    assert!(stdout.text.contains("build header"), "{}", stdout.text);
    assert!(
        stdout
            .text
            .contains("omitted 99973 bytes (13..99986 of 100000 total)"),
        "{}",
        stdout.text
    );
    assert!(stdout.text.contains("final summary"), "{}", stdout.text);
    assert!(
        stdout
            .text
            .contains("[full log: /tmp/merry-logs-1/p1-stdout.log (rotated: .prev)]"),
        "{}",
        stdout.text
    );

    assert_eq!(stderr.utf8, Some(true));
    assert!(
        stderr
            .text
            .contains("[full log: /tmp/merry-logs-1/p1-stderr.log]"),
        "{}",
        stderr.text
    );

    let copied = captured.copy_text();
    assert!(copied.contains("build header"));
    assert!(copied.contains("final summary"));
    assert!(copied.contains("/tmp/merry-logs-1/p1-stdout.log"));
    assert!(copied.contains("error: boom"));
    assert!(copied.contains("/tmp/merry-logs-1/p1-stderr.log"));
}

#[test]
fn five_line_preview_preserves_folded_stderr_tail_after_short_unfolded_stdout() {
    // 2 lines of unfolded stdout + folded stderr -> remaining budget = 3 lines,
    // so the omitted notice and final 2 stderr error lines are NEVER clipped.
    let two_stdout = json!({
        "kind": "process_action",
        "status": {"kind": "exited", "code": 101},
        "stdout": {
            "text": "running 10 tests\ntest foo ... FAILED\n",
            "bytes": 37,
            "truncated": false,
            "utf8": true
        },
        "stderr": {
            "text": "Compiling crate v0.1.0\nwarning: noise\n",
            "bytes": 65536,
            "total_bytes": 120_000,
            "truncated": true,
            "utf8": true,
            "tail_text": "noise 1\nnoise 2\nerror[E0308]: mismatched types\nerror: aborting due to 1 previous error\n",
            "omitted_range": [8192, 62_656],
            "tail_utf8": true
        }
    })
    .to_string();

    let preview = process_output_preview(&two_stdout).expect("valid process preview");
    assert_eq!(preview.lines.len(), 5, "{:?}", preview.lines);
    assert!(preview.truncated);
    assert_eq!(preview.lines[0], "running 10 tests");
    assert_eq!(preview.lines[1], "test foo ... FAILED");
    assert!(preview.lines[2].contains("omitted"), "{:?}", preview.lines);
    assert_eq!(preview.lines[3], "error[E0308]: mismatched types");
    assert_eq!(preview.lines[4], "error: aborting due to 1 previous error");

    // 4 lines of unfolded stdout + folded stderr -> remaining budget = 1 line -> keeps final stderr error line.
    let four_stdout = json!({
        "kind": "process_action",
        "status": {"kind": "exited", "code": 1},
        "stdout": {
            "text": "s1\ns2\ns3\ns4\n",
            "bytes": 12,
            "truncated": false
        },
        "stderr": {
            "text": "head err\n",
            "bytes": 64,
            "total_bytes": 90_000,
            "truncated": true,
            "tail_text": "mid\nfatal root cause\n",
            "omitted_range": [9, 89_980]
        }
    })
    .to_string();
    let preview4 = process_output_preview(&four_stdout).expect("valid process preview");
    assert_eq!(preview4.lines, ["s1", "s2", "s3", "s4", "fatal root cause"]);
    assert!(preview4.truncated);

    // Empty stdout + folded stderr -> keeps head line, omitted notice, and final 3 tail lines.
    let empty_stdout = json!({
        "kind": "process_action",
        "status": {"kind": "exited", "code": 1},
        "stdout": { "text": "", "bytes": 0, "truncated": false },
        "stderr": {
            "text": "stderr first\nstderr second\n",
            "bytes": 64,
            "total_bytes": 90_000,
            "truncated": true,
            "tail_text": "t1\nt2\nt3\nt4\n",
            "omitted_range": [27, 89_988]
        }
    })
    .to_string();
    let preview_stderr_only = process_output_preview(&empty_stdout).expect("valid preview");
    assert_eq!(preview_stderr_only.lines.len(), 5);
    assert_eq!(preview_stderr_only.lines[0], "stderr first");
    assert!(preview_stderr_only.lines[1].contains("omitted"));
    assert_eq!(&preview_stderr_only.lines[2..], ["t2", "t3", "t4"]);
    assert!(preview_stderr_only.truncated);
}

#[test]
fn collapsed_multiline_run_previews_separate_lines_and_strip_controls() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();

    let ok_output = r#"{"kind":"process_action","status":{"kind":"exited","code":0},"stdout":{"text":"ok\n","bytes":3,"truncated":false},"stderr":{"text":"","bytes":0,"truncated":false}}"#;
    let cases = [
        ("call-pwd-find", "pwd\nfind . -maxdepth 2", "."),
        (
            "call-git-multi",
            "git diff --check\ngit diff -- calc.py test_calc.py\ngit status --short",
            ".",
        ),
        (
            "call-crlf-tabs-ansi",
            "echo\t\x1b[31mred\x1b[0m\r\n\n  printf   '\x00ok\x07'\x1b]0;title\x07\rls\t-la\n",
            "crates/merry-tui",
        ),
        ("call-controls-only", "\n\t\r\x1b[31m\x00\x07", "."),
    ];

    for (id, command, cwd) in cases {
        projector.apply(
            RuntimeEvent::ToolCallStarted {
                call: pending_call_with_args(
                    id,
                    "run_process",
                    json!({ "command": command, "cwd": cwd }),
                ),
                source: source(),
            },
            &mut state,
        );
        if id == "call-crlf-tabs-ansi" {
            let running = render_to_text(&state, 140, 24);
            assert!(
                running.contains("echo red ↵ printf 'ok' ↵ ls -la")
                    && running.contains("in crates/merry-tui"),
                "{running}"
            );
        }
        projector.apply(
            RuntimeEvent::ToolCallFinished {
                result: ToolCallResult::succeeded(ToolCallId::new(id).unwrap()),
                output: Some(ToolOutput::Json {
                    json: ok_output.to_owned(),
                }),
                source: source(),
            },
            &mut state,
        );
    }

    // All commands remain collapsed; rendered preview must separate lines cleanly
    // without concatenating adjacent tokens or leaking control/ANSI sequences.
    let rendered = render_to_text(&state, 140, 24);
    assert!(
        rendered.contains("Run     pwd ↵ find . -maxdepth 2"),
        "{rendered}"
    );
    assert!(!rendered.contains("pwdfind"), "{rendered}");
    assert!(
        rendered.contains(
            "Run     git diff --check ↵ git diff -- calc.py test_calc.py ↵ git status --short"
        ),
        "{rendered}"
    );
    assert!(!rendered.contains("--checkgit"), "{rendered}");
    assert!(!rendered.contains("test_calc.pygit"), "{rendered}");
    assert!(
        rendered.lines().any(|line| {
            line.contains("Run     echo red ↵ printf 'ok' ↵ ls -la")
                && line.contains("in crates/merry-tui")
        }),
        "{rendered}"
    );
    assert!(rendered.contains("Run     run_process"), "{rendered}");
    assert!(!rendered.contains("[31m"), "{rendered}");
    assert!(!rendered.contains("title"), "{rendered}");
    assert!(
        !rendered
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r')),
        "{rendered}"
    );

    // Raw multi-line command remains intact on CommandView::Finished for inspection/copy.
    let TimelineItem::Command {
        view: CommandView::Finished { command, .. },
    } = &state.timeline()[0]
    else {
        panic!("expected finished command at index 0");
    };
    assert_eq!(command, "pwd\nfind . -maxdepth 2");

    // Collapsed separator `↵` renders muted and restarts command highlighting on the next line.
    let spans = crate::tui::render::command_spans(&state, "pwd ↵ find . -maxdepth 2");
    let theme = TuiTheme::default();
    let sep = spans.iter().find(|span| span.content == "↵").unwrap();
    assert_eq!(
        sep.style.fg,
        theme.color(crate::tui::theme::SemanticColor::Muted)
    );
    let find_span = spans.iter().find(|span| span.content == "find").unwrap();
    assert_eq!(
        find_span.style.fg,
        theme.color(crate::tui::theme::SemanticColor::Command)
    );
    assert!(
        find_span
            .style
            .add_modifier
            .contains(ratatui::style::Modifier::BOLD)
    );
}

#[test]
fn multiline_trailing_parenthesized_subshell_is_never_misparsed_as_cwd_metadata() {
    use crate::tui::{render::render_to_buffer, tests::find_cell_color, theme::SemanticColor};

    let ok_output = r#"{"kind":"process_action","status":{"kind":"exited","code":0},"stdout":{"text":"ok\n","bytes":3,"truncated":false},"stderr":{"text":"","bytes":0,"truncated":false}}"#;
    let fail_output = r#"{"kind":"process_action","status":{"kind":"exited","code":2},"stdout":{"text":"","bytes":0,"truncated":false},"stderr":{"text":"boom\n","bytes":5,"truncated":false}}"#;

    // 1. Default cwd ("."): `(find .)` on a subsequent line stays command text in
    //    Running, Finished (success + failure), and Expanded states.
    for (exit_code, output) in [(0, ok_output), (2, fail_output)] {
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
                call: pending_call_with_args(
                    "call-subshell",
                    "run_process",
                    json!({ "command": "pwd\n(find .)", "cwd": "." }),
                ),
                source: source(),
            },
            &mut state,
        );

        let running = render_to_text(&state, 120, 24);
        assert!(running.contains("pwd ↵ (find .)"), "{running}");
        assert!(!running.contains("in find ."), "{running}");

        let result = if exit_code == 0 {
            ToolCallResult::succeeded(ToolCallId::new("call-subshell").unwrap())
        } else {
            ToolCallResult::failed(
                ToolCallId::new("call-subshell").unwrap(),
                ErrorInfo::new("process_action_failed", "exited with code 2").unwrap(),
            )
        };
        projector.apply(
            RuntimeEvent::ToolCallFinished {
                result,
                output: Some(ToolOutput::Json {
                    json: output.to_owned(),
                }),
                source: source(),
            },
            &mut state,
        );

        // Collapsed Finished header
        let collapsed = render_to_text(&state, 120, 24);
        assert!(
            collapsed.contains("Run     pwd ↵ (find .)"),
            "exit={exit_code}\n{collapsed}"
        );
        assert!(
            !collapsed.contains("in find ."),
            "exit={exit_code}\n{collapsed}"
        );
        if exit_code != 0 {
            assert!(collapsed.contains("-> 2"), "{collapsed}");
        }

        // Verify cell colors: `(find` is styled as command (not muted metadata).
        let buf = render_to_buffer(&state, 120, 24);
        let theme = TuiTheme::default();
        assert_eq!(
            find_cell_color(&buf, "pwd"),
            theme.color(SemanticColor::Command)
        );
        assert_eq!(
            find_cell_color(&buf, "(find"),
            theme.color(SemanticColor::Command)
        );

        // Expanded Finished header
        state.toggle_command_expanded(0);
        let expanded = render_to_text(&state, 120, 24);
        assert!(
            expanded.contains("Run     pwd ↵ (find .)"),
            "exit={exit_code}\n{expanded}"
        );
        assert!(
            !expanded.contains("in find ."),
            "exit={exit_code}\n{expanded}"
        );

        // Raw command copy payload stays intact.
        let TimelineItem::Command {
            view: CommandView::Finished { command, cwd, .. },
        } = &state.timeline()[0]
        else {
            panic!("expected finished command");
        };
        assert_eq!(command, "pwd\n(find .)");
        assert_eq!(cwd, ".");
    }

    // 2. Explicit non-default cwd ("sub/dir"): both `(find .)` command text and
    //    `in sub/dir` muted metadata render accurately across Running, Collapsed, Expanded.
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
            call: pending_call_with_args(
                "call-subshell-cwd",
                "run_process",
                json!({ "command": "pwd\n(find .)", "cwd": "sub/dir" }),
            ),
            source: source(),
        },
        &mut state,
    );
    let running_cwd = render_to_text(&state, 120, 24);
    assert!(
        running_cwd.contains("pwd ↵ (find .)")
            && running_cwd.contains("in sub/dir")
            && !running_cwd.contains("in find ."),
        "{running_cwd}"
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new("call-subshell-cwd").unwrap()),
            output: Some(ToolOutput::Json {
                json: ok_output.to_owned(),
            }),
            source: source(),
        },
        &mut state,
    );

    for expand in [false, true] {
        if expand {
            state.toggle_command_expanded(0);
        }
        let text = render_to_text(&state, 120, 24);
        assert!(
            text.lines().any(|line| {
                line.contains("Run     pwd ↵ (find .)") && line.contains("in sub/dir")
            }),
            "expand={expand}\n{text}"
        );
        assert!(!text.contains("in find ."), "expand={expand}\n{text}");
        let buf = render_to_buffer(&state, 120, 24);
        let theme = TuiTheme::default();
        assert_eq!(
            find_cell_color(&buf, "(find"),
            theme.color(SemanticColor::Command)
        );
        assert_eq!(
            find_cell_color(&buf, "in sub/dir"),
            theme.color(SemanticColor::Muted)
        );
    }

    // 3. Literal `" -> "` inside a command is not misparsed as a failure status.
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "call-arrow",
                "run_process",
                json!({ "command": "echo 'a -> b'\n(find .)", "cwd": "." }),
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new("call-arrow").unwrap()),
            output: Some(ToolOutput::Json {
                json: ok_output.to_owned(),
            }),
            source: source(),
        },
        &mut state,
    );
    let arrow_text = render_to_text(&state, 120, 24);
    assert!(
        arrow_text.contains("Run     echo 'a -> b' ↵ (find .)"),
        "{arrow_text}"
    );
    assert!(!arrow_text.contains("in find ."), "{arrow_text}");
}
