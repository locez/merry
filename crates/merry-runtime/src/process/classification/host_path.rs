//! Host-path token and embedded absolute path detection for host-mode process review.

use super::shell::{ShellKind, parse_bash_security_analysis};
#[cfg(windows)]
use super::windows_shell::analyze_powershell_script;

pub(super) fn shell_script_contains_host_path(kind: ShellKind, script: &str) -> bool {
    match kind {
        ShellKind::Bash => {
            let Some(analysis) = parse_bash_security_analysis(script) else {
                return true;
            };
            analysis.has_command_substitution
                || analysis.path_check_tokens.iter().any(|token| {
                    is_explicit_host_path_token(token) || contains_embedded_absolute_path(token)
                })
        }
        #[cfg(windows)]
        ShellKind::PowerShell => {
            let Some(analysis) = analyze_powershell_script(script) else {
                return true;
            };
            analysis.has_command_substitution
                || analysis.path_check_tokens.iter().any(|token| {
                    is_explicit_host_path_token(token) || contains_embedded_absolute_path(token)
                })
        }
        #[cfg(windows)]
        ShellKind::Cmd => true,
    }
}

fn contains_embedded_absolute_path(value: &str) -> bool {
    if contains_embedded_windows_drive_path(value) {
        return true;
    }
    value.char_indices().any(|(index, character)| {
        if character != '/' {
            return false;
        }
        if index == 0 {
            return true;
        }
        let Some(previous) = value[..index].chars().next_back() else {
            return false;
        };
        if previous == ':' && is_non_file_url_scheme_separator(value, index) {
            return false;
        }
        matches!(previous, '"' | '\'' | '(' | '[' | '{' | '=' | ':' | ',')
    })
}

fn contains_embedded_windows_drive_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() < 3 {
        return false;
    }
    for i in 0..=bytes.len() - 3 {
        if bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
            && matches!(bytes[i + 2], b'\\' | b'/')
            && (i == 0
                || matches!(
                    bytes[i - 1],
                    b'"' | b'\'' | b'(' | b'[' | b'{' | b'=' | b',' | b';'
                ))
        {
            return true;
        }
    }
    false
}

/// Returns whether the `/` at `slash_index` is the `://` separator of a
/// network URL scheme (such as `https://` or `http://`). `file://` is excluded
/// because it references local filesystem paths.
fn is_non_file_url_scheme_separator(value: &str, slash_index: usize) -> bool {
    if !value[slash_index..].starts_with("//") {
        return false;
    }
    let prefix = &value[..slash_index - 1];
    let scheme_start = prefix
        .rfind(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.')))
        .map_or(0, |pos| pos + 1);
    let scheme = &prefix[scheme_start..];
    matches!(
        scheme.to_ascii_lowercase().as_str(),
        "http" | "https" | "ws" | "wss" | "ftp" | "ftps" | "git" | "ssh"
    )
}

pub(super) fn is_explicit_host_path_token(argument: &str) -> bool {
    let argument = argument.trim_matches(|character| matches!(character, '\'' | '"'));
    let argument = argument
        .find(['>', '<'])
        .map_or(argument, |index| &argument[index + 1..]);
    let lower = argument.to_ascii_lowercase();
    argument == ".."
        || argument.starts_with("../")
        || argument.starts_with("..\\")
        || argument.contains("/../")
        || argument.contains("\\..\\")
        || argument.starts_with('/')
        || argument.starts_with("\\\\")
        || has_windows_drive_prefix(argument)
        || argument == "~"
        || argument.starts_with("~/")
        || argument.starts_with("~\\")
        || argument.starts_with("$HOME/")
        || argument.starts_with("${HOME}/")
        || lower.starts_with("$env:userprofile")
        || lower.starts_with("$env:appdata")
        || lower.starts_with("$env:localappdata")
        || lower.starts_with("%userprofile%")
        || lower.starts_with("%appdata%")
        || lower.starts_with("%localappdata%")
        || argument
            .split_once('=')
            .is_some_and(|(_, value)| is_explicit_host_path_token(value))
}

pub(super) fn has_windows_drive_prefix(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || matches!(bytes[2], b'\\' | b'/'))
}
