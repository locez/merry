//! Thin composable master-detail layout slicing and compact `[← Back]` bar helpers.

use crate::tui::{
    click_target::truncate_columns,
    layout::{ViewportProfile, WidthClass},
    modal_frame::{modal_surface_style, render_divider},
    state::TuiState,
    text_wrap::semantic_style,
    theme::SemanticColor,
};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Position, Rect},
    style::Modifier,
    text::{Line, Span},
    widgets::Paragraph,
};
use unicode_width::UnicodeWidthStr;

pub(crate) const SELECTION_ACCENT: &str = "▌ ";
pub(crate) const SELECTION_INACTIVE: &str = "  ";
pub(crate) const COMPACT_BACK_LABEL: &str = "[← Back]";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MasterDetailSplit {
    pub(crate) two_column: bool,
    pub(crate) master: Rect,
    pub(crate) divider: Option<Rect>,
    pub(crate) detail: Rect,
}

/// Splits `area` into side-by-side panes outside `Compact`, or single-column
/// full-width panes for compact push navigation (`List ⇄ [← Back] Detail`).
pub(crate) fn split_master_detail(
    area: Rect,
    profile: ViewportProfile,
    min_two_column_width: u16,
    master_min: u16,
    master_max: u16,
    master_fraction_denom: u16,
) -> MasterDetailSplit {
    if area.is_empty()
        || matches!(profile.width, WidthClass::Compact)
        || area.width < min_two_column_width
    {
        return MasterDetailSplit {
            two_column: false,
            master: area,
            divider: None,
            detail: area,
        };
    }
    let master_w = (area.width / master_fraction_denom.max(2)).clamp(master_min, master_max);
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(master_w),
            Constraint::Length(3),
            Constraint::Min(1),
        ])
        .split(area);
    MasterDetailSplit {
        two_column: true,
        master: cols[0],
        divider: Some(Rect::new(cols[1].x + 1, cols[1].y, 1, cols[1].height)),
        detail: cols[2],
    }
}

/// Splits a compact detail pane into `(back_bar, body)`.
pub(crate) fn split_back_bar(area: Rect) -> (Rect, Rect) {
    if area.height <= 1 {
        return (Rect::default(), area);
    }
    let bar_h = if area.height >= 4 { 2 } else { 1 };
    (
        Rect::new(area.x, area.y, area.width, bar_h),
        Rect::new(area.x, area.y + bar_h, area.width, area.height - bar_h),
    )
}

/// Renders the shared compact `[← Back] · <title>` bar with an optional divider.
pub(crate) fn render_back_bar(frame: &mut Frame<'_>, state: &TuiState, title: &str, area: Rect) {
    if area.is_empty() {
        return;
    }
    let surface = modal_surface_style(state);
    let back_style = semantic_style(state, SemanticColor::Focus)
        .add_modifier(Modifier::BOLD)
        .patch(surface);
    let title_budget = usize::from(area.width).saturating_sub(COMPACT_BACK_LABEL.width() + 3);
    let mut spans = vec![Span::styled(COMPACT_BACK_LABEL, back_style)];
    if title_budget > 0 && !title.is_empty() {
        spans.push(Span::styled(
            " · ",
            semantic_style(state, SemanticColor::Muted).patch(surface),
        ));
        spans.push(Span::styled(
            truncate_columns(title, title_budget),
            semantic_style(state, SemanticColor::Heading)
                .add_modifier(Modifier::BOLD)
                .patch(surface),
        ));
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(surface),
        Rect::new(area.x, area.y, area.width, 1),
    );
    if area.height >= 2 {
        render_divider(frame, state, Rect::new(area.x, area.y + 1, area.width, 1));
    }
}

pub(crate) fn back_bar_hit(bar: Rect, position: Position) -> bool {
    !bar.is_empty() && position.y == bar.y && position.x >= bar.x && position.x < bar.right()
}
