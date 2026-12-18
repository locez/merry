//! Display-only MCP activity row styling; mirrors `command_style` for shell rows.

use super::tool_editorial::{EditorialLine, editorial_tool_line, push_meta_sep};
use crate::tui::{
    state::TuiState,
    text_wrap::{inline_code_spans, semantic_style},
    theme::SemanticColor,
};
use ratatui::{style::Modifier, text::Span};

/// Styles an `MCP` activity title using the 4-slot editorial layout:
/// 2-col inline prefix, aligned `MCP` verb, `server · tool` (or legacy
/// `server/tool`) target, and muted trailing summary / elapsed metadata.
pub(super) fn mcp_title_line(state: &TuiState, detail: &str, region_width: u16) -> EditorialLine {
    let (target_spans, tail_spans) = if detail.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        let (body, tail) = split_mcp_tail_spans(state, detail);
        let mut target = Vec::new();
        if !body.is_empty() {
            append_mcp_body_spans(state, body, &mut target);
        }
        (target, tail)
    };
    editorial_tool_line(
        state,
        "MCP",
        SemanticColor::ToolKeyword,
        target_spans,
        tail_spans,
        region_width,
    )
}

fn split_mcp_tail_spans<'a>(state: &TuiState, detail: &'a str) -> (&'a str, Vec<Span<'static>>) {
    let mut rest = detail;
    let mut parts_rev: Vec<Span<'static>> = Vec::new();

    if let Some((head, elapsed)) = split_elapsed_tail(rest) {
        parts_rev.push(Span::styled(
            elapsed.to_owned(),
            semantic_style(state, SemanticColor::Muted),
        ));
        rest = head;
    }

    if let Some(head) = rest.strip_suffix(" -> failed") {
        parts_rev.push(Span::styled(
            "-> failed".to_owned(),
            semantic_style(state, SemanticColor::Error).add_modifier(Modifier::BOLD),
        ));
        rest = head;
    } else if let Some(head) = rest.strip_suffix(" -> cancelled") {
        parts_rev.push(Span::styled(
            "-> cancelled".to_owned(),
            semantic_style(state, SemanticColor::Warning).add_modifier(Modifier::BOLD),
        ));
        rest = head;
    }

    if rest.ends_with(')')
        && let Some(index) = rest.rfind(" (")
        && !rest[index..].contains('"')
        && !rest[index..].contains('=')
    {
        parts_rev.push(Span::styled(
            rest[index + 1..].to_owned(),
            semantic_style(state, SemanticColor::Muted),
        ));
        rest = &rest[..index];
    }

    parts_rev.reverse();
    let mut meta_spans = Vec::new();
    for span in parts_rev {
        push_meta_sep(state, &mut meta_spans);
        meta_spans.push(span);
    }
    (rest, meta_spans)
}

fn split_elapsed_tail(text: &str) -> Option<(&str, &str)> {
    let index = text.rfind("  ")?;
    let trimmed = text[index..].strip_prefix("  ")?;
    let body = trimmed.strip_suffix('s')?;
    let (secs, tenths) = body.split_once('.')?;
    if !secs.is_empty()
        && secs.bytes().all(|byte| byte.is_ascii_digit())
        && tenths.len() == 1
        && tenths.bytes().all(|byte| byte.is_ascii_digit())
    {
        Some((&text[..index], trimmed))
    } else {
        None
    }
}

fn append_mcp_body_spans(state: &TuiState, body: &str, spans: &mut Vec<Span<'static>>) {
    let (first, rest) = body.split_once(' ').unwrap_or((body, ""));
    let parsed = if let Some((server, after)) = body.split_once(" · ")
        && !server.is_empty()
        && !server.contains(' ')
        && !after.is_empty()
    {
        let (tool, args) = after
            .split_once("  ")
            .or_else(|| after.split_once(' '))
            .unwrap_or((after, ""));
        Some((server, " · ", tool, "  ", args))
    } else {
        first
            .split_once('/')
            .filter(|(s, t)| !s.is_empty() && !t.is_empty())
            .map(|(server, tool)| (server, "/", tool, " ", rest))
    };

    if let Some((server, sep, tool, arg_sep, rest)) = parsed {
        spans.push(Span::styled(
            server.to_owned(),
            semantic_style(state, SemanticColor::TextSecondary),
        ));
        spans.push(Span::styled(
            sep,
            semantic_style(state, SemanticColor::Muted),
        ));
        spans.push(Span::styled(
            tool.to_owned(),
            semantic_style(state, SemanticColor::Command).add_modifier(Modifier::BOLD),
        ));
        if !rest.is_empty() {
            spans.push(Span::styled(
                arg_sep,
                semantic_style(state, SemanticColor::Muted),
            ));
            if rest.starts_with('"') {
                spans.push(Span::styled(
                    rest.to_owned(),
                    semantic_style(state, SemanticColor::Assistant),
                ));
            } else {
                append_mcp_arg_spans(state, rest, spans);
            }
        }
        return;
    }

    if matches!(
        first,
        "searched" | "searching" | "refreshed" | "refreshing" | "listed" | "listing"
    ) {
        spans.push(Span::styled(
            first.to_owned(),
            semantic_style(state, SemanticColor::TextSecondary),
        ));
        if !rest.is_empty() {
            spans.push(Span::styled(
                " ".to_owned(),
                semantic_style(state, SemanticColor::Muted),
            ));
            if let Some((target, query)) = rest.split_once(" · ") {
                spans.push(Span::styled(
                    target.to_owned(),
                    semantic_style(state, SemanticColor::Assistant),
                ));
                spans.push(Span::styled(
                    " · ".to_owned(),
                    semantic_style(state, SemanticColor::Muted),
                ));
                spans.push(Span::styled(
                    query.to_owned(),
                    semantic_style(state, SemanticColor::Command).add_modifier(Modifier::BOLD),
                ));
            } else if rest.starts_with('"') {
                spans.push(Span::styled(
                    rest.to_owned(),
                    semantic_style(state, SemanticColor::Command).add_modifier(Modifier::BOLD),
                ));
            } else {
                spans.push(Span::styled(
                    rest.to_owned(),
                    semantic_style(state, SemanticColor::Assistant),
                ));
            }
        }
        return;
    }

    spans.extend(inline_code_spans(
        state,
        body,
        semantic_style(state, SemanticColor::Assistant),
    ));
}

fn append_mcp_arg_spans(state: &TuiState, args: &str, spans: &mut Vec<Span<'static>>) {
    let mut remaining = args;
    let mut first = true;
    while !remaining.is_empty() {
        let end = next_arg_token_end(remaining);
        let token = &remaining[..end];
        if !first {
            spans.push(Span::raw(" "));
        }
        first = false;
        if let Some((key, value)) = token.split_once('=')
            && !key.is_empty()
        {
            spans.push(Span::styled(
                format!("{key}="),
                semantic_style(state, SemanticColor::Muted),
            ));
            spans.push(Span::styled(
                value.to_owned(),
                semantic_style(state, SemanticColor::Assistant),
            ));
        } else {
            spans.push(Span::styled(
                token.to_owned(),
                semantic_style(state, SemanticColor::Assistant),
            ));
        }
        remaining = remaining[end..].trim_start();
    }
}

fn next_arg_token_end(text: &str) -> usize {
    let mut in_quotes = false;
    let mut escaped = false;
    for (index, ch) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ch if ch.is_whitespace() && !in_quotes => return index,
            _ => {}
        }
    }
    text.len()
}
