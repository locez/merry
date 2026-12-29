//! Status-bar Style 2 (`✦ Tip: ...`) and Welcome-screen (`✦ Tip  ...`) renderers
//! plus exact click hit-testing shared by rendering and pointer routing.

use super::catalog::{RenderedTipCopy, ResolvedTip, TipSegment};
use crate::tui::{
    state::TuiState,
    text_wrap::{
        StyledTextPart, inline_code_style, inline_code_text, semantic_style, wrap_styled_parts,
    },
    theme::SemanticColor,
};
use ratatui::{
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

/// Minimum empty middle gap (`W - 2 - left_w - chips_w`) required to show a status-bar tip.
pub(crate) const MIN_MIDDLE_FREE: usize = 26;
/// Threshold switching from compact (`"  ✦ "`) to medium (`"  ✦ Tip: "`) status-bar tip chrome.
const MEDIUM_MIDDLE_THRESHOLD: usize = 36;
/// Threshold switching from medium (`"  ✦ Tip: "`) to wide (`"   ✦ Tip: "`) status-bar tip chrome.
const WIDE_MIDDLE_THRESHOLD: usize = 48;
/// Mandatory trailing whitespace separating tip text from the first right-aligned chip.
const RIGHT_GUARD_COLS: usize = 2;
const WIDE_LEAD: &str = "   ";
const MEDIUM_LEAD: &str = "  ";
const SPARK_GLYPH: &str = "✦ ";
const STATUS_TIP_PREFIX: &str = "Tip: ";
const WELCOME_TIP_INDENT: usize = 9; // "  " (2) + "✦ " (2) + "Tip  " (5)

#[derive(Debug, Clone, Copy)]
struct StatusTipChrome {
    lead: &'static str,
    prefix: &'static str,
    body_budget: usize,
}

fn status_tip_chrome(middle_free: usize) -> Option<StatusTipChrome> {
    if middle_free < MIN_MIDDLE_FREE {
        return None;
    }
    let (lead, prefix) = if middle_free >= WIDE_MIDDLE_THRESHOLD {
        (WIDE_LEAD, STATUS_TIP_PREFIX)
    } else if middle_free >= MEDIUM_MIDDLE_THRESHOLD {
        (MEDIUM_LEAD, STATUS_TIP_PREFIX)
    } else {
        (MEDIUM_LEAD, "")
    };
    let chrome_w =
        lead.len() + UnicodeWidthStr::width(SPARK_GLYPH) + prefix.len() + RIGHT_GUARD_COLS;
    let body_budget = middle_free.checked_sub(chrome_w)?;
    Some(StatusTipChrome {
        lead,
        prefix,
        body_budget,
    })
}

/// Returns the maximum tip body width that fits inside `middle_free`, or `0` when below [`MIN_MIDDLE_FREE`].
pub(crate) fn status_tip_body_budget(middle_free: usize) -> usize {
    status_tip_chrome(middle_free).map_or(0, |chrome| chrome.body_budget)
}

/// Laid-out status-bar `✦ Tip: ...` / `✦ ...` spans paired with its clickable screen rect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StatusTipLayout {
    pub(crate) spans: Vec<Span<'static>>,
    pub(crate) hit_rect: Rect,
}

/// Computes the Style 2 status-bar tip spans and clickable hit rectangle strictly inside
/// the unused middle gap between `left_used` and `chip_start_offset`.
///
/// Never evicts chips and never emits truncated ellipsis stubs: selects `full` when it fits,
/// otherwise `short`, otherwise returns `None` (clean auto-hide).
pub(crate) fn layout_status_tip(
    state: &TuiState,
    status_region: Rect,
    left_used: usize,
    chip_start_offset: usize,
    bg_style: Style,
) -> Option<StatusTipLayout> {
    if status_region.is_empty() || !state.can_render_status_tip() {
        return None;
    }
    let resolved = state.active_status_tip_resolved()?;
    let middle_free = chip_start_offset.saturating_sub(left_used);
    let chrome = status_tip_chrome(middle_free)?;
    let chosen = pick_fitting_copy(&resolved, chrome.body_budget)?;

    let spark_style = semantic_style(state, SemanticColor::ToolKeyword).patch(bg_style);
    let muted_style = semantic_style(state, SemanticColor::Muted).patch(bg_style);
    let token_style = semantic_style(state, SemanticColor::TextSecondary)
        .add_modifier(Modifier::BOLD)
        .patch(bg_style);

    let mut spans = Vec::with_capacity(chosen.segments.len() + 3);
    spans.push(Span::styled(chrome.lead, bg_style));
    spans.push(Span::styled(SPARK_GLYPH, spark_style));
    if !chrome.prefix.is_empty() {
        spans.push(Span::styled(chrome.prefix, muted_style));
    }
    for segment in &chosen.segments {
        match segment {
            TipSegment::Plain(text) => spans.push(Span::styled(text.clone(), muted_style)),
            TipSegment::Highlight(code) => spans.push(Span::styled(code.clone(), token_style)),
        }
    }

    let label_w = UnicodeWidthStr::width(SPARK_GLYPH) + chrome.prefix.len();
    let hit_offset = u16::try_from(left_used.saturating_add(chrome.lead.len())).ok()?;
    let hit_width = u16::try_from(label_w.saturating_add(chosen.display_width)).ok()?;
    let hit_rect = Rect::new(
        status_region.x.saturating_add(hit_offset),
        status_region.y,
        hit_width,
        1,
    );
    Some(StatusTipLayout { spans, hit_rect })
}

fn pick_fitting_copy(resolved: &ResolvedTip, budget: usize) -> Option<&RenderedTipCopy> {
    if resolved.full.display_width <= budget {
        Some(&resolved.full)
    } else if resolved.short.display_width <= budget {
        Some(&resolved.short)
    } else {
        None
    }
}

/// Renders the Welcome-canvas editorial tip block (`  ✦ Tip  ...   /tips`) placed
/// beneath the Braille bow divider on empty sessions (`timeline.is_empty()`).
pub(crate) fn welcome_tip_lines(
    state: &TuiState,
    area_width: u16,
    area_height: u16,
    used_rows: usize,
) -> Vec<Line<'static>> {
    if !state.show_tips() || area_width < 24 || area_height <= 6 {
        return Vec::new();
    }
    let remaining = usize::from(area_height).saturating_sub(used_rows);
    if remaining == 0 {
        return Vec::new();
    }
    let Some(resolved) = state.welcome_tip_resolved() else {
        return Vec::new();
    };

    let max_reading = state.max_reading_width();
    let effective_width = if max_reading == 0 {
        area_width
    } else {
        area_width.min(max_reading)
    };
    let width = usize::from(effective_width);
    if width <= WELCOME_TIP_INDENT + 12 {
        return Vec::new();
    }

    let add_breathing_row = remaining >= 2;
    let max_text_rows = remaining.saturating_sub(usize::from(add_breathing_row));
    if max_text_rows == 0 {
        return Vec::new();
    }

    let spark_style = semantic_style(state, SemanticColor::Focus);
    let label_style =
        semantic_style(state, SemanticColor::ToolKeyword).add_modifier(Modifier::BOLD);
    let body_style = semantic_style(state, SemanticColor::TextSecondary);
    let hint_style = semantic_style(state, SemanticColor::Muted);

    let prefix_spans = vec![
        Span::raw("  "),
        Span::styled(SPARK_GLYPH, spark_style),
        Span::styled("Tip  ", label_style),
    ];

    let mut out = Vec::new();
    if add_breathing_row {
        out.push(Line::default());
    }

    let inline_body_width = rendered_welcome_copy_width(state, &resolved.full);
    let trailing_cue = "   /tips";
    if WELCOME_TIP_INDENT + inline_body_width + trailing_cue.len() <= width {
        let mut spans = prefix_spans;
        push_welcome_segments(state, &resolved.full, body_style, &mut spans);
        spans.push(Span::styled(trailing_cue, hint_style));
        out.push(Line::from(spans));
        return out;
    }

    // If only one row fits, try the concise `short` copy before wrapping.
    if max_text_rows == 1 {
        let short_w = rendered_welcome_copy_width(state, &resolved.short);
        if WELCOME_TIP_INDENT + short_w + trailing_cue.len() <= width {
            let mut spans = prefix_spans;
            push_welcome_segments(state, &resolved.short, body_style, &mut spans);
            spans.push(Span::styled(trailing_cue, hint_style));
            out.push(Line::from(spans));
            return out;
        }
        if WELCOME_TIP_INDENT + short_w <= width {
            let mut spans = prefix_spans;
            push_welcome_segments(state, &resolved.short, body_style, &mut spans);
            out.push(Line::from(spans));
            return out;
        }
        return Vec::new();
    }

    let wrap_width = u16::try_from(width.saturating_sub(WELCOME_TIP_INDENT)).unwrap_or(1);
    let mut parts = Vec::with_capacity(resolved.full.segments.len() + 1);
    for segment in &resolved.full.segments {
        match segment {
            TipSegment::Plain(text) => {
                parts.push(StyledTextPart::new(text.clone(), body_style, false));
            }
            TipSegment::Highlight(code) => {
                parts.push(StyledTextPart::new(
                    inline_code_text(state, code),
                    inline_code_style(state, body_style),
                    true,
                ));
            }
        }
    }
    parts.push(StyledTextPart::new(
        "  (/tips)".to_owned(),
        hint_style,
        true,
    ));

    let wrapped = wrap_styled_parts(parts, wrap_width);
    if wrapped.len() > max_text_rows {
        return Vec::new();
    }
    for (idx, mut line) in wrapped.into_iter().enumerate() {
        let mut row_spans = if idx == 0 {
            prefix_spans.clone()
        } else {
            vec![Span::raw(" ".repeat(WELCOME_TIP_INDENT))]
        };
        row_spans.append(&mut line.spans);
        out.push(Line::from(row_spans));
    }
    out
}

fn rendered_welcome_copy_width(state: &TuiState, copy: &RenderedTipCopy) -> usize {
    copy.segments
        .iter()
        .map(|seg| match seg {
            TipSegment::Plain(text) => UnicodeWidthStr::width(text.as_str()),
            TipSegment::Highlight(code) => {
                UnicodeWidthStr::width(inline_code_text(state, code).as_str())
            }
        })
        .sum()
}

fn push_welcome_segments(
    state: &TuiState,
    copy: &RenderedTipCopy,
    body_style: Style,
    spans: &mut Vec<Span<'static>>,
) {
    let code_style = inline_code_style(state, body_style);
    for seg in &copy.segments {
        match seg {
            TipSegment::Plain(text) => spans.push(Span::styled(text.clone(), body_style)),
            TipSegment::Highlight(code) => {
                spans.push(Span::styled(inline_code_text(state, code), code_style));
            }
        }
    }
}
