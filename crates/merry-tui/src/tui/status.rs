use crate::config::HeaderItemKind;
use crate::tui::theme::SemanticColor;
use merry::events::{ContextWindowSource, SessionUsage};
use std::ffi::OsStr;
use std::path::{Component, Path};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub(crate) const HEADER_BRAND_MARK: &str = crate::tui::glyphs::BRAND_PAW;
/// Upper bound on the width reserved for the workspace label before the model
/// segment claims the remaining header space; sized to cover typical
/// fish-style abbreviated paths such as `~/W/merry`.
const MIN_WORKSPACE_WIDTH: usize = 10;
const MIN_TOPIC_WIDTH: usize = 6;
pub(crate) const MAX_TOPIC_WIDTH: usize = 28;

/// A styled segment produced for the configurable top header bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeaderSegment {
    pub(crate) kind: HeaderItemKind,
    pub(crate) text: String,
    pub(crate) color: SemanticColor,
    pub(crate) bold: bool,
    pub(crate) underlined: bool,
    pub(crate) dim: bool,
}

/// Resolved header bar layout shared by both rendering and click hit-testing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeaderLayout {
    pub(crate) left_pad: u16,
    /// Workspace, topic, and model segments drawn after the brand mark with
    /// two-space gaps.
    pub(crate) segments: Vec<HeaderSegment>,
    /// Usage group pinned to the right inner edge; empty when there is nothing
    /// to show.
    pub(crate) telemetry: Vec<HeaderSegment>,
    /// Spaces between the brand mark or last segment and `telemetry` (at least
    /// two); zero when `telemetry` is empty.
    pub(crate) telemetry_gap: usize,
    pub(crate) model_range: Option<(u16, u16)>,
    pub(crate) reasoning_range: Option<(u16, u16)>,
}

/// Inputs used to resolve the top header bar segments and clickable model range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HeaderInputs<'a> {
    pub(crate) workspace: &'a Path,
    /// User home directory used to collapse the workspace path to a
    /// fish-style `~`-prefixed abbreviation on narrow widths.
    pub(crate) home: Option<&'a Path>,
    pub(crate) topic: Option<&'a str>,
    pub(crate) model: &'a str,
    pub(crate) reasoning_effort: Option<&'a str>,
    pub(crate) usage: Option<&'a SessionUsage>,
    /// Effective context window resolved for the session's model; shown until
    /// usage reports one or when usage carries no window snapshot.
    pub(crate) context_window_tokens: Option<u64>,
    /// Label of the last measurable throughput sample; absent until one exists.
    pub(crate) rate: Option<&'a str>,
    pub(crate) active_run: bool,
    pub(crate) configured_items: &'a [HeaderItemKind],
}

/// Builds the top header layout from `state` so rendering and pointer hit-testing
/// always compute identical segments and model bounds.
pub(crate) fn build_header_layout_for_state(
    state: &crate::tui::state::TuiState,
    width: u16,
) -> HeaderLayout {
    let model = state.model_display_label();
    let rate = state.output_rate().measured_label();
    build_header_layout(
        HeaderInputs {
            workspace: state.workspace_root(),
            home: state.home_dir(),
            topic: state.session_topic(),
            model: &model,
            reasoning_effort: state.reasoning_effort_label(),
            usage: state.usage(),
            context_window_tokens: state.context_window_tokens(),
            rate: rate.as_deref(),
            active_run: state.is_active_run(),
            configured_items: state.header_items(),
        },
        width,
    )
}

/// Builds the configurable header segments with semantic coloring and graceful
/// narrow-width degradation while tracking the exact clickable model range.
pub(crate) fn build_header_layout(inputs: HeaderInputs<'_>, width: u16) -> HeaderLayout {
    let HeaderInputs {
        workspace,
        home,
        topic,
        model,
        reasoning_effort,
        usage,
        context_window_tokens,
        rate,
        active_run,
        configured_items,
    } = inputs;
    let total_width = usize::from(width);
    let outer_pad = if width >= 80 {
        2usize
    } else if width >= 24 {
        1usize
    } else {
        0usize
    };
    let inner_width = total_width.saturating_sub(outer_pad.saturating_mul(2));
    let brand_width = display_width(HEADER_BRAND_MARK);

    let items = if configured_items.is_empty() {
        &HeaderItemKind::DEFAULT_ITEMS[..]
    } else {
        configured_items
    };

    let want_workspace = items.contains(&HeaderItemKind::Workspace);
    let topic_raw = topic.map(str::trim).filter(|value| !value.is_empty());
    let want_topic = items.contains(&HeaderItemKind::Topic) && topic_raw.is_some();
    let want_model = items.contains(&HeaderItemKind::Model);
    let telemetry_kinds: Vec<HeaderItemKind> = items
        .iter()
        .copied()
        .filter(|kind| {
            matches!(
                kind,
                HeaderItemKind::Context
                    | HeaderItemKind::Cache
                    | HeaderItemKind::Rate
                    | HeaderItemKind::Tokens
            )
        })
        .collect();

    let workspace_labels = want_workspace.then(|| {
        let raw = format_collapsed_workspace(workspace, home, false);
        // The fish-style abbreviated form is the compact fallback on narrow
        // widths; reserve room for it before the model claims the rest.
        let abbrev = abbreviate_workspace(workspace, home);
        (raw, abbrev)
    });
    let min_ws = workspace_labels.as_ref().map_or(0, |(_, abbrev)| {
        display_width(abbrev).min(MIN_WORKSPACE_WIDTH)
    });
    let desired_topic = topic_raw
        .filter(|_| want_topic)
        .map_or(0, |value| display_width(value).min(MAX_TOPIC_WIDTH));
    let min_topic = desired_topic.min(MIN_TOPIC_WIDTH);
    let model_width = if want_model { display_width(model) } else { 0 };

    // Build candidate telemetry segments in configured order, then drop lower-priority
    // segments on narrow widths so context pressure is always preserved first.
    let mut telemetry_segments = build_telemetry_segments(
        usage,
        context_window_tokens,
        rate,
        active_run,
        &telemetry_kinds,
    );
    let fixed_left = brand_width
        + if want_workspace { 2 + min_ws } else { 0 }
        + if want_topic { 2 + min_topic } else { 0 }
        + if want_model { 2 + model_width } else { 0 };

    while telemetry_segments.len() > 1
        && fixed_left + 2 + telemetry_display_width(&telemetry_segments) > inner_width
    {
        // Drop lowest priority telemetry first: Tokens -> Rate -> Cache -> Context.
        if let Some(pos) = telemetry_segments
            .iter()
            .rposition(|seg| seg.kind == HeaderItemKind::Tokens)
            .or_else(|| {
                telemetry_segments
                    .iter()
                    .rposition(|seg| seg.kind == HeaderItemKind::Rate)
            })
            .or_else(|| {
                telemetry_segments
                    .iter()
                    .rposition(|seg| seg.kind == HeaderItemKind::Cache)
            })
        {
            telemetry_segments.remove(pos);
        } else {
            telemetry_segments.pop();
        }
    }

    let telemetry_width = if telemetry_segments.is_empty() {
        0
    } else {
        2 + telemetry_display_width(&telemetry_segments)
    };
    let mut remaining_left = inner_width
        .saturating_sub(brand_width)
        .saturating_sub(telemetry_width);

    let mut segments = Vec::new();
    let mut cursor_x = outer_pad + brand_width;
    let mut model_range = None;

    // Allocate Topic budget only when it fits comfortably alongside Workspace and Model.
    let topic_text = if let Some(raw_topic) = topic_raw.filter(|_| want_topic) {
        let min_ws_need = if want_workspace { 2 + min_ws } else { 0 };
        let min_model_need = if want_model {
            2 + model_width.min(12)
        } else {
            0
        };
        let available_for_topic = remaining_left
            .saturating_sub(min_ws_need + min_model_need)
            .saturating_sub(2);
        if available_for_topic >= 4 {
            let budget = available_for_topic.min(desired_topic);
            let fitted = truncate_end(raw_topic, budget);
            if !fitted.is_empty() {
                remaining_left = remaining_left.saturating_sub(2 + display_width(&fitted));
                Some(fitted)
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    let (ws_text, model_text) = match (workspace_labels.as_ref(), want_model) {
        (Some((workspace_raw, workspace_abbrev)), true) => {
            let budget = remaining_left.saturating_sub(4);
            let reserved_ws = budget.min(min_ws);
            let model_budget = budget.saturating_sub(reserved_ws).min(model_width);
            let fitted_model = compact_middle(model, model_budget);
            let ws_budget = budget.saturating_sub(display_width(&fitted_model));
            let fitted_ws = fit_workspace(workspace_raw, workspace_abbrev, ws_budget);
            (Some(fitted_ws), Some(fitted_model))
        }
        (Some((workspace_raw, workspace_abbrev)), false) => {
            let budget = remaining_left.saturating_sub(2);
            (
                Some(fit_workspace(workspace_raw, workspace_abbrev, budget)),
                None,
            )
        }
        (None, true) => {
            let budget = remaining_left.saturating_sub(2);
            (None, Some(compact_middle(model, budget)))
        }
        (None, false) => (None, None),
    };

    if let Some(ws) = ws_text
        && !ws.is_empty()
    {
        cursor_x += 2;
        cursor_x += display_width(&ws);
        segments.push(HeaderSegment {
            kind: HeaderItemKind::Workspace,
            text: ws,
            color: SemanticColor::Command,
            bold: false,
            underlined: false,
            dim: false,
        });
    }

    if let Some(topic_str) = topic_text
        && !topic_str.is_empty()
    {
        cursor_x += 2;
        cursor_x += display_width(&topic_str);
        segments.push(HeaderSegment {
            kind: HeaderItemKind::Topic,
            text: topic_str,
            color: SemanticColor::Heading,
            bold: false,
            underlined: false,
            dim: false,
        });
    }

    let mut reasoning_range = None;
    if let Some(model_str) = model_text
        && !model_str.is_empty()
    {
        cursor_x += 2;
        let start = u16::try_from(cursor_x).unwrap_or(u16::MAX);
        let w = u16::try_from(display_width(&model_str)).unwrap_or(0);
        cursor_x += usize::from(w);
        if w > 0 {
            if let Some(effort) = reasoning_effort.filter(|e| !e.is_empty())
                && let Some(model_only) = model_str.strip_suffix(&format!(" {effort}"))
                && !model_only.is_empty()
            {
                let model_w = u16::try_from(display_width(model_only)).unwrap_or(0);
                let effort_w = u16::try_from(display_width(effort)).unwrap_or(0);
                model_range = Some((start, model_w));
                reasoning_range = Some((start.saturating_add(model_w).saturating_add(1), effort_w));
            } else {
                model_range = Some((start, w));
            }
        }
        segments.push(HeaderSegment {
            kind: HeaderItemKind::Model,
            text: model_str,
            color: SemanticColor::ToolKeyword,
            bold: true,
            underlined: true,
            dim: false,
        });
    }

    // Telemetry is right-aligned to the inner header edge; the usual two-space
    // separator doubles as the minimum gap from the left-hand segments.
    let telemetry_gap = if telemetry_segments.is_empty() {
        0
    } else {
        total_width
            .saturating_sub(outer_pad)
            .saturating_sub(telemetry_display_width(&telemetry_segments))
            .saturating_sub(cursor_x)
            .max(2)
    };

    HeaderLayout {
        left_pad: u16::try_from(outer_pad).unwrap_or(0),
        segments,
        telemetry: telemetry_segments,
        telemetry_gap,
        model_range,
        reasoning_range,
    }
}

fn truncate_end(value: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if display_width(value) <= max_width {
        return value.to_owned();
    }
    if max_width == 1 {
        return "…".to_owned();
    }
    let mut out = String::new();
    let mut used = 0usize;
    let target = max_width - 1;
    for ch in value.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > target {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

fn build_telemetry_segments(
    usage: Option<&SessionUsage>,
    context_window_tokens: Option<u64>,
    rate: Option<&str>,
    active_run: bool,
    kinds: &[HeaderItemKind],
) -> Vec<HeaderSegment> {
    // Empty placeholders ("usage -", "- tok/s", cache percentages) carry no
    // information, so a segment only appears once it has something to show.
    let mut segments = Vec::new();
    for &kind in kinds {
        match kind {
            HeaderItemKind::Context => {
                let Some((text, color, dim)) = context_segment(usage, context_window_tokens) else {
                    continue;
                };
                segments.push(HeaderSegment {
                    kind,
                    text,
                    color,
                    bold: matches!(color, SemanticColor::Warning | SemanticColor::Error),
                    underlined: false,
                    dim,
                });
            }
            HeaderItemKind::Cache => {
                let Some(usage) = usage else {
                    continue;
                };
                if let Some((text, percent)) = format_cache_ratio_with_percent(
                    usage.last.input_tokens(),
                    usage.last.cached_input_tokens(),
                ) {
                    let color = if percent >= 60 {
                        SemanticColor::Success
                    } else if percent >= 25 {
                        SemanticColor::TextSecondary
                    } else {
                        SemanticColor::Muted
                    };
                    segments.push(HeaderSegment {
                        kind,
                        text,
                        color,
                        bold: false,
                        underlined: false,
                        dim: false,
                    });
                }
            }
            HeaderItemKind::Rate => {
                // A measured sample shows up as soon as it exists, even before
                // usage arrives; without usage it is dimmed once the run ends.
                if let Some(rate) = rate {
                    segments.push(HeaderSegment {
                        kind,
                        text: rate.to_owned(),
                        color: if active_run {
                            SemanticColor::ToolKeyword
                        } else {
                            SemanticColor::TextSecondary
                        },
                        bold: false,
                        underlined: false,
                        dim: usage.is_none() && !active_run,
                    });
                }
            }
            HeaderItemKind::Tokens => {
                let Some(usage) = usage else {
                    continue;
                };
                let text = format!(
                    "in {} out {} · tot {}",
                    format_token_count(usage.last.input_tokens()),
                    format_token_count(usage.last.output_tokens()),
                    format_token_count(usage.total.total_tokens()),
                );
                segments.push(HeaderSegment {
                    kind,
                    text,
                    color: SemanticColor::Muted,
                    bold: false,
                    underlined: false,
                    dim: false,
                });
            }
            HeaderItemKind::Workspace | HeaderItemKind::Topic | HeaderItemKind::Model => {}
        }
    }
    segments
}

/// The context segment: the usage ratio once a request reports a window, and
/// until then — or when usage carries no window snapshot of its own, as with
/// subagent-only usage — the window the session resolved for the model, dimmed.
/// With usage it is the same text `/status` leads its usage line with, so the
/// two agree on the compaction marker. `None` when there is nothing to show.
fn context_segment(
    usage: Option<&SessionUsage>,
    context_window_tokens: Option<u64>,
) -> Option<(String, SemanticColor, bool)> {
    match usage {
        Some(usage) => {
            let text = format_context_pressure(usage, context_window_tokens);
            (!text.is_empty())
                .then(|| (text, context_pressure_color(usage), usage.context.is_none()))
        }
        None => context_window_tokens.map(|window| {
            (
                format_context_window(window),
                SemanticColor::TextSecondary,
                true,
            )
        }),
    }
}

fn context_pressure_color(usage: &SessionUsage) -> SemanticColor {
    let Some(context) = usage.context else {
        return SemanticColor::TextSecondary;
    };
    if context.effective_window_tokens == 0 {
        return SemanticColor::TextSecondary;
    }
    let percent =
        u128::from(usage.last.input_tokens()) * 100 / u128::from(context.effective_window_tokens);
    if percent >= 90 {
        SemanticColor::Error
    } else if percent >= 70 {
        SemanticColor::Warning
    } else {
        SemanticColor::TextSecondary
    }
}

fn telemetry_display_width(segments: &[HeaderSegment]) -> usize {
    if segments.is_empty() {
        return 0;
    }
    let text_sum: usize = segments.iter().map(|seg| display_width(&seg.text)).sum();
    text_sum + segments.len().saturating_sub(1) * 3 // " · "
}

/// Formats the usage line of the `/status` body: the same context window and
/// throughput the header shows before usage exists, then the full breakdown.
/// `"unknown"` when nothing about the session's usage or window is known yet.
pub(crate) fn format_session_usage_full(
    usage: Option<&SessionUsage>,
    context_window_tokens: Option<u64>,
    rate: Option<&str>,
) -> String {
    // Before the first provider response only the resolved context window and
    // any measured throughput are known; empty placeholders carry no information.
    let Some(usage) = usage else {
        let mut parts = Vec::with_capacity(2);
        if let Some(window) = context_window_tokens {
            parts.push(format_context_window(window));
        }
        if let Some(rate) = rate {
            parts.push(rate.to_owned());
        }
        return if parts.is_empty() {
            "unknown".to_owned()
        } else {
            parts.join(" · ")
        };
    };
    format_session_usage(usage, context_window_tokens, rate)
}

fn format_session_usage(
    usage: &SessionUsage,
    context_window_tokens: Option<u64>,
    rate: Option<&str>,
) -> String {
    let minimal = format_context_pressure(usage, context_window_tokens);
    let cache = format_cache_ratio(usage.last.input_tokens(), usage.last.cached_input_tokens());

    let mut context_parts = Vec::new();
    if !minimal.is_empty() {
        context_parts.push(minimal);
    }
    if let Some(context) = usage.context {
        context_parts.push(format!(
            "win {} {}",
            format_token_count(context.resolved_model_window_tokens),
            context_window_source_label(context.source)
        ));
    }
    if let Some(cache) = cache {
        context_parts.push(cache);
    }

    let mut sections = Vec::with_capacity(3);
    if !context_parts.is_empty() {
        sections.push(context_parts.join(" · "));
    }
    sections.push(format!(
        "last in {} out {} | total {} tok",
        format_token_count(usage.last.input_tokens()),
        format_token_count(usage.last.output_tokens()),
        format_token_count(usage.total.total_tokens())
    ));
    if let Some(rate) = rate {
        sections.push(rate.to_owned());
    }
    sections.join(" | ")
}

fn format_context_pressure(usage: &SessionUsage, context_window_tokens: Option<u64>) -> String {
    let mut context = match (usage.context, context_window_tokens) {
        (Some(context), _) => {
            format!(
                "ctx {}/{}",
                format_token_count(usage.last.input_tokens()),
                format_token_count(context.effective_window_tokens)
            )
        }
        // Usage without its own window snapshot (for example subagent-only
        // usage) still has the window the session resolved for the model.
        (None, Some(window)) => format_context_window(window),
        // Nothing is known: leave the part empty rather than inventing a
        // placeholder; callers join only non-empty parts.
        (None, None) => String::new(),
    };
    if usage
        .compaction
        .is_some_and(|compaction| !compaction.auto_compaction_enabled)
    {
        if context.is_empty() {
            context.push_str("compact off");
        } else {
            context.push_str(" · compact off");
        }
    }
    context
}

fn format_cache_ratio(input_tokens: u64, cached_input_tokens: Option<u64>) -> Option<String> {
    format_cache_ratio_with_percent(input_tokens, cached_input_tokens).map(|(text, _)| text)
}

fn format_cache_ratio_with_percent(
    input_tokens: u64,
    cached_input_tokens: Option<u64>,
) -> Option<(String, u128)> {
    let cached_input_tokens = cached_input_tokens?;
    if input_tokens == 0 {
        return None;
    }
    let percent = ((u128::from(cached_input_tokens) * 100 + u128::from(input_tokens / 2))
        / u128::from(input_tokens))
    .min(100);
    Some((format!("cache {percent}%"), percent))
}

fn context_window_source_label(source: ContextWindowSource) -> &'static str {
    match source {
        ContextWindowSource::ExplicitConfig => "config",
        ContextWindowSource::ProviderCapabilities => "provider",
        ContextWindowSource::BundledCatalog => "catalog",
        ContextWindowSource::Fallback => "fallback",
    }
}

/// Formats `workspace` to fit `budget`: home-collapsed full path (`~/...`)
/// when it fits, otherwise fish-style abbreviated, otherwise center-truncated.
pub(crate) fn format_workspace_path(
    workspace: &Path,
    home: Option<&Path>,
    budget: usize,
) -> String {
    let full = format_collapsed_workspace(workspace, home, false);
    if display_width(&full) <= budget {
        return full;
    }
    fit_workspace(&full, &abbreviate_workspace(workspace, home), budget)
}

/// Chooses the most specific workspace label that fits `budget`: the
/// home-collapsed full path when it fits, otherwise the fish-style abbreviated
/// form, otherwise the abbreviated form center-truncated.
fn fit_workspace(raw: &str, abbreviated: &str, budget: usize) -> String {
    if display_width(raw) <= budget {
        return raw.to_owned();
    }
    if display_width(abbreviated) <= budget {
        return abbreviated.to_owned();
    }
    compact_middle(abbreviated, budget)
}

/// Collapses a non-root `home` prefix on `workspace` to `~`.
fn collapse_home(workspace: &Path, home: Option<&Path>) -> std::path::PathBuf {
    home.filter(|home| home.parent().is_some())
        .and_then(|home| workspace.strip_prefix(home).ok())
        .map_or_else(|| workspace.to_path_buf(), |rest| Path::new("~").join(rest))
}

/// Renders a fish-style compact display form of `workspace`: a non-root home
/// directory collapses to `~`, every directory component except the last
/// collapses to its first character (hidden components keep their leading dots
/// plus one visible character), and the final component is never shortened.
/// With home `/home/alice`: `/home/alice/WorkSpace/merry` -> `~/W/merry`,
/// `/usr/local/share` -> `/u/l/share`.
pub(crate) fn abbreviate_workspace(workspace: &Path, home: Option<&Path>) -> String {
    format_collapsed_workspace(workspace, home, true)
}

fn format_collapsed_workspace(
    workspace: &Path,
    home: Option<&Path>,
    abbreviate_parents: bool,
) -> String {
    let path = collapse_home(workspace, home);

    let components: Vec<_> = path.components().collect();
    let last_normal = abbreviate_parents
        .then(|| {
            components
                .iter()
                .rposition(|component| matches!(component, Component::Normal(_)))
        })
        .flatten();
    let mut out = String::new();
    let mut needs_separator = false;
    for (index, component) in components.iter().enumerate() {
        let text: String = match component {
            Component::Prefix(prefix) => {
                out.push_str(&prefix.as_os_str().to_string_lossy());
                needs_separator = false;
                continue;
            }
            Component::RootDir => {
                out.push('/');
                needs_separator = false;
                continue;
            }
            Component::CurDir => ".".to_owned(),
            Component::ParentDir => "..".to_owned(),
            Component::Normal(name) if !abbreviate_parents || Some(index) == last_normal => {
                name.to_string_lossy().into_owned()
            }
            Component::Normal(name) => abbreviate_component(name),
        };
        if needs_separator {
            out.push('/');
        }
        out.push_str(&text);
        needs_separator = true;
    }
    if out.is_empty() {
        return path.display().to_string();
    }
    out
}

/// Collapses a directory component to its first character, keeping any leading
/// dots plus one visible character for hidden directories (`.config` -> `.c`,
/// `..cache` -> `..c`).
fn abbreviate_component(name: &OsStr) -> String {
    let text = name.to_string_lossy();
    let leading_dots = text.chars().take_while(|&ch| ch == '.').count();
    text.chars().take(leading_dots + 1).collect()
}

fn compact_middle(value: &str, max_width: usize) -> String {
    if display_width(value) <= max_width {
        return value.to_owned();
    }
    if max_width == 0 {
        return String::new();
    }
    if max_width == 1 {
        return "…".to_owned();
    }

    let prefix_width = (max_width - 1) / 2;
    let suffix_width = max_width - prefix_width - 1;
    let prefix = take_prefix_to_width(value, prefix_width);
    let suffix = take_suffix_to_width(value, suffix_width);
    format!("{prefix}…{suffix}")
}

fn take_prefix_to_width(value: &str, max_width: usize) -> String {
    let mut width = 0;
    value
        .chars()
        .take_while(|character| {
            let character_width = UnicodeWidthChar::width(*character).unwrap_or(0);
            if width + character_width > max_width {
                return false;
            }
            width += character_width;
            true
        })
        .collect()
}

fn take_suffix_to_width(value: &str, max_width: usize) -> String {
    let mut width = 0;
    let mut suffix = value
        .chars()
        .rev()
        .take_while(|character| {
            let character_width = UnicodeWidthChar::width(*character).unwrap_or(0);
            if width + character_width > max_width {
                return false;
            }
            width += character_width;
            true
        })
        .collect::<Vec<_>>();
    suffix.reverse();
    suffix.into_iter().collect()
}

fn display_width(value: &str) -> usize {
    UnicodeWidthStr::width(value)
}

fn format_context_window(window_tokens: u64) -> String {
    format!("ctx {}", format_token_count(window_tokens))
}

fn format_token_count(tokens: u64) -> String {
    if tokens < 1_000 {
        return tokens.to_string();
    }

    let rounded_tenths = tokens.saturating_add(50) / 100;
    let whole = rounded_tenths / 10;
    let decimal = rounded_tenths % 10;
    if decimal == 0 {
        format!("{whole}k")
    } else {
        format!("{whole}.{decimal}k")
    }
}
