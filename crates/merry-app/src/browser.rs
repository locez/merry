//! Shared external browser launching, URL validation, and SSH/headless
//! environment detection for Merry CLI and TUI.

use std::{env, process::Stdio, time::Duration};
use thiserror::Error;

/// Maximum accepted URL length when launching an external browser.
const MAX_EXTERNAL_URL_BYTES: usize = 8192;

/// Maximum time to wait for a platform browser launcher to report immediate
/// failure before detaching it cleanly.
const BROWSER_LAUNCH_WAIT: Duration = Duration::from_secs(2);

/// Failure reason when validating a hyperlink before opening it externally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum UrlValidationError {
    #[error("link URL is empty")]
    Empty,
    #[error("link URL exceeds maximum supported length")]
    TooLong,
    #[error("link URL contains whitespace or disallowed control characters")]
    InvalidCharacter,
    #[error("only http:// and https:// links can be opened in a browser")]
    UnsupportedScheme,
    #[error("link URL is missing a valid host")]
    MissingHost,
}

/// Returns `true` when Merry appears to be running in a remote SSH session or a
/// headless Linux environment without a desktop display server.
#[must_use]
pub fn is_headless_or_ssh() -> bool {
    is_headless_or_ssh_from_env(|key| env::var_os(key).map(|v| v.to_string_lossy().into_owned()))
}

fn is_headless_or_ssh_from_env<F>(get_env: F) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    let has_non_empty = |key: &str| get_env(key).is_some_and(|value| !value.trim().is_empty());
    if has_non_empty("SSH_TTY") || has_non_empty("SSH_CONNECTION") || has_non_empty("SSH_CLIENT") {
        return true;
    }
    #[cfg(target_os = "linux")]
    if !has_non_empty("DISPLAY") && !has_non_empty("WAYLAND_DISPLAY") {
        return true;
    }
    false
}

/// Validates that `url` is a safe, well-formed `http://` or `https://` URL
/// suitable for passing as an explicit argument to a platform browser launcher.
pub fn validate_external_url(url: &str) -> Result<&str, UrlValidationError> {
    if url.is_empty() {
        return Err(UrlValidationError::Empty);
    }
    if url.len() > MAX_EXTERNAL_URL_BYTES {
        return Err(UrlValidationError::TooLong);
    }
    if url.chars().any(|ch| {
        ch.is_control() || ch.is_whitespace() || matches!(ch, '"' | '<' | '>' | '`' | '\\')
    }) {
        return Err(UrlValidationError::InvalidCharacter);
    }
    let after_scheme = strip_http_scheme(url).ok_or(UrlValidationError::UnsupportedScheme)?;
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    if authority.is_empty() {
        return Err(UrlValidationError::MissingHost);
    }
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        let Some(end) = rest.find(']') else {
            return Err(UrlValidationError::MissingHost);
        };
        &rest[..end]
    } else {
        host_port
            .split_once(':')
            .map_or(host_port, |(host, _)| host)
    };
    if host.is_empty() || host.starts_with('.') || host.starts_with('-') {
        return Err(UrlValidationError::MissingHost);
    }
    Ok(url)
}

/// Strips a case-insensitive `https://` or `http://` prefix without panicking
/// on multibyte UTF-8 characters.
#[must_use]
pub fn strip_http_scheme(url: &str) -> Option<&str> {
    if let Some(prefix) = url.get(..8)
        && prefix.eq_ignore_ascii_case("https://")
    {
        return url.get(8..);
    }
    if let Some(prefix) = url.get(..7)
        && prefix.eq_ignore_ascii_case("http://")
    {
        return url.get(7..);
    }
    None
}

/// Opens a validated external `http://` or `https://` URL using the platform's
/// browser launcher without invoking a shell.
///
/// Uses `open` on macOS, `xdg-open` on Linux, and
/// `rundll32.exe url.dll,FileProtocolHandler <url>` on Windows (never
/// `cmd /C start`, so query separators like `&` are never parsed by `cmd.exe`).
pub async fn open_browser_url(url: &str) -> Result<(), String> {
    let validated = validate_external_url(url).map_err(|error| error.to_string())?;
    let (program, args): (&str, Vec<&str>) = if cfg!(target_os = "macos") {
        ("open", vec![validated])
    } else if cfg!(target_os = "linux") {
        ("xdg-open", vec![validated])
    } else if cfg!(target_os = "windows") {
        // Invokes the URL handler directly without cmd.exe so query characters
        // like `&` are never interpreted as shell command separators.
        (
            "rundll32.exe",
            vec!["url.dll,FileProtocolHandler", validated],
        )
    } else {
        return Err("automatic browser opening is unsupported on this platform".to_owned());
    };

    let mut child = tokio::process::Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("browser launcher {program} failed: {error}"))?;

    match tokio::time::timeout(BROWSER_LAUNCH_WAIT, child.wait()).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(format!("browser launcher {program} exited with {status}")),
        Ok(Err(error)) => Err(format!("browser launcher {program} failed: {error}")),
        // Some Linux launchers keep the child alive while the spawned browser
        // runs; treat surviving past the startup window as a successful launch.
        Err(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_env_vars_trigger_headless_detection() {
        assert!(is_headless_or_ssh_from_env(|key| match key {
            "SSH_TTY" => Some("/dev/pts/1".to_owned()),
            "DISPLAY" => Some(":0".to_owned()),
            _ => None,
        }));
        assert!(is_headless_or_ssh_from_env(|key| match key {
            "SSH_CONNECTION" => Some("1.2.3.4 1234 5.6.7.8 22".to_owned()),
            "WAYLAND_DISPLAY" => Some("wayland-0".to_owned()),
            _ => None,
        }));
        assert!(is_headless_or_ssh_from_env(|key| match key {
            "SSH_CLIENT" => Some("1.2.3.4 1234 22".to_owned()),
            "DISPLAY" => Some(":0".to_owned()),
            _ => None,
        }));
        assert!(!is_headless_or_ssh_from_env(|key| match key {
            "DISPLAY" => Some(":0".to_owned()),
            _ => None,
        }));
        #[cfg(target_os = "linux")]
        assert!(is_headless_or_ssh_from_env(|_| None));
    }

    #[test]
    fn validate_external_url_rejects_disallowed_schemes_and_controls() {
        assert_eq!(
            validate_external_url("https://auth.openai.com/authorize?a=1&b=2"),
            Ok("https://auth.openai.com/authorize?a=1&b=2")
        );
        assert_eq!(
            validate_external_url("javascript:alert(1)"),
            Err(UrlValidationError::UnsupportedScheme)
        );
        assert_eq!(
            validate_external_url("https://example.com/a\nb"),
            Err(UrlValidationError::InvalidCharacter)
        );
    }
}
