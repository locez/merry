//! Fullscreen framed Plan Review & History overlay renderer and pointer
//! hit-tester (sharing `SubagentTakeoverOverlay` chrome + `render_timeline_pane`
//! for full Markdown rendering and `Alt+C` inline comment highlights).

use super::{
    PlanViewFocus, PlanViewOverlay, PlanViewPointer,
    footer::{footer_pointer_at, layout_footer_rows, render_plan_footer},
    plan_status_glyph, plan_status_label,
};
use crate::tui::{
    click_target::truncate_columns,
    modal_frame::{
        EmbeddedComposerSpec, ModalRects, embedded_composer_height, fullscreen_modal_rects,
        modal_selection_style, modal_surface_style, render_divider, render_embedded_composer,
        render_modal_container, render_vertical_divider,
    },
    overlay_render::semantic_style,
    render::{TimelineMouseDown, render_timeline_pane, timeline_mouse_down},
    state::TuiState,
    theme::SemanticColor,
};
use merry::events::{PlanDocument, PlanDocumentStatus};
use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Direction, Layout, Position, Rect, Size},
    style::Modifier,
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Paragraph},
};
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, Copy)]
struct PlanViewLayout {
    modal: ModalRects,
    copy_button: Option<Rect>,
    rail: Option<Rect>,
    divider: Option<Rect>,
    timeline: Rect,
    composer: Rect,
    footer_divider: Rect,
    footer: Rect,
}

pub(crate) fn can_review_plan(state: &TuiState, view: &PlanViewOverlay) -> bool {
    state
        .plan()
        .plan_by_id(view.selected_plan_id())
        .is_some_and(|doc| {
            matches!(
                doc.summary.status,
                PlanDocumentStatus::AwaitingApproval | PlanDocumentStatus::Draft
            )
        })
}

fn plan_view_layout(
    area: Rect,
    plan_count: usize,
    view: Option<&PlanViewOverlay>,
    can_review: bool,
) -> PlanViewLayout {
    let modal = fullscreen_modal_rects(area);
    let copy_button = (plan_count > 0 && modal.region.width >= 20)
        .then(|| {
            modal
                .close_button
                .map(|close| Rect::new(close.x.saturating_sub(4), close.y, 3, 1))
        })
        .flatten();
    let inner = modal.inner;

    if inner.is_empty() {
        return PlanViewLayout {
            modal,
            copy_button,
            rail: None,
            divider: None,
            timeline: Rect::default(),
            composer: Rect::default(),
            footer_divider: Rect::default(),
            footer: Rect::default(),
        };
    }

    let max_footer_rows = inner.height.saturating_sub(4).clamp(1, 4);
    let footer_rows = view.map_or(1, |overlay| {
        let rows = layout_footer_rows(overlay, can_review, inner.width);
        u16::try_from(rows.len())
            .unwrap_or(max_footer_rows)
            .clamp(1, max_footer_rows)
    });
    let has_footer_divider = inner.height >= footer_rows.saturating_add(5);
    let v_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(1),
            Constraint::Length(u16::from(has_footer_divider)),
            Constraint::Length(footer_rows),
        ])
        .split(inner);

    let main = v_chunks[0];
    let (rail, divider, content) = if plan_count > 1 && main.width >= 76 {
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
        view.map_or(3, |overlay| {
            embedded_composer_height(
                overlay.child_state(),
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

    PlanViewLayout {
        modal,
        copy_button,
        rail,
        divider,
        timeline: right_chunks[0],
        composer: right_chunks[1],
        footer_divider: v_chunks[1],
        footer: v_chunks[2],
    }
}

pub(crate) fn plan_view_timeline_rect(state: &TuiState, area: Rect) -> Rect {
    let view = match state.overlay() {
        Some(crate::tui::overlay::Overlay::PlanView(view)) => Some(view),
        _ => None,
    };
    let can_review = view.is_some_and(|v| can_review_plan(state, v));
    plan_view_layout(area, state.plan().plans().len(), view, can_review).timeline
}

pub(crate) fn render_plan_view(frame: &mut Frame<'_>, state: &TuiState, view: &PlanViewOverlay) {
    let plans = state.plan().plans();
    let can_review = can_review_plan(state, view);
    let layout = plan_view_layout(frame.area(), plans.len(), Some(view), can_review);
    let selected_index = plans
        .iter()
        .position(|doc| &doc.summary.id == view.selected_plan_id())
        .unwrap_or(0);
    let current = plans.get(selected_index);
    let border_slot = current.map_or(SemanticColor::BorderFocus, |doc| {
        status_color(doc.summary.status)
    });
    let surface = modal_surface_style(state);

    let mut right_spans = vec![Span::raw(" ")];
    if let Some(doc) = current {
        right_spans.push(Span::styled(
            format!("[{}]", plan_status_label(doc.summary.status)),
            semantic_style(state, status_color(doc.summary.status)).add_modifier(Modifier::BOLD),
        ));
        if plans.len() > 1 {
            right_spans.push(Span::styled(
                format!("  {}/{}", selected_index + 1, plans.len()),
                semantic_style(state, SemanticColor::Muted),
            ));
        }
        right_spans.push(Span::raw(if layout.modal.region.width >= 56 {
            "  "
        } else {
            " "
        }));
    }
    if layout.copy_button.is_some() {
        right_spans.push(Span::styled(
            "[⧉]",
            semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD),
        ));
        right_spans.push(Span::raw(" "));
    }
    right_spans.push(Span::styled(
        "[×]",
        semantic_style(state, SemanticColor::Muted).add_modifier(Modifier::BOLD),
    ));
    right_spans.push(Span::raw(" "));

    let right_width: usize = right_spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum();
    let badge_width = UnicodeWidthStr::width(crate::tui::glyphs::BRAND_PAW_BADGE);
    let max_title_width = usize::from(layout.modal.region.width)
        .saturating_sub(right_width + badge_width + 4)
        .max(6);
    let raw_title = match current {
        Some(doc) if layout.modal.region.width >= 68 => format!(
            "{} Plan · {}  ({})  v{}",
            plan_status_glyph(doc.summary.status),
            doc.summary.title,
            doc.summary.file_name,
            doc.summary.revision
        ),
        Some(doc) => format!(
            "{} {}",
            plan_status_glyph(doc.summary.status),
            doc.summary.title
        ),
        None => "Plans".to_owned(),
    };
    let title_text = truncate_columns(&raw_title, max_title_width);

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
        .title(Line::from(right_spans).alignment(Alignment::Right))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(semantic_style(state, border_slot).add_modifier(Modifier::BOLD));
    render_modal_container(frame, state.theme(), layout.modal.region, block);

    if layout.modal.inner.is_empty() {
        return;
    }

    if let Some(rail) = layout.rail {
        render_plan_rail(frame, state, view, plans, selected_index, rail);
    }
    if let Some(divider) = layout.divider {
        render_vertical_divider(frame, state, divider);
    }

    if !layout.timeline.is_empty() {
        if current.is_none() {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    "No plans have been written in this session yet.",
                    semantic_style(state, SemanticColor::Muted).patch(surface),
                )))
                .style(surface),
                layout.timeline,
            );
        } else {
            render_timeline_pane(frame, view.child_state(), layout.timeline, false);
        }
    }

    if !layout.composer.is_empty() {
        render_plan_composer(frame, state, view, can_review, layout.composer);
    }

    render_divider(frame, state, layout.footer_divider);
    render_plan_footer(frame, state, view, can_review, layout.footer);
}

fn render_plan_rail(
    frame: &mut Frame<'_>,
    state: &TuiState,
    view: &PlanViewOverlay,
    plans: &[PlanDocument],
    selected_index: usize,
    area: Rect,
) {
    let surface = modal_surface_style(state);
    let visible_rows = usize::from(area.height.saturating_sub(1));
    let scroll = view.effective_rail_scroll(selected_index, plans.len(), visible_rows);
    let mut header_spans = vec![Span::styled(
        "PLANS",
        semantic_style(state, SemanticColor::Focus)
            .add_modifier(Modifier::BOLD)
            .patch(surface),
    )];
    if visible_rows > 0 && plans.len() > visible_rows {
        let end = (scroll + visible_rows).min(plans.len());
        header_spans.push(Span::styled(
            format!(" {}-{}/{}", scroll + 1, end, plans.len()),
            semantic_style(state, SemanticColor::Muted).patch(surface),
        ));
    }
    let mut lines = vec![Line::from(header_spans)];
    let width = usize::from(area.width);
    for (index, doc) in plans.iter().enumerate().skip(scroll).take(visible_rows) {
        let selected = index == selected_index;
        let base = modal_selection_style(state, selected);
        let glyph = plan_status_glyph(doc.summary.status);
        let label = truncate_columns(&doc.summary.title, width.saturating_sub(5).max(1));
        let pad = width.saturating_sub(4 + UnicodeWidthStr::width(label.as_str()));
        let row_spans = vec![
            Span::styled(if selected { "▌ " } else { "  " }, base),
            Span::styled(
                format!("{glyph} "),
                semantic_style(state, status_color(doc.summary.status))
                    .add_modifier(Modifier::BOLD)
                    .patch(base),
            ),
            Span::styled(label, base.add_modifier(Modifier::BOLD)),
            Span::styled(" ".repeat(pad), base),
        ];
        lines.push(Line::from(row_spans));
    }
    frame.render_widget(Paragraph::new(lines).style(surface), area);
}

fn render_plan_composer(
    frame: &mut Frame<'_>,
    parent: &TuiState,
    view: &PlanViewOverlay,
    can_review: bool,
    area: Rect,
) {
    let child = view.child_state();
    let feedback_focused = can_review && view.focus() == PlanViewFocus::Feedback;
    let border_style = semantic_style(
        parent,
        if feedback_focused {
            SemanticColor::BorderFocus
        } else {
            SemanticColor::Border
        },
    );
    let header_style = if child.pending_comment_quote().is_some() {
        semantic_style(parent, SemanticColor::Warning).add_modifier(Modifier::BOLD)
    } else if feedback_focused {
        semantic_style(parent, SemanticColor::Focus).add_modifier(Modifier::BOLD)
    } else {
        semantic_style(parent, SemanticColor::Muted)
    };

    let raw_label = if let Some(hint) = view.hint() {
        hint.to_owned()
    } else if child.pending_comment_quote().is_some() {
        child
            .composer_title(area.width.saturating_sub(6))
            .trim()
            .to_owned()
    } else if !can_review {
        "Plan archive (read-only)".to_owned()
    } else if feedback_focused {
        let count = child.comment_count();
        if count > 0 && area.width >= 48 {
            format!(
                "Revision feedback ({count} inline comment{})",
                if count == 1 { "" } else { "s" }
            )
        } else {
            "Revision feedback".to_owned()
        }
    } else {
        let count = child.comment_count();
        if count > 0 {
            format!(
                "{count} inline comment{} · press r to add feedback",
                if count == 1 { "" } else { "s" }
            )
        } else if area.width >= 60 {
            "Revision feedback (press r to type · drag text to comment)".to_owned()
        } else {
            "Revision feedback (r)".to_owned()
        }
    };
    let placeholder = if child.pending_comment_quote().is_some() {
        "Type your comment for the highlighted quote and press Enter…"
    } else if !can_review {
        "Archived plan — read-only."
    } else if feedback_focused {
        if child.comment_count() > 0 {
            "Add revision feedback, then Enter to send (Esc returns to actions)…"
        } else {
            "Type revision feedback and press Enter to send (Esc returns to actions)…"
        }
    } else if child.comment_count() > 0 {
        "Press Enter/a to approve with comments, or r to type revision feedback…"
    } else {
        "Press Enter/a to approve, r for revision feedback, or drag text to comment…"
    };

    render_embedded_composer(
        frame,
        parent,
        child,
        area,
        EmbeddedComposerSpec {
            label: &raw_label,
            placeholder,
            border_style,
            header_style,
            show_cursor: feedback_focused,
        },
    );
}

pub(crate) fn plan_view_pointer(
    state: &TuiState,
    area: Rect,
    position: Position,
) -> Option<PlanViewPointer> {
    let plans = state.plan().plans();
    let view = match state.overlay() {
        Some(crate::tui::overlay::Overlay::PlanView(view)) => Some(view),
        _ => None,
    };
    let can_review = view.is_some_and(|v| can_review_plan(state, v));
    let layout = plan_view_layout(area, plans.len(), view, can_review);
    if layout.modal.close_hit(position) {
        return Some(PlanViewPointer::Close);
    }
    if layout
        .copy_button
        .is_some_and(|button| button.contains(position))
    {
        return Some(PlanViewPointer::CopyPlan);
    }
    if let Some(rail) = layout.rail
        && rail.contains(position)
        && let Some(view) = view
    {
        let local_y = usize::from(position.y.saturating_sub(rail.y));
        if local_y >= 1 {
            let visible_rows = usize::from(rail.height.saturating_sub(1));
            let selected_index = plans
                .iter()
                .position(|doc| &doc.summary.id == view.selected_plan_id())
                .unwrap_or(0);
            let scroll = view.effective_rail_scroll(selected_index, plans.len(), visible_rows);
            if let Some(doc) = plans.get(scroll.saturating_add(local_y - 1)) {
                return Some(PlanViewPointer::SelectPlan(doc.summary.id.clone()));
            }
        }
    }
    if can_review && layout.composer.contains(position) {
        return Some(PlanViewPointer::Composer);
    }
    if layout.timeline.contains(position)
        && let Some(view) = view
    {
        return match timeline_mouse_down(
            view.child_state(),
            layout.timeline,
            Size::new(area.width, area.height),
            position,
        ) {
            TimelineMouseDown::Copy(text) => Some(PlanViewPointer::TimelineCopy(text)),
            TimelineMouseDown::CopyTooLarge => Some(PlanViewPointer::TimelineCopyTooLarge),
            TimelineMouseDown::Select(selection) => {
                Some(PlanViewPointer::TimelineSelect(selection))
            }
            _ => None,
        };
    }
    if let Some(view) = view
        && let Some(pointer) = footer_pointer_at(view, can_review, layout.footer, position)
    {
        return Some(pointer);
    }
    None
}

/// Synchronizes the embedded plan timeline viewport (clamping its initial
/// top-of-document scroll offset to the real `max_scroll`) and rail scroll
/// position before rendering or handling scroll input.
pub(crate) fn prepare_viewport(state: &mut TuiState, area: Rect) {
    let plan_count = state.plan().plans().len();
    let (layout, selected_index) = {
        let Some(crate::tui::overlay::Overlay::PlanView(view)) = state.overlay() else {
            return;
        };
        let can_review = can_review_plan(state, view);
        let selected_index = state
            .plan()
            .plans()
            .iter()
            .position(|doc| &doc.summary.id == view.selected_plan_id())
            .unwrap_or(0);
        (
            plan_view_layout(area, plan_count, Some(view), can_review),
            selected_index,
        )
    };
    let Some(crate::tui::overlay::Overlay::PlanView(view)) = state.overlay_mut() else {
        return;
    };
    if let Some(rail) = layout.rail {
        let visible_rows = usize::from(rail.height.saturating_sub(1));
        view.sync_rail_scroll(selected_index, plan_count, visible_rows);
    }
    view.child_state_mut().sync_viewport_size(area.as_size());
    if !layout.composer.is_empty() {
        view.child_state_mut()
            .set_composer_columns(usize::from(layout.composer.width.saturating_sub(4).max(1)));
    }
    if !layout.timeline.is_empty() && view.child_state().text_selection().is_none() {
        crate::tui::render::prepare_timeline_viewport(view.child_state_mut(), layout.timeline);
    }
}

/// Handles mouse wheel scrolling inside [`PlanViewOverlay`]:
/// - Hovering the left `PLANS` rail steps to the previous/next plan (and scrolls
///   the rail viewport automatically when there are more plans than visible rows).
/// - Hovering the plan document pane scrolls the Markdown timeline.
pub(crate) fn handle_mouse_scroll(
    state: &mut TuiState,
    area: Rect,
    position: Position,
    up: bool,
    lines: usize,
) -> crate::tui::controller::ControllerEffect {
    prepare_viewport(state, area);

    let plan_count = state.plan().plans().len();
    let (layout, selected_index) = {
        let Some(crate::tui::overlay::Overlay::PlanView(view)) = state.overlay() else {
            return crate::tui::controller::ControllerEffect::None;
        };
        let can_review = can_review_plan(state, view);
        let selected_index = state
            .plan()
            .plans()
            .iter()
            .position(|doc| &doc.summary.id == view.selected_plan_id())
            .unwrap_or(0);
        (
            plan_view_layout(area, plan_count, Some(view), can_review),
            selected_index,
        )
    };

    if layout.rail.is_some_and(|rail| rail.contains(position)) {
        if plan_count > 1 {
            let next_index = if up {
                selected_index.saturating_sub(1)
            } else {
                selected_index
                    .saturating_add(1)
                    .min(plan_count.saturating_sub(1))
            };
            if next_index != selected_index
                && let Some(next_id) = state
                    .plan()
                    .plans()
                    .get(next_index)
                    .map(|doc| doc.summary.id.clone())
            {
                state.select_plan_view(next_id);
                prepare_viewport(state, area);
            }
        }
        return crate::tui::controller::ControllerEffect::None;
    }

    if let Some(crate::tui::overlay::Overlay::PlanView(view)) = state.overlay_mut() {
        let step = lines.max(1);
        if up {
            view.scroll_up(step);
        } else {
            view.scroll_down(step);
        }
    }
    crate::tui::controller::ControllerEffect::None
}

fn status_color(status: PlanDocumentStatus) -> SemanticColor {
    match status {
        PlanDocumentStatus::Draft => SemanticColor::Focus,
        PlanDocumentStatus::AwaitingApproval => SemanticColor::Warning,
        PlanDocumentStatus::Approved => SemanticColor::Success,
        PlanDocumentStatus::Abandoned => SemanticColor::Muted,
    }
}
