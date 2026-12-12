use crate::config::HeaderItemKind;
use crate::tui::click_target::header_model_rect;
use crate::tui::keymap::Keymap;
use crate::tui::render::render_to_buffer;
use crate::tui::state::TuiState;
use crate::tui::status::{
    HEADER_BRAND_MARK, HeaderInputs, HeaderLayout, MAX_TOPIC_WIDTH, abbreviate_workspace,
    build_header_layout, build_header_layout_for_state,
};
use crate::tui::theme::TuiTheme;
use ratatui::layout::Rect;
use std::path::{Path, PathBuf};
use unicode_width::UnicodeWidthStr;

const HOME: &str = "/home/alice";

/// Builds header inputs for the workspace under the test home directory with
/// telemetry disabled so tests exercise the workspace/model width budget.
fn header_inputs<'a>(
    workspace: &'a Path,
    model: &'a str,
    configured_items: &'a [HeaderItemKind],
) -> HeaderInputs<'a> {
    HeaderInputs {
        workspace,
        home: Some(Path::new(HOME)),
        topic: None,
        model,
        reasoning_effort: None,
        usage: None,
        context_window_tokens: None,
        rate: None,
        active_run: false,
        configured_items,
    }
}

fn header_with_topic(topic: Option<&str>, width: u16) -> HeaderLayout {
    let items = [
        HeaderItemKind::Workspace,
        HeaderItemKind::Topic,
        HeaderItemKind::Model,
        HeaderItemKind::Context,
    ];
    build_header_layout(
        HeaderInputs {
            workspace: Path::new("/repo"),
            home: None,
            topic,
            model: "gpt-5.4",
            reasoning_effort: None,
            usage: None,
            context_window_tokens: None,
            rate: None,
            active_run: false,
            configured_items: &items,
        },
        width,
    )
}

fn workspace_segment_text(width: u16, workspace: &Path, model: &str) -> String {
    let layout = build_header_layout(
        header_inputs(
            workspace,
            model,
            &[HeaderItemKind::Workspace, HeaderItemKind::Model],
        ),
        width,
    );
    layout
        .segments
        .iter()
        .find(|segment| segment.kind == HeaderItemKind::Workspace)
        .expect("header keeps a workspace segment")
        .text
        .clone()
}

#[test]
fn abbreviate_workspace_collapses_home_prefix_and_intermediate_directories() {
    assert_eq!(
        abbreviate_workspace(
            Path::new("/home/alice/WorkSpace/merry"),
            Some(Path::new(HOME)),
        ),
        "~/W/merry"
    );
}

#[test]
fn abbreviate_workspace_without_home_prefix_abbreviates_every_intermediate_directory() {
    assert_eq!(
        abbreviate_workspace(Path::new("/usr/local/share/merry"), None),
        "/u/l/s/merry"
    );
}

#[test]
fn abbreviate_workspace_keeps_hidden_directories_recognizable() {
    assert_eq!(
        abbreviate_workspace(
            Path::new("/home/alice/.config/merry"),
            Some(Path::new(HOME)),
        ),
        "~/.c/merry"
    );
}

#[test]
fn abbreviate_workspace_keeps_multi_dot_hidden_directories_distinct() {
    assert_eq!(
        abbreviate_workspace(
            Path::new("/home/alice/..cache/merry"),
            Some(Path::new(HOME)),
        ),
        "~/..c/merry"
    );
    assert_eq!(
        abbreviate_workspace(
            Path::new("/home/alice/...deep/merry"),
            Some(Path::new(HOME)),
        ),
        "~/...d/merry"
    );
}

#[test]
fn abbreviate_workspace_preserves_shallow_paths_and_bare_home() {
    assert_eq!(abbreviate_workspace(Path::new("/repo"), None), "/repo");
    assert_eq!(abbreviate_workspace(Path::new("/"), None), "/");
    assert_eq!(
        abbreviate_workspace(Path::new(HOME), Some(Path::new(HOME))),
        "~"
    );
}

#[test]
fn abbreviate_workspace_ignores_root_home_directory() {
    let root = Some(Path::new("/"));
    assert_eq!(abbreviate_workspace(Path::new("/repo"), root), "/repo");
    assert_eq!(
        abbreviate_workspace(Path::new("/usr/local/share"), root),
        "/u/l/share"
    );
    assert_eq!(abbreviate_workspace(Path::new("/"), root), "/");
}

#[test]
fn abbreviate_workspace_keeps_relative_traversals_intact() {
    assert_eq!(
        abbreviate_workspace(Path::new("deps/../merry"), None),
        "d/../merry"
    );
}

#[cfg(windows)]
#[test]
fn abbreviate_workspace_preserves_windows_drive_relative_paths() {
    use crate::tui::status::format_workspace_path;

    assert_eq!(
        abbreviate_workspace(Path::new(r"C:foo\bar"), None),
        "C:f/bar"
    );
    assert_eq!(
        abbreviate_workspace(Path::new(r"C:\WorkSpace\merry"), None),
        "C:/W/merry"
    );
    assert_eq!(
        format_workspace_path(
            Path::new(r"C:\Users\alice\WorkSpace\merry"),
            Some(Path::new(r"C:\Users\alice")),
            80,
        ),
        "~/WorkSpace/merry"
    );
    assert_eq!(
        format_workspace_path(Path::new(r"C:\WorkSpace\merry"), None, 80),
        "C:/WorkSpace/merry"
    );
}

#[test]
fn narrow_header_prefers_fish_abbreviated_workspace_over_center_truncation() {
    assert_eq!(
        workspace_segment_text(
            24,
            Path::new("/home/alice/WorkSpace/merry"),
            "gpt-5.6-sol xhigh"
        ),
        "~/W/merry"
    );
}

#[test]
fn wide_header_keeps_the_home_collapsed_workspace_path() {
    assert_eq!(
        workspace_segment_text(
            80,
            Path::new("/home/alice/WorkSpace/merry"),
            "gpt-5.6-sol xhigh"
        ),
        "~/WorkSpace/merry"
    );
    assert_eq!(
        workspace_segment_text(80, Path::new("/opt/work/merry"), "gpt-5.6-sol xhigh"),
        "/opt/work/merry"
    );
}

#[test]
fn very_narrow_header_center_truncates_the_abbreviated_workspace() {
    assert_eq!(
        workspace_segment_text(20, Path::new("/home/alice/services/api-gateway"), "m"),
        "~/s/ap…ateway"
    );
}

#[test]
fn header_layout_renders_topic_when_configured_and_preserves_clickable_model_range() {
    let with = header_with_topic(Some("Redesign resume UI"), 100);
    let seg = with
        .segments
        .iter()
        .find(|s| s.kind == HeaderItemKind::Topic)
        .unwrap();
    assert_eq!(seg.text, "Redesign resume UI");

    let without = header_with_topic(None, 100);
    assert!(
        without
            .segments
            .iter()
            .all(|s| s.kind != HeaderItemKind::Topic)
    );

    let (s_with, w_with) = with.model_range.unwrap();
    let (s_without, w_without) = without.model_range.unwrap();
    assert_eq!(
        (w_with, s_with - s_without),
        (
            w_without,
            (UnicodeWidthStr::width("Redesign resume UI") + 2) as u16
        )
    );

    let cjk = header_with_topic(
        Some("这是一个非常长的中文会话标题用来测试顶栏截断显示效果"),
        120,
    );
    let cjk_seg = cjk
        .segments
        .iter()
        .find(|s| s.kind == HeaderItemKind::Topic)
        .unwrap();
    assert!(
        UnicodeWidthStr::width(cjk_seg.text.as_str()) <= MAX_TOPIC_WIDTH
            && cjk_seg.text.ends_with('…')
    );
}

#[test]
fn narrow_header_abbreviation_preserves_clickable_model_range_and_rect() {
    let state = TuiState::new(
        PathBuf::from("/home/alice/WorkSpace/merry"),
        "gpt-5.6-sol".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    )
    .with_home_dir(Some(PathBuf::from(HOME)))
    .with_header_items(vec![HeaderItemKind::Workspace, HeaderItemKind::Model]);

    let width = 30u16;
    let layout = build_header_layout_for_state(&state, width);
    let workspace = layout
        .segments
        .iter()
        .find(|seg| seg.kind == HeaderItemKind::Workspace)
        .expect("workspace segment should be present");
    assert_eq!(workspace.text, "~/W/merry");

    let (offset, range_width) = layout
        .model_range
        .expect("model range should remain clickable after workspace abbreviation");
    let rect = header_model_rect(Rect::new(0, 0, width, 1), &state)
        .expect("header_model_rect should resolve clickable bounds");
    assert_eq!(rect, Rect::new(offset, 0, range_width, 1));

    let buffer = render_to_buffer(&state, width, 10);
    let rendered_model: String = (rect.x..rect.x + rect.width)
        .map(|x| buffer[(x, rect.y)].symbol())
        .collect();
    assert_eq!(rendered_model, "gpt-5.6-sol");
}

#[test]
fn header_with_topic_and_abbreviated_workspace_keeps_model_range_aligned() {
    let items = [
        HeaderItemKind::Workspace,
        HeaderItemKind::Topic,
        HeaderItemKind::Model,
    ];
    let layout = build_header_layout(
        HeaderInputs {
            workspace: Path::new("/home/alice/WorkSpace/merry"),
            home: Some(Path::new(HOME)),
            topic: Some("Fix header"),
            model: "gpt-5.4",
            reasoning_effort: None,
            usage: None,
            context_window_tokens: None,
            rate: None,
            active_run: false,
            configured_items: &items,
        },
        42,
    );

    let ws = layout
        .segments
        .iter()
        .find(|seg| seg.kind == HeaderItemKind::Workspace)
        .expect("workspace segment should render");
    let topic = layout
        .segments
        .iter()
        .find(|seg| seg.kind == HeaderItemKind::Topic)
        .expect("topic segment should render alongside abbreviated workspace");
    let model = layout
        .segments
        .iter()
        .find(|seg| seg.kind == HeaderItemKind::Model)
        .expect("model segment should render");

    assert_eq!(ws.text, "~/W/merry");
    assert_eq!(topic.text, "Fix header");
    assert_eq!(model.text, "gpt-5.4");

    let expected_start = usize::from(layout.left_pad)
        + UnicodeWidthStr::width(HEADER_BRAND_MARK)
        + 2
        + UnicodeWidthStr::width(ws.text.as_str())
        + 2
        + UnicodeWidthStr::width(topic.text.as_str())
        + 2;
    assert_eq!(
        layout.model_range,
        Some((
            u16::try_from(expected_start).unwrap(),
            u16::try_from(UnicodeWidthStr::width(model.text.as_str())).unwrap(),
        ))
    );
}

#[test]
fn idle_status_bar_renders_available_update_notice_and_truncates_on_narrow_width() {
    let mut state = TuiState::new(
        PathBuf::from("/repo"),
        "gpt-5.4".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.set_available_update(Some("v0.2.0".to_owned()));

    let wide = crate::tui::render::render_to_text(&state, 120, 20);
    let wide_status = wide.lines().last().expect("status line");
    assert!(
        wide_status.contains("update v0.2.0 (merry update)"),
        "wide idle status bar should display the update hint: {wide_status:?}"
    );

    let narrow = crate::tui::render::render_to_text(&state, 44, 20);
    let narrow_status = narrow.lines().last().expect("narrow status line");
    assert!(
        narrow_status.contains("Ready"),
        "narrow status bar should preserve Ready: {narrow_status:?}"
    );
}
