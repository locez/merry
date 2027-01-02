//! Presentation-safe text helpers shared by the CLI surfaces.
//!
//! Model, provider, and process text reaches the terminal as written, so
//! control characters are sanitized in one place instead of once per renderer.
//! These helpers only prepare text for display; they never decide what is
//! shown or what a tool is allowed to do.

pub use merry::events::normalize_line_endings;

/// Normalizes CRLF (`\r\n`) and bare CR (`\r`) in an owned string without
/// reallocating when no carriage returns are present.
pub fn normalize_line_endings_owned(value: String) -> String {
    match normalize_line_endings(&value) {
        std::borrow::Cow::Borrowed(_) => value,
        std::borrow::Cow::Owned(normalized) => normalized,
    }
}

/// Normalizes pasted text for single-line search inputs by collapsing each
/// line break (`\r\n`, `\r`, or `\n`) into a single space.
pub fn single_line_paste_collapsed(value: &str) -> String {
    normalize_line_endings(value).replace('\n', " ")
}

/// Normalizes pasted text for single-line value inputs (such as API keys,
/// URLs, or model names) by stripping all line breaks.
pub fn single_line_paste_stripped(value: &str) -> String {
    value
        .chars()
        .filter(|character| !matches!(character, '\r' | '\n'))
        .collect()
}

/// Drops control characters so text stays on a single line.
pub fn without_control_chars(value: &str) -> String {
    value
        .chars()
        .filter(|character| !character.is_control())
        .collect()
}

/// Replaces control characters with spaces so separate words stay separate.
///
/// A newline or tab inside a command or path otherwise joins the words on both
/// sides of it, which reads as a different value than the one that ran.
pub fn with_control_chars_as_spaces(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

/// Drops control characters except line breaks, which keep their lines.
pub fn without_control_chars_keeping_newlines(value: &str) -> String {
    value
        .chars()
        .filter(|character| !character.is_control() || *character == '\n')
        .collect()
}

/// Formats a shell command as a sanitized single-line preview for compact UI rows.
///
/// Line breaks (`\r\n`, `\r`, `\n`) separate non-empty lines with `" ↵ "`,
/// tabs and repeated whitespace within each line collapse to a single space,
/// and ANSI CSI/OSC sequences plus non-whitespace control characters are stripped.
pub fn single_line_command_preview(value: &str) -> String {
    let normalized = normalize_line_endings(value);
    let mut preview = String::new();
    for raw_line in normalized.split('\n') {
        let sanitized = strip_ansi_and_non_whitespace_controls(raw_line);
        let mut words = sanitized.split_whitespace();
        let Some(first) = words.next() else {
            continue;
        };
        if !preview.is_empty() {
            preview.push_str(" ↵ ");
        }
        preview.push_str(first);
        for word in words {
            preview.push(' ');
            preview.push_str(word);
        }
    }
    preview
}

fn strip_ansi_and_non_whitespace_controls(line: &str) -> String {
    enum State {
        Normal,
        Esc,
        Csi,
        Osc { saw_esc: bool },
    }

    let mut out = String::with_capacity(line.len());
    let mut state = State::Normal;

    for ch in line.chars() {
        let mut pending = Some(ch);
        while let Some(current) = pending.take() {
            state = match state {
                State::Normal => {
                    if current == '\x1b' {
                        State::Esc
                    } else {
                        if !current.is_control() || current.is_whitespace() {
                            out.push(current);
                        }
                        State::Normal
                    }
                }
                State::Esc => match current {
                    '[' => State::Csi,
                    ']' => State::Osc { saw_esc: false },
                    _ => {
                        pending = Some(current);
                        State::Normal
                    }
                },
                State::Csi => {
                    if ('\x40'..='\x7e').contains(&current) {
                        State::Normal
                    } else if ('\x20'..='\x3f').contains(&current) {
                        State::Csi
                    } else {
                        pending = Some(current);
                        State::Normal
                    }
                }
                State::Osc { saw_esc } => match current {
                    '\x07' => State::Normal,
                    '\\' if saw_esc => State::Normal,
                    '\x1b' => State::Osc { saw_esc: true },
                    _ => State::Osc { saw_esc: false },
                },
            };
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_policy_sanitizes_control_characters_its_own_way() {
        let text = "a\tb\nc\rd\u{1b}";

        assert_eq!(without_control_chars(text), "abcd");
        assert_eq!(with_control_chars_as_spaces(text), "a b c d ");
        assert_eq!(without_control_chars_keeping_newlines(text), "ab\ncd");
    }

    #[test]
    fn printable_text_is_returned_unchanged() {
        let text = "正常 text with spaces  and emoji 🚀";

        assert_eq!(without_control_chars(text), text);
        assert_eq!(with_control_chars_as_spaces(text), text);
        assert_eq!(without_control_chars_keeping_newlines(text), text);
        assert_eq!(normalize_line_endings(text), text);
    }

    #[test]
    fn line_ending_and_single_line_paste_helpers_normalize_cr_and_crlf() {
        assert_eq!(normalize_line_endings("a\r\nb\rc\nd\r\n"), "a\nb\nc\nd\n");
        assert_eq!(
            single_line_paste_collapsed("foo\r\nbar\rbaz\nqux"),
            "foo bar baz qux"
        );
        assert_eq!(single_line_paste_stripped("sk-secret\r\n"), "sk-secret");
        assert_eq!(single_line_paste_stripped("line1\rline2\n"), "line1line2");
    }

    #[test]
    fn single_line_command_preview_separates_lines_and_collapses_whitespace() {
        assert_eq!(
            single_line_command_preview("pwd\nfind . -maxdepth 2"),
            "pwd ↵ find . -maxdepth 2"
        );
        assert_eq!(
            single_line_command_preview(
                "git diff --check\ngit diff -- calc.py test_calc.py\ngit status --short"
            ),
            "git diff --check ↵ git diff -- calc.py test_calc.py ↵ git status --short"
        );
        assert_eq!(
            single_line_command_preview("\r\n  pwd  \r\n\n\tfind\t.\t-maxdepth   2\rgit  status\n"),
            "pwd ↵ find . -maxdepth 2 ↵ git status"
        );
        assert_eq!(
            single_line_command_preview("echo\tfoo\t\tbar   baz"),
            "echo foo bar baz"
        );
        assert_eq!(
            single_line_command_preview("echo 正常\nprintf 🚀"),
            "echo 正常 ↵ printf 🚀"
        );
    }

    #[test]
    fn single_line_command_preview_strips_ansi_escapes_and_control_chars_safely() {
        let input = "echo \x1b[31mred\x1b[0m\r\n\tprintf '\x00a\x07b\x08\x7f'  \x1b]0;window-title\x07\n\x1b]7501;state=done\x1b\\git\tstatus\x1b\n\x1b[?25l\x00\x07\n\x1b]0;unterminated\nls -la";
        let preview = single_line_command_preview(input);

        assert_eq!(preview, "echo red ↵ printf 'ab' ↵ git status ↵ ls -la");
        assert!(!preview.chars().any(char::is_control));
        assert!(!preview.contains("[31m"));
        assert!(!preview.contains("window-title"));
        assert!(!preview.contains("unterminated"));

        // Bare ESC before printable text drops only ESC without eating the next char.
        assert_eq!(single_line_command_preview("echo \x1bhello"), "echo hello");
        assert_eq!(single_line_command_preview(" \n\t\r\x1b[31m\x00\x07 "), "");
    }
}
