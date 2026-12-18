use crate::tui::{
    keymap::Keymap,
    projector::TuiProjector,
    render::render_to_text,
    state::{TimelineItem, TuiState},
    tests::{pending_call_with_args, source},
    theme::TuiTheme,
};
use merry::events::SessionTranscriptItem;
use merry::events::{ErrorInfo, RuntimeEvent, ToolCallId, ToolCallResult, ToolOutput};
use serde_json::json;

#[test]
fn successful_read_output_follows_display_policy_live_and_on_resume() {
    for show_output in [false, true] {
        for replay in [false, true] {
            for output in [
                ToolOutput::Json {
                    json: json!({
                        "ok": true,
                        "tool": "read_file",
                        "path": "notes.txt",
                        "start_line": 2,
                        "end_line": 4,
                        "content": "read-output-marker\nsecond line\nthird line\n",
                        "truncated": true,
                    })
                    .to_string(),
                },
                ToolOutput::Text {
                    text: "read-output-marker".to_owned(),
                },
            ] {
                let mut state = read_state(show_output);
                let result = successful_read_result();

                project_read_result(
                    &mut state,
                    replay,
                    result,
                    output,
                    json!({"path": "notes.txt", "start_line": 2, "max_lines": 3}),
                );

                let collapsed = render_to_text(&state, 120, 24);
                assert!(collapsed.contains("Read    notes.txt"), "{collapsed}");
                assert!(!collapsed.contains("read_file path="), "{collapsed}");
                assert!(
                    !collapsed.contains("read-output-marker"),
                    "read output stays folded until clicked open: replay={replay}"
                );
                assert_eq!(collapsed.contains('▸'), show_output);

                state.toggle_command_expanded(0);
                let rendered = render_to_text(&state, 120, 24);
                assert_eq!(
                    rendered.contains("read-output-marker"),
                    show_output,
                    "read output policy must hold for live and replayed results: replay={replay}"
                );
            }
        }
    }
}

#[test]
fn failed_read_output_stays_visible_live_and_on_resume() {
    for show_output in [false, true] {
        for replay in [false, true] {
            let mut state = read_state(show_output);
            let result = ToolCallResult::failed(
                ToolCallId::new("read-call").unwrap(),
                ErrorInfo::new("file_not_found", "workspace file was not found").unwrap(),
            );
            let output = ToolOutput::Json {
                json: json!({
                    "ok": false,
                    "tool": "read_file",
                    "path": "notes.txt",
                    "error": {
                        "code": "file_not_found",
                        "message": "workspace file was not found",
                    },
                })
                .to_string(),
            };

            project_read_result(
                &mut state,
                replay,
                result,
                output,
                json!({"path": "notes.txt", "start_line": 2, "max_lines": 3}),
            );

            let rendered = render_to_text(&state, 120, 24);
            let normalized = rendered.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(normalized.contains("Read notes.txt"), "{rendered}");
            assert!(normalized.contains("L2–4"), "{rendered}");
            assert!(normalized.contains("failed"), "{rendered}");
            assert!(
                normalized.contains("workspace file was not found"),
                "{rendered}"
            );
        }
    }
}

#[test]
fn read_preview_preserves_truncation_and_follows_render_time_settings() {
    for replay in [false, true] {
        for (content, source_truncated, preview_truncated) in [
            ("first\nsecond\nthird\nfourth\nfifth\n", false, false),
            ("first\nsecond\nthird\nfourth\nfifth\n", true, true),
            ("first\nsecond\nthird\nfourth\nfifth\nsixth\n", false, true),
            (
                "\nfirst\n\nsecond\nthird\nfourth\nfifth\nsixth\n",
                false,
                true,
            ),
            ("first\n", true, true),
        ] {
            let mut state = read_state(false);
            let result = successful_read_result();
            let output = ToolOutput::Json {
                json: json!({
                    "ok": true,
                    "tool": "read_file",
                    "path": "notes.txt",
                    "content": content,
                    "truncated": source_truncated,
                })
                .to_string(),
            };
            project_read_result(
                &mut state,
                replay,
                result,
                output,
                json!({"path": "notes.txt", "start_line": 2, "max_lines": 3}),
            );

            assert!(!render_to_text(&state, 120, 24).contains("first"));
            state = state.with_successful_command_output(true);
            assert!(
                !render_to_text(&state, 120, 24).contains("first"),
                "read preview stays collapsed until opened"
            );
            state.toggle_command_expanded(0);
            let rendered = render_to_text(&state, 120, 24);
            assert!(rendered.contains("first"));
            assert!(!rendered.contains("sixth"));
            assert_eq!(rendered.contains("..."), preview_truncated);
            state = state.with_successful_command_output(false);
            assert!(!render_to_text(&state, 120, 24).contains("first"));
        }
    }
}

#[test]
fn successful_read_shows_decoded_content_and_arguments_without_completion_noise() {
    for arguments in [json!({}), json!({"path": "AGENTS.md"})] {
        let has_path = arguments.get("path").is_some();
        let mut state = read_state(true);
        let result = successful_read_result();
        let output = ToolOutput::Json {
            json: json!({
                "ok": true,
                "tool": "read_file",
                "path": "AGENTS.md",
                "bytes": 19704,
                "content": "large raw content",
            })
            .to_string(),
        };

        project_read_result(&mut state, false, result, output, arguments);

        assert_eq!(state.timeline().len(), 1);
        let collapsed = render_to_text(&state, 120, 24);
        assert!(collapsed.contains('▸'), "{collapsed}");
        assert!(!collapsed.contains("large raw content"), "{collapsed}");
        state.toggle_command_expanded(0);
        let rendered = render_to_text(&state, 120, 24);
        assert!(rendered.contains("Read    AGENTS.md"), "{rendered}");
        assert!(!rendered.contains("read_file path="), "{rendered}");
        let _ = has_path;
        assert!(rendered.contains("large raw content"));
        assert!(!rendered.contains("AGENTS.md:1"));
        assert!(!rendered.contains("completed"));
        assert!(!rendered.contains(r#""content":"#));
    }
}

#[test]
fn read_projection_retains_only_bounded_previews_for_json_text_and_empty_files() {
    let content = "界🚀".repeat(150_000);
    for replay in [false, true] {
        for output in [
            ToolOutput::Text {
                text: content.clone(),
            },
            ToolOutput::Json {
                json: json!({
                    "ok": true, "tool": "read_file", "path": "notes.txt", "content": content,
                })
                .to_string(),
            },
            ToolOutput::Json {
                json: json!({
                    "ok": true, "tool": "read_file", "path": content, "content": "",
                })
                .to_string(),
            },
        ] {
            let mut state = read_state(false);
            project_read_result(
                &mut state,
                replay,
                successful_read_result(),
                output,
                json!({"path": "notes.txt"}),
            );

            let TimelineItem::Read { preview, .. } = &state.timeline()[0] else {
                panic!("read result must retain a bounded preview");
            };
            assert!(preview.lines.iter().map(String::len).sum::<usize>() <= 720);
            assert!(preview.truncated);
            assert!(!render_to_text(&state, 400, 24).contains('界'));
            state = state.with_successful_command_output(true);
            state.toggle_command_expanded(0);
            let rendered = render_to_text(&state, 400, 24);
            assert!(rendered.contains('界'));
            assert!(rendered.contains("..."));
        }
    }
}

#[test]
fn successful_read_file_image_and_pdf_outputs_project_summaries_live_and_on_resume() {
    for replay in [false, true] {
        let mut state = read_state(true);
        let result = successful_read_result();
        let output = ToolOutput::Json {
            json: json!({
                "ok": true,
                "tool": "read_file",
                "kind": "image",
                "path": "assets/mockup.webp",
                "source_format": "webp",
                "source_width": 640,
                "source_height": 480,
                "width": 640,
                "height": 480,
                "resized": false,
                "source_bytes": 12345,
                "png_bytes": 23456,
            })
            .to_string(),
        };

        project_read_result(
            &mut state,
            replay,
            result,
            output,
            json!({"path": "assets/mockup.webp"}),
        );

        let collapsed = render_to_text(&state, 120, 24);
        assert!(
            collapsed.contains("Read    assets/mockup.webp"),
            "{collapsed}"
        );
        assert!(collapsed.contains("640×480 webp"), "{collapsed}");
        assert!(!collapsed.contains("PNG attached"), "{collapsed}");
        state.toggle_command_expanded(0);
        let expanded = render_to_text(&state, 120, 24);
        assert!(expanded.contains("assets/mockup.webp (640x480, webp, 23456 bytes PNG attached)"));
        assert!(!expanded.contains(r#""source_format""#));

        let mut pdf_state = read_state(true);
        let pdf_output = ToolOutput::Json {
            json: json!({
                "ok": true,
                "tool": "read_file",
                "kind": "pdf_pages",
                "path": "spec.pdf",
                "total_pages": 5,
                "rendered_pages": [1, 2],
                "source_bytes": 9000,
                "total_png_bytes": 45000,
            })
            .to_string(),
        };
        project_read_result(
            &mut pdf_state,
            replay,
            successful_read_result(),
            pdf_output,
            json!({"path": "spec.pdf", "pages": "1-2"}),
        );
        pdf_state.toggle_command_expanded(0);
        let pdf_expanded = render_to_text(&pdf_state, 120, 24);
        assert!(
            pdf_expanded.contains("spec.pdf (PDF: rendered 2/5 pages, 45000 bytes PNG attached)")
        );
    }
}

fn read_state(show_output: bool) -> TuiState {
    TuiState::new(
        "/repo".into(),
        "test-model".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    )
    .with_successful_command_output(show_output)
}

fn successful_read_result() -> ToolCallResult {
    ToolCallResult::succeeded(ToolCallId::new("read-call").unwrap())
}

fn project_read_result(
    state: &mut TuiState,
    replay: bool,
    result: ToolCallResult,
    output: ToolOutput,
    arguments: serde_json::Value,
) {
    let mut projector = TuiProjector::default();
    let call = pending_call_with_args(result.call_id().as_str(), "read_file", arguments);
    if replay {
        projector.apply_transcript_item(SessionTranscriptItem::ToolCall { call }, state);
        projector.apply_transcript_item(
            SessionTranscriptItem::ToolResult {
                call_id: result.call_id().clone(),
                result,
                output: Some(output),
            },
            state,
        );
    } else {
        projector.apply(
            RuntimeEvent::ToolCallStarted {
                call,
                source: source(),
            },
            state,
        );
        projector.apply(
            RuntimeEvent::ToolCallFinished {
                result,
                output: Some(output),
                source: source(),
            },
            state,
        );
    }
}
