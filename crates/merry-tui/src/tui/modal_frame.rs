//! Shared modal chrome, responsive sizing tiers, consistent padding, dividers,
//! and clickable top-right `[×]` close hit-testing across all TUI overlays.

pub(crate) mod master_detail;

use super::{
    state::{TimelineItem, TuiState},
    text_wrap::semantic_style,
    theme::{SemanticColor, TuiTheme},
};
use ratatui::{
    Frame,
    layout::{Alignment, Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
};

use std::sync::atomic::{AtomicUsize, Ordering};
use unicode_width::UnicodeWidthStr;

/// Thread-safe (`Send + Sync`) render-updated upper scroll bound shared by
/// scrollable modal overlays so `scroll_down` never accumulates dead offset.
#[derive(Debug, Default)]
pub(crate) struct ScrollLimit(AtomicUsize);

impl ScrollLimit {
    pub(crate) const fn new(initial: usize) -> Self {
        Self(AtomicUsize::new(initial))
    }

    pub(crate) fn get(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }

    pub(crate) fn set(&self, value: usize) {
        self.0.store(value, Ordering::Relaxed);
    }
}

impl Clone for ScrollLimit {
    fn clone(&self) -> Self {
        Self::new(self.get())
    }
}

impl PartialEq for ScrollLimit {
    fn eq(&self, other: &Self) -> bool {
        self.get() == other.get()
    }
}

impl Eq for ScrollLimit {}

/// Responsive sizing and inner-padding geometry shared by rendering and mouse
/// hit-testing for any centered modal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ModalRects {
    pub(crate) region: Rect,
    pub(crate) inner: Rect,
    pub(crate) close_button: Option<Rect>,
}

impl ModalRects {
    pub(crate) fn close_hit(&self, position: Position) -> bool {
        self.close_button
            .is_some_and(|button| button.contains(position))
    }

    pub(crate) fn backdrop_hit(&self, position: Position) -> bool {
        !self.region.contains(position)
    }
}

/// Computes centered outer bounds, responsive horizontal/vertical inner padding,
/// and the top-right `[×]` close button rect for a modal dialog.
pub(crate) fn modal_rects(area: Rect, max_width: u16, desired_height: u16) -> ModalRects {
    let width = area.width.saturating_sub(4).min(max_width).max(1);
    let height = area.height.saturating_sub(2).min(desired_height).max(1);
    let region = Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    );
    let h_pad: u16 = if region.width >= 76 {
        3
    } else if region.width >= 32 {
        2
    } else {
        1
    };
    let v_pad: u16 = 1;
    let inner = Rect::new(
        region.x.saturating_add(h_pad),
        region.y.saturating_add(v_pad),
        region.width.saturating_sub(h_pad.saturating_mul(2)),
        region.height.saturating_sub(v_pad.saturating_mul(2)),
    );
    let close_button = (region.width >= 16 && region.height >= 3).then(|| {
        // Sits inside the top border on the right: `... [×] ╮`
        Rect::new(region.right().saturating_sub(5), region.y, 3, 1)
    });
    ModalRects {
        region,
        inner,
        close_button,
    }
}

/// Computes fullscreen framed modal bounds (`margin_x` of 1 on widths >= 48),
/// inner padded rect, and top-right `[×]` close button rect shared by fullscreen
/// document review overlays (Plan Review and Handoff Preview).
pub(crate) fn fullscreen_modal_rects(area: Rect) -> ModalRects {
    let margin_x = u16::from(area.width >= 48);
    let region = Rect::new(
        area.x.saturating_add(margin_x),
        area.y,
        area.width.saturating_sub(margin_x.saturating_mul(2)).max(1),
        area.height.max(1),
    );
    let h_pad: u16 = if region.width >= 60 { 2 } else { 1 };
    let inner = Rect::new(
        region.x.saturating_add(h_pad),
        region.y.saturating_add(1),
        region.width.saturating_sub(h_pad.saturating_mul(2)),
        region.height.saturating_sub(2),
    );
    let close_button = (region.width >= 16 && region.height >= 3)
        .then(|| Rect::new(region.right().saturating_sub(5), region.y, 3, 1));
    ModalRects {
        region,
        inner,
        close_button,
    }
}

/// Constructs an embedded child [`TuiState`] inheriting the parent's workspace,
/// theme, keymap, and display preferences, seeded with a single Markdown
/// document scrolled to the top.
pub(crate) fn fresh_markdown_preview_child_state(parent: &TuiState, markdown: &str) -> TuiState {
    let mut child = TuiState::new(
        parent.workspace_root().to_path_buf(),
        parent.model_display_label(),
        parent.keymap().clone(),
        parent.theme().clone(),
    )
    .with_successful_command_output(parent.show_successful_command_output())
    .with_copy_button_position(parent.copy_button_position())
    .with_brand_mark(parent.brand_mark())
    .with_animations(parent.animations_enabled())
    .with_max_reading_width(0)
    .with_reply_chrome(false);
    child.sync_viewport_size(parent.viewport_size());
    child.push_timeline_item(TimelineItem::Assistant {
        text: markdown.to_owned(),
    });
    // Start reading from the top of the document rather than the bottom.
    child.scroll_timeline_up_by(usize::MAX / 2);
    child
}

/// Declarative specification for one clickable footer action chip `[label]`.
#[derive(Debug, Clone)]
pub(crate) struct ChipSpec<T> {
    pub(crate) label: String,
    pub(crate) color: SemanticColor,
    pub(crate) selected: bool,
    pub(crate) payload: T,
}

/// One laid-out footer chip positioned relative to its container's left edge.
#[derive(Debug, Clone)]
pub(crate) struct LaidOutChip<T> {
    pub(crate) spec: ChipSpec<T>,
    pub(crate) x_offset: u16,
    pub(crate) width: u16,
}

/// Wraps action chips across one or more rows within `avail_width`.
///
/// When `preferred_gap > 1` and tightening the gap to `1` allows all chips to
/// stay on a single row, automatically tightens the gap to `1`.
pub(crate) fn layout_chip_rows<T>(
    chips: Vec<ChipSpec<T>>,
    avail_width: u16,
    preferred_gap: u16,
) -> Vec<Vec<LaidOutChip<T>>> {
    let widths: Vec<u16> = chips
        .iter()
        .map(|chip| {
            u16::try_from(UnicodeWidthStr::width(chip.label.as_str()).saturating_add(2))
                .unwrap_or(u16::MAX)
        })
        .collect();
    let total_width = widths.iter().copied().fold(0u16, u16::saturating_add);
    let gaps = u16::try_from(chips.len().saturating_sub(1)).unwrap_or(u16::MAX);
    let gap = if preferred_gap > 1
        && total_width.saturating_add(gaps.saturating_mul(preferred_gap)) > avail_width
        && total_width.saturating_add(gaps) <= avail_width
    {
        1
    } else {
        preferred_gap
    };

    let mut rows = Vec::new();
    let mut current = Vec::new();
    let mut cursor_x = 0u16;
    for (spec, width) in chips.into_iter().zip(widths) {
        let needed = if current.is_empty() {
            width
        } else {
            gap.saturating_add(width)
        };
        if !current.is_empty() && cursor_x.saturating_add(needed) > avail_width {
            rows.push(current);
            current = Vec::new();
            cursor_x = 0;
        }
        let x_offset = if current.is_empty() {
            0
        } else {
            cursor_x.saturating_add(gap)
        };
        current.push(LaidOutChip {
            spec,
            x_offset,
            width,
        });
        cursor_x = x_offset.saturating_add(width);
    }
    if !current.is_empty() {
        rows.push(current);
    }
    rows
}

/// Renders wrapped modal footer chips with an optional right-aligned single-row
/// keyboard hint when there is room.
pub(crate) fn render_chip_rows<T>(
    frame: &mut Frame<'_>,
    state: &TuiState,
    rows: &[Vec<LaidOutChip<T>>],
    area: Rect,
    single_row_hint: Option<&str>,
) {
    if area.is_empty() {
        return;
    }
    let surface = modal_surface_style(state);
    let chip_bg = state.theme().bg_color(SemanticColor::ChipBackground);
    let single_row = rows.len() == 1;
    let avail = usize::from(area.width);
    let mut lines = Vec::with_capacity(rows.len().min(usize::from(area.height)));

    for (row_index, row) in rows.iter().take(usize::from(area.height)).enumerate() {
        let mut spans = Vec::new();
        let mut cursor = 0u16;
        for chip in row {
            if chip.x_offset > cursor {
                spans.push(Span::styled(
                    " ".repeat(usize::from(chip.x_offset - cursor)),
                    surface,
                ));
            }
            let mut style = semantic_style(state, chip.spec.color).add_modifier(Modifier::BOLD);
            if chip.spec.selected {
                style = style.add_modifier(Modifier::REVERSED);
            } else if let Some(bg) = chip_bg {
                style = style.bg(bg);
            }
            spans.push(Span::styled(format!("[{}]", chip.spec.label), style));
            cursor = chip.x_offset.saturating_add(chip.width);
        }

        if single_row
            && row_index == 0
            && let Some(hint) = single_row_hint
        {
            let chips_width = usize::from(cursor);
            let hint_width = UnicodeWidthStr::width(hint);
            if chips_width + 2 + hint_width <= avail {
                let pad = avail.saturating_sub(chips_width + hint_width);
                spans.push(Span::styled(" ".repeat(pad), surface));
                spans.push(Span::styled(
                    hint,
                    semantic_style(state, SemanticColor::Muted).patch(surface),
                ));
            }
        }
        lines.push(Line::from(spans));
    }
    frame.render_widget(Paragraph::new(lines).style(surface), area);
}

/// Hit-tests `position` against laid-out footer chip rows within `area`.
pub(crate) fn chip_pointer_at<T: Clone>(
    rows: &[Vec<LaidOutChip<T>>],
    area: Rect,
    position: Position,
) -> Option<T> {
    if !area.contains(position) {
        return None;
    }
    let row_index = usize::from(position.y.saturating_sub(area.y));
    let col = position.x.saturating_sub(area.x);
    rows.get(row_index).and_then(|row| {
        row.iter()
            .find(|chip| col >= chip.x_offset && col < chip.x_offset.saturating_add(chip.width))
            .map(|chip| chip.spec.payload.clone())
    })
}

/// Renders a unified rounded modal container with `Background` border cells,
/// interior `Surface` fill, semantic border, branded title prefix, and optional
/// clickable `[×]` close badge.
pub(crate) fn render_modal_frame(
    frame: &mut Frame<'_>,
    state: &TuiState,
    rects: ModalRects,
    title: &str,
    border_slot: SemanticColor,
    show_close: bool,
) {
    let clean_title = title
        .trim()
        .strip_prefix("M  ")
        .map(str::trim)
        .unwrap_or(title.trim());
    let mut block = Block::default()
        .title(Line::from(vec![
            Span::styled(
                state.primary_brand_badge(),
                semantic_style(state, SemanticColor::Status).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{clean_title} "),
                semantic_style(state, SemanticColor::Heading).add_modifier(Modifier::BOLD),
            ),
        ]))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(semantic_style(state, border_slot).add_modifier(Modifier::BOLD));

    if show_close && rects.close_button.is_some() {
        block = block.title(
            Line::from(vec![
                Span::styled(
                    "[×]",
                    semantic_style(state, SemanticColor::Muted).add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
            ])
            .alignment(Alignment::Right),
        );
    }

    render_modal_container(frame, state.theme(), rects.region, block);
}

/// Clears `region`, draws a rounded modal `block` whose border perimeter sits on
/// the canvas `Background` (preventing `Surface` bleed outside rounded corners),
/// and fills only the strictly interior `block.inner(region)` with `Surface`.
pub(crate) fn render_modal_container(
    frame: &mut Frame<'_>,
    theme: &TuiTheme,
    region: Rect,
    block: Block<'_>,
) {
    let backdrop = theme.bg_style(SemanticColor::Background);
    let surface = theme.bg_style(SemanticColor::Surface);
    frame.render_widget(Clear, region);
    let inner = block.inner(region);
    frame.render_widget(block.style(backdrop), region);
    if !inner.is_empty() && surface != backdrop {
        frame.render_widget(Block::default().style(surface), inner);
    }
}

/// Renders a subtle horizontal hairline divider (`─`) across `area`.
pub(crate) fn render_divider(frame: &mut Frame<'_>, state: &TuiState, area: Rect) {
    if area.is_empty() {
        return;
    }
    let rule = "─".repeat(usize::from(area.width));
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            rule,
            semantic_style(state, SemanticColor::Border).patch(modal_surface_style(state)),
        ))),
        area,
    );
}

/// Renders a subtle vertical hairline divider (`│`) down `area`.
pub(crate) fn render_vertical_divider(frame: &mut Frame<'_>, state: &TuiState, area: Rect) {
    if area.is_empty() {
        return;
    }
    let style = semantic_style(state, SemanticColor::Border).patch(modal_surface_style(state));
    let lines: Vec<Line<'static>> = (0..area.height).map(|_| Line::styled("│", style)).collect();
    frame.render_widget(Paragraph::new(lines), area);
}

/// Elevated modal background style (`SemanticColor::Surface`).
pub(crate) fn modal_surface_style(state: &TuiState) -> Style {
    state.theme().bg_style(SemanticColor::Surface)
}

/// Active/selected row style inside modals (`SemanticColor::SelectionBackground`).
pub(crate) fn modal_selection_style(state: &TuiState, selected: bool) -> Style {
    modal_selection_style_for_theme(state.theme(), selected)
}

pub(crate) fn modal_selection_style_for_theme(theme: &TuiTheme, selected: bool) -> Style {
    if !selected {
        return theme.bg_style(SemanticColor::Surface);
    }
    let foreground = theme
        .color(SemanticColor::Assistant)
        .unwrap_or(Color::White);
    let background = theme
        .bg_color(SemanticColor::SelectionBackground)
        .unwrap_or(Color::Magenta);
    Style::default().fg(foreground).bg(background)
}

/// Renders a subtle vertical `┃`/`│` scrollbar in the rightmost column of `area`
/// whenever `total > visible`.
pub(crate) fn render_scrollbar(
    frame: &mut Frame<'_>,
    state: &TuiState,
    area: Rect,
    total: usize,
    visible: usize,
    offset: usize,
    on_modal_surface: bool,
) {
    if area.width == 0 || area.height == 0 || total <= visible || visible == 0 {
        return;
    }
    let track_h = usize::from(area.height);
    let thumb_h = ((visible * track_h) / total).clamp(1, track_h);
    let max_offset = total.saturating_sub(visible).max(1);
    let max_top = track_h.saturating_sub(thumb_h);
    let thumb_top = (offset.min(max_offset) * max_top) / max_offset;
    let bg = if on_modal_surface {
        modal_surface_style(state)
    } else {
        Style::default()
    };
    let thumb_style = semantic_style(state, SemanticColor::Focus).patch(bg);
    let track_style = semantic_style(state, SemanticColor::Border).patch(bg);
    let x = area.right().saturating_sub(1);
    let bar = Rect::new(x, area.y, 1, area.height);
    let lines: Vec<Line<'static>> = (0..track_h)
        .map(|row| {
            if row >= thumb_top && row < thumb_top + thumb_h {
                Line::styled("┃", thumb_style)
            } else {
                Line::styled("│", track_style)
            }
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), bar);
}

/// Pads a row of spans with spaces up to `width` so selection backgrounds fill
/// the full row cleanly without jagged edges.
pub(crate) fn pad_spans_to_width(
    mut spans: Vec<Span<'static>>,
    width: u16,
    fill_style: Style,
) -> Line<'static> {
    let used: usize = spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum();
    let target = usize::from(width);
    if used < target {
        spans.push(Span::styled(" ".repeat(target - used), fill_style));
    }
    Line::from(spans)
}

/// Splits `text` into styled spans where char indices listed in `positions`
/// receive `highlight` style (for fuzzy-search match highlighting).
pub(crate) fn fuzzy_highlight_spans(
    text: &str,
    positions: &[usize],
    base: Style,
    highlight: Style,
) -> Vec<Span<'static>> {
    if positions.is_empty() || text.is_empty() {
        return vec![Span::styled(text.to_owned(), base)];
    }
    let mut spans = Vec::new();
    let mut buf = String::new();
    let mut cur_hit = false;
    let mut pos_idx = 0usize;
    for (char_idx, ch) in text.chars().enumerate() {
        while pos_idx < positions.len() && positions[pos_idx] < char_idx {
            pos_idx += 1;
        }
        let is_hit = pos_idx < positions.len() && positions[pos_idx] == char_idx;
        if !buf.is_empty() && is_hit != cur_hit {
            spans.push(Span::styled(
                std::mem::take(&mut buf),
                if cur_hit { highlight } else { base },
            ));
        }
        cur_hit = is_hit;
        buf.push(ch);
    }
    if !buf.is_empty() {
        spans.push(Span::styled(buf, if cur_hit { highlight } else { base }));
    }
    spans
}

/// Renders the unified modal search bar (`❯  <query>   [count] [×]`) and places
/// the terminal cursor on the input line.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_search_bar(
    frame: &mut Frame<'_>,
    state: &TuiState,
    area: Rect,
    raw_query: &str,
    placeholder: &str,
    viewport_text: &str,
    cursor_column: usize,
    count_label: Option<&str>,
) {
    if area.is_empty() {
        return;
    }
    let surface = modal_surface_style(state);
    let prefix = "❯ ";
    let prefix_w = UnicodeWidthStr::width(prefix);
    let right_suffix = match (count_label, !raw_query.is_empty()) {
        (Some(count), true) => format!("  {count}  ×"),
        (Some(count), false) => format!("  {count}"),
        (None, true) => "  ×".to_owned(),
        (None, false) => String::new(),
    };
    let right_w = UnicodeWidthStr::width(right_suffix.as_str());
    let total_w = usize::from(area.width);
    let input_budget = total_w.saturating_sub(prefix_w + right_w).max(1);
    let display = if raw_query.is_empty() {
        crate::tui::click_target::truncate_columns(placeholder, input_budget)
    } else {
        crate::tui::click_target::truncate_columns(viewport_text, input_budget)
    };
    let display_w = UnicodeWidthStr::width(display.as_str());
    let gap = total_w.saturating_sub(prefix_w + display_w + right_w);

    let mut spans = vec![
        Span::styled(
            prefix,
            semantic_style(state, SemanticColor::Focus)
                .add_modifier(Modifier::BOLD)
                .patch(surface),
        ),
        Span::styled(
            display,
            if raw_query.is_empty() {
                semantic_style(state, SemanticColor::Muted).patch(surface)
            } else {
                semantic_style(state, SemanticColor::Assistant).patch(surface)
            },
        ),
    ];
    if gap > 0 {
        spans.push(Span::styled(" ".repeat(gap), surface));
    }
    if !right_suffix.is_empty() {
        spans.push(Span::styled(
            right_suffix,
            semantic_style(state, SemanticColor::Muted).patch(surface),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)).style(surface), area);

    let cursor_x = area
        .x
        .saturating_add(u16::try_from(prefix_w + cursor_column.min(input_budget)).unwrap_or(0))
        .min(area.right().saturating_sub(1));
    frame.set_cursor_position(Position::new(cursor_x, area.y));
}

/// Maximum visible editable input lines inside an embedded modal composer.
pub(crate) const MAX_EMBEDDED_COMPOSER_VISIBLE_ROWS: usize = 4;

/// Computes the total height (2 hairlines + `1..=4` wrapped input rows) for an
/// embedded modal composer, returning `0` when the available space is too small.
pub(crate) fn embedded_composer_height(child: &TuiState, width: u16, max_height: u16) -> u16 {
    if width < 6 || max_height < 3 {
        return 0;
    }
    let text_w = usize::from(width.saturating_sub(4).max(1));
    let max_visible =
        usize::from(max_height.saturating_sub(2)).clamp(1, MAX_EMBEDDED_COMPOSER_VISIBLE_ROWS);
    let visible_rows = if child.plain_input_text().is_none_or(str::is_empty) {
        1
    } else {
        child
            .input_viewport_rows(text_w, max_visible)
            .visible_rows
            .clamp(1, max_visible)
    };
    u16::try_from(visible_rows)
        .unwrap_or(1)
        .saturating_add(2)
        .min(max_height)
}

/// Visual parameters for an auto-growing embedded modal composer (`── label ──`, `❯ text`, `────`).
pub(crate) struct EmbeddedComposerSpec<'a> {
    pub(crate) label: &'a str,
    pub(crate) placeholder: &'a str,
    pub(crate) border_style: Style,
    pub(crate) header_style: Style,
    pub(crate) show_cursor: bool,
}

/// Renders the shared auto-growing (`1–4` visible input lines) embedded composer
/// used by fullscreen modal views (`PlanViewOverlay` and `SubagentTakeoverOverlay`).
pub(crate) fn render_embedded_composer(
    frame: &mut Frame<'_>,
    parent: &TuiState,
    child: &TuiState,
    area: Rect,
    spec: EmbeddedComposerSpec<'_>,
) {
    if area.height < 3 || area.width < 6 {
        return;
    }
    let surface_bg = parent.theme().bg_color(SemanticColor::SurfaceSubtle);
    let band_style = surface_bg.map_or_else(Style::default, |bg| Style::default().bg(bg));

    let label = crate::tui::click_target::truncate_columns(
        spec.label,
        usize::from(area.width).saturating_sub(5).max(8),
    );
    let prefix_w = UnicodeWidthStr::width("── ") + UnicodeWidthStr::width(label.as_str()) + 1;
    let tail_len = usize::from(area.width).saturating_sub(prefix_w);
    let top_line = Line::from(vec![
        Span::styled("── ", spec.border_style),
        Span::styled(label, spec.header_style),
        Span::styled(" ", spec.border_style),
        Span::styled("─".repeat(tail_len), spec.border_style),
    ]);
    frame.render_widget(
        Paragraph::new(top_line),
        Rect::new(area.x, area.y, area.width, 1),
    );

    let band_h = area.height.saturating_sub(2).max(1);
    let input_band = Rect::new(area.x, area.y.saturating_add(1), area.width, band_h);
    frame.render_widget(Block::default().style(band_style), input_band);
    let prompt_x = input_band.x.saturating_add(1);
    if prompt_x < input_band.right() {
        let prompt_cell = &mut frame.buffer_mut()[(prompt_x, input_band.y)];
        prompt_cell.set_symbol("❯");
        prompt_cell.set_style(spec.header_style.patch(band_style));
    }

    let text_x = input_band.x.saturating_add(3);
    let text_w = input_band.width.saturating_sub(4).max(1);
    let text_area = Rect::new(text_x, input_band.y, text_w, band_h);
    if child.plain_input_text().is_none_or(str::is_empty) {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                crate::tui::click_target::truncate_columns(spec.placeholder, usize::from(text_w)),
                semantic_style(parent, SemanticColor::Muted)
                    .add_modifier(Modifier::DIM)
                    .patch(band_style),
            ))),
            text_area,
        );
        if spec.show_cursor {
            frame.set_cursor_position(Position::new(text_area.x, text_area.y));
        }
    } else {
        let vp = child.input_viewport_rows(usize::from(text_w), usize::from(band_h));
        let input_lines = crate::tui::render::styled_input_lines(
            parent,
            &vp.text,
            &vp.highlighted_placeholders,
            &vp.row_selections,
            band_style,
        );
        frame.render_widget(
            Paragraph::new(input_lines)
                .style(semantic_style(parent, SemanticColor::Assistant).patch(band_style)),
            text_area,
        );
        if spec.show_cursor {
            let cursor_x = text_area
                .x
                .saturating_add(u16::try_from(vp.cursor_column).unwrap_or(0))
                .min(text_area.right().saturating_sub(1));
            let cursor_y = text_area
                .y
                .saturating_add(u16::try_from(vp.cursor_row).unwrap_or(0))
                .min(text_area.bottom().saturating_sub(1));
            frame.set_cursor_position(Position::new(cursor_x, cursor_y));
        }
    }

    let bottom_y = area.bottom().saturating_sub(1);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "─".repeat(usize::from(area.width)),
            spec.border_style,
        ))),
        Rect::new(area.x, bottom_y, area.width, 1),
    );
}

#[cfg(test)]
mod tests {
    use super::modal_rects;
    use ratatui::layout::{Position, Rect};

    #[test]
    fn modal_rects_provide_responsive_padding_and_close_hit_target() {
        let wide = modal_rects(Rect::new(0, 0, 120, 40), 104, 24);
        assert_eq!(wide.region.width, 104);
        assert_eq!(wide.inner.x, wide.region.x + 3);
        let close = wide.close_button.expect("close button should exist");
        assert!(wide.close_hit(Position::new(close.x + 1, close.y)));
        assert!(!wide.close_hit(Position::new(wide.region.x, wide.region.y)));

        let narrow = modal_rects(Rect::new(0, 0, 40, 16), 80, 20);
        assert_eq!(narrow.region.width, 36);
        assert_eq!(narrow.inner.x, narrow.region.x + 2);
    }
}
