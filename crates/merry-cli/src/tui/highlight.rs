use super::preferences::CodeTheme;
use ratatui::text::Line;

pub(crate) fn highlight_code_to_lines(
    code: &str,
    lang: &str,
    code_theme: CodeTheme,
) -> Vec<Line<'static>> {
    #[cfg(feature = "syntax-highlight")]
    {
        super::highlight_syntect::highlight_to_line_spans(code, lang, code_theme)
            .map(|lines| lines.into_iter().map(Line::from).collect())
            .unwrap_or_else(|| plain_code_lines(code))
    }
    #[cfg(not(feature = "syntax-highlight"))]
    {
        let _ = (lang, code_theme);
        plain_code_lines(code)
    }
}

pub(crate) fn has_syntax(token: &str) -> bool {
    #[cfg(feature = "syntax-highlight")]
    {
        super::highlight_syntect::has_syntax(token)
    }
    #[cfg(not(feature = "syntax-highlight"))]
    {
        let _ = token;
        false
    }
}

pub(crate) fn detect_syntax_from_first_line(first_line: &str) -> Option<&'static str> {
    #[cfg(feature = "syntax-highlight")]
    {
        super::highlight_syntect::detect_syntax_from_first_line(first_line)
    }
    #[cfg(not(feature = "syntax-highlight"))]
    {
        let _ = first_line;
        None
    }
}

fn plain_code_lines(code: &str) -> Vec<Line<'static>> {
    let mut lines = code
        .lines()
        .map(|line| Line::from(line.to_owned()))
        .collect::<Vec<_>>();
    if lines.is_empty() {
        lines.push(Line::from(String::new()));
    }
    lines
}

#[cfg(all(test, not(feature = "syntax-highlight")))]
mod tests {
    use super::*;

    #[test]
    fn without_syntax_highlight_returns_plain_code_lines() {
        let lines = highlight_code_to_lines(
            "def greet(name):\n    return \"hello\"",
            "python",
            CodeTheme::Dracula,
        );
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].to_string(), "def greet(name):");
        assert_eq!(lines[1].to_string(), "    return \"hello\"");
        assert!(!has_syntax("rust"));
        assert_eq!(detect_syntax_from_first_line("#!/usr/bin/env bash"), None);
    }
}
