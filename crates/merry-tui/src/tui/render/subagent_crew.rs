//! Main Crew Card rendering and pointer hit-testing for `TimelineItem::SubagentCrew`.

use super::timeline_cache::{TimelineLayoutSnapshot, WidthProfile};
use crate::tui::{
    motion::{self, MotionClock},
    state::{SubagentCrewNoticeKind, SubagentCrewView, TimelineItem, TuiState},
    status::telemetry::{compact_model_label, format_elapsed_ms},
    subagent_view::SubagentPhase,
    text_wrap::{semantic_style, truncate_columns},
    theme::SemanticColor,
    transcript::{SelectionPolicy, TranscriptRow},
};
use ratatui::{
    layout::{Position, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
};
use std::time::Duration;
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SubagentCrewHit {
    ToggleFold(usize),
    InspectAgent(String),
}

pub(super) fn subagent_crew_width_profile(crew: &SubagentCrewView) -> WidthProfile {
    if crew.collapsed {
        return WidthProfile::fixed(1);
    }
    let body = if !crew.agent_ids.is_empty() {
        crew.agent_ids.len()
    } else {
        crew.pending_labels.len().max(1)
    };
    WidthProfile::fixed(2 + body + usize::from(crew.visible_notice().is_some()))
}

pub(super) fn subagent_crew_lines(
    state: &TuiState,
    crew: &SubagentCrewView,
    region_width: u16,
) -> Vec<TranscriptRow> {
    let clock = MotionClock::now();
    let width = usize::from(region_width).max(12);
    let border_style = semantic_style(state, crew_border_color(state, crew));
    let header = crew_header_line(state, crew, width, border_style);
    if crew.collapsed {
        return vec![TranscriptRow::new(header, SelectionPolicy::Keep)];
    }

    let inner_w = width.saturating_sub(4).max(6);
    let mut rows = vec![TranscriptRow::new(header, SelectionPolicy::Keep)];
    let text_row = |text: String, color: SemanticColor| {
        bordered_row(
            border_style,
            vec![Span::styled(
                truncate_columns(&text, inner_w),
                semantic_style(state, color),
            )],
            inner_w,
        )
    };
    if !crew.agent_ids.is_empty() {
        rows.extend(
            crew.agent_ids
                .iter()
                .map(|id| crew_agent_row(state, id, inner_w, border_style, clock)),
        );
    } else if !crew.pending_labels.is_empty() {
        let glyph = motion::spinner_glyph(Duration::from_millis(clock.millis()));
        for label in &crew.pending_labels {
            let text = truncate_columns(&format!(" {glyph} {label}  Starting…"), inner_w);
            let spans = motion::flow_running_spans(
                vec![Span::styled(
                    text,
                    semantic_style(state, SemanticColor::Focus),
                )],
                state.theme(),
                None,
                clock,
                state.animations_enabled(),
            );
            rows.push(bordered_row(border_style, spans, inner_w));
        }
    } else {
        rows.push(text_row(
            "No subagents spawned.".into(),
            SemanticColor::Muted,
        ));
    }
    if let Some(notice) = crew.visible_notice() {
        match notice.kind {
            SubagentCrewNoticeKind::Info => {
                rows.push(text_row(notice.text.clone(), SemanticColor::Muted));
            }
            SubagentCrewNoticeKind::Warning => {
                rows.push(text_row(
                    format!("! {}", notice.text),
                    SemanticColor::Warning,
                ));
            }
        }
    }
    let bottom = Line::from(Span::styled(
        format!("╰{}╯", "─".repeat(width.saturating_sub(2))),
        border_style,
    ));
    rows.push(TranscriptRow::new(bottom, SelectionPolicy::Skip));
    rows
}

fn bordered_row(border_style: Style, inner: Vec<Span<'static>>, inner_w: usize) -> TranscriptRow {
    let used: usize = inner.iter().map(Span::width).sum();
    let pad = inner_w.saturating_sub(used);
    let mut spans = Vec::with_capacity(inner.len() + 3);
    spans.push(Span::styled("│ ", border_style));
    spans.extend(inner);
    if pad > 0 {
        spans.push(Span::raw(" ".repeat(pad)));
    }
    spans.push(Span::styled(" │", border_style));
    TranscriptRow::new(Line::from(spans), SelectionPolicy::StripPrefix(2))
}

fn crew_border_color(state: &TuiState, crew: &SubagentCrewView) -> SemanticColor {
    if state.is_subagent_crew_active(crew) {
        return SemanticColor::BorderFocus;
    }
    let mut color = SemanticColor::Border;
    for id in &crew.agent_ids {
        if let Some(entry) = state.subagent_by_id(id) {
            if entry.phase == SubagentPhase::Failed || entry.descendants.failed > 0 {
                return SemanticColor::Error;
            }
            if matches!(
                entry.phase,
                SubagentPhase::Cancelled | SubagentPhase::Blocked
            ) || entry.descendants.blocked > 0
            {
                color = SemanticColor::Warning;
            }
        }
    }
    color
}

fn crew_header_line(
    state: &TuiState,
    crew: &SubagentCrewView,
    width: usize,
    border: Style,
) -> Line<'static> {
    let total = crew.agent_ids.len().max(crew.pending_labels.len());
    let (mut running, mut done, mut failed, mut max_ms) = (0usize, 0usize, 0usize, 0u64);
    for e in crew
        .agent_ids
        .iter()
        .filter_map(|id| state.subagent_by_id(id))
    {
        max_ms = max_ms.max(e.elapsed_ms);
        if e.phase.is_active() {
            running += 1;
        } else if e.phase == SubagentPhase::Completed {
            done += 1;
        } else {
            failed += 1;
        }
    }
    if crew.agent_ids.is_empty() {
        running = crew.pending_labels.len();
    }
    let s = if total == 1 { "" } else { "s" };
    let mut summary = format!("{} {total} Subagent{s}", crate::tui::glyphs::BRAND_PAW);
    for (count, label) in [(running, "running"), (done, "done"), (failed, "failed")] {
        if count > 0 {
            summary.push_str(&format!(" · {count} {label}"));
        }
    }
    if max_ms > 0 {
        summary.push_str(&format!(" · {}", format_elapsed_ms(max_ms, true)));
    }
    let fold_chip = if crew.collapsed { "[▸]" } else { "[▾]" };
    let tail_w = fold_chip.width() + 4;
    let fitted = truncate_columns(&summary, width.saturating_sub(tail_w + 4).max(4));
    let fill = width.saturating_sub(4 + fitted.width() + tail_w);
    Line::from(vec![
        Span::styled("╭─ ", border),
        Span::styled(
            fitted,
            semantic_style(state, SemanticColor::Heading).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled("─".repeat(fill), border),
        Span::raw(" "),
        Span::styled(
            fold_chip.to_owned(),
            semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" ─╮", border),
    ])
}

fn crew_agent_progress(entry: Option<&crate::tui::subagent_view::SubagentEntry>) -> String {
    let Some(e) = entry else {
        return "Starting…".to_owned();
    };
    match e.phase {
        p if p.is_active() => {
            let base = format_subagent_activity_summary(&e.summary);
            let mut t = if base.is_empty() {
                "Working…".into()
            } else {
                base
            };
            if e.tool_calls > 0 {
                let s = if e.tool_calls == 1 { "" } else { "s" };
                t.push_str(&format!(" · {} tool{s}", e.tool_calls));
            }
            t
        }
        SubagentPhase::Completed => e
            .conclusion
            .as_deref()
            .and_then(|c| c.lines().find(|l| !l.trim().is_empty()))
            .map_or_else(
                || format_subagent_activity_summary(&e.summary),
                |l| l.trim().to_owned(),
            ),
        _ => e
            .diagnostic
            .as_deref()
            .unwrap_or(&e.summary)
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .to_owned(),
    }
}

fn crew_agent_row(
    state: &TuiState,
    agent_id: &str,
    inner_w: usize,
    border: Style,
    clock: MotionClock,
) -> TranscriptRow {
    let entry = state.subagent_by_id(agent_id);
    let phase = entry.map_or(SubagentPhase::Starting, |e| e.phase);
    let label = entry.map_or(agent_id, |e| e.display_label());
    let elapsed = entry
        .filter(|e| e.elapsed_ms > 0)
        .map(|e| format_elapsed_ms(e.elapsed_ms, false));
    let show_open = inner_w >= 40;
    let right_w = elapsed.as_deref().map_or(0, UnicodeWidthStr::width)
        + usize::from(show_open) * 7
        + usize::from(elapsed.is_some() && show_open);
    let left_budget = inner_w
        .saturating_sub(if right_w > 0 { right_w + 2 } else { 0 })
        .max(6);
    let progress = crew_agent_progress(entry);

    let styled = |text: String, color| Span::styled(text, semantic_style(state, color));
    let mut spans = vec![
        Span::styled(
            format!(" {} ", phase.glyph(clock)),
            semantic_style(state, phase.color()).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            truncate_columns(label, left_budget.min(20)),
            semantic_style(state, SemanticColor::Heading).add_modifier(Modifier::BOLD),
        ),
    ];
    let mut used: usize = spans.iter().map(Span::width).sum();
    if let Some(model) = entry
        .and_then(|e| e.model.as_deref())
        .map(compact_model_label)
        && left_budget > used + 12
    {
        let tag = truncate_columns(
            &format!(" · {model}"),
            left_budget.saturating_sub(used).min(18),
        );
        used += tag.width();
        spans.push(styled(tag, SemanticColor::Muted));
    }
    if let Some(entry) = entry
        && let Some(badge) = entry.descendants.badge_label()
        && left_budget > used + 4
    {
        let fitted = truncate_columns(&badge, left_budget.saturating_sub(used + 1));
        used += 1 + fitted.width();
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            fitted,
            semantic_style(state, entry.descendants.badge_color()).add_modifier(Modifier::BOLD),
        ));
    }
    if left_budget > used + 4 && !progress.is_empty() {
        let color = match phase {
            SubagentPhase::Failed => SemanticColor::Error,
            SubagentPhase::Cancelled | SubagentPhase::Blocked => SemanticColor::Warning,
            _ => SemanticColor::TextSecondary,
        };
        let fitted = truncate_columns(&progress, left_budget.saturating_sub(used + 2));
        used += 2 + fitted.width();
        spans.extend([Span::raw("  "), styled(fitted, color)]);
    }
    if entry.is_some_and(crate::tui::subagent_view::SubagentEntry::has_active_work) {
        spans = motion::flow_running_spans(
            spans,
            state.theme(),
            state.theme().color(SemanticColor::Muted),
            clock,
            state.animations_enabled(),
        );
    }
    let gap = inner_w.saturating_sub(used + right_w);
    if gap > 0 {
        spans.push(Span::raw(" ".repeat(gap)));
    }
    if let Some(el) = elapsed {
        spans.push(styled(el, SemanticColor::Muted));
        if show_open {
            spans.push(Span::raw(" "));
        }
    }
    if show_open {
        let mut chip = semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD);
        if let Some(bg) = state.theme().bg_color(SemanticColor::ChipBackground) {
            chip = chip.bg(bg);
        }
        spans.push(Span::styled("[Open▸]", chip));
    }
    bordered_row(border, spans, inner_w)
}

pub(super) fn subagent_crew_hit(
    state: &TuiState,
    content: Rect,
    timeline: &TimelineLayoutSnapshot,
    scroll: usize,
    position: Position,
) -> Option<SubagentCrewHit> {
    let row = scroll.saturating_add(usize::from(position.y.saturating_sub(content.y)));
    let index = timeline.item_at_visual(row)?;
    let (start, end) = timeline.item_content_visual_range(index)?;
    let TimelineItem::SubagentCrew(crew) = state.timeline().get(index)? else {
        return None;
    };
    if !(start..end).contains(&row) {
        return None;
    }
    let local = row - start;
    if local == 0 {
        Some(SubagentCrewHit::ToggleFold(index))
    } else {
        (!crew.collapsed)
            .then(|| crew.agent_ids.get(local - 1).cloned())
            .flatten()
            .map(SubagentCrewHit::InspectAgent)
    }
}

/// Formats neutral runtime `activity.rs` summaries into TUI display copy.
pub(crate) fn format_subagent_activity_summary(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("batch: ") {
        return rest.strip_suffix(" tools").map_or_else(
            || format!("Running {rest}"),
            |n| format!("{n} parallel tools"),
        );
    }
    if let Some(rest) = trimmed.strip_prefix("tool: ") {
        let (tool, target) = rest.split_once(' ').map_or((rest, None), |(n, t)| {
            (n.trim(), Some(t.trim()).filter(|s| !s.is_empty()))
        });
        let short = target.map(|t| {
            t.rsplit(['/', '\\'])
                .find(|s| !s.is_empty() && *s != "…")
                .unwrap_or(t)
        });
        let fmt = |verb, fallback: &str, v: Option<&str>| {
            v.map_or_else(|| fallback.to_owned(), |s| format!("{verb} {s}"))
        };
        return match tool {
            "read_file" | "read_plan" => fmt("Reading", "Reading file", short),
            "apply_patch" => fmt("Patching", "Applying patch", short),
            "run_process" => fmt("Running", "Running command", target),
            "mcp_search" | "grep" | "glob" | "search_files" | "web_search" => {
                fmt("Searching", "Searching", target)
            }
            "mcp_call" => fmt("MCP", "Calling MCP", target),
            "spawn_subagents" => "Delegating subagents".into(),
            "wait_subagents" => "Waiting on subagents".into(),
            "update_todos" => "Updating checklist".into(),
            "write_plan" => "Writing plan".into(),
            other => fmt(other, other, short),
        };
    }
    match trimmed {
        "" => String::new(),
        "working" => "Thinking…".into(),
        "starting" => "Starting…".into(),
        "waiting for input" => "Waiting for input".into(),
        "plan saved" => "Saved plan".into(),
        other => other.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::{subagent_crew_lines, subagent_crew_width_profile};
    use crate::tui::{
        keymap::Keymap,
        state::{SubagentCrewNotice, SubagentCrewView, SubagentUpdate, TimelineItem, TuiState},
        subagent_view::SubagentPhase,
        theme::{SemanticColor, TuiTheme},
    };

    fn crew_test_state() -> TuiState {
        TuiState::new(
            "/repo".into(),
            "gpt-test".to_owned(),
            Keymap::default(),
            TuiTheme::default(),
        )
        .with_animations(false)
    }

    #[test]
    fn width_profile_always_matches_rendered_rows_across_notice_and_settlement_states() {
        let mut state = crew_test_state();
        let crew_idx = state.timeline().len();
        state.push_timeline_item(TimelineItem::SubagentCrew(SubagentCrewView {
            agent_ids: Vec::new(),
            pending_labels: vec!["worker-1".to_owned(), "worker-2".to_owned()],
            notice: None,
            collapsed: false,
        }));

        let assert_layout_matches = |state: &TuiState, idx: usize| {
            let TimelineItem::SubagentCrew(crew) = &state.timeline()[idx] else {
                panic!("expected SubagentCrew");
            };
            let profile = subagent_crew_width_profile(crew);
            for width in [32u16, 80, 120] {
                let estimated = profile.estimate_content_height(width, state.max_reading_width());
                let rendered = subagent_crew_lines(state, crew, width).len();
                assert_eq!(
                    estimated, rendered,
                    "width_profile estimate must equal rendered row count at width {width} for {crew:?}"
                );
            }
        };

        // Pending spawn placeholders before any agent attaches.
        assert_layout_matches(&state, crew_idx);

        // Partial attach: 1 agent attached while 2 pending_labels remain.
        state.mutate_timeline_item(crew_idx, |slot| {
            let TimelineItem::SubagentCrew(crew) = slot else {
                return false;
            };
            crew.agent_ids.push("agent-1".to_owned());
            true
        });
        state.bind_or_insert_crew_subagent(
            crew_idx,
            SubagentUpdate::new("agent-1", "task-1", SubagentPhase::Running, "working"),
        );
        assert_layout_matches(&state, crew_idx);

        // Full attach + transient Info notice -> muted style, no `! ` prefix, +1 row.
        state.mutate_timeline_item(crew_idx, |slot| {
            let TimelineItem::SubagentCrew(crew) = slot else {
                return false;
            };
            crew.agent_ids.push("agent-2".to_owned());
            crew.pending_labels.clear();
            crew.notice = SubagentCrewNotice::info("Continuing in background (2 running)");
            true
        });
        state.bind_or_insert_crew_subagent(
            crew_idx,
            SubagentUpdate::new("agent-2", "task-2", SubagentPhase::Running, "working"),
        );
        assert_layout_matches(&state, crew_idx);
        let TimelineItem::SubagentCrew(crew) = &state.timeline()[crew_idx] else {
            panic!("expected SubagentCrew");
        };
        let info_rows = subagent_crew_lines(&state, crew, 80);
        let info_notice_spans = &info_rows[info_rows.len() - 2].display.spans;
        let info_span = info_notice_spans
            .iter()
            .find(|s| s.content.contains("Continuing in background (2 running)"))
            .expect("muted info notice row");
        assert!(!info_span.content.starts_with("! "));
        assert_eq!(
            info_span.style.fg,
            state.theme().color(SemanticColor::Muted)
        );

        // Collapsed with notice -> 1 row.
        state.toggle_command_expanded(crew_idx);
        assert_layout_matches(&state, crew_idx);
        state.toggle_command_expanded(crew_idx);

        // Settling all agents auto-clears transient Info notice and shrinks height by 1.
        state.upsert_subagent(SubagentUpdate::new(
            "agent-1",
            "task-1",
            SubagentPhase::Completed,
            "done",
        ));
        state.upsert_subagent(SubagentUpdate::new(
            "agent-2",
            "task-2",
            SubagentPhase::Completed,
            "done",
        ));
        let TimelineItem::SubagentCrew(crew) = &state.timeline()[crew_idx] else {
            panic!("expected SubagentCrew");
        };
        assert_eq!(crew.notice, None);
        assert_layout_matches(&state, crew_idx);

        // Real Warning notice -> yellow Warning style with `! ` prefix, +1 row.
        state.mutate_timeline_item(crew_idx, |slot| {
            let TimelineItem::SubagentCrew(crew) = slot else {
                return false;
            };
            crew.notice = SubagentCrewNotice::warning("1 rejected: max concurrency");
            true
        });
        assert_layout_matches(&state, crew_idx);
        let TimelineItem::SubagentCrew(crew) = &state.timeline()[crew_idx] else {
            panic!("expected SubagentCrew");
        };
        let warn_rows = subagent_crew_lines(&state, crew, 80);
        let warn_span = warn_rows[warn_rows.len() - 2]
            .display
            .spans
            .iter()
            .find(|s| s.content.contains("! 1 rejected: max concurrency"))
            .expect("warning notice row");
        assert_eq!(
            warn_span.style.fg,
            state.theme().color(SemanticColor::Warning)
        );
    }
}
