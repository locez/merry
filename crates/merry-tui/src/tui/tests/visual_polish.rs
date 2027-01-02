use super::{
    click_mouse as click, drag_mouse as drag, draw_buffer as draw, find_cell_style,
    find_text_position, pending_call_with_args, point_in_buffer as point, project_finished_command,
    source,
};
use crate::tui::{
    click_target::{StatusAction, status_actions, status_chips},
    controller::{ControllerEffect, handle_key_event, handle_mouse_input},
    keymap::Keymap,
    motion::{self, MotionClock},
    projector::TuiProjector,
    render::{command_spans, render_timeline_pane, render_to_buffer, render_to_text},
    state::{
        CommandView, PatchChangeView, PatchLineView, PatchOperationView, TimelineItem,
        ToolOutputPreview, TuiState,
    },
    terminal::TerminalSession,
    text_interaction::MouseInput,
    text_wrap::{
        StyledTextPart, truncate_columns, truncate_path_left, truncate_styled_spans,
        wrap_styled_parts,
    },
    theme::{SemanticColor, ThemeMotionMode, ThemePreset, TuiTheme},
    virtual_terminal::{VirtualOutputSink, VirtualTerminalConfig},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::events::{RuntimeEvent, ToolCallId, ToolCallResult, ToolOutput};
use ratatui::{
    layout::{Position, Rect, Size},
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use serde_json::json;
use std::time::Duration;
use unicode_width::UnicodeWidthStr;

fn state_with_theme(theme: TuiTheme) -> TuiState {
    TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        theme,
    )
}

#[test]
fn cjk_truncation_path_left_and_wrapping_never_overflow_display_width() {
    for max_width in 0..=14 {
        let trimmed = truncate_columns("中文排版测试ABC世界", max_width);
        assert!(
            UnicodeWidthStr::width(trimmed.as_str()) <= max_width,
            "truncate_columns({max_width}) overflowed: {trimmed:?}"
        );
    }
    assert_eq!(truncate_columns("你好世界", 5), "你好…");

    assert_eq!(
        truncate_path_left("crates/merry-tui/src/tui/render.rs", 18),
        "…/tui/render.rs"
    );
    assert_eq!(
        truncate_path_left("文档/长目录/子目录/测试文件.md", 16),
        "…/测试文件.md"
    );
    for max_width in 0..=20 {
        let trimmed = truncate_path_left("a/b/测试中文路径文件名称.rs", max_width);
        assert!(
            UnicodeWidthStr::width(trimmed.as_str()) <= max_width,
            "truncate_path_left({max_width}) overflowed: {trimmed:?}"
        );
    }

    let boundary_trimmed = truncate_styled_spans(vec![Span::raw("abcd"), Span::raw("ef")], 4);
    let boundary_text: String = boundary_trimmed
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert_eq!(
        boundary_text, "abc…",
        "exact span boundary overflow must still show ellipsis"
    );

    let wrapped = wrap_styled_parts(
        vec![StyledTextPart::new(
            "Hello 世界你好中文换行测试 end".to_owned(),
            Style::default(),
            false,
        )],
        12,
    );
    assert!(wrapped.len() >= 3);
    // "Hello 世" (8 cols) or "Hello 世界" (10 cols) should stay on line 0 instead of
    // leaving a blank tail after "Hello " like whitespace-only wrapping did.
    let first_line: String = wrapped[0]
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert!(
        first_line.contains('世'),
        "mixed Latin+CJK should wrap on CJK boundaries: {first_line:?}"
    );
    for line in &wrapped {
        assert!(
            line.width() <= 12,
            "wrapped CJK line overflowed 12 cols: {line:?}"
        );
    }

    let spans = truncate_styled_spans(
        vec![
            Span::styled("Merry ", Style::default().fg(Color::Magenta)),
            Span::styled("正在处理长文本", Style::default().fg(Color::White)),
        ],
        11,
    );
    let total: usize = spans.iter().map(Span::width).sum();
    assert!(total <= 11, "truncate_styled_spans overflowed: {spans:?}");
    assert_eq!(spans.last().map(|s| s.content.as_ref()), Some("正在…"));
}

#[test]
fn status_bar_chip_eviction_protects_left_status_and_essential_controls() {
    let mut state = state_with_theme(TuiTheme::default());
    state.sync_active_permission_posture(
        crate::coding::SandboxMode::Workspace,
        crate::coding::PermissionMode::Ask,
    );
    state.set_run_state(merry::events::AgentRunState::RunningModel);
    state.push_timeline_item(TimelineItem::User {
        text: "hello".to_owned(),
    });
    state.push_timeline_item(TimelineItem::Assistant {
        text: "reply".to_owned(),
    });
    state.toggle_comment_mode();
    state.scroll_timeline_up_by(2);

    let actions = status_actions(&state);
    let narrow = Rect::new(0, 0, 42, 1);
    let shown = status_chips(&state, narrow, &actions);
    let shown_actions: Vec<StatusAction> = shown.iter().map(|(a, _)| *a).collect();
    assert!(
        shown_actions.contains(&StatusAction::Stop),
        "essential [stop] must survive narrowing: {shown_actions:?}"
    );
    assert!(
        shown_actions.contains(&StatusAction::Commands),
        "essential [commands] must survive secondary chips: {shown_actions:?}"
    );
    assert!(
        !shown_actions.contains(&StatusAction::Comment),
        "secondary [commenting] chip should evict first: {shown_actions:?}"
    );
    let first_x = shown.first().map_or(narrow.width, |(_, rect)| rect.x);
    assert!(
        first_x >= 16,
        "left status text must keep >= 16 cols on 42-col bar, got {first_x}"
    );
}

#[test]
fn terminal_paper_light_sakura_and_transparent_themes_honor_motion_and_contrast_contracts() {
    let terminal = TuiTheme::from_preset(ThemePreset::Terminal);
    assert_eq!(terminal.motion_mode(), ThemeMotionMode::AnsiSafe);
    assert_eq!(terminal.color(SemanticColor::Assistant), Some(Color::Reset));
    for surface in [
        SemanticColor::Background,
        SemanticColor::Surface,
        SemanticColor::SurfaceSubtle,
        SemanticColor::HeaderBackground,
        SemanticColor::StatusBackground,
        SemanticColor::UserBackground,
        SemanticColor::CodeBackground,
        SemanticColor::InlineCodeBackground,
        SemanticColor::SelectionBackground,
        SemanticColor::DiffAddBackground,
        SemanticColor::DiffDeleteBackground,
    ] {
        assert_eq!(
            terminal.bg_color(surface),
            None,
            "Terminal surface {surface:?} must be Color::Reset"
        );
    }
    assert_eq!(terminal.all_slots().len(), 30);
    for &(slot, color) in terminal.all_slots() {
        assert!(
            !matches!(color, Color::Rgb(..) | Color::White),
            "Terminal slot {slot:?} must not use RGB or White: {color:?}"
        );
    }

    // AnsiSafe motion must never emit Color::Rgb.
    let clock = MotionClock::from_millis(240);
    for span in motion::brand_status_spans("Working…", &terminal, clock, true) {
        assert!(
            !matches!(span.style.fg, Some(Color::Rgb(..))),
            "AnsiSafe brand wave leaked RGB: {span:?}"
        );
    }
    for span in motion::shimmer_text(
        "Thinking…",
        Style::default().fg(Color::LightCyan),
        ThemeMotionMode::AnsiSafe,
        clock,
        true,
    ) {
        assert!(
            !matches!(span.style.fg, Some(Color::Rgb(..))),
            "AnsiSafe shimmer leaked RGB: {span:?}"
        );
    }
    let (_, rail_style) = motion::flow_rail_cell(
        1,
        4,
        (Color::DarkGray, Color::LightMagenta, Color::LightCyan),
        ThemeMotionMode::AnsiSafe,
        clock,
        true,
    );
    assert!(!matches!(rail_style.fg, Some(Color::Rgb(..))));

    // PaperLight uses LightRgb Ink-Bloom Jewel palette (no near-white foreground stops).
    let light = TuiTheme::from_preset(ThemePreset::PaperLight);
    assert_eq!(light.motion_mode(), ThemeMotionMode::LightRgb);
    let light_brand = motion::brand_status_spans("Working…", &light, clock, true);
    for span in &light_brand {
        if let Some(Color::Rgb(r, g, b)) = span.style.fg {
            let luma = (u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114) / 1000;
            assert!(
                luma < 170,
                "PaperLight brand stop should keep high contrast on paper: rgb({r},{g},{b}) luma={luma}"
            );
        }
    }

    // Sakura Risk is distinct crimson-coral #FF647F, separate from Focus #FF7AC8.
    let sakura = TuiTheme::from_preset(ThemePreset::Sakura);
    assert_eq!(
        sakura.color(SemanticColor::Risk),
        Some(Color::Rgb(255, 100, 127))
    );
    assert_ne!(
        sakura.color(SemanticColor::Risk),
        sakura.color(SemanticColor::Focus)
    );

    // Comment marks fall back to REVERSED | UNDERLINED both when SelectionBackground
    // is Reset (Terminal) AND when is_transparent() is true (Sakura + transparent).
    for (label, theme) in [
        ("Terminal", terminal.clone()),
        (
            "Sakura transparent",
            sakura.clone().with_transparent_background(true),
        ),
    ] {
        let mut marked_state = state_with_theme(theme);
        marked_state.push_timeline_item(TimelineItem::Assistant {
            text: "alpha beta".to_owned(),
        });
        marked_state.push_timeline_item(TimelineItem::Assistant {
            text: "```rust\nlet x = 1;\n```".to_owned(),
        });
        marked_state.toggle_comment_mode();
        let size = Size::new(60, 20);
        let buf = draw(&mut marked_state, size);
        let start = point(&buf, "alpha");
        assert_eq!(
            drag(
                &mut marked_state,
                size,
                start,
                Position::new(start.x + 4, start.y)
            ),
            ControllerEffect::None
        );
        marked_state.insert_input_str("note");
        assert_eq!(
            handle_key_event(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                &mut marked_state
            ),
            ControllerEffect::None
        );
        let buf = draw(&mut marked_state, size);
        let style = find_cell_style(&buf, "alpha").expect("commented word");
        assert!(
            style.add_modifier.contains(Modifier::REVERSED)
                && style.add_modifier.contains(Modifier::UNDERLINED),
            "{label}: expected REVERSED | UNDERLINED fallback, got {style:?}"
        );
        let code_style = find_cell_style(&buf, "let x = 1;").expect("code line");
        let expected_code_bg = if label == "Terminal" {
            Some(Color::Reset)
        } else {
            sakura.bg_color(SemanticColor::CodeBackground)
        };
        assert_eq!(
            code_style.bg, expected_code_bg,
            "{label}: unexpected markdown code block bg"
        );
    }
}

#[test]
fn diff_backgrounds_tint_full_row_on_sakura_and_stay_clear_on_terminal() {
    let patch_item = TimelineItem::Patch {
        changes: vec![PatchChangeView {
            path: "crates/merry-tui/src/tui/theme.rs".to_owned(),
            operation: PatchOperationView::Update,
            added: 1,
            removed: 1,
            hunks: 1,
            lines_before: 10,
            lines_after: 10,
            bytes_before: 100,
            bytes_after: 112,
            lines: vec![
                PatchLineView::remove("old_line()", Some(4)),
                PatchLineView::add("new_line()", Some(4)),
            ],
            omitted_lines: 0,
        }],
        expanded: true,
    };

    let sakura = TuiTheme::from_preset(ThemePreset::Sakura);
    for theme in [
        sakura.clone(),
        sakura.clone().with_transparent_background(true),
    ] {
        let mut themed = state_with_theme(theme);
        themed.push_timeline_item(patch_item.clone());
        let buf = render_to_buffer(&themed, 80, 16);
        let (del_x, del_y) = find_text_position(&buf, "old_line()").expect("removed row");
        let (add_x, add_y) = find_text_position(&buf, "new_line()").expect("added row");
        assert_eq!(
            buf[(del_x, del_y)].bg,
            sakura
                .bg_color(SemanticColor::DiffDeleteBackground)
                .unwrap()
        );
        assert_eq!(
            buf[(75, del_y)].bg,
            sakura
                .bg_color(SemanticColor::DiffDeleteBackground)
                .unwrap(),
            "DiffDeleteBackground should span the full row width"
        );
        assert_eq!(
            buf[(add_x, add_y)].bg,
            sakura.bg_color(SemanticColor::DiffAddBackground).unwrap()
        );
        assert_eq!(
            buf[(75, add_y)].bg,
            sakura.bg_color(SemanticColor::DiffAddBackground).unwrap(),
            "DiffAddBackground should span the full row width"
        );
    }

    let mut terminal = state_with_theme(TuiTheme::from_preset(ThemePreset::Terminal));
    terminal.push_timeline_item(patch_item);
    let buf = render_to_buffer(&terminal, 80, 16);
    let (add_x, add_y) = find_text_position(&buf, "new_line()").expect("added row");
    assert_eq!(buf[(add_x, add_y)].bg, Color::Reset);
}

#[test]
fn running_command_sheen_preserves_syntax_hues_and_ansi_safe_uses_modifiers() {
    let clock = MotionClock::from_millis(320);
    let cmd = "cargo test --locked --workspace --all-targets $HOME && echo finished";

    let sakura = TuiTheme::from_preset(ThemePreset::Sakura);
    let state = state_with_theme(sakura.clone());
    let static_spans = command_spans(&state, cmd);
    let static_cargo_fg = static_spans.first().and_then(|s| s.style.fg);
    let static_var_fg = static_spans
        .iter()
        .find(|s| s.content.contains("$HOME"))
        .and_then(|s| s.style.fg);
    assert_ne!(static_cargo_fg, static_var_fg);

    let flowed = motion::flow_running_lines(vec![Line::from(static_spans)], &sakura, clock, true);
    let flowed_spans = &flowed[0].spans;
    let sheen_cargo_fg = flowed_spans
        .iter()
        .find(|s| s.content.contains('c'))
        .and_then(|s| s.style.fg);
    let sheen_var_fg = flowed_spans
        .iter()
        .find(|s| s.content.contains('$'))
        .and_then(|s| s.style.fg);
    assert_ne!(
        sheen_cargo_fg, static_cargo_fg,
        "RGB sheen must actually blend running command tokens toward flow stops"
    );
    assert_ne!(
        sheen_cargo_fg, sheen_var_fg,
        "sheen blend must preserve distinct command_style syntax hues"
    );

    // AnsiSafe must produce zero Color::Rgb across the whole line and modulate BOLD/DIM.
    let terminal = TuiTheme::from_preset(ThemePreset::Terminal);
    let term_state = state_with_theme(terminal.clone());
    let ansi_static = command_spans(&term_state, cmd);
    let ansi_flowed =
        motion::flow_running_lines(vec![Line::from(ansi_static)], &terminal, clock, true);
    let mut saw_bold = false;
    let mut saw_dim = false;
    for span in &ansi_flowed[0].spans {
        assert!(
            !matches!(span.style.fg, Some(Color::Rgb(..))),
            "AnsiSafe running command leaked RGB: {span:?}"
        );
        if span.style.add_modifier.contains(Modifier::BOLD) {
            saw_bold = true;
        }
        if span.style.add_modifier.contains(Modifier::DIM) {
            saw_dim = true;
        }
    }
    assert!(
        saw_bold && saw_dim,
        "AnsiSafe running sheen must modulate both BOLD and DIM: {:?}",
        ansi_flowed[0].spans
    );
}

#[test]
fn user_prompt_uses_two_cols_without_rail_strips_prefix_on_copy_and_sticky_never_duplicates() {
    for (expect_user_bg, theme) in [
        (true, TuiTheme::from_preset(ThemePreset::Sakura)),
        (
            true,
            TuiTheme::from_preset(ThemePreset::Sakura).with_transparent_background(true),
        ),
        (false, TuiTheme::from_preset(ThemePreset::Terminal)),
    ] {
        let mut state = state_with_theme(theme);
        state.push_timeline_item(TimelineItem::User {
            text: "line-1\nline-2\nline-3\nline-4\nline-5\nline-6".to_owned(),
        });
        state.push_timeline_item(TimelineItem::Assistant {
            text: (0..40)
                .map(|i| format!("reply-{i:02}"))
                .collect::<Vec<_>>()
                .join("\n"),
        });

        // Regular height (24) shows 2 sticky rows on Compact width 60; Cramped (18) collapses to 1.
        let size = Size::new(60, 24);
        let sticky_buf = draw(&mut state, size);
        let text = render_to_text(&state, size.width, size.height);
        assert!(text.contains("❯ line-1"), "{text}");
        assert!(text.contains("  line-2"), "{text}");
        assert!(!text.contains("┃ ❯"), "{text}");
        assert!(!text.contains("┃   "), "{text}");
        // Clipped sticky header must NOT duplicate the last body line (`line-6`).
        assert!(
            !text.contains("line-6"),
            "sticky truncation must drop trailing lines cleanly instead of duplicating last line:\n{text}"
        );
        let sticky_row1 = point(&sticky_buf, "line-1");
        let sticky_row2 = point(&sticky_buf, "line-2");
        if expect_user_bg {
            let expected_bg = sticky_buf[(sticky_row1.x, sticky_row1.y)].bg;
            assert_ne!(expected_bg, Color::Reset);
            assert_eq!(sticky_buf[(0, sticky_row1.y)].bg, expected_bg);
            assert_eq!(sticky_buf[(size.width - 1, sticky_row1.y)].bg, expected_bg);
            assert_eq!(sticky_buf[(0, sticky_row2.y)].bg, expected_bg);
            assert_eq!(sticky_buf[(size.width - 1, sticky_row2.y)].bg, expected_bg);
        }

        // Scroll to top and drag-copy the first two user lines; 2-col `❯ ` / `  ` must strip cleanly.
        state.scroll_timeline_up_by(usize::MAX);
        let buf = draw(&mut state, size);
        let start = point(&buf, "line-1");
        let end_pos = point(&buf, "line-2");
        assert_eq!(
            buf[(start.x, start.y)].bg != Color::Reset,
            expect_user_bg,
            "UserBackground band should be preserved on Sakura opaque/transparent and Reset on Terminal"
        );
        let copied = drag(
            &mut state,
            size,
            Position::new(start.x.saturating_sub(2), start.y),
            Position::new(end_pos.x + 5, end_pos.y),
        );
        assert_eq!(
            copied,
            ControllerEffect::CopyText("line-1\nline-2".to_owned())
        );
    }
}

#[test]
fn inline_command_fold_ignores_outer_padding_and_supports_safe_mouse_up_collapse() {
    let mut state = state_with_theme(TuiTheme::default());
    project_finished_command(
        &mut state,
        "fold-cmd",
        "echo https://example.com/docs",
        ".",
        "out-line-1\nout-line-2\n",
    );
    state.push_timeline_item(TimelineItem::Assistant {
        text: (0..30)
            .map(|i| format!("filler-{i:02}"))
            .collect::<Vec<_>>()
            .join("\n"),
    });
    state.scroll_timeline_up_by(usize::MAX);

    // 1. On narrow width 30 (`timeline_padding` left = 1, content.x = 1), inline chevron
    //    paints at content.x == 1 and verb aligns at content.x + 2 == 3.
    //    (Direct content.x == 0 painting & hit-testing is verified in render::command_rows::tests.)
    let backend = ratatui::backend::TestBackend::new(30, 8);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| {
            let area = Rect::new(0, 0, 30, 5);
            render_timeline_pane(frame, &state, area, false);
        })
        .unwrap();
    let direct_buf = terminal.backend().buffer().clone();
    let (verb_x, verb_y) = find_text_position(&direct_buf, "Run").expect("direct Run row");
    assert_eq!(verb_x, 3);
    assert_eq!(direct_buf[(verb_x - 2, verb_y)].symbol(), "▸");

    // 2. On standard 80x20 cockpit (content.x == 1):
    //    - outer padding at content.x - 1 (col 0) is NOT a fold hit target.
    //    - both columns of inline chevron (content.x and content.x + 1) toggle immediately on MouseDown.
    let size = Size::new(80, 20);
    let buf = draw(&mut state, size);
    let (chev_x, chev_y) = find_text_position(&buf, "▸").expect("inline chevron");
    assert_eq!(chev_x, 1, "width 80 has content.x == 1");
    assert_eq!(
        handle_mouse_input(
            MouseInput::Down(Position::new(chev_x - 1, chev_y)),
            size,
            &mut state
        ),
        ControllerEffect::None
    );
    handle_mouse_input(
        MouseInput::Up(Position::new(chev_x - 1, chev_y)),
        size,
        &mut state,
    );
    assert!(
        !render_to_text(&state, size.width, size.height).contains("out-line-1"),
        "clicking outer padding content.x - 1 must not toggle fold"
    );

    // Second column of inline chevron (chev_x + 1) opens immediately on MouseDown,
    // and clicking `▾` at chev_x collapses immediately on MouseDown.
    assert_eq!(
        handle_mouse_input(
            MouseInput::Down(Position::new(chev_x + 1, chev_y)),
            size,
            &mut state
        ),
        ControllerEffect::None
    );
    assert!(
        render_to_text(&state, size.width, size.height).contains("out-line-1"),
        "MouseDown on content.x + 1 inline chevron slot must open immediately"
    );
    let open_buf = draw(&mut state, size);
    let (open_x, open_y) = find_text_position(&open_buf, "▾").expect("expanded chevron");
    assert_eq!(open_x, chev_x);
    assert_eq!(
        handle_mouse_input(
            MouseInput::Down(Position::new(open_x, open_y)),
            size,
            &mut state
        ),
        ControllerEffect::None
    );
    assert!(
        !render_to_text(&state, size.width, size.height).contains("out-line-1"),
        "MouseDown on expanded ▾ must collapse immediately"
    );

    // Re-open via chev_x to test expanded title body interactions.
    handle_mouse_input(
        MouseInput::Down(Position::new(chev_x, chev_y)),
        size,
        &mut state,
    );
    assert!(render_to_text(&state, size.width, size.height).contains("out-line-1"));

    // 3. Expanded title body: clicking a hyperlink opens the URL instead of collapsing.
    let open_buf = draw(&mut state, size);
    let url_pos = point(&open_buf, "https://example.com/docs");
    assert_eq!(
        click(&mut state, size, url_pos),
        ControllerEffect::OpenUrl("https://example.com/docs".to_owned())
    );
    assert!(
        render_to_text(&state, size.width, size.height).contains("out-line-1"),
        "link click on expanded title must not collapse command"
    );

    // 4. Expanded title body: drag-selecting copies text (stripping 2-col prefix) without collapsing.
    let open_buf = draw(&mut state, size);
    let run_pos = point(&open_buf, "Run");
    let echo_pos = point(&open_buf, "echo");
    let copied = drag(
        &mut state,
        size,
        Position::new(chev_x + 2, run_pos.y),
        Position::new(echo_pos.x + 3, run_pos.y),
    );
    assert_eq!(
        copied,
        ControllerEffect::CopyText("Run     echo".to_owned())
    );
    assert!(
        render_to_text(&state, size.width, size.height).contains("out-line-1"),
        "drag-copy on expanded title must not collapse command"
    );

    // 5. Expanded title body: scrolling mid-press prevents MouseUp mis-toggle.
    let open_buf = draw(&mut state, size);
    let title_pos = point(&open_buf, "echo");
    handle_mouse_input(MouseInput::Down(title_pos), size, &mut state);
    state.scroll_timeline_down_by(2);
    handle_mouse_input(MouseInput::Up(title_pos), size, &mut state);
    state.scroll_timeline_up_by(2);
    assert!(
        render_to_text(&state, size.width, size.height).contains("out-line-1"),
        "mid-press scroll before MouseUp must not collapse command"
    );

    // 6. Expanded title body: zero-drag click on non-link text clears 1x1 selection and collapses.
    let open_buf = draw(&mut state, size);
    let title_pos = point(&open_buf, "echo");
    assert_eq!(click(&mut state, size, title_pos), ControllerEffect::None);
    assert!(state.text_selection().is_none());
    assert!(
        !render_to_text(&state, size.width, size.height).contains("out-line-1"),
        "zero-drag MouseUp on expanded command title must collapse it"
    );
}

#[test]
fn editorial_tool_rows_left_truncate_narrow_paths_and_strip_prefix_per_row_on_copy() {
    let mut state = state_with_theme(TuiTheme::default());
    let mut projector = TuiProjector::default();
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "read-long",
                "read_file",
                json!({"path": "crates/merry-tui/src/tui/render.rs"}),
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new("read-long").unwrap()),
            output: Some(ToolOutput::Json {
                json: json!({
                    "ok": true,
                    "tool": "read_file",
                    "path": "crates/merry-tui/src/tui/render.rs",
                    "start_line": 1,
                    "end_line": 120,
                    "lines": 120,
                    "content": "fn render() {}\nfn helper() {}",
                    "truncated": false,
                })
                .to_string(),
            }),
            source: source(),
        },
        &mut state,
    );
    // Generic custom tool completion must drop debug `-> succeeded`.
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args("custom-1", "custom_tool", json!({"target": "docs"})),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new("custom-1").unwrap()),
            output: Some(ToolOutput::Text {
                text: "body-row".to_owned(),
            }),
            source: source(),
        },
        &mut state,
    );

    let narrow = render_to_text(&state, 46, 16);
    assert!(
        narrow.contains("…/tui/render.rs"),
        "narrow Read row should left-truncate path: \n{narrow}"
    );
    assert!(narrow.contains("L1–120 · 120 lines"), "{narrow}");
    assert!(!narrow.contains("-> succeeded"), "{narrow}");

    // Expand Read row and drag-copy title + body; both rows strip their 2-col indent cleanly.
    state.toggle_command_expanded(0);
    let size = Size::new(80, 18);
    let buf = draw(&mut state, size);
    let title_pos = point(&buf, "Read");
    let body_pos = point(&buf, "fn render() {}");
    let copied = drag(
        &mut state,
        size,
        Position::new(title_pos.x, title_pos.y),
        Position::new(body_pos.x + 13, body_pos.y),
    );
    let ControllerEffect::CopyText(text) = copied else {
        panic!("expected copied text, got {copied:?}");
    };
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines.len() >= 2, "expected title + body lines: {text:?}");
    assert!(
        lines[0].starts_with("Read"),
        "title row should strip 2-col fold prefix: {:?}",
        lines[0]
    );
    assert_eq!(
        lines[1], "fn render() {}",
        "expanded body row should strip 2-col indent: {:?}",
        lines[1]
    );

    // Non-foldable tool row also strips 2-col prefix on copy.
    state.push_timeline_item(TimelineItem::Muted {
        title: "Tool".to_owned(),
        detail: "ping".to_owned(),
    });
    let buf = draw(&mut state, size);
    let tool_pos = point(&buf, "ping");
    let copied = drag(
        &mut state,
        size,
        Position::new(2, tool_pos.y),
        Position::new(tool_pos.x + 3, tool_pos.y),
    );
    assert_eq!(
        copied,
        ControllerEffect::CopyText("Tool    ping".to_owned())
    );
}

#[test]
fn narrow_collapsed_tool_rows_preserve_status_metadata_and_ellipsis() {
    let mut state = state_with_theme(TuiTheme::default());
    // 1. Failed command with cwd + exit code + elapsed (`in src · -> 101 · 15.0s`).
    state.push_timeline_item(TimelineItem::Command {
        view: CommandView::Finished {
            detail: "cargo test --workspace --all-targets --locked  in src".to_owned(),
            exit_code: Some(101),
            failure: None,
            preview: ToolOutputPreview::new(["failed"].into_iter(), false),
            command: "cargo test --workspace --all-targets --locked".to_owned(),
            cwd: "src".to_owned(),
            source: crate::tui::user_shell::CommandOutputSource::RuntimeToolCall(
                ToolCallId::new("narrow-fail").unwrap(),
            ),
            elapsed: Some(Duration::from_secs(15)),
            expanded: false,
            user_shell_state: None,
        },
    });
    // 2. Successful command with non-default cwd only (`in subdir`).
    state.push_timeline_item(TimelineItem::Command {
        view: CommandView::Finished {
            detail: "cargo check --locked --all-targets  in subdir".to_owned(),
            exit_code: Some(0),
            failure: None,
            preview: ToolOutputPreview::new(["ok"].into_iter(), false),
            command: "cargo check --locked --all-targets".to_owned(),
            cwd: "subdir".to_owned(),
            source: crate::tui::user_shell::CommandOutputSource::RuntimeToolCall(
                ToolCallId::new("narrow-cwd").unwrap(),
            ),
            elapsed: None,
            expanded: false,
            user_shell_state: None,
        },
    });
    // 3. MCP row with summary count and elapsed (`(1 tool, 1 offline)  1.2s`).
    state.push_timeline_item(TimelineItem::Expanded {
        title: "MCP github · list_repository_pull_requests (1 tool, 1 offline)  1.2s".to_owned(),
        body: "details".to_owned(),
        expanded: false,
    });
    // 4. Non-keyword Expanded title (`Session handoff "..." (orchestrate)`).
    state.push_timeline_item(TimelineItem::Expanded {
        title: "Session handoff \"Autonomous Cache Refactor\" (orchestrate)".to_owned(),
        body: ".merry/handoffs/cache.md".to_owned(),
        expanded: false,
    });

    // 5. Ultra-narrow Read row with long metadata drops metadata cleanly instead of doubling `…`.
    state.push_timeline_item(TimelineItem::Read {
        title: "Read crates/merry-tui/src/tui/render.rs  L1–120 · 120 lines".to_owned(),
        preview: ToolOutputPreview::new(["fn render() {}"].into_iter(), false),
        expanded: false,
    });

    // At width 48: all rows collapse cleanly with metadata & 2-col gap preserved.
    let mid = render_to_text(&state, 48, 20);
    assert!(
        mid.contains("…  -> 101 · 15.0s") || mid.contains("…  in src · -> 101 · 15.0s"),
        "failed command must keep exit code + 2-col gap after ellipsis:\n{mid}"
    );
    assert!(
        !mid.contains("…15.0s"),
        "elapsed must never glue onto ellipsis:\n{mid}"
    );
    assert!(
        mid.contains("…  in subdir"),
        "cwd metadata must survive narrow collapse:\n{mid}"
    );
    assert!(
        mid.contains("(1 tool, 1 offline)"),
        "MCP summary count must survive narrow collapse:\n{mid}"
    );
    assert!(
        mid.contains("Session handoff")
            && mid
                .lines()
                .any(|l| l.contains("Session handoff") && l.contains('…')),
        "non-keyword Expanded title must show ellipsis on narrow collapse:\n{mid}"
    );

    // At very narrow width 28: failure status `-> 101` still survives ahead of `in src` and `15.0s`,
    // and Read reclaims full path width without producing a double ellipsis (`….rs…`).
    let tight = render_to_text(&state, 28, 20);
    assert!(
        tight.contains("…  -> 101"),
        "failure exit code must stay visible even on 28-col viewport:\n{tight}"
    );
    let read_line = tight
        .lines()
        .find(|line| line.contains("Read"))
        .expect("ultra-narrow Read line");
    assert!(
        read_line.contains("…/tui/render.rs") && read_line.matches('…').count() == 1,
        "ultra-narrow Read row must keep single left ellipsis without doubling: {read_line:?}"
    );
}

#[test]
fn handoff_session_and_blank_mcp_call_args_project_cleanly() {
    let mut state = state_with_theme(TuiTheme::default());
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "call-handoff",
                "handoff_session",
                json!({ "launch_mode": "orchestrate", "focus": "cache" }),
            ),
            source: source(),
        },
        &mut state,
    );
    match state.timeline().last() {
        Some(TimelineItem::ToolRunning { title, detail, .. }) => {
            assert_eq!(title, "Handoff");
            assert_eq!(detail, "distill (orchestrate) · cache");
        }
        other => panic!("expected running Handoff row, got {other:?}"),
    }

    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(
                ToolCallId::new("call-handoff").expect("valid call id"),
            ),
            output: Some(ToolOutput::Json {
                json: json!({
                    "ok": true,
                    "title": "Autonomous Cache",
                    "launch_mode": "orchestrate",
                    "file_path": ".merry/handoffs/20261217-160000-autonomous-cache.md"
                })
                .to_string(),
            }),
            source: source(),
        },
        &mut state,
    );
    assert_eq!(
        state.timeline().last(),
        Some(&TimelineItem::Expanded {
            title: "Session handoff \"Autonomous Cache\" (orchestrate)".to_owned(),
            body: ".merry/handoffs/20261217-160000-autonomous-cache.md".to_owned(),
            expanded: false,
        })
    );

    // Blank/control-only MCP_CALL_TOOL server/tool must not emit a ghost " · " title.
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "call-blank-mcp",
                merry::mcp::MCP_CALL_TOOL,
                json!({ "server": "   ", "tool": "\u{0007}\t" }),
            ),
            source: source(),
        },
        &mut state,
    );
    match state.timeline().last() {
        Some(TimelineItem::ToolRunning { title, detail, .. }) => {
            assert_eq!(title, "MCP");
            assert!(
                !detail.contains(" · "),
                "unexpected ghost separator: {detail:?}"
            );
        }
        other => panic!("expected running MCP row, got {other:?}"),
    }
}

#[test]
fn virtual_terminal_session_reports_is_virtual() {
    let sink = VirtualOutputSink::from_callback(|_bytes: Vec<u8>| {});
    let (session, _handle) =
        TerminalSession::enter_virtual(VirtualTerminalConfig::new(80, 24), sink)
            .expect("virtual terminal should enter");
    assert!(session.is_virtual());
}
