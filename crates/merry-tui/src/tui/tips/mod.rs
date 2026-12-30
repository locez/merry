//! Pure in-memory Tips catalog, Fisher-Yates deck shuffler, and welcome/status renderers.
//!
//! Zero disk persistence and zero idle timers: automatic tips piggyback on
//! active-run ticks and turn-settlement boundaries.

#[cfg(test)]
mod tests;

use crate::tui::{
    keymap::{KeyAction as K, Keymap},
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
use std::{
    collections::hash_map::RandomState,
    hash::{BuildHasher, Hasher},
    time::{Duration, Instant},
};
use unicode_width::UnicodeWidthStr;

pub(crate) const TIP_COOLDOWN: Duration = Duration::from_secs(300);
pub(crate) const LONG_WAIT_THRESHOLD: Duration = Duration::from_secs(6);
pub(crate) const QUIET_STREAM_THRESHOLD: Duration = Duration::from_secs(3);
const SPARK: &str = "✦ ";
const WELCOME_INDENT: usize = 9; // "  ✦ Tip  "
const CATEGORIES: &[&str] = &[
    "Navigation",
    "Input",
    "Workflow",
    "Session",
    "Customization",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TipGate {
    Any,
    Key(K),
    Skills,
    ServiceTier,
    MultiProvider,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct TipEligibility {
    pub(crate) has_skills: bool,
    pub(crate) has_service_tier: bool,
    pub(crate) has_multiple_providers: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TipEntry {
    pub(crate) category: &'static str,
    pub(crate) gate: TipGate,
    pub(crate) full: &'static str,
    pub(crate) short: &'static str,
}

macro_rules! tip_entries {
    ($( $(#[$m:meta])* $c:literal : $g:expr => $f:literal | $s:literal ; )*) => {
        &[$( $(#[$m])* TipEntry { category: $c, gate: $g, full: $f, short: $s }, )*]
    };
}

use TipGate as G;

/// Curated pure-English tips (`full` <= 48 cols, `short` <= 25 cols, backticks mark highlights).
pub(crate) const TIP_CATALOG: &[TipEntry] = tip_entries! {
    "Navigation": G::Key(K::OpenCommandPanel) => "Press `{key}` to search commands & settings" | "`{key}` command palette";
    "Navigation": G::Key(K::OpenCommandDetails) => "Press `{key}` to inspect full command output" | "`{key}` views cmd output";
    "Navigation": G::Key(K::ReviewPreviousUserInput) => "Press `{key}` to jump to previous user prompts" | "`{key}` previous prompt";
    "Navigation": G::Key(K::JumpToLatestResponse) => "Press `{key}` to jump to the latest reply top" | "`{key}` latest reply top";
    #[cfg(feature = "web")]
    "Navigation": G::Key(K::OpenSessionInBrowser) => "Press `{key}` or `/web` to view in browser" | "`/web` opens trajectory";
    "Input": G::Any => "Type `/` to fuzzy-search commands (e.g. `/cr`)" | "Type `/` for fuzzy commands";
    "Input": G::Any => "Type `@` to fuzzy-mention files or directories" | "Type `@` to mention files";
    "Input": G::Any => "Prefix `!cmd` to run shell & stage its output" | "`!cmd` runs shell inline";
    "Input": G::Key(K::InsertNewline) => "Press `Shift+Enter` or `{key}` for a newline" | "`{key}` inserts a newline";
    "Input": G::Key(K::PasteImage) => "Press `{key}` to paste clipboard images" | "`{key}` pastes images";
    "Input": G::Key(K::HistorySearch) => "Press `{key}` to fuzzy-search prompt history" | "`{key}` searches history";
    "Input": G::Key(K::FocusPendingDock) => "Press `{key}` to edit or drop queued messages" | "`{key}` edits the queue";
    "Workflow": G::Key(K::ToggleComment) => "Press `{key}` to annotate replies with notes" | "`{key}` adds reply notes";
    "Workflow": G::Key(K::TogglePlan) => "Press `{key}` or `/plan` to toggle Plan Mode" | "`/plan` toggles Plan Mode";
    "Workflow": G::Any => "Run `/code-review` or `/security-review` on diffs" | "`/code-review` audits diffs";
    "Workflow": G::Any => "Run `/expand` or `/orchestrate` for big tasks" | "`/expand` sharpens prompts";
    "Workflow": G::Skills => "Run `/skills` or type `$` to insert a skill" | "Type `$` to insert a skill";
    "Session": G::Any => "Run `/compact [focus]` to trim older context" | "`/compact` trims context";
    "Session": G::Any => "Run `/handoff [focus]` to continue fresh" | "`/handoff` starts fresh";
    "Session": G::Any => "Run `/resume` to search & switch past sessions" | "`/resume` switches sessions";
    "Session": G::Any => "Press `Tab` in `/resume` to toggle all dirs" | "`Tab` in `/resume`: all dirs";
    "Session": G::Any => "Run `/rename <title>` to name this session" | "`/rename` titles session";
    "Session": G::Any => "Run `/copy` to copy the latest assistant reply" | "`/copy` copies last reply";
    "Customization": G::Any => "Click model in header or run `/model` to switch" | "`/model` switches models";
    "Customization": G::Any => "Run `/reasoning [effort]` to adjust thinking" | "`/reasoning` tunes effort";
    "Customization": G::ServiceTier => "Run `/tier` to switch provider speed or tier" | "`/tier` switches speed tier";
    "Customization": G::MultiProvider => "Press `Tab` in `/model` to filter by provider" | "`Tab` in `/model` filters";
    "Customization": G::Any => "Run `/settings` to customize themes & shortcuts" | "`/settings` tunes theme";
};

pub(crate) fn split_tip_tokens(text: &str) -> impl Iterator<Item = (&str, bool)> {
    text.split('`')
        .enumerate()
        .filter(|(_, p)| !p.is_empty())
        .map(|(i, p)| (p, i % 2 == 1))
}

pub(crate) fn tip_display_width(text: &str) -> usize {
    split_tip_tokens(text).map(|(p, _)| p.width()).sum()
}

pub(crate) fn resolve_tip(
    e: &TipEntry,
    km: &Keymap,
    el: TipEligibility,
) -> Option<(String, String)> {
    let key = match e.gate {
        G::Any => None,
        G::Key(a) => Some(km.binding_label_for(a)?),
        G::Skills if el.has_skills => None,
        G::ServiceTier if el.has_service_tier => None,
        G::MultiProvider if el.has_multiple_providers => None,
        _ => return None,
    };
    let fill = |t: &str| {
        key.as_deref()
            .map_or_else(|| t.into(), |k| t.replace("{key}", k))
    };
    Some((fill(e.full), fill(e.short)))
}

pub(crate) fn resolve_tip_at(
    i: usize,
    km: &Keymap,
    el: TipEligibility,
) -> Option<(String, String)> {
    resolve_tip(TIP_CATALOG.get(i)?, km, el)
}

pub(crate) fn format_tips_reference(km: &Keymap, el: TipEligibility, on: bool) -> String {
    let mut sections = Vec::new();
    for &cat in CATEGORIES {
        let mut items: Vec<_> = TIP_CATALOG
            .iter()
            .filter(|e| e.category == cat)
            .filter_map(|e| resolve_tip(e, km, el).map(|(f, _)| format!("- {f}")))
            .collect();
        if !items.is_empty() {
            items.insert(0, format!("**{cat}**"));
            sections.push(items.join("\n"));
        }
    }
    sections.push(if on {
        "Auto tips: on · `/tips next` to cycle · `/tips off` to hide (or Settings → Interaction → Tips)".into()
    } else {
        "Auto tips: off · `/tips on` to enable (or Settings → Interaction → Tips)".into()
    });
    sections.join("\n\n")
}

/// Pure in-memory non-repeating tip deck and cadence state for one TUI session.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct TipSessionState {
    rng_state: u64,
    pub(crate) deck: Vec<usize>,
    pub(crate) last_eligible_count: usize,
    pub(crate) last_shown: Option<usize>,
    pub(crate) welcome_tip: Option<usize>,
    pub(crate) active_tip: Option<usize>,
    pub(crate) last_auto_shown_at: Option<Instant>,
    pub(crate) last_assistant_delta_at: Option<Instant>,
    pub(crate) wait_tip_triggered_for_run: bool,
    pub(crate) run_negative_outcome: bool,
}

impl TipSessionState {
    pub(crate) fn from_entropy() -> Self {
        Self::new_seeded(RandomState::new().build_hasher().finish())
    }

    pub(crate) fn new_seeded(seed: u64) -> Self {
        Self {
            rng_state: seed.max(1),
            ..Self::default()
        }
    }

    pub(crate) fn reset_run(&mut self, clear_tip: bool, negative: bool) {
        self.run_negative_outcome = negative;
        self.wait_tip_triggered_for_run = false;
        self.last_assistant_delta_at = None;
        if clear_tip {
            self.active_tip = None;
        }
    }

    /// Draws the next non-repeating eligible tip fitting `max_w` (refilling via Fisher-Yates).
    pub(crate) fn draw_next(
        &mut self,
        km: &Keymap,
        el: TipEligibility,
        max_w: Option<usize>,
    ) -> Option<usize> {
        if max_w == Some(0) {
            return None;
        }
        let fits = |i| {
            resolve_tip_at(i, km, el).is_some_and(|(f, s)| {
                max_w.is_none_or(|b| tip_display_width(&f) <= b || tip_display_width(&s) <= b)
            })
        };
        let pick = |d: &[usize], prev| {
            d.iter()
                .rposition(|&i| Some(i) != prev && fits(i))
                .or_else(|| d.iter().rposition(|&i| fits(i)))
        };
        self.deck.retain(|&i| resolve_tip_at(i, km, el).is_some());
        let pos = match pick(&self.deck, self.last_shown) {
            Some(p) => p,
            None => {
                let mut pool: Vec<_> = (0..TIP_CATALOG.len())
                    .filter(|&i| resolve_tip_at(i, km, el).is_some())
                    .collect();
                if !pool.iter().copied().any(fits) {
                    return None;
                }
                for i in (1..pool.len()).rev() {
                    let mut x = self.rng_state;
                    x ^= x >> 12;
                    x ^= x << 25;
                    x ^= x >> 27;
                    self.rng_state = x;
                    let j = (x.wrapping_mul(0x2545_F491_4F6C_DD1D) as usize) % (i + 1);
                    pool.swap(i, j);
                }
                if pool.len() > 1 && pool.last().copied() == self.last_shown {
                    let last = pool.len() - 1;
                    pool.swap(0, last);
                }
                self.deck = pool;
                pick(&self.deck, self.last_shown)?
            }
        };
        let picked = self.deck.remove(pos);
        self.last_shown = Some(picked);
        Some(picked)
    }
}

fn chrome(free: usize) -> Option<(&'static str, &'static str, usize)> {
    let (lead, prefix) = match free {
        48.. => ("   ", "Tip: "),
        36..=47 => ("  ", "Tip: "),
        26..=35 => ("  ", ""),
        _ => return None,
    };
    let budget = free.checked_sub(lead.len() + SPARK.width() + prefix.len() + 2)?;
    Some((lead, prefix, budget))
}

pub(crate) fn status_tip_body_budget(free: usize) -> usize {
    chrome(free).map_or(0, |(_, _, b)| b)
}

/// Computes Style 2 status-bar tip `(spans, hit_rect)` strictly inside the middle gap.
pub(crate) fn layout_status_tip(
    state: &TuiState,
    region: Rect,
    left_used: usize,
    chip_start: usize,
    bg: Style,
) -> Option<(Vec<Span<'static>>, Rect)> {
    if region.is_empty() || !state.can_render_status_tip() {
        return None;
    }
    let (full, short) = state.tip_resolved(true)?;
    let (lead, prefix, budget) = chrome(chip_start.saturating_sub(left_used))?;
    let (copy, copy_w) = [&full, &short]
        .into_iter()
        .map(|c| (c.as_str(), tip_display_width(c)))
        .find(|&(_, w)| w <= budget)?;
    let spark = semantic_style(state, SemanticColor::ToolKeyword).patch(bg);
    let muted = semantic_style(state, SemanticColor::Muted).patch(bg);
    let tok = semantic_style(state, SemanticColor::TextSecondary).add_modifier(Modifier::BOLD);
    let token = tok.patch(bg);
    let mut spans = vec![Span::styled(lead, bg), Span::styled(SPARK, spark)];
    if !prefix.is_empty() {
        spans.push(Span::styled(prefix, muted));
    }
    for (p, code) in split_tip_tokens(copy) {
        spans.push(Span::styled(p.to_owned(), if code { token } else { muted }));
    }
    let dx = u16::try_from(left_used + lead.len()).ok()?;
    let w = u16::try_from(SPARK.width() + prefix.len() + copy_w).ok()?;
    Some((
        spans,
        Rect::new(region.x.saturating_add(dx), region.y, w, 1),
    ))
}

/// Renders the Welcome-canvas editorial tip (`  ✦ Tip  ...   /tips`) beneath the bow divider.
pub(crate) fn welcome_tip_lines(
    state: &TuiState,
    w: u16,
    h: u16,
    used: usize,
) -> Vec<Line<'static>> {
    let rem = usize::from(h).saturating_sub(used);
    let cap = state.max_reading_width();
    let width = usize::from(if cap == 0 { w } else { w.min(cap) });
    let max_rows = rem.saturating_sub(usize::from(rem >= 2));
    if !state.show_tips() || w < 24 || h <= 6 || width <= WELCOME_INDENT + 12 || max_rows == 0 {
        return Vec::new();
    }
    let Some((full, short)) = state.tip_resolved(false) else {
        return Vec::new();
    };
    let body = semantic_style(state, SemanticColor::TextSecondary);
    let code = inline_code_style(state, body);
    let hint = semantic_style(state, SemanticColor::Muted);
    let avail = u16::try_from(width - WELCOME_INDENT).unwrap_or(1);
    let wrap = |copy: &str, cue: &str| {
        let mut parts = Vec::new();
        for (p, c) in split_tip_tokens(copy) {
            let txt = if c {
                inline_code_text(state, p)
            } else {
                p.into()
            };
            parts.push(StyledTextPart::new(txt, if c { code } else { body }, c));
        }
        if !cue.is_empty() {
            parts.push(StyledTextPart::new(cue.into(), hint, true));
        }
        wrap_styled_parts(parts, avail)
    };
    let fit = |c, q, lim| Some(wrap(c, q)).filter(|l| l.len() <= lim);
    let Some(lines) = fit(&full, "   /tips", 1).or_else(|| match max_rows {
        1 => fit(&short, "   /tips", 1).or_else(|| fit(&short, "", 1)),
        n => fit(&full, "  (/tips)", n),
    }) else {
        return Vec::new();
    };
    let tip = semantic_style(state, SemanticColor::ToolKeyword).add_modifier(Modifier::BOLD);
    let mut lead = vec![
        Span::raw("  "),
        Span::styled(SPARK, semantic_style(state, SemanticColor::Focus)),
        Span::styled("Tip  ", tip),
    ];
    let pad = Span::raw(" ".repeat(WELCOME_INDENT));
    let mut out = Vec::new();
    if rem >= 2 {
        out.push(Line::default());
    }
    for l in lines {
        let mut spans = std::mem::replace(&mut lead, vec![pad.clone()]);
        spans.extend(l.spans);
        out.push(Line::from(spans));
    }
    out
}
