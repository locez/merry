//! Timeline content, wrapping, and bounded viewport projection.

use super::activity::paint_activity;
pub(super) use super::command_rows::{
    command_fold_hit, command_lines, expanded_command_header_at, expanded_tool_lines,
    read_tool_lines, tool_running_lines,
};
use super::command_rows::{command_fold_marks, paint_command_folds};
use super::comment_marks::{comment_overlay, paint_comment_overlay};
use super::mcp_style::mcp_title_line;
use super::sticky::paint_sticky_header;
use super::task_dock::render_activity_docks;
pub(super) use super::tool_editorial::TOOL_PREFIX_COLS;
use super::tool_editorial::{
    EditorialLine, command_title_line, editorial_path_tool_line, editorial_tool_line,
    push_meta_sep, split_double_space_meta,
};
pub(super) use super::user_shell_rows::{UserShellCardAction, user_shell_card_hit};
use crate::tui::{
    copy_controls::{
        ChromeCopyEdge, CopyContent, CopyTarget, reply_chrome, reply_chrome_bar_count,
    },
    layout::ViewportProfile,
    links::{LinkTarget, push_text_with_bare_urls, render_link_tooltip},
    markdown::{RenderedMarkdown, markdown_lines},
    motion::{self, MotionClock},
    state::{
        MAX_EXPANDED_PATCH_LINES, PatchChangeView, PatchLineKind, PatchLineView,
        PatchOperationView, TuiState,
    },
    text_wrap::{
        StyledTextPart, WrappedLine, inline_code_and_url_parts, inline_code_spans, semantic_style,
        truncate_columns, wrap_styled_parts_with_links,
    },
    theme::SemanticColor,
    transcript::{SelectionPolicy, TranscriptRow},
};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Wrap},
};

pub(crate) use super::timeline_layout::prepare_timeline_viewport;
use super::timeline_layout::timeline_padding;

pub(crate) fn render_timeline_pane(
    frame: &mut Frame<'_>,
    state: &TuiState,
    region: Rect,
    show_welcome: bool,
) {
    let block = Block::default()
        .borders(Borders::NONE)
        .padding(timeline_padding(region));
    let content_region = block.inner(region);
    frame.render_widget(block, region);
    if content_region.is_empty() {
        return;
    }
    let profile = ViewportProfile::for_area(frame.area());
    let Some(resolved) = super::timeline_pointer::resolve_timeline_docks(state, region, profile)
    else {
        return;
    };
    let (timeline, header, split, docks, body_scroll) = (
        resolved.timeline,
        resolved.header,
        resolved.split,
        resolved.docks,
        resolved.body_scroll,
    );
    paint_sticky_header(frame, header, &split);
    paint_sticky_user_band_bleed(frame, state, region, content_region, header, &split);
    render_activity_docks(frame, state, docks, profile);
    let body = docks.body;
    if body.is_empty() {
        let comments = comment_overlay(state, &timeline, content_region.width);
        paint_comment_overlay(frame, state, &comments, &split, body_scroll, header, body);
        return;
    }
    if show_welcome
        && state.timeline().is_empty()
        && docks.task_rect.is_empty()
        && docks.todo_rect.is_empty()
    {
        super::welcome::render_welcome_banner(frame, state, body);
        return;
    }
    if let Some(selection) = state.text_selection()
        && selection.area() == body
    {
        let selection_timeline = selection.snapshot();
        let selection_scroll = selection.scroll();
        let comments = comment_overlay(state, selection_timeline, content_region.width);
        let folds = command_fold_marks(selection_timeline, body, selection_scroll);
        selection.render_rows(frame.buffer_mut());
        paint_body_user_band_bleed(
            frame,
            state,
            region,
            content_region,
            body,
            selection_timeline,
            selection_scroll,
        );
        paint_activity(frame, state, body, selection_timeline, selection_scroll);
        paint_command_folds(frame, state, body, &folds);
        paint_comment_overlay(
            frame,
            state,
            &comments,
            &split,
            selection_scroll,
            header,
            body,
        );
        selection.render_highlight(frame.buffer_mut());
        return;
    }
    let comments = comment_overlay(state, &timeline, content_region.width);
    let folds = command_fold_marks(&timeline, body, body_scroll);
    let viewport = timeline.viewport_slice(body_scroll, body.height);
    frame.render_widget(
        Paragraph::new(viewport.lines)
            .wrap(Wrap { trim: false })
            .scroll((viewport.scroll, 0)),
        body,
    );
    paint_body_user_band_bleed(
        frame,
        state,
        region,
        content_region,
        body,
        &timeline,
        body_scroll,
    );
    paint_activity(frame, state, body, &timeline, body_scroll);
    paint_command_folds(frame, state, body, &folds);
    paint_comment_overlay(frame, state, &comments, &split, body_scroll, header, body);
    if let Some(hovered) = state.hovered_link()
        && let Some(screen_y) =
            super::timeline_pointer::hovered_link_screen_y(&timeline, body, body_scroll, hovered)
    {
        let tooltip_bounds = if show_welcome {
            Rect::new(frame.area().x, region.y, frame.area().width, region.height)
        } else {
            region
        };
        render_link_tooltip(frame, state, tooltip_bounds, body, hovered, screen_y);
    }
}

/// Each enabled reply chrome edge adds 1 bar row + 1 blank breathing row.
const REPLY_CHROME_EDGE_ROWS: usize = 2;

/// Nominal vertical chrome overhead for an assistant reply, shared with
/// `WidthProfile` height estimation in `timeline_layout`.
pub(super) fn assistant_chrome_overhead_rows(state: &TuiState) -> usize {
    reply_chrome_bar_count(state).saturating_mul(REPLY_CHROME_EDGE_ROWS)
}

pub(super) fn assistant_lines(
    state: &TuiState,
    text: &str,
    item_index: usize,
    region_width: u16,
) -> RenderedMarkdown {
    let mut rendered = markdown_lines(state, text, region_width);
    let chrome = reply_chrome(state, region_width);
    let has_body = !rendered.rows.is_empty();
    let top_line_index = chrome.top_bar.map(|top_bar| {
        rendered
            .rows
            .insert(0, TranscriptRow::new(top_bar, SelectionPolicy::Skip));
        let shift = if has_body {
            rendered
                .rows
                .insert(1, TranscriptRow::new(Line::from(""), SelectionPolicy::Skip));
            2
        } else {
            1
        };
        for target in &mut rendered.copy_targets {
            target.line_index += shift;
        }
        for target in &mut rendered.link_targets {
            target.line_index += shift;
        }
        0
    });
    let bottom_line_index = chrome.bottom_bar.map(|bar| {
        if has_body {
            rendered
                .rows
                .push(TranscriptRow::new(Line::from(""), SelectionPolicy::Skip));
        }
        let line_index = rendered.rows.len();
        rendered
            .rows
            .push(TranscriptRow::new(bar, SelectionPolicy::Skip));
        line_index
    });
    if let Some(hit) = chrome.copy_hit {
        match hit.edge {
            ChromeCopyEdge::Top => {
                if let Some(line_index) = top_line_index {
                    rendered.copy_targets.insert(
                        0,
                        CopyTarget::new(
                            line_index,
                            hit.column,
                            hit.width,
                            CopyContent::AssistantMessage(item_index),
                        ),
                    );
                }
            }
            ChromeCopyEdge::Bottom => {
                if let Some(line_index) = bottom_line_index {
                    rendered.copy_targets.push(CopyTarget::new(
                        line_index,
                        hit.column,
                        hit.width,
                        CopyContent::AssistantMessage(item_index),
                    ));
                }
            }
        }
    }
    rendered
}

pub(super) fn muted_lines(
    state: &TuiState,
    title: &str,
    detail: &str,
    region_width: u16,
) -> Vec<TranscriptRow> {
    if let Some(editorial) = tool_title_line_from_parts(state, title, detail, region_width) {
        return vec![TranscriptRow::new(
            editorial.line,
            SelectionPolicy::StripPrefix(TOOL_PREFIX_COLS as u16),
        )];
    }

    if let Some(label) = title.strip_prefix("⊘ ") {
        let mut spans = vec![
            Span::styled("⊘ ", semantic_style(state, SemanticColor::Muted)),
            Span::styled(
                label.to_owned(),
                semantic_style(state, SemanticColor::TextSecondary),
            ),
        ];
        if !detail.is_empty() {
            spans.push(Span::styled(
                format!(" · {detail}"),
                semantic_style(state, SemanticColor::Muted),
            ));
        }
        return vec![TranscriptRow::new(Line::from(spans), SelectionPolicy::Keep)];
    }

    let mut spans = vec![Span::styled(
        title.to_owned(),
        semantic_style(state, SemanticColor::Muted),
    )];
    if detail.is_empty() {
        return vec![TranscriptRow::new(Line::from(spans), SelectionPolicy::Keep)];
    }
    spans.push(Span::styled(
        " ",
        semantic_style(state, SemanticColor::Muted),
    ));
    spans.extend(inline_code_spans(
        state,
        detail,
        semantic_style(state, SemanticColor::Muted),
    ));
    vec![TranscriptRow::new(Line::from(spans), SelectionPolicy::Keep)]
}

pub(super) fn patch_lines(
    state: &TuiState,
    changes: &[PatchChangeView],
    expanded: bool,
    region_width: u16,
) -> Vec<TranscriptRow> {
    let mut rows = Vec::new();
    for change in changes {
        let title = patch_change_title_line(state, change, region_width);
        rows.push(TranscriptRow::new(
            title,
            SelectionPolicy::StripPrefix(TOOL_PREFIX_COLS as u16),
        ));
        if !expanded {
            continue;
        }
        rows.push(TranscriptRow::new(
            Line::from(Span::styled(
                patch_change_detail(change),
                semantic_style(state, SemanticColor::Muted),
            )),
            SelectionPolicy::StripPrefix(TOOL_PREFIX_COLS as u16),
        ));
        rows.extend(patch_diff_lines(
            state,
            &change.lines,
            change.omitted_lines,
            region_width,
        ));
    }
    rows
}

fn patch_change_title_line(
    state: &TuiState,
    change: &PatchChangeView,
    region_width: u16,
) -> Line<'static> {
    let add = Span::styled(
        format!("+{}", change.added),
        semantic_style(state, SemanticColor::DiffAdd).add_modifier(Modifier::BOLD),
    );
    let del = Span::styled(
        format!("-{}", change.removed),
        semantic_style(state, SemanticColor::DiffDelete).add_modifier(Modifier::BOLD),
    );
    let meta = match change.operation {
        PatchOperationView::Add => vec![add],
        PatchOperationView::Update => vec![
            add,
            Span::styled(" ", semantic_style(state, SemanticColor::Muted)),
            del,
        ],
        PatchOperationView::Delete => vec![del],
    };
    editorial_path_tool_line(
        state,
        "Patch",
        SemanticColor::ToolKeyword,
        &change.path,
        meta,
        region_width,
    )
    .line
}

fn patch_diff_lines(
    state: &TuiState,
    diff_lines: &[PatchLineView],
    omitted_lines: usize,
    region_width: u16,
) -> Vec<TranscriptRow> {
    if diff_lines.is_empty() && omitted_lines == 0 {
        return Vec::new();
    }
    let max_line_no = diff_lines
        .iter()
        .filter_map(|l| l.new_line.or(l.old_line))
        .max()
        .unwrap_or(0);
    let num_width = if max_line_no == 0 {
        0
    } else {
        max_line_no.to_string().len().max(2)
    };
    let rail_style = semantic_style(state, SemanticColor::Border);
    let muted_style = semantic_style(state, SemanticColor::Muted);
    let add_bg = state.theme().bg_color(SemanticColor::DiffAddBackground);
    let del_bg = state.theme().bg_color(SemanticColor::DiffDeleteBackground);
    let prefix_cols = 6 + if num_width > 0 { num_width + 1 } else { 0 };
    let code_width = usize::from(region_width).saturating_sub(prefix_cols).max(8);

    let shown_count = diff_lines.len().min(MAX_EXPANDED_PATCH_LINES);
    let mut out = Vec::with_capacity(shown_count + 1);
    for entry in &diff_lines[..shown_count] {
        let (row_bg, sign, fg_color, bold_sign) = match entry.kind {
            PatchLineKind::Add => (add_bg, "+ ", SemanticColor::DiffAdd, true),
            PatchLineKind::Remove => (del_bg, "- ", SemanticColor::DiffDelete, true),
            PatchLineKind::Context => (None, "  ", SemanticColor::TextSecondary, false),
        };
        let bg_style = row_bg.map_or_else(Style::default, |bg| Style::default().bg(bg));
        let mut spans = vec![
            Span::styled("  ", bg_style),
            Span::styled("│ ", rail_style.patch(bg_style)),
        ];
        if num_width > 0 {
            let line_no = match entry.kind {
                PatchLineKind::Remove => entry.old_line,
                PatchLineKind::Add | PatchLineKind::Context => entry.new_line.or(entry.old_line),
            };
            let num_text =
                line_no.map_or_else(|| " ".repeat(num_width), |n| format!("{n:>num_width$}"));
            spans.push(Span::styled(
                format!("{num_text} "),
                muted_style.patch(bg_style),
            ));
        }
        let body_style = semantic_style(state, fg_color).patch(bg_style);
        let sign_style = if bold_sign {
            body_style.add_modifier(Modifier::BOLD)
        } else {
            muted_style
        };
        let clean = crate::text::without_control_chars(&entry.text);
        spans.push(Span::styled(sign, sign_style));
        spans.push(Span::styled(
            truncate_columns(&clean, code_width),
            body_style,
        ));
        let mut line = Line::from(spans);
        if let Some(bg) = row_bg {
            line.style.bg = Some(bg);
            pad_row_bg(&mut line, region_width, bg_style);
        }
        out.push(TranscriptRow::new(
            line,
            SelectionPolicy::StripPrefix(TOOL_PREFIX_COLS as u16),
        ));
    }
    let omitted = diff_lines
        .len()
        .saturating_sub(shown_count)
        .saturating_add(omitted_lines);
    if omitted > 0 {
        out.push(TranscriptRow::new(
            Line::from(vec![
                Span::raw("  "),
                Span::styled("│ ", rail_style),
                Span::styled(format!("… (+{omitted} more lines)"), muted_style),
            ]),
            SelectionPolicy::StripPrefix(TOOL_PREFIX_COLS as u16),
        ));
    }
    out
}

fn patch_change_detail(change: &PatchChangeView) -> String {
    let op = match change.operation {
        PatchOperationView::Add => "Created",
        PatchOperationView::Update => "Edited",
        PatchOperationView::Delete => "Deleted",
    };
    let hunks = if change.operation == PatchOperationView::Update {
        format!("{} hunk(s), ", change.hunks)
    } else {
        String::new()
    };
    format!(
        "  {op} · {hunks}{} -> {} lines, {} -> {} bytes",
        change.lines_before, change.lines_after, change.bytes_before, change.bytes_after
    )
}

pub(super) fn expanded_title_line(
    state: &TuiState,
    title: &str,
    region_width: u16,
) -> EditorialLine {
    if let Some(line) = tool_title_line(state, title, region_width) {
        return line;
    }

    EditorialLine::plain(
        Line::from(vec![
            Span::raw("  "),
            Span::styled(
                title.to_owned(),
                semantic_style(state, SemanticColor::Focus),
            ),
        ]),
        1,
    )
}

pub(super) fn local_command_lines(
    state: &TuiState,
    title: &str,
    body: &str,
    region_width: u16,
) -> RenderedMarkdown {
    let mut rows = vec![TranscriptRow::new(
        Line::from(Span::styled(
            title.to_owned(),
            semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD),
        )),
        SelectionPolicy::Skip,
    )];
    let body_width = region_width.saturating_sub(1).max(1);
    let mut rendered = markdown_lines(state, body, body_width);
    rows.extend(rendered.rows.into_iter().map(|row| {
        let mut spans = vec![Span::raw(" ")];
        spans.extend(row.display.spans);
        TranscriptRow::new(Line::from(spans), row.selection.with_prefix(1))
    }));
    rendered.rows = rows;
    for target in &mut rendered.copy_targets {
        target.line_index += 1;
        target.column += 1;
    }
    for target in &mut rendered.link_targets {
        target.line_index += 1;
        target.column += 1;
    }
    rendered
}

pub(super) fn diagnostic_lines(
    state: &TuiState,
    title: &str,
    body: &str,
    region_width: u16,
) -> (Vec<Line<'static>>, Vec<LinkTarget>) {
    let reason = body
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("run failed");
    let mut parts = vec![
        StyledTextPart::new(
            "! Error  ".to_owned(),
            semantic_style(state, SemanticColor::Error).add_modifier(Modifier::BOLD),
            true,
        ),
        StyledTextPart::new(
            title.to_owned(),
            semantic_style(state, SemanticColor::Error).add_modifier(Modifier::BOLD),
            true,
        ),
        StyledTextPart::new(
            ": ".to_owned(),
            semantic_style(state, SemanticColor::Assistant),
            false,
        ),
    ];
    let body_style = semantic_style(state, SemanticColor::Assistant);
    push_text_with_bare_urls(&mut parts, state, reason, body_style);
    let wrapped = wrap_styled_parts_with_links(parts, region_width);
    let mut lines = Vec::with_capacity(wrapped.len());
    let mut link_targets = Vec::new();
    for (line_index, item) in wrapped.into_iter().enumerate() {
        for link in item.links {
            link_targets.push(LinkTarget::new(
                line_index,
                link.column,
                link.width,
                link.url,
            ));
        }
        lines.push(item.line);
    }
    (lines, link_targets)
}

pub(super) fn tool_title_line_from_parts(
    state: &TuiState,
    title: &str,
    detail: &str,
    region_width: u16,
) -> Option<EditorialLine> {
    if detail.is_empty() {
        return tool_title_line(state, title, region_width);
    }

    if title == "Ran" || title == "Run" {
        return Some(command_title_line(state, detail, region_width));
    }
    if title == "MCP" {
        return Some(mcp_title_line(state, detail, region_width));
    }
    tool_title_keyword(title)
        .map(|keyword| tool_keyword_title_line(state, keyword, detail, region_width))
}

pub(super) fn tool_title_line(
    state: &TuiState,
    title: &str,
    region_width: u16,
) -> Option<EditorialLine> {
    if let Some(command) = title
        .strip_prefix("Run ")
        .or_else(|| title.strip_prefix("Ran "))
        .or_else(|| title.strip_prefix("Ran: "))
    {
        return Some(command_title_line(state, command, region_width));
    }

    if let Some(detail) = strip_tool_title_detail(title, "MCP") {
        return Some(mcp_title_line(state, detail, region_width));
    }

    for keyword in TOOL_TITLE_KEYWORDS {
        if let Some(detail) = strip_tool_title_detail(title, keyword) {
            return Some(tool_keyword_title_line(
                state,
                keyword,
                detail,
                region_width,
            ));
        }
    }

    None
}

pub(super) fn strip_tool_title_detail<'a>(title: &'a str, keyword: &str) -> Option<&'a str> {
    if title == keyword {
        return Some("");
    }
    title.strip_prefix(keyword)?.strip_prefix(' ')
}

pub(super) const TOOL_TITLE_KEYWORDS: &[&str] = &[
    "Read",
    "Searched",
    "Permission",
    "Patch",
    "Plan",
    "Handoff",
    "Todos",
    "Delegated",
    "Waited",
    "Cancelled",
    "Process",
    "Stopped",
    "Tool",
];

pub(super) fn tool_title_keyword(title: &str) -> Option<&'static str> {
    TOOL_TITLE_KEYWORDS
        .iter()
        .copied()
        .find(|keyword| title == *keyword)
}

pub(super) fn tool_keyword_title_line(
    state: &TuiState,
    keyword: &str,
    detail: &str,
    region_width: u16,
) -> EditorialLine {
    let (body, status) = if let Some(head) = detail.strip_suffix(" -> failed") {
        (head, Some(("-> failed", SemanticColor::Error)))
    } else if let Some(head) = detail.strip_suffix(" -> cancelled") {
        (head, Some(("-> cancelled", SemanticColor::Warning)))
    } else {
        (detail, None)
    };
    let (target, meta) = split_double_space_meta(body);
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
        .map(|text| Span::styled(text.to_owned(), semantic_style(state, SemanticColor::Muted)))
        .into_iter()
        .collect();
    if let Some((label, color)) = status {
        push_meta_sep(state, &mut meta_spans);
        meta_spans.push(Span::styled(
            label,
            semantic_style(state, color).add_modifier(Modifier::BOLD),
        ));
    }
    editorial_tool_line(
        state,
        keyword,
        SemanticColor::ToolKeyword,
        target_spans,
        meta_spans,
        region_width,
    )
}

/// Shared 2-column prefix width (`"❯ "` / `"  "`) across every theme,
/// driving `user_lines`, `WidthProfile`, `shift_links`, and `StripPrefix`.
pub(super) const USER_PREFIX_COLS: usize = 2;
const USER_PROMPT_MARK: &str = "\u{276F} ";
const USER_PROMPT_CONT: &str = "  ";

/// Compact user-turn anchor band with a 2-column `❯ ` prefix
/// (continuations `  `) and full-width `UserBackground` tint.
pub(super) fn user_lines(
    state: &TuiState,
    text: &str,
    width: u16,
) -> (Vec<TranscriptRow>, Vec<LinkTarget>) {
    let band = state.theme().bg_color(SemanticColor::UserBackground);
    let bg_style = band.map_or_else(Style::default, |color| Style::default().bg(color));
    let mark_style = semantic_style(state, SemanticColor::Focus)
        .add_modifier(Modifier::BOLD)
        .patch(bg_style);
    let body_style = semantic_style(state, SemanticColor::Assistant)
        .add_modifier(Modifier::BOLD)
        .patch(bg_style);

    let segments: Vec<&str> = if text.is_empty() {
        vec![""]
    } else {
        text.split('\n').collect()
    };

    let content_width = width.saturating_sub(USER_PREFIX_COLS as u16).max(1);
    let mut rows = Vec::with_capacity(segments.len());
    let mut link_targets = Vec::new();
    let mut is_first_visual_row = true;
    for segment in segments {
        let wrapped = if segment.is_empty() {
            vec![WrappedLine::plain(Line::default())]
        } else {
            let parts = inline_code_and_url_parts(state, segment, body_style);
            wrap_styled_parts_with_links(parts, content_width)
        };
        for mut wrapped_line in wrapped {
            let prompt = if is_first_visual_row {
                is_first_visual_row = false;
                USER_PROMPT_MARK
            } else {
                USER_PROMPT_CONT
            };
            wrapped_line.shift_links(USER_PREFIX_COLS);
            let mut spans = Vec::with_capacity(wrapped_line.line.spans.len() + 1);
            spans.push(Span::styled(prompt.to_owned(), mark_style));
            spans.extend(wrapped_line.line.spans);
            let line_index = rows.len();
            for link in wrapped_line.links {
                link_targets.push(LinkTarget::new(
                    line_index,
                    link.column,
                    link.width,
                    link.url,
                ));
            }
            let mut line = Line::from(spans);
            if let Some(color) = band {
                line.style.bg = Some(color);
                pad_row_bg(&mut line, width, bg_style);
            }
            rows.push(TranscriptRow::new(
                line,
                SelectionPolicy::StripPrefix(USER_PREFIX_COLS as u16),
            ));
        }
    }
    (rows, link_targets)
}

fn pad_row_bg(line: &mut Line<'static>, width: u16, bg_style: Style) {
    let columns = usize::from(width);
    let current = line.width();
    if columns > current {
        line.push_span(Span::styled(" ".repeat(columns - current), bg_style));
    }
}

fn paint_user_band_row_margins(
    buffer: &mut ratatui::buffer::Buffer,
    region: Rect,
    content_region: Rect,
    y: u16,
    user_bg: ratatui::style::Color,
) {
    for x in region.x..content_region.x {
        buffer[(x, y)].set_bg(user_bg);
    }
    for x in content_region.right()..region.right() {
        buffer[(x, y)].set_bg(user_bg);
    }
}

fn paint_sticky_user_band_bleed(
    frame: &mut Frame<'_>,
    state: &TuiState,
    region: Rect,
    content_region: Rect,
    header: Rect,
    split: &super::sticky::TimelineScrollSplit,
) {
    let Some(user_bg) = state.theme().bg_color(SemanticColor::UserBackground) else {
        return;
    };
    let height = split.content_rows.min(header.height);
    if height == 0 || split.lines.is_empty() {
        return;
    }
    let buffer = frame.buffer_mut();
    for dy in 0..height {
        paint_user_band_row_margins(buffer, region, content_region, header.y + dy, user_bg);
    }
}

fn paint_body_user_band_bleed(
    frame: &mut Frame<'_>,
    state: &TuiState,
    region: Rect,
    content_region: Rect,
    body: Rect,
    timeline: &super::timeline_cache::TimelineLayoutSnapshot,
    scroll: usize,
) {
    let Some(user_bg) = state.theme().bg_color(SemanticColor::UserBackground) else {
        return;
    };
    if body.is_empty() || timeline.user_prompts.is_empty() {
        return;
    }
    let visible_end = scroll.saturating_add(usize::from(body.height));
    let first = timeline
        .user_prompts
        .partition_point(|prompt| prompt.y.saturating_add(prompt.content_height) <= scroll);
    let buffer = frame.buffer_mut();
    for prompt in &timeline.user_prompts[first..] {
        if prompt.y >= visible_end {
            break;
        }
        let start = prompt.y.max(scroll);
        let end = prompt
            .y
            .saturating_add(prompt.content_height)
            .min(visible_end);
        for doc_row in start..end {
            let y = body
                .y
                .saturating_add(u16::try_from(doc_row - scroll).unwrap_or(0));
            if y < body.bottom() {
                paint_user_band_row_margins(buffer, region, content_region, y, user_bg);
            }
        }
    }
}

/// Renders a clickable subagent summary row inside the parent timeline.
///
/// Active subagents use horizontal shimmer across the status line (no vertical
/// rail) and expose a right-aligned `[Inspect ▸]` chip.
pub(super) fn subagent_lines(
    state: &TuiState,
    agent_id: &str,
    task_id: &str,
    region_width: u16,
) -> Vec<Line<'static>> {
    let clock = MotionClock::now();
    let entry = state.subagent_by_id(agent_id);
    let phase = entry.map_or(crate::tui::subagent_view::SubagentPhase::Starting, |e| {
        e.phase
    });
    let formatted_summary = entry
        .map(|e| super::format_subagent_activity_summary(&e.summary))
        .filter(|value| !value.trim().is_empty());
    let summary = formatted_summary.as_deref().unwrap_or(task_id);
    let glyph = phase.glyph(clock);
    let inspect_label = "[Inspect ▸]";
    let inspect_width = unicode_width::UnicodeWidthStr::width(inspect_label);

    let label = entry.map_or(
        agent_id,
        crate::tui::subagent_view::SubagentEntry::display_label,
    );
    let prefix_text = format!("{glyph} {} Subagent ", crate::tui::glyphs::BRAND_PAW);
    let mut left_spans = vec![
        Span::styled(
            prefix_text,
            semantic_style(state, phase.color()).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            label.to_owned(),
            semantic_style(state, SemanticColor::Heading).add_modifier(Modifier::BOLD),
        ),
    ];
    if let Some(entry) = entry
        && let Some(badge) = entry.descendants.badge_label()
    {
        left_spans.push(Span::raw(" "));
        left_spans.push(Span::styled(
            badge,
            semantic_style(state, entry.descendants.badge_color()).add_modifier(Modifier::BOLD),
        ));
    }
    left_spans.push(Span::styled(
        " · ",
        semantic_style(state, SemanticColor::Muted),
    ));
    let left_prefix_w: usize = left_spans.iter().map(Span::width).sum();
    let summary_budget = usize::from(region_width)
        .saturating_sub(left_prefix_w)
        .saturating_sub(
            if usize::from(region_width) >= left_prefix_w + inspect_width + 6 {
                inspect_width + 2
            } else {
                0
            },
        )
        .max(4);
    left_spans.push(Span::styled(
        truncate_columns(summary, summary_budget),
        semantic_style(state, SemanticColor::TextSecondary),
    ));

    if entry.is_some_and(crate::tui::subagent_view::SubagentEntry::has_active_work) {
        left_spans = motion::flow_running_spans(
            left_spans,
            state.theme(),
            state.theme().color(SemanticColor::Muted),
            clock,
            state.animations_enabled(),
        );
    }

    let left_w: usize = left_spans.iter().map(Span::width).sum();
    if usize::from(region_width) >= left_w + inspect_width + 2 {
        let gap = usize::from(region_width).saturating_sub(left_w + inspect_width);
        left_spans.push(Span::raw(" ".repeat(gap.max(2))));
        let mut chip_style =
            semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD);
        if let Some(bg) = state.theme().bg_color(SemanticColor::ChipBackground) {
            chip_style = chip_style.bg(bg);
        }
        left_spans.push(Span::styled(inspect_label.to_owned(), chip_style));
    }

    vec![Line::from(left_spans)]
}
