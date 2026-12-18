//! Fullscreen framed interactive Subagent Takeover View renderer and pointer
//! hit-tester (reusing the parent timeline renderer + embedded follow-up
//! composer, matching Section 4.2 of the TUI redesign spec).

use super::{SubagentEntry, SubagentTakeoverOverlay, SubagentTakeoverPointer};
use crate::tui::{
    click_target::truncate_columns,
    modal_frame::{
        ChipSpec, EmbeddedComposerSpec, LaidOutChip, ModalRects, chip_pointer_at,
        embedded_composer_height, fullscreen_modal_rects, layout_chip_rows, modal_selection_style,
        modal_surface_style, render_chip_rows, render_divider, render_embedded_composer,
        render_modal_container, render_vertical_divider,
    },
    motion::{self, MotionClock},
    overlay_render::semantic_style,
    render::{TimelineMouseDown, render_timeline_pane, timeline_link_at, timeline_mouse_down},
    state::TuiState,
    theme::SemanticColor,
};
use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Direction, Layout, Position, Rect, Size},
    style::Modifier,
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Paragraph},
};
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, Copy)]
struct TakeoverLayout {
    modal: ModalRects,
    rail: Option<Rect>,
    divider: Option<Rect>,
    timeline: Rect,
    composer: Rect,
    footer_divider: Rect,
    footer: Rect,
}

fn takeover_layout(
    area: Rect,
    subagent_count: usize,
    takeover: Option<&SubagentTakeoverOverlay>,
) -> TakeoverLayout {
    let modal = fullscreen_modal_rects(area);
    let inner = modal.inner;

    if inner.is_empty() {
        return TakeoverLayout {
            modal,
            rail: None,
            divider: None,
            timeline: Rect::default(),
            composer: Rect::default(),
            footer_divider: Rect::default(),
            footer: Rect::default(),
        };
    }

    let has_footer_divider = inner.height >= 6;
    let v_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(1),
            Constraint::Length(u16::from(has_footer_divider)),
            Constraint::Length(1),
        ])
        .split(inner);

    let main = v_chunks[0];
    let (rail, divider, content) = if subagent_count > 1 && main.width >= 76 {
        let rail_w = (main.width / 4).clamp(20, 28);
        let h_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Length(rail_w),
                Constraint::Length(3),
                Constraint::Min(1),
            ])
            .split(main);
        (
            Some(h_chunks[0]),
            Some(Rect::new(
                h_chunks[1].x + 1,
                h_chunks[1].y,
                1,
                h_chunks[1].height,
            )),
            h_chunks[2],
        )
    } else {
        (None, None, main)
    };

    let composer_h = if content.height >= 6 {
        takeover.map_or(3, |view| {
            embedded_composer_height(
                view.child_state(),
                content.width,
                content.height.saturating_sub(3),
            )
        })
    } else {
        0
    };
    let right_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(composer_h)])
        .split(content);

    TakeoverLayout {
        modal,
        rail,
        divider,
        timeline: right_chunks[0],
        composer: right_chunks[1],
        footer_divider: v_chunks[1],
        footer: v_chunks[2],
    }
}

pub(crate) fn render_subagent_takeover(
    frame: &mut Frame<'_>,
    state: &TuiState,
    takeover: &SubagentTakeoverOverlay,
) {
    let subagents = state.subagents();
    let layout = takeover_layout(frame.area(), subagents.len(), Some(takeover));
    let selected_index = subagents
        .iter()
        .position(|entry| entry.agent_id == takeover.selected_agent_id())
        .unwrap_or(0);
    let current = subagents.get(selected_index);
    let border_slot = current.map_or(SemanticColor::BorderFocus, |entry| entry.phase.color());
    let surface = modal_surface_style(state);
    let clock = MotionClock::now();

    let title_text = match current {
        Some(entry) => {
            if let Some(display_name) = entry
                .display_name
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                format!(
                    "{} Subagent · {} ({})",
                    entry.phase.glyph(clock),
                    display_name,
                    entry.agent_id
                )
            } else {
                format!(
                    "{} Subagent · {} ({})",
                    entry.phase.glyph(clock),
                    entry.agent_id,
                    entry.task_id
                )
            }
        }
        None => "Subagents".to_owned(),
    };
    let mut block = Block::default()
        .title(Line::from(vec![
            Span::styled(
                crate::tui::glyphs::BRAND_PAW_BADGE,
                semantic_style(state, SemanticColor::Status).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{title_text} "),
                semantic_style(state, SemanticColor::Heading).add_modifier(Modifier::BOLD),
            ),
        ]))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(semantic_style(state, border_slot).add_modifier(Modifier::BOLD));

    let mut right_spans = vec![Span::raw(" ")];
    if let Some(entry) = current {
        right_spans.push(Span::styled(
            format!("[{}]", entry.phase.label()),
            semantic_style(state, entry.phase.color()).add_modifier(Modifier::BOLD),
        ));
        if subagents.len() > 1 {
            right_spans.push(Span::styled(
                format!("  {}/{}", selected_index + 1, subagents.len()),
                semantic_style(state, SemanticColor::Muted),
            ));
        }
        right_spans.push(Span::raw("  "));
    }
    right_spans.push(Span::styled(
        "[×]",
        semantic_style(state, SemanticColor::Muted).add_modifier(Modifier::BOLD),
    ));
    right_spans.push(Span::raw(" "));
    block = block.title(Line::from(right_spans).alignment(Alignment::Right));
    render_modal_container(frame, state.theme(), layout.modal.region, block);

    if layout.modal.inner.is_empty() {
        return;
    }

    if let Some(rail) = layout.rail {
        render_subagent_rail(frame, state, subagents, selected_index, clock, rail);
    }
    if let Some(divider) = layout.divider {
        render_vertical_divider(frame, state, divider);
    }

    // Reuse the main virtualized timeline renderer for full Markdown, Thinking
    // rails, running shimmer, and collapsible tool outputs!
    if !layout.timeline.is_empty() {
        if takeover.child_state().timeline().is_empty() {
            let empty_msg = current.map_or(
                "No subagents have been launched in this session.",
                |_| "Waiting for subagent transcript…",
            );
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    empty_msg,
                    semantic_style(state, SemanticColor::Muted).patch(surface),
                )))
                .style(surface),
                layout.timeline,
            );
        } else {
            render_timeline_pane(frame, takeover.child_state(), layout.timeline, false);
        }
    }

    // Interactive composer directly below the subagent timeline.
    if !layout.composer.is_empty() {
        render_subagent_composer(frame, state, takeover, current, layout.composer);
    }

    render_divider(frame, state, layout.footer_divider);
    let is_active = current.is_some_and(|entry| entry.phase.is_active());
    let can_close = current.is_some_and(|entry| !entry.phase.is_active() && !entry.closed);
    render_takeover_footer(
        frame,
        state,
        subagents.len() > 1,
        is_active,
        can_close,
        layout.footer,
    );
}

fn render_subagent_composer(
    frame: &mut Frame<'_>,
    parent: &TuiState,
    takeover: &SubagentTakeoverOverlay,
    current: Option<&SubagentEntry>,
    area: Rect,
) {
    let label = current.map_or_else(
        || "Subagent input".to_owned(),
        |entry| {
            let name = entry.display_label();
            if entry.phase.is_active() {
                format!("Guide {name}")
            } else {
                format!("Follow up with {name}")
            }
        },
    );
    let placeholder = if current.is_some_and(|e| e.phase.is_active()) {
        "Type guidance for this subagent and press Enter…"
    } else {
        "Send a follow-up message to continue with this subagent…"
    };
    render_embedded_composer(
        frame,
        parent,
        takeover.child_state(),
        area,
        EmbeddedComposerSpec {
            label: &label,
            placeholder,
            border_style: semantic_style(parent, SemanticColor::Border),
            header_style: semantic_style(parent, SemanticColor::Focus).add_modifier(Modifier::BOLD),
            show_cursor: true,
        },
    );
}

fn render_subagent_rail(
    frame: &mut Frame<'_>,
    state: &TuiState,
    subagents: &[SubagentEntry],
    selected_index: usize,
    clock: MotionClock,
    area: Rect,
) {
    let surface = modal_surface_style(state);
    let mut lines = vec![Line::from(Span::styled(
        "AGENTS",
        semantic_style(state, SemanticColor::Focus)
            .add_modifier(Modifier::BOLD)
            .patch(surface),
    ))];
    let rail_visible = usize::from(area.height.saturating_sub(1)).max(1);
    let rail_offset = subagent_rail_offset(selected_index, subagents.len(), rail_visible);
    let has_scrollbar = subagents.len() > rail_visible && area.width >= 4;
    let width = usize::from(area.width.saturating_sub(u16::from(has_scrollbar)));
    for (index, entry) in subagents
        .iter()
        .enumerate()
        .skip(rail_offset)
        .take(rail_visible)
    {
        let selected = index == selected_index;
        let base = modal_selection_style(state, selected);
        let glyph = entry.phase.glyph(clock);
        let label = truncate_columns(entry.display_label(), width.saturating_sub(5).max(1));
        let pad = width.saturating_sub(4 + UnicodeWidthStr::width(label.as_str()));
        let mut row_spans = vec![
            Span::styled(if selected { "▌ " } else { "  " }, base),
            Span::styled(
                format!("{glyph} "),
                semantic_style(state, entry.phase.color())
                    .add_modifier(Modifier::BOLD)
                    .patch(base),
            ),
            Span::styled(label, base.add_modifier(Modifier::BOLD)),
        ];
        if entry.phase.is_active() {
            row_spans = motion::flow_running_spans(
                row_spans,
                state.theme(),
                None,
                clock,
                state.animations_enabled(),
            );
        }
        row_spans.push(Span::styled(" ".repeat(pad), base));
        lines.push(Line::from(row_spans));
    }
    frame.render_widget(Paragraph::new(lines).style(surface), area);
    if has_scrollbar {
        let bar_area = Rect::new(
            area.x,
            area.y.saturating_add(1),
            area.width,
            area.height.saturating_sub(1),
        );
        crate::tui::modal_frame::render_scrollbar(
            frame,
            state,
            bar_area,
            subagents.len(),
            rail_visible,
            rail_offset,
            true,
        );
    }
}

fn takeover_footer_rows(
    has_multiple: bool,
    is_active: bool,
    can_close: bool,
    avail_width: u16,
) -> Vec<Vec<LaidOutChip<SubagentTakeoverPointer>>> {
    let mut chips = vec![ChipSpec {
        label: "← Back".to_owned(),
        color: SemanticColor::Focus,
        selected: false,
        payload: SubagentTakeoverPointer::Back,
    }];
    if is_active {
        chips.push(ChipSpec {
            label: "Stop agent".to_owned(),
            color: SemanticColor::Error,
            selected: false,
            payload: SubagentTakeoverPointer::Stop,
        });
    } else if can_close {
        chips.push(ChipSpec {
            label: "Close".to_owned(),
            color: SemanticColor::Muted,
            selected: false,
            payload: SubagentTakeoverPointer::Close,
        });
    }
    if has_multiple {
        chips.push(ChipSpec {
            label: "Prev".to_owned(),
            color: SemanticColor::ToolKeyword,
            selected: false,
            payload: SubagentTakeoverPointer::Previous,
        });
        chips.push(ChipSpec {
            label: "Next".to_owned(),
            color: SemanticColor::ToolKeyword,
            selected: false,
            payload: SubagentTakeoverPointer::Next,
        });
    }
    chips.push(ChipSpec {
        label: "Refresh".to_owned(),
        color: SemanticColor::Muted,
        selected: false,
        payload: SubagentTakeoverPointer::Refresh,
    });
    layout_chip_rows(chips, avail_width, 2)
}

fn render_takeover_footer(
    frame: &mut Frame<'_>,
    state: &TuiState,
    has_multiple: bool,
    is_active: bool,
    can_close: bool,
    area: Rect,
) {
    let rows = takeover_footer_rows(has_multiple, is_active, can_close, area.width);
    render_chip_rows(
        frame,
        state,
        &rows,
        area,
        Some("Enter Send · Esc Back · ↑↓ Scroll"),
    );
}

pub(crate) fn prepare_viewport(state: &mut TuiState, area: Rect) {
    let subagent_count = state.subagents().len();
    let layout = match state.overlay() {
        Some(crate::tui::overlay::Overlay::SubagentInspect(takeover)) => {
            takeover_layout(area, subagent_count, Some(takeover))
        }
        _ => return,
    };
    if let Some(crate::tui::overlay::Overlay::SubagentInspect(takeover)) = state.overlay_mut() {
        if !layout.composer.is_empty() {
            takeover
                .child_state_mut()
                .set_composer_columns(usize::from(layout.composer.width.saturating_sub(4).max(1)));
        }
        if !layout.timeline.is_empty() {
            crate::tui::render::timeline_layout::prepare_timeline_viewport(
                takeover.child_state_mut(),
                layout.timeline,
            );
        }
    }
}

fn subagent_rail_offset(selected_index: usize, total: usize, visible: usize) -> usize {
    let visible = visible.max(1);
    selected_index
        .saturating_sub(visible.saturating_sub(1))
        .min(total.saturating_sub(visible))
}

pub(crate) fn subagent_view_timeline_rect(state: &TuiState, area: Rect) -> Rect {
    let takeover = match state.overlay() {
        Some(crate::tui::overlay::Overlay::SubagentInspect(view)) => Some(view),
        _ => None,
    };
    takeover_layout(area, state.subagents().len(), takeover).timeline
}

pub(crate) fn subagent_takeover_pointer(
    state: &TuiState,
    area: Rect,
    position: Position,
) -> Option<SubagentTakeoverPointer> {
    let subagents = state.subagents();
    let takeover = match state.overlay() {
        Some(crate::tui::overlay::Overlay::SubagentInspect(view)) => Some(view),
        _ => None,
    };
    let layout = takeover_layout(area, subagents.len(), takeover);
    if layout.modal.close_hit(position) {
        return Some(SubagentTakeoverPointer::Back);
    }
    if let Some(rail) = layout.rail
        && rail.contains(position)
    {
        let selected_index = match state.overlay() {
            Some(crate::tui::overlay::Overlay::SubagentInspect(takeover)) => subagents
                .iter()
                .position(|entry| entry.agent_id == takeover.selected_agent_id())
                .unwrap_or(0),
            _ => 0,
        };
        let rail_visible = usize::from(rail.height.saturating_sub(1)).max(1);
        let rail_offset = subagent_rail_offset(selected_index, subagents.len(), rail_visible);
        let local_y = usize::from(position.y.saturating_sub(rail.y));
        if local_y >= 1
            && let Some(entry) = subagents.get(rail_offset + local_y - 1)
        {
            return Some(SubagentTakeoverPointer::SelectAgent(entry.agent_id.clone()));
        }
    }
    if layout.composer.contains(position) {
        return Some(SubagentTakeoverPointer::Composer);
    }
    if layout.timeline.contains(position)
        && let Some(crate::tui::overlay::Overlay::SubagentInspect(takeover)) = state.overlay()
    {
        return match timeline_mouse_down(
            takeover.child_state(),
            layout.timeline,
            Size::new(area.width, area.height),
            position,
        ) {
            TimelineMouseDown::ToggleCommand(index) => {
                Some(SubagentTakeoverPointer::TimelineToggleCommand(index))
            }
            TimelineMouseDown::ToggleThinking(index) => {
                Some(SubagentTakeoverPointer::TimelineToggleThinking(index))
            }
            TimelineMouseDown::Copy(text) => Some(SubagentTakeoverPointer::TimelineCopy(text)),
            TimelineMouseDown::CopyTooLarge => Some(SubagentTakeoverPointer::TimelineCopyTooLarge),
            _ => {
                let child = takeover.child_state();
                let profile =
                    crate::tui::layout::ViewportProfile::for_area(area, child.max_reading_width());
                timeline_link_at(child, layout.timeline, profile, position)
                    .map(|link| SubagentTakeoverPointer::TimelineOpenUrl(link.url))
            }
        };
    }
    if layout.footer.contains(position) {
        let selected_id = match state.overlay() {
            Some(crate::tui::overlay::Overlay::SubagentInspect(takeover)) => {
                takeover.selected_agent_id()
            }
            _ => "",
        };
        let selected_entry = state.subagent_by_id(selected_id);
        let is_active = selected_entry.is_some_and(|entry| entry.phase.is_active());
        let can_close =
            selected_entry.is_some_and(|entry| !entry.phase.is_active() && !entry.closed);
        let rows = takeover_footer_rows(
            subagents.len() > 1,
            is_active,
            can_close,
            layout.footer.width,
        );
        return chip_pointer_at(&rows, layout.footer, position);
    }
    None
}
