//! Command/tool row assembly, running sheen, output previews, and inline fold gutters.

use super::timeline::{expanded_title_line, tool_title_line};
use super::timeline_cache::TimelineLayoutSnapshot;
use super::tool_editorial::{
    EditorialLine, TOOL_PREFIX_COLS, collapsed_editorial_line, command_title_line_with_meta,
    editorial_path_tool_line, editorial_tool_line, push_elapsed_meta_span, split_double_space_meta,
    tool_row, wrap_editorial_line,
};
use super::user_shell_rows::user_shell_command_lines;
use crate::tui::{
    motion::{self, MotionClock},
    state::{CommandFailure, CommandView, TimelineItem, ToolOutputPreview, TuiState},
    text_wrap::{inline_code_spans, semantic_style, truncate_columns},
    theme::SemanticColor,
    transcript::TranscriptRow,
    user_shell::CommandOutputSource,
};
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::Modifier,
    text::{Line, Span},
};

fn push_indented_output_rows<'a>(
    state: &TuiState,
    lines: impl IntoIterator<Item = &'a str>,
    region_width: u16,
    rows: &mut Vec<TranscriptRow>,
) {
    let body_width = usize::from(region_width)
        .saturating_sub(TOOL_PREFIX_COLS)
        .max(4);
    let style = output_panel_style(state);
    for line in lines {
        let clean = crate::text::without_control_chars(line);
        let clean = clean.trim();
        if !clean.is_empty() {
            rows.push(tool_row(Line::from(Span::styled(
                format!("  {}", truncate_columns(clean, body_width)),
                style,
            ))));
        }
    }
}

pub(super) fn output_preview_lines(
    state: &TuiState,
    preview: &ToolOutputPreview,
    always_show: bool,
    region_width: u16,
) -> Vec<TranscriptRow> {
    let mut rows = Vec::new();
    if !always_show && !state.show_successful_command_output() {
        return rows;
    }
    push_indented_output_rows(
        state,
        preview.lines.iter().map(String::as_str),
        region_width,
        &mut rows,
    );
    if preview.truncated {
        rows.push(tool_row(Line::from(Span::styled(
            "  ...",
            output_panel_style(state),
        ))));
    }
    rows
}

fn live_output_lines(
    state: &TuiState,
    live_preview: &crate::tui::state::LiveCommandOutput,
    region_width: u16,
) -> Vec<TranscriptRow> {
    let (tail_lines, older_omitted) = live_preview.latest_tail();
    let mut rows = Vec::new();
    if older_omitted {
        rows.push(tool_row(Line::from(Span::styled(
            "  …",
            semantic_style(state, SemanticColor::Muted),
        ))));
    }
    push_indented_output_rows(
        state,
        tail_lines.iter().map(String::as_str),
        region_width,
        &mut rows,
    );
    rows
}

fn output_panel_style(state: &TuiState) -> ratatui::style::Style {
    // Keep command output transparent so expanded previews blend naturally on
    // translucent terminals instead of painting uneven solid rectangles.
    semantic_style(state, SemanticColor::TextSecondary)
}

pub(super) fn command_lines(
    state: &TuiState,
    view: &CommandView,
    region_width: u16,
) -> Vec<TranscriptRow> {
    if view.is_user_shell() {
        return user_shell_command_lines(state, view, region_width);
    }
    match view {
        CommandView::Running {
            detail,
            started_at,
            live_preview,
            expanded,
            ..
        } => {
            let title = running_command_title(state, detail, started_at.elapsed(), region_width);
            let mut rows = render_running_tool_lines(state, title, *expanded, region_width);
            if *expanded && live_preview.has_output() {
                rows.extend(live_output_lines(state, live_preview, region_width));
            }
            rows
        }
        CommandView::Finished {
            detail,
            exit_code,
            failure,
            preview,
            elapsed,
            expanded,
            ..
        } => {
            let failed =
                exit_code.is_some_and(|code| code != 0) || *failure == Some(CommandFailure::Failed);
            let title =
                finished_command_title(state, detail, *exit_code, *failure, *elapsed, region_width);
            // Finished commands close to one line. The inline chevron opens the
            // command and its output again.
            if !expanded {
                return vec![tool_row(collapsed_editorial_line(
                    state,
                    title,
                    region_width,
                ))];
            }
            let mut rows = wrap_editorial_line(title, region_width);
            if failed || failure.is_none() {
                rows.extend(output_preview_lines(state, preview, failed, region_width));
            }
            rows
        }
    }
}

/// Renders an active non-process tool call (`read_file`, `apply_patch`, `MCP`, etc.).
pub(super) fn tool_running_lines(
    state: &TuiState,
    title: &str,
    detail: &str,
    started_at: tokio::time::Instant,
    expanded: bool,
    region_width: u16,
) -> Vec<TranscriptRow> {
    let line = running_generic_tool_title(state, title, detail, started_at.elapsed(), region_width);
    render_running_tool_lines(state, line, expanded, region_width)
}

/// Renders a finished `Read` tool row with single-line collapse and left-truncated paths.
pub(super) fn read_tool_lines(
    state: &TuiState,
    title: &str,
    preview: &ToolOutputPreview,
    expanded: bool,
    region_width: u16,
) -> Vec<TranscriptRow> {
    if !expanded {
        return vec![tool_row(read_collapsed_title_line(
            state,
            title,
            region_width,
        ))];
    }
    let mut rows = wrap_editorial_line(
        expanded_title_line(state, title, region_width),
        region_width,
    );
    rows.extend(output_preview_lines(state, preview, false, region_width));
    rows
}

/// Renders a finished generic/MCP/permission tool row with single-line collapse.
pub(super) fn expanded_tool_lines(
    state: &TuiState,
    title: &str,
    body: &str,
    expanded: bool,
    region_width: u16,
) -> Vec<TranscriptRow> {
    let title_line = expanded_title_line(state, title, region_width);
    if !expanded {
        return vec![tool_row(collapsed_editorial_line(
            state,
            title_line,
            region_width,
        ))];
    }
    let mut rows = wrap_editorial_line(title_line, region_width);
    if tool_title_line(state, title, region_width).is_some() {
        rows.extend(output_preview_lines(
            state,
            &ToolOutputPreview::new(body.lines(), false),
            true,
            region_width,
        ));
    }
    rows
}

fn render_running_tool_lines(
    state: &TuiState,
    title: EditorialLine,
    expanded: bool,
    region_width: u16,
) -> Vec<TranscriptRow> {
    let rows = if expanded {
        wrap_editorial_line(title, region_width)
    } else {
        vec![tool_row(collapsed_editorial_line(
            state,
            title,
            region_width,
        ))]
    };
    let (lines, policies): (Vec<_>, Vec<_>) =
        rows.into_iter().map(|r| (r.display, r.selection)).unzip();
    motion::flow_running_lines(
        lines,
        state.theme(),
        MotionClock::now(),
        state.animations_enabled(),
    )
    .into_iter()
    .zip(policies)
    .map(|(line, policy)| TranscriptRow::new(line, policy))
    .collect()
}

fn running_generic_tool_title(
    state: &TuiState,
    title: &str,
    detail: &str,
    elapsed: std::time::Duration,
    region_width: u16,
) -> EditorialLine {
    let (target, meta) = split_double_space_meta(detail);
    let target_spans = if target.is_empty() {
        Vec::new()
    } else {
        inline_code_spans(
            state,
            target,
            semantic_style(state, SemanticColor::Assistant),
        )
    };
    let mut meta_spans: Vec<_> = meta
        .map(|m| Span::styled(m.to_owned(), semantic_style(state, SemanticColor::Muted)))
        .into_iter()
        .collect();
    push_elapsed_meta_span(state, &mut meta_spans, Some(elapsed));
    editorial_tool_line(
        state,
        &format!("{} {title}", motion::spinner_glyph(elapsed)),
        SemanticColor::Focus,
        target_spans,
        meta_spans,
        region_width,
    )
}

fn running_command_title(
    state: &TuiState,
    detail: &str,
    elapsed: std::time::Duration,
    region_width: u16,
) -> EditorialLine {
    command_title_line_with_meta(
        state,
        &format!("{} Running", motion::spinner_glyph(elapsed)),
        SemanticColor::Focus,
        detail,
        None,
        Some(elapsed),
        region_width,
    )
}

fn finished_command_title(
    state: &TuiState,
    detail: &str,
    exit_code: Option<i64>,
    failure: Option<CommandFailure>,
    elapsed: Option<std::time::Duration>,
    region_width: u16,
) -> EditorialLine {
    let status = match failure {
        Some(CommandFailure::Cancelled) => {
            Some(("-> cancelled".to_owned(), SemanticColor::Warning))
        }
        Some(CommandFailure::Failed) => Some(("-> failed".to_owned(), SemanticColor::Error)),
        None => exit_code
            .filter(|&code| code != 0)
            .map(|code| (format!("-> {code}"), SemanticColor::Error)),
    }
    .map(|(label, color)| {
        Span::styled(
            label,
            semantic_style(state, color).add_modifier(Modifier::BOLD),
        )
    });
    command_title_line_with_meta(
        state,
        "Run",
        SemanticColor::ToolKeyword,
        detail,
        status,
        elapsed,
        region_width,
    )
}

fn read_collapsed_title_line(state: &TuiState, title: &str, region_width: u16) -> Line<'static> {
    let Some(detail) = super::timeline::strip_tool_title_detail(title, "Read") else {
        return collapsed_editorial_line(
            state,
            expanded_title_line(state, title, region_width),
            region_width,
        );
    };
    let (target, meta) = split_double_space_meta(detail);
    let meta_spans = meta
        .map(|text| Span::styled(text.to_owned(), semantic_style(state, SemanticColor::Muted)))
        .into_iter()
        .collect();
    let editorial = editorial_path_tool_line(
        state,
        "Read",
        SemanticColor::ToolKeyword,
        target,
        meta_spans,
        region_width,
    );
    collapsed_editorial_line(state, editorial, region_width)
}

/// `Some(true)` is an open fold, `Some(false)` is a closed one.
/// Unified across commands, active tools, `Read`, and generic tool outputs.
pub(super) fn tool_fold(state: &TuiState, item: &TimelineItem, region_width: u16) -> Option<bool> {
    match item {
        TimelineItem::Command { view } => command_fold(state, view, region_width),
        TimelineItem::ToolRunning {
            title,
            detail,
            started_at,
            expanded,
        } => {
            let line = running_generic_tool_title(
                state,
                title,
                detail,
                started_at.elapsed(),
                region_width,
            );
            line.wraps_at(region_width).then_some(*expanded)
        }
        TimelineItem::Read {
            title,
            preview,
            expanded,
        } => {
            let wraps = expanded_title_line(state, title, region_width).wraps_at(region_width);
            let has_preview = state.show_successful_command_output()
                && (preview.truncated || preview.lines.iter().any(|line| !line.trim().is_empty()));
            (wraps || has_preview).then_some(*expanded)
        }
        TimelineItem::Expanded {
            title,
            body,
            expanded,
        } => {
            let wraps = expanded_title_line(state, title, region_width).wraps_at(region_width);
            let has_preview = tool_title_line(state, title, region_width).is_some()
                && body.lines().any(|line| !line.trim().is_empty());
            (wraps || has_preview).then_some(*expanded)
        }
        TimelineItem::Patch { changes, expanded } => (!changes.is_empty()).then_some(*expanded),
        TimelineItem::ToolBatch(batch) => super::tool_batch::tool_batch_fold(batch),
        _ => None,
    }
}

/// `Some(true)` is an open fold, `Some(false)` is a closed one.
fn command_fold(state: &TuiState, view: &CommandView, region_width: u16) -> Option<bool> {
    match view {
        CommandView::Running {
            detail,
            started_at,
            live_preview,
            expanded,
            user_shell,
        } => {
            if let Some(live) = user_shell {
                return live.has_output().then_some(*expanded);
            }
            let wraps = running_command_title(state, detail, started_at.elapsed(), region_width)
                .wraps_at(region_width);
            (live_preview.has_output() || wraps).then_some(*expanded)
        }
        CommandView::Finished {
            expanded, source, ..
        } => {
            if let CommandOutputSource::LocalCaptured(capture) = source {
                let has_body = !capture.stdout.is_empty() || !capture.stderr.is_empty();
                return has_body.then_some(*expanded);
            }
            finished_command_reveals_body(state, view, region_width).then_some(*expanded)
        }
    }
}

/// Opening the row shows either the rest of a wrapped command or its output.
fn finished_command_reveals_body(state: &TuiState, view: &CommandView, region_width: u16) -> bool {
    let CommandView::Finished {
        detail,
        exit_code,
        failure,
        preview,
        elapsed,
        ..
    } = view
    else {
        return false;
    };
    let title = finished_command_title(state, detail, *exit_code, *failure, *elapsed, region_width);
    if title.wraps_at(region_width) {
        return true;
    }
    let failed =
        exit_code.is_some_and(|code| code != 0) || *failure == Some(CommandFailure::Failed);
    let has_preview = preview.truncated || preview.lines.iter().any(|line| !line.trim().is_empty());
    has_preview && (failed || failure.is_none() && state.show_successful_command_output())
}

pub(super) struct CommandFoldMark {
    local_y: u16,
    open: bool,
}

pub(super) fn command_fold_marks(
    timeline: &TimelineLayoutSnapshot,
    content: Rect,
    scroll: usize,
) -> Vec<CommandFoldMark> {
    if content.width == 0 || content.height == 0 {
        return Vec::new();
    }
    let mut marks = Vec::new();
    let range_end = scroll.saturating_add(usize::from(content.height));
    let first_item = timeline
        .item_visual_starts
        .partition_point(|start| *start <= scroll)
        .saturating_sub(1);
    for index in first_item..timeline.items.len() {
        let visual = timeline.item_visual_starts[index];
        if visual >= range_end {
            break;
        }
        if visual < scroll {
            continue;
        }
        let Some(open) = timeline
            .item_layout(index)
            .and_then(|layout| layout.chrome.command_fold)
        else {
            continue;
        };
        let Ok(local_y) = u16::try_from(visual - scroll) else {
            continue;
        };
        marks.push(CommandFoldMark { local_y, open });
    }
    marks
}

pub(super) fn paint_command_folds(
    frame: &mut Frame<'_>,
    state: &TuiState,
    content: Rect,
    folds: &[CommandFoldMark],
) {
    if content.width == 0 || content.height == 0 {
        return;
    }
    let style = semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD);
    for fold in folds {
        let y = content.y.saturating_add(fold.local_y);
        if y >= content.bottom() {
            continue;
        }
        let cell = &mut frame.buffer_mut()[(content.x, y)];
        cell.set_symbol(if fold.open { "▾" } else { "▸" });
        cell.set_style(style);
    }
}

fn tool_fold_row_at(
    state: &TuiState,
    content: Rect,
    timeline: &TimelineLayoutSnapshot,
    scroll: usize,
    position: Position,
) -> Option<(usize, bool, bool)> {
    if !content.contains(position) {
        return None;
    }
    let visual = scroll.saturating_add(usize::from(position.y - content.y));
    let index = timeline.item_at_visual(visual)?;
    let open = tool_fold(state, state.timeline().get(index)?, content.width)?;
    let first_visual = timeline.item_visual_starts.get(index).copied()?;
    Some((index, open, visual == first_visual))
}

/// Immediate `MouseDown` toggle for collapsed tool rows (full header row) or
/// expanded tool rows' inline 2-column chevron slot (`content.x..content.x+2`).
pub(super) fn command_fold_hit(
    state: &TuiState,
    content: Rect,
    timeline: &TimelineLayoutSnapshot,
    scroll: usize,
    position: Position,
) -> Option<usize> {
    let (index, open, is_header) = tool_fold_row_at(state, content, timeline, scroll, position)?;
    let in_chevron = position.x < content.x.saturating_add(TOOL_PREFIX_COLS as u16);
    (is_header && (!open || in_chevron)).then_some(index)
}

/// Resolves `(timeline_index, is_header_row)` for an expanded foldable tool item
/// so `MouseUp` can collapse on a zero-drag, link-free click without scroll races.
pub(super) fn expanded_command_header_at(
    state: &TuiState,
    content: Rect,
    timeline: &TimelineLayoutSnapshot,
    scroll: usize,
    position: Position,
) -> Option<(usize, bool)> {
    let (index, open, is_header) = tool_fold_row_at(state, content, timeline, scroll, position)?;
    open.then_some((index, is_header))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::{keymap::Keymap, theme::TuiTheme};
    use merry::events::ToolCallId;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn inline_command_fold_paints_and_hits_at_content_x_zero() {
        let mut state = TuiState::new(
            "/repo".into(),
            "sess".to_owned(),
            Keymap::default(),
            TuiTheme::default(),
        )
        .with_successful_command_output(true);
        state.push_timeline_item(TimelineItem::Command {
            view: CommandView::Finished {
                detail: "echo hello".to_owned(),
                exit_code: Some(0),
                failure: None,
                preview: ToolOutputPreview::new(["hello"].into_iter(), false),
                command: "echo hello".to_owned(),
                cwd: ".".to_owned(),
                source: CommandOutputSource::RuntimeToolCall(
                    ToolCallId::new("call-fold-x0").unwrap(),
                ),
                elapsed: None,
                expanded: false,
                user_shell_state: None,
            },
        });
        let content = Rect::new(0, 0, 30, 5);
        let snapshot = super::super::timeline_layout::timeline_layout(&state, content);
        let marks = command_fold_marks(&snapshot, content, 0);
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].local_y, 0);
        assert!(!marks[0].open);

        let mut terminal = Terminal::new(TestBackend::new(content.width, content.height)).unwrap();
        terminal
            .draw(|frame| paint_command_folds(frame, &state, content, &marks))
            .unwrap();
        assert_eq!(terminal.backend().buffer()[(0, 0)].symbol(), "▸");

        // Both columns of the inline 2-col chevron slot hit at content.x == 0.
        assert_eq!(
            command_fold_hit(&state, content, &snapshot, 0, Position::new(0, 0)),
            Some(0)
        );
        assert_eq!(
            command_fold_hit(&state, content, &snapshot, 0, Position::new(1, 0)),
            Some(0)
        );

        // When expanded, only columns 0..2 hit immediately on MouseDown; column 2 defers to MouseUp.
        state.toggle_command_expanded(0);
        let expanded_snapshot = super::super::timeline_layout::timeline_layout(&state, content);
        let expanded_marks = command_fold_marks(&expanded_snapshot, content, 0);
        terminal
            .draw(|frame| paint_command_folds(frame, &state, content, &expanded_marks))
            .unwrap();
        assert_eq!(terminal.backend().buffer()[(0, 0)].symbol(), "▾");
        assert_eq!(
            command_fold_hit(&state, content, &expanded_snapshot, 0, Position::new(0, 0)),
            Some(0)
        );
        assert_eq!(
            command_fold_hit(&state, content, &expanded_snapshot, 0, Position::new(1, 0)),
            Some(0)
        );
        assert_eq!(
            command_fold_hit(&state, content, &expanded_snapshot, 0, Position::new(2, 0)),
            None
        );
    }
}
