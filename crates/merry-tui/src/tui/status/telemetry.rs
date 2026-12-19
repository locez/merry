//! Pure telemetry formatting helpers shared by the main header bar, `/status`,
//! Main Crew Card, and `SubagentTakeoverOverlay`.

use crate::tui::theme::SemanticColor;
use merry::events::{ContextWindowSource, SessionUsage};

pub(crate) fn format_token_count(tokens: u64) -> String {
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

pub(crate) fn format_model_with_reasoning(model: &str, reasoning_effort: Option<&str>) -> String {
    let model = model.trim();
    match reasoning_effort.map(str::trim).filter(|e| !e.is_empty()) {
        Some(effort) if !model.is_empty() => format!("{model} ({effort})"),
        Some(effort) => effort.to_owned(),
        None => model.to_owned(),
    }
}

pub(crate) fn compact_model_label(model: &str) -> String {
    let tail = model.trim().rsplit('/').next().unwrap_or(model.trim());
    tail.strip_prefix("claude-").unwrap_or(tail).to_owned()
}

pub(crate) fn format_context_usage(used: Option<u64>, window: Option<u64>) -> Option<String> {
    match (used, window) {
        (Some(u), Some(w)) if w > 0 => {
            let pct = (u128::from(u) * 100 / u128::from(w)).min(100);
            Some(format!(
                "{} / {} ({pct}%)",
                format_token_count(u),
                format_token_count(w)
            ))
        }
        (Some(u), _) => Some(format!("{} tok", format_token_count(u))),
        (None, Some(w)) if w > 0 => Some(format!("{} ctx", format_token_count(w))),
        _ => None,
    }
}

pub(crate) fn format_elapsed_ms(elapsed_ms: u64, precise: bool) -> String {
    if elapsed_ms < 1_000 {
        return if precise {
            format!("0.{}s", elapsed_ms / 100)
        } else {
            "<1s".into()
        };
    }
    let secs = elapsed_ms / 1_000;
    if secs < 60 {
        if precise {
            format!("{secs}.{}s", (elapsed_ms % 1_000) / 100)
        } else {
            format!("{secs}s")
        }
    } else {
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

pub(super) fn format_context_window(window_tokens: u64) -> String {
    format!("ctx {}", format_token_count(window_tokens))
}

pub(super) fn context_pressure_color(usage: &SessionUsage) -> SemanticColor {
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

pub(super) fn format_context_pressure(
    usage: &SessionUsage,
    context_window_tokens: Option<u64>,
) -> String {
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

pub(super) fn format_cache_ratio_with_percent(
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
