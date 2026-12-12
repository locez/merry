use super::{find_text_position, rendered_buffer_text};
use crate::tui::{
    keymap::Keymap,
    render::{
        TimelineMouseDown, render_timeline_pane, render_to_buffer, render_to_text,
        timeline_mouse_down,
    },
    state::{SessionModel, TimelineItem, TuiState},
    theme::{SemanticColor, ThemePreset, TuiTheme},
};
use ratatui::{
    Terminal,
    backend::TestBackend,
    buffer::Buffer,
    layout::{Position, Rect, Size},
    style::Color,
};
use std::path::PathBuf;

const BOW_CROWN: &str = "⢀⣀⣀⡀";
const VERSION: &str = concat!("Merry v", env!("CARGO_PKG_VERSION"));

fn welcome_state(preset: ThemePreset, effort: Option<&str>) -> TuiState {
    let mut state = TuiState::new(
        PathBuf::from("/home/alice/source/rust/merry"),
        "claude-sonnet-4".to_owned(),
        Keymap::default(),
        TuiTheme::from_preset(preset),
    )
    .with_home_dir(Some(PathBuf::from("/home/alice")));
    state.set_model(SessionModel {
        label: "claude-sonnet-4".to_owned(),
        reasoning_effort_label: effort.map(str::to_owned),
        context_window_tokens: None,
    });
    state
}

fn row_text(buf: &Buffer, y: u16) -> String {
    (buf.area.x..buf.area.right())
        .map(|x| buf[(x, y)].symbol())
        .collect()
}

fn body_text(buf: &Buffer) -> String {
    (buf.area.y + 1..buf.area.bottom())
        .map(|y| row_text(buf, y))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn empty_session_renders_braille_bow_info_divider_and_ignores_clicks() {
    let mut state = welcome_state(ThemePreset::Sakura, Some("high"));
    let buf = render_to_buffer(&state, 96, 20);
    let body = body_text(&buf);
    let (x, y_title) = find_text_position(&buf, VERSION).expect("version row");
    let (_, y_model) = find_text_position(&buf, "claude-sonnet-4 (high)").expect("model row");
    assert!(
        body.contains(BOW_CROWN) && body.contains("────────"),
        "{body}"
    );
    assert_eq!(y_model, y_title + 1);
    assert!(row_text(&buf, y_model + 1).contains("~/source/rust/merry"));

    let hit = timeline_mouse_down(
        &state,
        Rect::new(0, 1, 96, 14),
        Size::new(96, 20),
        Position::new(x, y_title),
    );
    assert_eq!(hit, TimelineMouseDown::None);

    state.set_model(SessionModel {
        label: "claude-sonnet-4".to_owned(),
        reasoning_effort_label: Some(String::new()),
        context_window_tokens: None,
    });
    assert!(!render_to_text(&state, 96, 20).contains("claude-sonnet-4 ()"));
}

#[test]
fn banner_hides_once_timeline_has_items() {
    let mut state = welcome_state(ThemePreset::Sakura, Some("high"));
    state.push_timeline_item(TimelineItem::User {
        text: "hello merry".to_owned(),
    });
    let rendered = render_to_text(&state, 96, 20);
    assert!(rendered.contains("hello merry"));
    assert!(!rendered.contains(BOW_CROWN) && !rendered.contains(VERSION));
}

#[test]
fn available_update_adds_fourth_line_without_shifting_existing_rows() {
    let mut state = welcome_state(ThemePreset::Sakura, Some("high"));
    let before = render_to_buffer(&state, 96, 20);
    let y_title = find_text_position(&before, VERSION).expect("title").1;
    let y_model = find_text_position(&before, "claude-sonnet-4 (high)")
        .expect("model")
        .1;
    let y_path = y_model + 1;
    assert!(row_text(&before, 0).contains("~/source/rust/merry"));
    assert!(row_text(&before, y_path).contains("~/source/rust/merry"));

    state.set_available_update(Some("v0.2.0".to_owned()));
    let after = render_to_buffer(&state, 96, 20);
    assert_eq!(
        find_text_position(&after, VERSION).map(|p| p.1),
        Some(y_title)
    );
    assert_eq!(
        find_text_position(&after, "claude-sonnet-4 (high)").map(|p| p.1),
        Some(y_model)
    );
    assert!(row_text(&after, y_path).contains("~/source/rust/merry"));
    assert_eq!(
        find_text_position(&after, "↑ v0.2.0 available · merry update").map(|p| p.1),
        Some(y_path + 1)
    );
}

#[test]
fn theme_gradient_preserves_terminal_ansi16_and_brightens_paper_light_knot() {
    let term_buf = render_to_buffer(&welcome_state(ThemePreset::Terminal, None), 96, 20);
    let mut saw_braille = false;
    for y in 1..12 {
        for x in 0..24 {
            let cell = &term_buf[(x, y)];
            if cell
                .symbol()
                .chars()
                .any(|c| ('\u{2801}'..='\u{28FF}').contains(&c))
            {
                saw_braille = true;
                assert!(!matches!(cell.style().fg, Some(Color::Rgb(..))));
            }
        }
    }
    assert!(saw_braille);

    for transparent in [false, true] {
        let theme =
            TuiTheme::from_preset(ThemePreset::PaperLight).with_transparent_background(transparent);
        let state = TuiState::new("/repo".into(), "m".to_owned(), Keymap::default(), theme);
        let buf = render_to_buffer(&state, 96, 20);
        let (kx, ky) = find_text_position(&buf, "⠖⠲").expect("center knot");
        let (Some(Color::Rgb(kr, kg, kb)), Some(Color::Rgb(hr, hg, hb))) = (
            buf[(kx, ky)].style().fg,
            state.theme().color(SemanticColor::Heading),
        ) else {
            panic!("expected RGB colors for PaperLight (transparent={transparent})");
        };
        assert!(
            u16::from(kr) + u16::from(kg) + u16::from(kb)
                > u16::from(hr) + u16::from(hg) + u16::from(hb)
        );
    }
}

#[test]
fn narrow_short_and_boundary_viewports_degrade_cleanly_without_wrapping() {
    let mut state = welcome_state(ThemePreset::Sakura, Some("high"));
    state.set_available_update(Some("v0.2.0".to_owned()));

    let narrow = body_text(&render_to_buffer(&state, 44, 20));
    assert!(!narrow.contains(BOW_CROWN) && narrow.contains(VERSION) && narrow.contains("↑ v0.2.0"));

    // Height 10 leaves body.height == 4: even with 3 info lines, drop bow & divider.
    state.set_available_update(None);
    let short_buf = render_to_buffer(&state, 96, 10);
    let y_title = find_text_position(&short_buf, VERSION)
        .expect("short title")
        .1;
    let short_timeline = (y_title..y_title + 4)
        .map(|y| row_text(&short_buf, y))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!short_timeline.contains(BOW_CROWN) && !short_timeline.contains("────────"));
    assert!(row_text(&short_buf, y_title + 1).contains("claude-sonnet-4 (high)"));
    assert!(row_text(&short_buf, y_title + 2).contains("~/source/rust/merry"));

    // Width 52 -> body.width == 50 (>= 48): full bow with narrow right column must not wrap.
    state.set_available_update(Some("v0.2.0".to_owned()));
    state.set_model(SessionModel {
        label: "provider/very-long-model-name-exceeding-budget".to_owned(),
        reasoning_effort_label: Some("high".to_owned()),
        context_window_tokens: None,
    });
    let tight_buf = render_to_buffer(&state, 52, 20);
    let y_t = find_text_position(&tight_buf, VERSION)
        .expect("tight title")
        .1;
    assert!(body_text(&tight_buf).contains(BOW_CROWN));
    assert!(row_text(&tight_buf, y_t + 1).contains("provider/very-long"));
    assert!(row_text(&tight_buf, y_t + 2).contains("merry"));
    assert!(row_text(&tight_buf, y_t + 3).contains("↑ v0.2.0"));
}

#[test]
fn show_welcome_false_suppresses_welcome_banner_on_empty_timeline() {
    let state = welcome_state(ThemePreset::Sakura, None);
    let area = Rect::new(0, 0, 96, 16);
    let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).expect("terminal");

    terminal
        .draw(|f| render_timeline_pane(f, &state, area, false))
        .expect("draw false");
    let hidden = rendered_buffer_text(terminal.backend().buffer());
    assert!(
        !hidden.contains(BOW_CROWN) && !hidden.contains(VERSION),
        "{hidden}"
    );

    terminal
        .draw(|f| render_timeline_pane(f, &state, area, true))
        .expect("draw true");
    let shown = rendered_buffer_text(terminal.backend().buffer());
    assert!(
        shown.contains(BOW_CROWN) && shown.contains(VERSION),
        "{shown}"
    );
}
