//! Content builders and allocation-free line counting for the Approval Dock.

use crate::{
    permission_prompt::{
        PermissionCapabilityBadge, PermissionFallbackNotice, PermissionQueueSummary,
        PermissionReviewView, human_trigger_label,
    },
    tui::{
        overlay_render::semantic_style,
        state::TuiState,
        text_wrap::{prefix_by_width, truncate_columns},
        theme::SemanticColor,
    },
};
use merry::permissions::{ActionReviewTrigger, PathAccess, PermissionReviewRisk};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

pub(super) fn count_meta_lines(view: &PermissionReviewView, width: usize, cramped: bool) -> usize {
    if cramped {
        return usize::from(cramped_meta_spec(view).is_some());
    }
    if view.plain_body.is_some() {
        return 0;
    }
    let has_badges = view.sandbox_badge.is_some()
        || view.is_high_risk
        || view.actor_label.is_some()
        || matches!(
            view.fallback,
            Some(PermissionFallbackNotice::ModelDenied { .. })
        );
    let mut n = usize::from(has_badges);
    let mut has_access = false;
    for_each_access_entry(view, |text, _| {
        has_access = true;
        n += count_wrapped(&text, width);
    });
    n += usize::from(has_access);
    if let Some(fb) = &view.fallback {
        n += 1 + count_wrapped(fb.detail(), width);
    }
    if let Some(reason) = &view.agent_reason {
        n += count_wrapped(&format!("WHY  {reason}"), width);
    }
    n
}

pub(super) fn count_command_lines(view: &PermissionReviewView, width: usize) -> usize {
    if let Some(body) = &view.plain_body {
        return count_wrapped(body, width);
    }
    let w = if view.is_file_action {
        width
    } else {
        width.saturating_sub(2).max(1)
    };
    count_wrapped(&view.command, w)
}

pub(super) fn build_queue_pills_spans(
    state: &TuiState,
    previews: &[PermissionQueueSummary],
    max_width: usize,
) -> Vec<Span<'static>> {
    let chip_bg = state
        .theme()
        .bg_color(SemanticColor::ChipBackground)
        .map_or_else(Style::default, |bg| Style::default().bg(bg));
    let (mut spans, mut used) = (Vec::new(), 0usize);
    for (idx, item) in previews.iter().enumerate() {
        let text = if idx == 0 {
            format!("[● {} {}]", idx + 1, item.label)
        } else {
            format!("  {} {}", idx + 1, item.label)
        };
        let w = UnicodeWidthStr::width(text.as_str());
        if used + w > max_width {
            break;
        }
        let slot = match (idx == 0, item.is_high_risk) {
            (_, true) => SemanticColor::Error,
            (true, false) => SemanticColor::Focus,
            (false, false) => SemanticColor::Muted,
        };
        let mut style = semantic_style(state, slot);
        if idx == 0 {
            style = style.add_modifier(Modifier::BOLD).patch(chip_bg);
        }
        spans.push(Span::styled(text, style));
        used += w;
    }
    spans
}

pub(super) fn build_cramped_meta_line(
    state: &TuiState,
    view: &PermissionReviewView,
    width: usize,
) -> Option<Line<'static>> {
    let (text, slot, bold) = cramped_meta_spec(view)?;
    let style = semantic_style(state, slot);
    let style = if bold {
        style.add_modifier(Modifier::BOLD)
    } else {
        style
    };
    Some(Line::from(Span::styled(
        truncate_columns(&text, width),
        style,
    )))
}

pub(super) fn build_meta_lines(
    state: &TuiState,
    view: &PermissionReviewView,
    width: usize,
) -> Vec<Line<'static>> {
    if view.plain_body.is_some() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let bold = |slot| semantic_style(state, slot).add_modifier(Modifier::BOLD);
    let label_style = bold(SemanticColor::Muted);
    let text_style = semantic_style(state, SemanticColor::Assistant);

    let mut badge_spans = Vec::new();
    let mut push_badge = |text: String, slot: SemanticColor| {
        if !badge_spans.is_empty() {
            badge_spans.push(Span::styled(
                " · ",
                semantic_style(state, SemanticColor::Muted),
            ));
        }
        badge_spans.push(Span::styled(text, bold(slot)));
    };
    if let Some(sb) = &view.sandbox_badge {
        let slot = if sb.contains("off") {
            SemanticColor::Warning
        } else {
            SemanticColor::Muted
        };
        push_badge(format!("[{sb}]"), slot);
    }
    if let Some(PermissionFallbackNotice::ModelDenied { risk, .. }) = &view.fallback {
        let (label, slot) = match risk {
            PermissionReviewRisk::Low => ("LOW RISK", SemanticColor::Success),
            PermissionReviewRisk::Medium => ("MEDIUM RISK", SemanticColor::Warning),
            PermissionReviewRisk::High => ("HIGH RISK", SemanticColor::Error),
            PermissionReviewRisk::Critical => ("CRITICAL", SemanticColor::Error),
            PermissionReviewRisk::Unknown => ("UNKNOWN RISK", SemanticColor::Muted),
        };
        push_badge(format!("[{label}]"), slot);
    } else if view.is_high_risk {
        push_badge("[HIGH RISK]".to_owned(), SemanticColor::Error);
    }
    if let Some(actor) = &view.actor_label {
        push_badge(actor.clone(), SemanticColor::ToolKeyword);
    }
    if !badge_spans.is_empty() {
        lines.push(Line::from(badge_spans));
    }

    let mut wrote_access_hdr = false;
    for_each_access_entry(view, |text, slot| {
        if !wrote_access_hdr {
            lines.push(Line::from(Span::styled("TRIGGER / ACCESS", label_style)));
            wrote_access_hdr = true;
        }
        push_wrapped(&mut lines, &text, width, bold(slot));
    });

    if let Some(fb) = &view.fallback {
        let (heading, slot) = fallback_label_and_slot(fb);
        let style = bold(slot);
        lines.push(Line::from(vec![
            Span::styled(heading, style),
            Span::raw("  "),
            Span::styled(fb.headline(), style),
        ]));
        push_wrapped(&mut lines, fb.detail(), width, text_style);
    }

    if let Some(reason) = &view.agent_reason {
        let mut first = true;
        for_each_wrapped_chunk(&format!("WHY  {reason}"), width, |chunk| {
            if first && let Some(rest) = chunk.strip_prefix("WHY  ") {
                lines.push(Line::from(vec![
                    Span::styled("WHY  ", label_style),
                    Span::styled(rest.to_owned(), text_style),
                ]));
            } else {
                lines.push(Line::from(Span::styled(chunk.to_owned(), text_style)));
            }
            first = false;
        });
    }
    lines
}

pub(super) fn build_command_lines(
    state: &TuiState,
    view: &PermissionReviewView,
    width: usize,
) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    if let Some(body) = &view.plain_body {
        push_wrapped(
            &mut out,
            body,
            width,
            semantic_style(state, SemanticColor::Assistant),
        );
        return out;
    }
    let cmd_style = semantic_style(state, SemanticColor::Command).add_modifier(Modifier::BOLD);
    let prompt_style =
        semantic_style(state, SemanticColor::ToolKeyword).add_modifier(Modifier::BOLD);
    let cmd_w = if view.is_file_action {
        width
    } else {
        width.saturating_sub(2).max(1)
    };
    let mut idx = 0usize;
    for_each_wrapped_chunk(&view.command, cmd_w, |chunk| {
        let line = if view.is_file_action {
            Line::from(Span::styled(chunk.to_owned(), cmd_style))
        } else if idx == 0 {
            Line::from(vec![
                Span::styled("$ ", prompt_style),
                Span::styled(chunk.to_owned(), cmd_style),
            ])
        } else {
            Line::from(vec![
                Span::raw("  "),
                Span::styled(chunk.to_owned(), cmd_style),
            ])
        };
        out.push(line);
        idx += 1;
    });
    out
}

fn cramped_meta_spec(view: &PermissionReviewView) -> Option<(String, SemanticColor, bool)> {
    if let Some(fb) = &view.fallback {
        let (label, slot) = fallback_label_and_slot(fb);
        return Some((
            format!("{label}: {} — {}", fb.headline(), fb.detail()),
            slot,
            true,
        ));
    }
    if view.protected_target {
        return Some((
            "! Protected Merry path (once-only)".to_owned(),
            SemanticColor::Error,
            true,
        ));
    }
    if let Some(t) = view.triggers.first() {
        return Some((
            format!("TRIGGER: {}", human_trigger_label(t)),
            trigger_slot(t),
            true,
        ));
    }
    if let Some(c) = view.capabilities.first() {
        return Some((c.human_label(), capability_slot(c), true));
    }
    view.sandbox_badge
        .as_ref()
        .map(|s| (format!("[{s}]"), SemanticColor::Muted, false))
}

fn for_each_access_entry(view: &PermissionReviewView, mut f: impl FnMut(String, SemanticColor)) {
    if view.protected_target {
        f(
            "! Protected Merry path (once-only)".to_owned(),
            SemanticColor::Error,
        );
    }
    for cap in &view.capabilities {
        f(cap.human_label(), capability_slot(cap));
    }
    for trigger in &view.triggers {
        f(
            format!("! {}", human_trigger_label(trigger)),
            trigger_slot(trigger),
        );
    }
}

fn push_wrapped(lines: &mut Vec<Line<'static>>, text: &str, width: usize, style: Style) {
    for_each_wrapped_chunk(text, width, |chunk| {
        lines.push(Line::from(Span::styled(chunk.to_owned(), style)));
    });
}

fn trigger_slot(trigger: &ActionReviewTrigger) -> SemanticColor {
    if trigger.is_high_risk() {
        SemanticColor::Error
    } else {
        SemanticColor::Warning
    }
}

fn fallback_label_and_slot(fb: &PermissionFallbackNotice) -> (&'static str, SemanticColor) {
    match fb {
        PermissionFallbackNotice::ModelDenied {
            risk: PermissionReviewRisk::Critical | PermissionReviewRisk::High,
            ..
        } => ("AI HOLD", SemanticColor::Error),
        PermissionFallbackNotice::ModelDenied { .. } => ("AI HOLD", SemanticColor::Warning),
        _ => ("AI REVIEWER", SemanticColor::Warning),
    }
}

fn capability_slot(cap: &PermissionCapabilityBadge) -> SemanticColor {
    match cap {
        PermissionCapabilityBadge::Path {
            access: PathAccess::ReadOnly,
            ..
        } => SemanticColor::ToolKeyword,
        PermissionCapabilityBadge::HostIntegration(_) => SemanticColor::Risk,
        _ => SemanticColor::Warning,
    }
}

fn for_each_wrapped_chunk<'a>(text: &'a str, max_width: usize, mut f: impl FnMut(&'a str)) {
    let max_width = max_width.max(1);
    for mut rest in text.split('\n') {
        if rest.is_empty() {
            f("");
            continue;
        }
        while !rest.is_empty() {
            let chunk = prefix_by_width(rest, max_width);
            let split = if chunk.is_empty() {
                rest.chars().next().map_or(0, char::len_utf8)
            } else {
                chunk.len()
            };
            f(&rest[..split]);
            rest = &rest[split..];
        }
    }
}

fn count_wrapped(text: &str, max_width: usize) -> usize {
    let mut count = 0;
    for_each_wrapped_chunk(text, max_width, |_| count += 1);
    count
}
