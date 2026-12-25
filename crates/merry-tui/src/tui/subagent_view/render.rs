//! Fullscreen framed Subagent Takeover View with responsive desktop two-pane
//! `AGENTS` rail (`inner.width >= 76`), narrow top horizontal tab bar (`‹`/`›`),
//! fractal breadcrumb drilldown header (`Root › agent-1 › agent-1.1`), and
//! 2-line read-only telemetry header sharing `status/telemetry.rs` formatters.

use super::{
    SubagentEntry, SubagentTakeoverOverlay, SubagentTakeoverPointer,
    nav::{
        breadcrumb_pointer_at, rail_pointer_at, render_breadcrumb_bar, render_subagent_rail,
        render_subagent_tab_bar, selected_subagent_index, tab_bar_pointer_at,
    },
};
use crate::tui::{
    click_target::truncate_columns,
    controller::ControllerEffect,
    modal_frame::{
        ChipSpec, EmbeddedComposerSpec, LaidOutChip, ModalRects, chip_pointer_at,
        embedded_composer_height, fullscreen_modal_rects, layout_chip_rows, modal_surface_style,
        render_chip_rows, render_divider, render_embedded_composer, render_modal_container,
        render_vertical_divider,
    },
    motion::MotionClock,
    overlay_render::semantic_style,
    render::{
        TimelineMouseDown, format_subagent_activity_summary, render_timeline_pane,
        timeline_link_at, timeline_mouse_down,
    },
    state::TuiState,
    status::telemetry::{
        format_context_usage, format_elapsed_ms, format_model_with_reasoning, format_token_count,
    },
    theme::SemanticColor,
};
use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Layout, Position, Rect, Size},
    style::Modifier,
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Paragraph},
};
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, Copy, Default)]
struct TakeoverLayout {
    modal: ModalRects,
    rail: Option<Rect>,
    divider: Option<Rect>,
    tabs: Rect,
    tabs_divider: Rect,
    breadcrumb: Rect,
    telemetry: Rect,
    telemetry_divider: Rect,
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
            ..TakeoverLayout::default()
        };
    }

    let use_rail = subagent_count > 1 && inner.width >= 76;
    let has_tabs = !use_rail && subagent_count > 1 && inner.height >= 7;
    let has_tabs_div = has_tabs && inner.height >= 10;
    let [tabs, tabs_divider, main, footer] = Layout::vertical([
        Constraint::Length(u16::from(has_tabs)),
        Constraint::Length(u16::from(has_tabs_div)),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(inner);
    let (mut rail, mut divider, content) = if use_rail {
        let [r, gap, c] = Layout::horizontal([
            Constraint::Length((main.width / 4).clamp(20, 28)),
            Constraint::Length(3),
            Constraint::Min(1),
        ])
        .areas(main);
        (Some(r), Some(Rect::new(gap.x + 1, gap.y, 1, gap.height)), c)
    } else {
        (None, None, main)
    };

    let has_nav = takeover.is_some_and(|v| !v.nav_stack().is_empty());
    let drilled_in = takeover.is_some_and(SubagentTakeoverOverlay::is_drilled_in);
    let breadcrumb_h =
        u16::from(has_nav && ((drilled_in && content.height >= 4) || content.height >= 12));
    let after_breadcrumb_h = content.height.saturating_sub(breadcrumb_h);
    let has_subject = subagent_count > 0 || has_nav;
    let telemetry_h = match (has_subject, after_breadcrumb_h) {
        (false, _) | (_, 0..=4) => 0,
        (_, 5..=7) => 1,
        _ => 2,
    };
    let has_tel_div = telemetry_h > 0 && after_breadcrumb_h >= 9;
    let body_rem = after_breadcrumb_h.saturating_sub(telemetry_h + u16::from(has_tel_div));
    let composer_h = if body_rem >= 6 {
        takeover.map_or(3, |v| {
            embedded_composer_height(v.child_state(), content.width, body_rem.saturating_sub(3))
        })
    } else {
        0
    };
    let full_fdiv = composer_h == 0 && inner.height >= 6;
    let [
        breadcrumb,
        telemetry,
        telemetry_divider,
        timeline,
        composer,
        content_fdiv,
    ] = Layout::vertical([
        Constraint::Length(breadcrumb_h),
        Constraint::Length(telemetry_h),
        Constraint::Length(u16::from(has_tel_div)),
        Constraint::Min(1),
        Constraint::Length(composer_h),
        Constraint::Length(u16::from(full_fdiv)),
    ])
    .areas(content);
    let footer_divider = if use_rail && main.height > 1 && (composer_h > 0 || full_fdiv) {
        if let Some(r) = rail.as_mut() {
            r.height = r.height.saturating_sub(1);
        }
        if let Some(d) = divider.as_mut() {
            d.height = d.height.saturating_sub(1);
        }
        let width = if full_fdiv {
            main.width
        } else {
            content.x.saturating_sub(main.x)
        };
        Rect::new(main.x, main.bottom().saturating_sub(1), width, 1)
    } else {
        content_fdiv
    };
    TakeoverLayout {
        modal,
        rail,
        divider,
        tabs,
        tabs_divider,
        breadcrumb,
        telemetry,
        telemetry_divider,
        timeline,
        composer,
        footer_divider,
        footer,
    }
}

pub(crate) fn render_subagent_takeover(
    frame: &mut Frame<'_>,
    state: &TuiState,
    takeover: &SubagentTakeoverOverlay,
) {
    let subagents = state.subagents();
    let layout = takeover_layout(frame.area(), subagents.len(), Some(takeover));
    let selected_index = selected_subagent_index(subagents, Some(takeover));
    let current = state
        .subagent_entry_any(takeover.selected_agent_id())
        .or_else(|| {
            (!takeover.is_drilled_in())
                .then(|| subagents.get(selected_index))
                .flatten()
        });
    let surface = modal_surface_style(state);
    let clock = MotionClock::now();

    let compact_title = layout.modal.region.width < 60;
    let sep = if compact_title { " " } else { "  " };
    let mut right = vec![Span::raw(" ")];
    if let Some(entry) = current {
        right.push(Span::styled(
            format!("[{}]", entry.phase.label()),
            semantic_style(state, entry.phase.color()).add_modifier(Modifier::BOLD),
        ));
        if takeover.is_drilled_in() {
            right.push(Span::styled(
                format!("{sep}depth {}", takeover.nav_stack().len()),
                semantic_style(state, SemanticColor::Muted),
            ));
        } else if subagents.len() > 1 {
            right.push(Span::styled(
                format!("{sep}{}/{}", selected_index + 1, subagents.len()),
                semantic_style(state, SemanticColor::Muted),
            ));
        }
        right.push(Span::raw(sep));
    }
    right.push(Span::styled(
        "[×] ",
        semantic_style(state, SemanticColor::Muted).add_modifier(Modifier::BOLD),
    ));
    let right_width: usize = right
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum();
    let badge_width = UnicodeWidthStr::width(crate::tui::glyphs::BRAND_PAW_BADGE);
    let max_title_width = usize::from(layout.modal.region.width)
        .saturating_sub(right_width + badge_width + 4)
        .max(4);
    let raw_title = current.map_or_else(
        || {
            let selected = takeover.selected_agent_id();
            if selected.is_empty() {
                "Subagents".to_owned()
            } else {
                format!("Subagent · {selected}")
            }
        },
        |e| {
            let g = e.phase.glyph(clock);
            let name = e
                .display_name
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty());
            match (name, compact_title) {
                (Some(n), true) => format!("{g} {n}"),
                (Some(n), false) => format!("{g} Subagent · {n} ({})", e.agent_id),
                (None, true) => format!("{g} {}", e.agent_id),
                (None, false) => format!("{g} Subagent · {} ({})", e.agent_id, e.task_id),
            }
        },
    );
    let title_text = truncate_columns(&raw_title, max_title_width);
    let border_color = current.map_or(SemanticColor::BorderFocus, |e| e.phase.color());
    let block = Block::default()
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
        .title(Line::from(right).alignment(Alignment::Right))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(semantic_style(state, border_color).add_modifier(Modifier::BOLD));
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
    if !layout.tabs.is_empty() {
        render_subagent_tab_bar(frame, state, subagents, selected_index, clock, layout.tabs);
    }
    render_divider(frame, state, layout.tabs_divider);
    if !layout.breadcrumb.is_empty() {
        render_breadcrumb_bar(frame, state, takeover, layout.breadcrumb);
    }
    if !layout.telemetry.is_empty()
        && let Some(entry) = current
    {
        render_telemetry_header(frame, state, takeover, entry, layout.telemetry);
    }
    render_divider(frame, state, layout.telemetry_divider);
    if !layout.timeline.is_empty() {
        if takeover.child_state().timeline().is_empty() {
            let msg = if current.is_some() || !takeover.selected_agent_id().is_empty() {
                "Waiting for subagent transcript…"
            } else {
                "No subagents have been launched in this session."
            };
            let style = semantic_style(state, SemanticColor::Muted).patch(surface);
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(msg, style))).style(surface),
                layout.timeline,
            );
        } else {
            render_timeline_pane(frame, takeover.child_state(), layout.timeline, false);
        }
    }
    if !layout.composer.is_empty() {
        render_subagent_composer(frame, state, takeover, current, layout.composer);
    }
    render_divider(frame, state, layout.footer_divider);
    let rows = takeover_footer_rows(
        current.is_some_and(|e| e.phase.is_active()),
        layout.footer.width,
    );
    let hint = fitting_footer_hint(&rows, layout.footer.width, subagents.len() > 1);
    render_chip_rows(frame, state, &rows, layout.footer, hint);
}

fn fitting_footer_hint(
    rows: &[Vec<LaidOutChip<SubagentTakeoverPointer>>],
    footer_width: u16,
    has_multiple: bool,
) -> Option<&'static str> {
    let [row] = rows else {
        return None;
    };
    let chips_w = row.last().map_or(0, |c| usize::from(c.x_offset + c.width));
    let primary = if has_multiple {
        "←→ Switch · Enter Send · Esc Back"
    } else {
        "Enter Send · Esc Back · ↑↓ Scroll"
    };
    [primary, "Enter Send · Esc Back"]
        .into_iter()
        .find(|h| chips_w + 2 + UnicodeWidthStr::width(*h) <= usize::from(footer_width))
}

fn render_telemetry_header(
    frame: &mut Frame<'_>,
    state: &TuiState,
    takeover: &SubagentTakeoverOverlay,
    entry: &SubagentEntry,
    area: Rect,
) {
    let surface = modal_surface_style(state);
    let width = usize::from(area.width);
    let child = takeover.child_state();

    let context_label = if let Some(u) = child.usage() {
        let window = u
            .context
            .map(|c| c.effective_window_tokens)
            .or(entry.context_window_tokens);
        format_context_usage(Some(u.last.input_tokens()), window)
    } else if let Some(u) = entry.usage {
        if entry.turns_used <= 1 {
            format_context_usage(Some(u.input_tokens), entry.context_window_tokens)
        } else {
            let total = format!("total {}", format_token_count(u.total_tokens));
            Some(match entry.context_window_tokens.filter(|&w| w > 0) {
                Some(w) => format!("{total} · ctx {}", format_token_count(w)),
                None => total,
            })
        }
    } else {
        format_context_usage(None, entry.context_window_tokens)
    };
    let mut line1: Vec<String> = [
        entry
            .model
            .as_deref()
            .map(|m| format_model_with_reasoning(m, entry.reasoning_effort.as_deref()))
            .or_else(|| {
                entry
                    .reasoning_effort
                    .as_deref()
                    .map(|e| format!("reasoning: {e}"))
            }),
        entry
            .output_rate
            .measured_label()
            .or_else(|| child.output_rate().measured_label()),
        context_label,
        (entry.elapsed_ms > 0).then(|| format_elapsed_ms(entry.elapsed_ms, true)),
    ]
    .into_iter()
    .flatten()
    .collect();
    if line1.is_empty() {
        line1.push(format!("{} · {}", entry.agent_id, entry.phase.label()));
    }
    let activity = format_subagent_activity_summary(&entry.summary);
    let line2: Vec<String> = [
        entry.role.as_deref().map(|r| format!("role: {r}")),
        (entry.turns_used > 0 || entry.role.is_some()).then(|| {
            format!(
                "{} turn{}",
                entry.turns_used,
                if entry.turns_used == 1 { "" } else { "s" }
            )
        }),
        (entry.tool_calls > 0 || entry.role.is_some()).then(|| {
            format!(
                "{} tool{}",
                entry.tool_calls,
                if entry.tool_calls == 1 { "" } else { "s" }
            )
        }),
        entry.descendants.badge_label(),
        (!activity.is_empty()).then(|| {
            format!(
                "{}{activity}",
                if entry.phase.is_active() { "Now: " } else { "" }
            )
        }),
    ]
    .into_iter()
    .flatten()
    .collect();

    let mut lines = vec![Line::from(Span::styled(
        truncate_columns(&line1.join(" · "), width),
        semantic_style(state, SemanticColor::ToolKeyword)
            .add_modifier(Modifier::BOLD)
            .patch(surface),
    ))];
    if area.height >= 2 {
        lines.push(Line::from(Span::styled(
            truncate_columns(&line2.join(" · "), width),
            semantic_style(state, SemanticColor::TextSecondary).patch(surface),
        )));
    }
    frame.render_widget(Paragraph::new(lines).style(surface), area);
}

fn render_subagent_composer(
    frame: &mut Frame<'_>,
    parent: &TuiState,
    takeover: &SubagentTakeoverOverlay,
    current: Option<&SubagentEntry>,
    area: Rect,
) {
    let active = current.is_some_and(|e| e.phase.is_active());
    let (verb, placeholder) = if active {
        ("Guide", "Type guidance for this subagent and press Enter…")
    } else {
        (
            "Follow up with",
            "Send a follow-up message to continue with this subagent…",
        )
    };
    let label = current.map_or_else(
        || {
            let id = takeover.selected_agent_id();
            if id.is_empty() {
                "Subagent input".to_owned()
            } else {
                format!("{verb} {id}")
            }
        },
        |e| format!("{verb} {}", e.display_label()),
    );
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

fn takeover_footer_rows(
    is_active: bool,
    avail_width: u16,
) -> Vec<Vec<LaidOutChip<SubagentTakeoverPointer>>> {
    let chip = |label: &str, color, payload| ChipSpec {
        label: label.to_owned(),
        color,
        selected: false,
        payload,
    };
    let mut chips = vec![chip(
        "← Back",
        SemanticColor::Focus,
        SubagentTakeoverPointer::Back,
    )];
    if is_active {
        chips.push(chip(
            "Stop agent",
            SemanticColor::Error,
            SubagentTakeoverPointer::Stop,
        ));
    }
    chips.push(chip(
        "Refresh",
        SemanticColor::Muted,
        SubagentTakeoverPointer::Refresh,
    ));
    layout_chip_rows(chips, avail_width, 2)
}

fn active_takeover(state: &TuiState) -> Option<&SubagentTakeoverOverlay> {
    match state.overlay() {
        Some(crate::tui::overlay::Overlay::SubagentInspect(view)) => Some(view),
        _ => None,
    }
}

pub(crate) fn prepare_viewport(state: &mut TuiState, area: Rect) {
    let Some(takeover) = active_takeover(state) else {
        return;
    };
    let layout = takeover_layout(area, state.subagents().len(), Some(takeover));
    if let Some(crate::tui::overlay::Overlay::SubagentInspect(takeover)) = state.overlay_mut() {
        let child = takeover.child_state_mut();
        child.sync_viewport_size(area.as_size());
        if !layout.composer.is_empty() {
            child.set_composer_columns(usize::from(layout.composer.width.saturating_sub(4).max(1)));
        }
        if !layout.timeline.is_empty() {
            crate::tui::render::timeline_layout::prepare_timeline_viewport(child, layout.timeline);
        }
    }
}

pub(crate) fn subagent_view_timeline_rect(state: &TuiState, area: Rect) -> Rect {
    takeover_layout(area, state.subagents().len(), active_takeover(state)).timeline
}

/// Handles mouse wheel scrolling inside [`SubagentTakeoverOverlay`]:
/// - Hovering the desktop `AGENTS` rail (or narrow top tab bar) switches agents.
/// - Hovering the right pane scrolls the child timeline.
pub(crate) fn handle_mouse_scroll(
    state: &mut TuiState,
    area: Rect,
    position: Position,
    up: bool,
    lines: usize,
) -> ControllerEffect {
    let subagent_count = state.subagents().len();
    let layout = takeover_layout(area, subagent_count, active_takeover(state));
    let over_switcher =
        layout.rail.is_some_and(|rail| rail.contains(position)) || layout.tabs.contains(position);
    if over_switcher {
        if subagent_count > 1 {
            let sel = selected_subagent_index(state.subagents(), active_takeover(state));
            let next = if up {
                sel.saturating_sub(1)
            } else {
                sel.saturating_add(1).min(subagent_count - 1)
            };
            if next != sel
                && let Some(next_id) = state.subagents().get(next).map(|e| e.agent_id.clone())
            {
                state.select_subagent_inspect(next_id);
                return ControllerEffect::RefreshSubagents;
            }
        }
        return ControllerEffect::None;
    }
    if let Some(crate::tui::overlay::Overlay::SubagentInspect(takeover)) = state.overlay_mut() {
        let step = lines.max(1);
        if up {
            takeover.scroll_up(step);
        } else {
            takeover.scroll_down(step);
        }
    }
    ControllerEffect::None
}

pub(crate) fn subagent_takeover_pointer(
    state: &TuiState,
    area: Rect,
    position: Position,
) -> Option<SubagentTakeoverPointer> {
    let subagents = state.subagents();
    let takeover = active_takeover(state);
    let layout = takeover_layout(area, subagents.len(), takeover);
    if layout.modal.close_hit(position) {
        return Some(SubagentTakeoverPointer::Close);
    }
    if let Some(rail) = layout.rail
        && rail.contains(position)
    {
        return rail_pointer_at(subagents, takeover, rail, position);
    }
    if layout.tabs.contains(position) {
        return tab_bar_pointer_at(subagents, takeover, layout.tabs, position);
    }
    if let Some(takeover) = takeover
        && layout.breadcrumb.contains(position)
    {
        return breadcrumb_pointer_at(takeover, layout.breadcrumb, position);
    }
    if layout.composer.contains(position) {
        return Some(SubagentTakeoverPointer::Composer);
    }
    if layout.timeline.contains(position)
        && let Some(takeover) = takeover
    {
        let child = takeover.child_state();
        let size = Size::new(area.width, area.height);
        return match timeline_mouse_down(child, layout.timeline, size, position) {
            TimelineMouseDown::ToggleCommand(i) => {
                Some(SubagentTakeoverPointer::TimelineToggleCommand(i))
            }
            TimelineMouseDown::ToggleThinking(i) => {
                Some(SubagentTakeoverPointer::TimelineToggleThinking(i))
            }
            TimelineMouseDown::InspectSubagent(agent_id) => {
                Some(SubagentTakeoverPointer::DrillIntoAgent(agent_id))
            }
            TimelineMouseDown::Copy(t) => Some(SubagentTakeoverPointer::TimelineCopy(t)),
            TimelineMouseDown::CopyTooLarge => Some(SubagentTakeoverPointer::TimelineCopyTooLarge),
            _ => {
                let p = crate::tui::layout::ViewportProfile::for_area(area);
                timeline_link_at(child, layout.timeline, p, position)
                    .map(|l| SubagentTakeoverPointer::TimelineOpenUrl(l.url))
            }
        };
    }
    if layout.footer.contains(position) {
        let active = takeover
            .and_then(|v| state.subagent_entry_any(v.selected_agent_id()))
            .is_some_and(|e| e.phase.is_active());
        return chip_pointer_at(
            &takeover_footer_rows(active, layout.footer.width),
            layout.footer,
            position,
        );
    }
    None
}
