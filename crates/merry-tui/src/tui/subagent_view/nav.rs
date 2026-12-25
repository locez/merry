//! Takeover navigation chrome: breadcrumb drilldown header (`Root › agent-1 › agent-1.1`),
//! desktop `AGENTS` rail, and narrow horizontal tab bar.

use super::{SubagentEntry, SubagentTakeoverOverlay, SubagentTakeoverPointer};
use crate::tui::{
    click_target::truncate_columns,
    modal_frame::{modal_selection_style, modal_surface_style},
    motion::{self, MotionClock},
    overlay_render::semantic_style,
    state::TuiState,
    status::telemetry::format_elapsed_ms,
    theme::SemanticColor,
};
use merry::events::SubagentId;
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::Modifier,
    text::{Line, Span},
    widgets::Paragraph,
};
use unicode_width::UnicodeWidthStr;

const BREADCRUMB_BACK_CHIP: &str = "[← Back]";
const BREADCRUMB_SEP: &str = " › ";

#[derive(Debug, Clone, PartialEq, Eq)]
struct BreadcrumbHit {
    start_x: usize,
    end_x: usize,
    pointer: SubagentTakeoverPointer,
}

struct BreadcrumbSegment {
    text: String,
    pointer: Option<SubagentTakeoverPointer>,
    current: bool,
    is_back_chip: bool,
}

struct BreadcrumbLayout {
    segments: Vec<BreadcrumbSegment>,
    hits: Vec<BreadcrumbHit>,
}

fn layout_breadcrumb_bar(nav_stack: &[SubagentId], width: u16) -> BreadcrumbLayout {
    let max_w = usize::from(width);
    if nav_stack.is_empty() || max_w == 0 {
        return BreadcrumbLayout {
            segments: Vec::new(),
            hits: Vec::new(),
        };
    }

    let drilled_in = nav_stack.len() > 1;
    let sep_w = UnicodeWidthStr::width(BREADCRUMB_SEP);

    // Build logical trail: [(label, pointer_if_clickable, is_current)]
    let mut trail: Vec<(String, Option<SubagentTakeoverPointer>, bool)> =
        Vec::with_capacity(nav_stack.len() + 1);
    trail.push((
        "Root".to_owned(),
        Some(SubagentTakeoverPointer::Close),
        false,
    ));
    for (idx, id) in nav_stack.iter().enumerate() {
        let is_current = idx + 1 == nav_stack.len();
        let pointer = (!is_current).then_some(SubagentTakeoverPointer::PopToDepth(idx + 1));
        trail.push((id.as_str().to_owned(), pointer, is_current));
    }

    let back_prefix_w = if drilled_in {
        UnicodeWidthStr::width(BREADCRUMB_BACK_CHIP) + 2
    } else {
        0
    };
    let trail_budget = max_w.saturating_sub(back_prefix_w);

    // If the full trail overflows, collapse middle segments to `Root › … › <current>`.
    let full_trail_w = |items: &[(String, Option<SubagentTakeoverPointer>, bool)]| -> usize {
        items
            .iter()
            .map(|(label, _, _)| UnicodeWidthStr::width(label.as_str()))
            .sum::<usize>()
            + items.len().saturating_sub(1) * sep_w
    };
    if full_trail_w(&trail) > trail_budget && trail.len() > 2 {
        let first = trail.remove(0);
        let last = trail.pop().expect("len > 2 guarantees last");
        let mut collapsed = vec![first, ("…".to_owned(), None, false), last];
        if full_trail_w(&collapsed) > trail_budget {
            collapsed.remove(0);
        }
        trail = collapsed;
    }

    let mut segments = Vec::new();
    let mut hits = Vec::new();
    let mut cursor = 0usize;

    if drilled_in && cursor < max_w {
        let chip_label = truncate_columns(BREADCRUMB_BACK_CHIP, max_w);
        let w = UnicodeWidthStr::width(chip_label.as_str());
        hits.push(BreadcrumbHit {
            start_x: cursor,
            end_x: cursor + w,
            pointer: SubagentTakeoverPointer::Back,
        });
        segments.push(BreadcrumbSegment {
            text: chip_label,
            pointer: Some(SubagentTakeoverPointer::Back),
            current: false,
            is_back_chip: true,
        });
        cursor += w;
        if cursor + 2 <= max_w {
            segments.push(BreadcrumbSegment {
                text: "  ".to_owned(),
                pointer: None,
                current: false,
                is_back_chip: false,
            });
            cursor += 2;
        }
    }

    for (idx, (label, pointer, is_current)) in trail.into_iter().enumerate() {
        if idx > 0 {
            if cursor + sep_w >= max_w {
                break;
            }
            segments.push(BreadcrumbSegment {
                text: BREADCRUMB_SEP.to_owned(),
                pointer: None,
                current: false,
                is_back_chip: false,
            });
            cursor += sep_w;
        }
        let avail = max_w.saturating_sub(cursor);
        if avail == 0 {
            break;
        }
        let fitted = truncate_columns(&label, avail);
        let w = UnicodeWidthStr::width(fitted.as_str());
        if let Some(action) = pointer.clone() {
            hits.push(BreadcrumbHit {
                start_x: cursor,
                end_x: cursor + w,
                pointer: action,
            });
        }
        segments.push(BreadcrumbSegment {
            text: fitted,
            pointer,
            current: is_current,
            is_back_chip: false,
        });
        cursor += w;
    }

    BreadcrumbLayout { segments, hits }
}

pub(super) fn render_breadcrumb_bar(
    frame: &mut Frame<'_>,
    state: &TuiState,
    takeover: &SubagentTakeoverOverlay,
    area: Rect,
) {
    if area.is_empty() {
        return;
    }
    let surface = modal_surface_style(state);
    let layout = layout_breadcrumb_bar(takeover.nav_stack(), area.width);
    let mut spans = Vec::with_capacity(layout.segments.len());
    for seg in layout.segments {
        let style = if seg.is_back_chip {
            let mut chip = semantic_style(state, SemanticColor::Focus)
                .add_modifier(Modifier::BOLD)
                .patch(surface);
            if let Some(bg) = state.theme().bg_color(SemanticColor::ChipBackground) {
                chip = chip.bg(bg);
            }
            chip
        } else if seg.current {
            semantic_style(state, SemanticColor::Heading)
                .add_modifier(Modifier::BOLD)
                .patch(surface)
        } else if seg.pointer.is_some() {
            semantic_style(state, SemanticColor::Focus).patch(surface)
        } else {
            semantic_style(state, SemanticColor::Muted).patch(surface)
        };
        spans.push(Span::styled(seg.text, style));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)).style(surface), area);
}

pub(super) fn breadcrumb_pointer_at(
    takeover: &SubagentTakeoverOverlay,
    area: Rect,
    position: Position,
) -> Option<SubagentTakeoverPointer> {
    if area.is_empty() || !area.contains(position) {
        return None;
    }
    let rel_x = usize::from(position.x.saturating_sub(area.x));
    let layout = layout_breadcrumb_bar(takeover.nav_stack(), area.width);
    layout
        .hits
        .into_iter()
        .find(|hit| (hit.start_x..hit.end_x).contains(&rel_x))
        .map(|hit| hit.pointer)
}

pub(super) struct LaidOutTab {
    pub(super) index: usize,
    pub(super) label: String,
    pub(super) start_x: usize,
    pub(super) end_x: usize,
}

pub(super) struct TabBarLayout {
    pub(super) show_prev: bool,
    pub(super) show_next: bool,
    pub(super) tabs: Vec<LaidOutTab>,
}

pub(super) fn layout_tab_bar(
    subagents: &[SubagentEntry],
    selected_index: usize,
    clock: MotionClock,
    width: u16,
) -> TabBarLayout {
    let total_w = usize::from(width);
    if subagents.is_empty() || total_w == 0 {
        return TabBarLayout {
            show_prev: false,
            show_next: false,
            tabs: Vec::new(),
        };
    }
    let sel = selected_index.min(subagents.len() - 1);
    let name_cap = if total_w < 60 { 14 } else { 20 };
    let labels: Vec<String> = subagents
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let g = e.phase.glyph(clock);
            let name = truncate_columns(e.display_label(), name_cap);
            let el = if e.elapsed_ms > 0 {
                format!(" {}", format_elapsed_ms(e.elapsed_ms, false))
            } else {
                String::new()
            };
            let mark = if i == sel { "▌ " } else { "" };
            format!("[{mark}{g} {name}{el}]")
        })
        .collect();

    let (mut start, mut end) = (sel, sel + 1);
    let fits = |s: usize, e: usize| {
        let arrows = (usize::from(s > 0) + usize::from(e < subagents.len())) * 2;
        let tabs_w: usize = labels[s..e].iter().map(|l| l.width()).sum::<usize>()
            + e.saturating_sub(s).saturating_sub(1) * 2;
        arrows + tabs_w <= total_w
    };
    while (end < subagents.len() && fits(start, end + 1)) || (start > 0 && fits(start - 1, end)) {
        if end < subagents.len() && fits(start, end + 1) {
            end += 1;
        }
        if start > 0 && fits(start - 1, end) {
            start -= 1;
        }
    }

    let (show_prev, show_next) = (start > 0, end < subagents.len());
    let mut cursor = usize::from(show_prev) * 2;
    let max_end = total_w.saturating_sub(usize::from(show_next) * 2);
    let mut tabs = Vec::with_capacity(end - start);
    for (idx, raw) in labels.iter().enumerate().take(end).skip(start) {
        let avail = max_end.saturating_sub(cursor);
        if avail == 0 {
            break;
        }
        let label = truncate_columns(raw, avail);
        let w = label.width();
        tabs.push(LaidOutTab {
            index: idx,
            label,
            start_x: cursor,
            end_x: cursor + w,
        });
        cursor = cursor.saturating_add(w + 2);
    }
    TabBarLayout {
        show_prev,
        show_next,
        tabs,
    }
}

pub(super) fn selected_subagent_index(
    subagents: &[SubagentEntry],
    takeover: Option<&SubagentTakeoverOverlay>,
) -> usize {
    takeover
        .and_then(|v| {
            let root = v.root_agent_id().unwrap_or(v.selected_agent_id());
            subagents.iter().position(|e| e.agent_id == root)
        })
        .unwrap_or(0)
}

pub(super) fn subagent_rail_offset(selected_index: usize, total: usize, visible: usize) -> usize {
    let visible = visible.max(1);
    selected_index
        .saturating_sub(visible - 1)
        .min(total.saturating_sub(visible))
}

pub(super) fn render_subagent_rail(
    frame: &mut Frame<'_>,
    state: &TuiState,
    subagents: &[SubagentEntry],
    selected_index: usize,
    clock: MotionClock,
    area: Rect,
) {
    if area.is_empty() {
        return;
    }
    let surface = modal_surface_style(state);
    let visible = usize::from(area.height.saturating_sub(1)).max(1);
    let offset = subagent_rail_offset(selected_index, subagents.len(), visible);
    let has_bar = subagents.len() > visible && area.width >= 4;
    let width = usize::from(area.width.saturating_sub(u16::from(has_bar)));
    let header_style = semantic_style(state, SemanticColor::Focus)
        .add_modifier(Modifier::BOLD)
        .patch(surface);
    let mut lines = vec![Line::from(Span::styled("AGENTS", header_style))];
    for (index, entry) in subagents.iter().enumerate().skip(offset).take(visible) {
        let base = modal_selection_style(state, index == selected_index);
        let badge = rail_descendant_suffix(entry);
        let badge_w = badge
            .as_ref()
            .map_or(0, |(text, _)| UnicodeWidthStr::width(text.as_str()));
        let label_cap = width.saturating_sub(5 + badge_w).max(1);
        let label = truncate_columns(entry.display_label(), label_cap);
        let used = 4 + label.width() + badge_w;
        let pad = width.saturating_sub(used);
        let glyph_style = semantic_style(state, entry.phase.color())
            .add_modifier(Modifier::BOLD)
            .patch(base);
        let mut spans = vec![
            Span::styled(
                if index == selected_index {
                    "▌ "
                } else {
                    "  "
                },
                base,
            ),
            Span::styled(format!("{} ", entry.phase.glyph(clock)), glyph_style),
            Span::styled(label, base.add_modifier(Modifier::BOLD)),
        ];
        if let Some((suffix, color)) = badge {
            spans.push(Span::styled(
                suffix,
                semantic_style(state, color)
                    .add_modifier(Modifier::BOLD)
                    .patch(base),
            ));
        }
        if entry.has_active_work() {
            spans = motion::flow_running_spans(
                spans,
                state.theme(),
                None,
                clock,
                state.animations_enabled(),
            );
        }
        spans.push(Span::styled(" ".repeat(pad), base));
        lines.push(Line::from(spans));
    }
    frame.render_widget(Paragraph::new(lines).style(surface), area);
    if has_bar {
        let bar = Rect::new(
            area.x,
            area.y.saturating_add(1),
            area.width,
            area.height.saturating_sub(1),
        );
        crate::tui::modal_frame::render_scrollbar(
            frame,
            state,
            bar,
            subagents.len(),
            visible,
            offset,
            true,
        );
    }
}

fn rail_descendant_suffix(entry: &SubagentEntry) -> Option<(String, SemanticColor)> {
    let d = entry.descendants;
    if d.failed > 0 {
        Some((" !".to_owned(), SemanticColor::Error))
    } else if d.blocked > 0 {
        Some((" !".to_owned(), SemanticColor::Warning))
    } else if d.active > 0 {
        Some((format!(" +{}", d.active), SemanticColor::Focus))
    } else {
        None
    }
}

pub(super) fn render_subagent_tab_bar(
    frame: &mut Frame<'_>,
    state: &TuiState,
    subagents: &[SubagentEntry],
    selected_index: usize,
    clock: MotionClock,
    area: Rect,
) {
    let surface = modal_surface_style(state);
    let bar = layout_tab_bar(subagents, selected_index, clock, area.width);
    let arrow = semantic_style(state, SemanticColor::Focus)
        .add_modifier(Modifier::BOLD)
        .patch(surface);
    let mut spans = Vec::new();
    let mut cursor = 0usize;
    if bar.show_prev {
        spans.push(Span::styled("‹ ", arrow));
        cursor = 2;
    }
    for (idx, tab) in bar.tabs.iter().enumerate() {
        if idx > 0 {
            spans.push(Span::styled("  ", surface));
        }
        let selected = tab.index == selected_index;
        let entry = &subagents[tab.index];
        let base = if selected {
            modal_selection_style(state, true).add_modifier(Modifier::BOLD)
        } else {
            semantic_style(state, entry.phase.color()).patch(surface)
        };
        let mut t_spans = vec![Span::styled(tab.label.clone(), base)];
        if entry.has_active_work() && !selected {
            t_spans = motion::flow_running_spans(
                t_spans,
                state.theme(),
                None,
                clock,
                state.animations_enabled(),
            );
        }
        cursor = tab.end_x;
        spans.extend(t_spans);
    }
    if bar.show_next {
        let gap = usize::from(area.width).saturating_sub(cursor + 2);
        if gap > 0 {
            spans.push(Span::styled(" ".repeat(gap), surface));
        }
        spans.push(Span::styled(" ›", arrow));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)).style(surface), area);
}

pub(super) fn rail_pointer_at(
    subagents: &[SubagentEntry],
    takeover: Option<&SubagentTakeoverOverlay>,
    rail: Rect,
    position: Position,
) -> Option<SubagentTakeoverPointer> {
    let sel = selected_subagent_index(subagents, takeover);
    let rail_visible = usize::from(rail.height.saturating_sub(1)).max(1);
    let rail_offset = subagent_rail_offset(sel, subagents.len(), rail_visible);
    let local_y = usize::from(position.y.saturating_sub(rail.y));
    if local_y >= 1
        && let Some(entry) = subagents.get(rail_offset + local_y - 1)
    {
        return Some(SubagentTakeoverPointer::SelectAgent(entry.agent_id.clone()));
    }
    None
}

pub(super) fn tab_bar_pointer_at(
    subagents: &[SubagentEntry],
    takeover: Option<&SubagentTakeoverOverlay>,
    tabs: Rect,
    position: Position,
) -> Option<SubagentTakeoverPointer> {
    let sel = selected_subagent_index(subagents, takeover);
    let bar = layout_tab_bar(subagents, sel, MotionClock::now(), tabs.width);
    let rel_x = usize::from(position.x.saturating_sub(tabs.x));
    if bar.show_prev && rel_x < 2 {
        return Some(SubagentTakeoverPointer::Previous);
    }
    if bar.show_next && rel_x >= usize::from(tabs.width).saturating_sub(2) {
        return Some(SubagentTakeoverPointer::Next);
    }
    bar.tabs
        .into_iter()
        .find(|t| (t.start_x..t.end_x).contains(&rel_x))
        .map(|t| SubagentTakeoverPointer::SelectAgent(subagents[t.index].agent_id.clone()))
}
