//! Width-aware styled text helpers shared by the TUI renderers.

use super::{
    links::{LineLink, inline_code_link, push_text_with_bare_urls},
    state::TuiState,
    theme::SemanticColor,
};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use std::sync::Arc;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StyledTextPart {
    pub(crate) text: String,
    pub(crate) style: Style,
    pub(crate) atomic: bool,
    pub(crate) link: Option<Arc<str>>,
}

impl StyledTextPart {
    pub(crate) fn new(text: String, style: Style, atomic: bool) -> Self {
        Self {
            text,
            style,
            atomic,
            link: None,
        }
    }

    pub(crate) fn with_link(
        text: String,
        style: Style,
        atomic: bool,
        link: Option<Arc<str>>,
    ) -> Self {
        Self {
            text,
            style,
            atomic,
            link,
        }
    }
}

/// A wrapped display line together with exact column-aligned hyperlink ranges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WrappedLine {
    pub(crate) line: Line<'static>,
    pub(crate) links: Vec<LineLink>,
}

impl WrappedLine {
    pub(crate) fn plain(line: Line<'static>) -> Self {
        Self {
            line,
            links: Vec::new(),
        }
    }

    pub(crate) fn with_links(line: Line<'static>, links: Vec<LineLink>) -> Self {
        Self { line, links }
    }

    pub(crate) fn shift_links(&mut self, offset: usize) {
        let delta = u16::try_from(offset).unwrap_or(u16::MAX);
        for link in &mut self.links {
            link.column = link.column.saturating_add(delta);
        }
    }
}

/// Returns the longest prefix of `text` fitting within `max_width` display columns.
pub(crate) fn prefix_by_width(text: &str, max_width: usize) -> &str {
    let mut width = 0;
    let mut end = 0;
    for (index, character) in text.char_indices() {
        let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
        if width + character_width > max_width {
            break;
        }
        width += character_width;
        end = index + character.len_utf8();
    }
    &text[..end]
}

/// Truncates `text` to at most `max_width` display columns, appending `…` when trimmed.
pub(crate) fn truncate_columns(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_owned();
    }
    format!("{}…", prefix_by_width(text, max_width.saturating_sub(1)))
}

/// Truncates a file path from the left so the trailing directory/filename stays
/// visible within `max_width` display columns (e.g., `…/tui/render.rs`).
pub(crate) fn truncate_path_left(path: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if UnicodeWidthStr::width(path) <= max_width {
        return path.to_owned();
    }
    let sep = if path.contains('\\') && !path.contains('/') {
        '\\'
    } else {
        '/'
    };
    let mut kept = Vec::new();
    let mut used = 2usize; // "…" + sep
    for segment in path.split(sep).filter(|segment| !segment.is_empty()).rev() {
        let add = UnicodeWidthStr::width(segment) + usize::from(!kept.is_empty());
        if used + add > max_width {
            break;
        }
        kept.push(segment);
        used += add;
    }
    if !kept.is_empty() {
        kept.reverse();
        return format!("…{sep}{}", kept.join(&sep.to_string()));
    }
    let target = max_width.saturating_sub(1);
    let mut tail = Vec::new();
    let mut width = 0usize;
    for character in path.chars().rev() {
        let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
        if width + character_width > target {
            break;
        }
        tail.push(character);
        width += character_width;
    }
    tail.reverse();
    format!("…{}", tail.into_iter().collect::<String>())
}

/// Returns the longest styled prefix of `spans` fitting within `max_width` display columns.
pub(crate) fn prefix_styled_spans(spans: &[Span<'static>], max_width: usize) -> Vec<Span<'static>> {
    let mut kept = Vec::new();
    let mut used = 0usize;
    for span in spans {
        let width = UnicodeWidthStr::width(span.content.as_ref());
        if used.saturating_add(width) <= max_width {
            used = used.saturating_add(width);
            kept.push(span.clone());
            continue;
        }
        let text = prefix_by_width(span.content.as_ref(), max_width.saturating_sub(used));
        if !text.is_empty() {
            kept.push(Span::styled(text.to_owned(), span.style));
        }
        break;
    }
    kept
}

/// Truncates styled spans to at most `max_width` display columns, preserving styles
/// and appending `…` when any trailing span overflows `max_width`.
pub(crate) fn truncate_styled_spans(
    spans: Vec<Span<'static>>,
    max_width: usize,
) -> Vec<Span<'static>> {
    if max_width == 0 {
        return Vec::new();
    }
    let total: usize = spans
        .iter()
        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
        .sum();
    if total <= max_width {
        return spans;
    }
    let mut kept = prefix_styled_spans(&spans, max_width.saturating_sub(1));
    if let Some(last) = kept.last_mut() {
        let mut text = last.content.clone().into_owned();
        text.push('…');
        last.content = text.into();
    } else if let Some(first) = spans.first() {
        kept.push(Span::styled("…", first.style));
    }
    kept
}

pub(super) fn inline_code_spans(
    state: &TuiState,
    text: &str,
    base_style: Style,
) -> Vec<Span<'static>> {
    inline_code_parts(state, text, base_style)
        .into_iter()
        .map(|part| Span::styled(part.text, part.style))
        .collect()
}

enum InlineCodeSegment<'a> {
    Text(&'a str),
    Code(&'a str),
}

fn split_inline_code(text: &str) -> Vec<InlineCodeSegment<'_>> {
    let mut segments = Vec::new();
    let mut remainder = text;
    loop {
        let Some(start) = remainder.find('`') else {
            if !remainder.is_empty() {
                segments.push(InlineCodeSegment::Text(remainder));
            }
            return segments;
        };
        let before = &remainder[..start];
        if !before.is_empty() {
            segments.push(InlineCodeSegment::Text(before));
        }
        let after_start = &remainder[start + 1..];
        let Some(end) = after_start.find('`') else {
            segments.push(InlineCodeSegment::Text(&remainder[start..]));
            return segments;
        };
        segments.push(InlineCodeSegment::Code(&after_start[..end]));
        remainder = &after_start[end + 1..];
    }
}

fn inline_code_parts(state: &TuiState, text: &str, base_style: Style) -> Vec<StyledTextPart> {
    split_inline_code(text)
        .into_iter()
        .map(|segment| match segment {
            InlineCodeSegment::Text(chunk) => {
                StyledTextPart::new(chunk.to_owned(), base_style, false)
            }
            InlineCodeSegment::Code(code) => StyledTextPart::new(
                inline_code_text(state, code),
                inline_code_style(state, base_style),
                true,
            ),
        })
        .collect()
}

/// Splits backticked inline code and bare `http(s)` URLs into wrappable styled parts.
pub(crate) fn inline_code_and_url_parts(
    state: &TuiState,
    text: &str,
    base_style: Style,
) -> Vec<StyledTextPart> {
    let mut parts = Vec::new();
    for segment in split_inline_code(text) {
        match segment {
            InlineCodeSegment::Text(chunk) => {
                push_text_with_bare_urls(&mut parts, state, chunk, base_style);
            }
            InlineCodeSegment::Code(code) => {
                let link = inline_code_link(code);
                let mut style = inline_code_style(state, base_style);
                if link.is_some() {
                    style = style.add_modifier(Modifier::UNDERLINED);
                }
                parts.push(StyledTextPart::with_link(
                    inline_code_text(state, code),
                    style,
                    true,
                    link,
                ));
            }
        }
    }
    parts
}

pub(crate) fn wrap_styled_parts(
    parts: Vec<StyledTextPart>,
    region_width: u16,
) -> Vec<Line<'static>> {
    wrap_styled_parts_with_links(parts, region_width)
        .into_iter()
        .map(|wrapped| wrapped.line)
        .collect()
}

pub(crate) fn wrap_styled_parts_with_links(
    parts: Vec<StyledTextPart>,
    region_width: u16,
) -> Vec<WrappedLine> {
    wrap_styled_parts_with_policy(parts, region_width, false)
}

pub(crate) fn wrap_styled_parts_preserving_leading_whitespace(
    parts: Vec<StyledTextPart>,
    region_width: u16,
) -> Vec<Line<'static>> {
    wrap_styled_parts_with_policy(parts, region_width, true)
        .into_iter()
        .map(|wrapped| wrapped.line)
        .collect()
}

struct WrapAccumulator {
    lines: Vec<WrappedLine>,
    current: Vec<Span<'static>>,
    current_links: Vec<LineLink>,
    current_width: usize,
    max_width: usize,
}

impl WrapAccumulator {
    fn new(max_width: usize) -> Self {
        Self {
            lines: Vec::new(),
            current: Vec::new(),
            current_links: Vec::new(),
            current_width: 0,
            max_width,
        }
    }

    fn flush_line(&mut self) {
        self.lines.push(WrappedLine::with_links(
            Line::from(std::mem::take(&mut self.current)),
            std::mem::take(&mut self.current_links),
        ));
        self.current_width = 0;
    }

    fn push_span(&mut self, text: String, style: Style, width: usize, link: Option<&Arc<str>>) {
        let start_col = self.current_width;
        self.current.push(Span::styled(text, style));
        self.current_width += width;
        if let Some(url) = link
            && width > 0
        {
            let col = u16::try_from(start_col).unwrap_or(u16::MAX);
            let span_width = u16::try_from(width).unwrap_or(u16::MAX);
            if let Some(last) = self.current_links.last_mut()
                && last.url == url.as_ref()
                && last.column.saturating_add(last.width) == col
            {
                last.width = last.width.saturating_add(span_width);
            } else {
                self.current_links
                    .push(LineLink::new(col, span_width, url.as_ref().to_owned()));
            }
        }
    }

    fn finish(mut self) -> Vec<WrappedLine> {
        self.flush_line();
        self.lines
    }
}

fn wrap_styled_parts_with_policy(
    parts: Vec<StyledTextPart>,
    region_width: u16,
    preserve_leading_whitespace: bool,
) -> Vec<WrappedLine> {
    let max_width = usize::from(region_width).max(1);
    let mut acc = WrapAccumulator::new(max_width);

    for part in parts {
        if part.atomic {
            push_atomic_part(part, &mut acc);
        } else {
            push_wrappable_part(part, &mut acc, preserve_leading_whitespace);
        }
    }

    acc.finish()
}

fn push_atomic_part(part: StyledTextPart, acc: &mut WrapAccumulator) {
    let width = UnicodeWidthStr::width(part.text.as_str());
    if width <= acc.max_width {
        if acc.current_width > 0 && acc.current_width + width > acc.max_width {
            acc.flush_line();
        }
        acc.push_span(part.text, part.style, width, part.link.as_ref());
        return;
    }
    if acc.current_width > 0 {
        acc.flush_line();
    }
    push_long_token_by_char(&part.text, part.style, part.link.as_ref(), acc);
}

fn push_wrappable_part(
    part: StyledTextPart,
    acc: &mut WrapAccumulator,
    preserve_leading_whitespace: bool,
) {
    for token in wrap_tokens(&part.text) {
        push_wrappable_token(
            token,
            part.style,
            part.link.as_ref(),
            acc,
            preserve_leading_whitespace,
        );
    }
}

fn wrap_tokens(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum TokenKind {
        Whitespace,
        Word,
        Wide,
    }

    let mut tokens = Vec::new();
    let mut token_start = 0;
    let mut previous: Option<TokenKind> = None;
    let mut join_next = false;

    for (index, character) in text.char_indices() {
        if character == '\u{200D}' {
            join_next = true;
            continue;
        }
        let char_width = UnicodeWidthChar::width(character).unwrap_or(0);
        if join_next || (char_width == 0 && previous.is_some()) {
            join_next = false;
            continue;
        }
        let kind = if character.is_whitespace() {
            TokenKind::Whitespace
        } else if char_width >= 2 {
            TokenKind::Wide
        } else {
            TokenKind::Word
        };
        if let Some(prev) = previous
            && (prev != kind || kind == TokenKind::Wide)
        {
            tokens.push(&text[token_start..index]);
            token_start = index;
        }
        previous = Some(kind);
    }
    tokens.push(&text[token_start..]);
    tokens
}

fn push_wrappable_token(
    token: &str,
    style: Style,
    link: Option<&Arc<str>>,
    acc: &mut WrapAccumulator,
    preserve_leading_whitespace: bool,
) {
    if token.chars().all(char::is_whitespace) {
        push_whitespace_token(token, style, link, acc, preserve_leading_whitespace);
        return;
    }

    let token_width = UnicodeWidthStr::width(token);
    if token_width <= acc.max_width {
        if acc.current_width > 0 && acc.current_width + token_width > acc.max_width {
            acc.flush_line();
        }
        acc.push_span(token.to_owned(), style, token_width, link);
        return;
    }

    push_long_token_by_char(token, style, link, acc);
}

fn push_whitespace_token(
    token: &str,
    style: Style,
    link: Option<&Arc<str>>,
    acc: &mut WrapAccumulator,
    preserve_leading_whitespace: bool,
) {
    if acc.current_width == 0 && !preserve_leading_whitespace {
        return;
    }

    let token_width = UnicodeWidthStr::width(token);
    if token_width > acc.max_width {
        push_long_token_by_char(token, style, link, acc);
        return;
    }

    if acc.current_width > 0 && acc.current_width + token_width > acc.max_width {
        acc.flush_line();
        return;
    }

    acc.push_span(token.to_owned(), style, token_width, link);
}

fn push_long_token_by_char(
    token: &str,
    style: Style,
    link: Option<&Arc<str>>,
    acc: &mut WrapAccumulator,
) {
    let mut chunk = String::new();
    let mut chunk_width = 0usize;
    for character in token.chars() {
        let width = UnicodeWidthChar::width(character).unwrap_or(0);
        if acc.current_width + chunk_width > 0
            && acc.current_width + chunk_width + width > acc.max_width
        {
            if !chunk.is_empty() {
                acc.push_span(std::mem::take(&mut chunk), style, chunk_width, link);
                chunk_width = 0;
            }
            acc.flush_line();
        }
        chunk.push(character);
        chunk_width += width;
    }
    if !chunk.is_empty() {
        acc.push_span(chunk, style, chunk_width, link);
    }
}

pub(super) fn inline_code_text(state: &TuiState, code: &str) -> String {
    if state
        .theme()
        .bg_color(SemanticColor::InlineCodeBackground)
        .is_some()
    {
        format!(" {code} ")
    } else {
        code.to_owned()
    }
}

pub(super) fn inline_code_style(state: &TuiState, base_style: Style) -> Style {
    let foreground = state.theme().color(SemanticColor::Focus);
    let mut style = base_style.add_modifier(Modifier::BOLD);
    if let Some(foreground) = foreground {
        style = style.fg(foreground);
    }
    if let Some(background) = state.theme().bg_color(SemanticColor::InlineCodeBackground) {
        style = style.bg(background);
    }
    style
}

pub(super) fn semantic_style(state: &TuiState, slot: SemanticColor) -> Style {
    state
        .theme()
        .color(slot)
        .map_or_else(Style::default, |color| Style::default().fg(color))
}
