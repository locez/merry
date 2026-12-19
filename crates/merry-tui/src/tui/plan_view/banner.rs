//! Compact 1-row pending plan approval banner rendered directly above the main
//! composer when a plan awaits review and no modal overlay is open.

use crate::tui::{
    click_target::truncate_columns, keymap::KeyAction, render::composer_side_padding,
    state::TuiState, text_wrap::semantic_style, theme::SemanticColor,
};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Paragraph},
};

/// Returns `1` when a plan awaits approval and no overlay is open, else `0`.
pub(crate) fn desired_plan_banner_height(state: &TuiState) -> u16 {
    u16::from(state.plan().is_awaiting_approval() && state.overlay().is_none())
}

/// Renders the 1-row pending approval banner directly above the main composer.
pub(crate) fn render_plan_approval_banner(frame: &mut Frame<'_>, state: &TuiState, region: Rect) {
    if region.width == 0
        || region.height == 0
        || !state.plan().is_awaiting_approval()
        || state.overlay().is_some()
    {
        return;
    }
    let surface_bg = state.theme().bg_color(SemanticColor::SurfaceSubtle);
    let surface_style = surface_bg.map_or_else(Style::default, |bg| Style::default().bg(bg));
    frame.render_widget(Block::default().style(surface_style), region);

    let key = state
        .keymap()
        .binding_label_for(KeyAction::TogglePlan)
        .unwrap_or_else(|| "Alt+P".to_owned());
    let pad = " ".repeat(usize::from(composer_side_padding(region.width)));
    let text =
        format!("{pad}● Plan ready for review · {key} Open plan · or type below to discuss/revise");
    let truncated = truncate_columns(&text, usize::from(region.width));
    let style = semantic_style(state, SemanticColor::Warning)
        .add_modifier(Modifier::BOLD)
        .patch(surface_style);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(truncated, style))).style(surface_style),
        region,
    );
}
