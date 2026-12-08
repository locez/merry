//! Shared HTTP/SOCKS proxy policy contracts with strict URL validation and
//! credential redaction.

use std::{
    fmt,
    net::{Ipv4Addr, Ipv6Addr},
    num::NonZeroU16,
    str::FromStr,
};
use thiserror::Error;

/// Supported explicit proxy URL schemes.
const ALLOWED_PROXY_SCHEMES: [&str; 4] = ["http", "https", "socks5", "socks5h"];

/// Validation errors for [`ProxyUrl`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProxyUrlError {
    /// Input was empty or whitespace-only.
    #[error("proxy URL must not be blank")]
    Empty,
    /// Input contained ASCII or Unicode control characters.
    #[error("proxy URL must not contain control characters")]
    ControlChars,
    /// Input had leading, trailing, or internal whitespace.
    #[error("proxy URL must not contain whitespace")]
    Whitespace,
    /// Input lacked a `scheme://` prefix.
    #[error("proxy URL must include a scheme (http, https, socks5, or socks5h)")]
    MissingScheme,
    /// Scheme was not one of `http`, `https`, `socks5`, or `socks5h`.
    #[error("unsupported proxy URL scheme `{scheme}`; expected http, https, socks5, or socks5h")]
    UnsupportedScheme {
        /// Normalized offending scheme label.
        scheme: String,
    },
    /// Authority was missing a valid host.
    #[error("proxy URL must include a valid host")]
    MissingHost,
    /// Authority specified a malformed or out-of-range port.
    #[error("proxy URL contains an invalid port")]
    InvalidPort,
    /// Input included a non-empty path, query string, or fragment.
    #[error("proxy URL must not include a non-empty path, query, or fragment")]
    DisallowedComponent,
}

/// Validated explicit HTTP or SOCKS5 proxy endpoint URL.
///
/// Credentials embedded in userinfo (`user:pass@host`) are preserved internally
/// for transport configuration via [`Self::as_str`] and always redacted by
/// [`Debug`](fmt::Debug), [`Display`](fmt::Display), and [`Self::redacted`].
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ProxyUrl(String);

impl ProxyUrl {
    /// Validates and constructs an explicit proxy URL.
    ///
    /// Accepted schemes are `http`, `https`, `socks5`, and `socks5h` (normalized
    /// to lowercase). Non-empty paths, queries, fragments, whitespace, and
    /// control characters are rejected.
    pub fn new(raw: impl AsRef<str>) -> Result<Self, ProxyUrlError> {
        let raw = raw.as_ref();
        if raw.trim().is_empty() {
            return Err(ProxyUrlError::Empty);
        }
        if raw.chars().any(char::is_control) {
            return Err(ProxyUrlError::ControlChars);
        }
        if raw.chars().any(char::is_whitespace) {
            return Err(ProxyUrlError::Whitespace);
        }

        let Some((raw_scheme, rest)) = raw.split_once("://") else {
            return Err(ProxyUrlError::MissingScheme);
        };
        if raw_scheme.is_empty() {
            return Err(ProxyUrlError::MissingScheme);
        }
        let scheme = raw_scheme.to_ascii_lowercase();
        if !ALLOWED_PROXY_SCHEMES.contains(&scheme.as_str()) {
            return Err(ProxyUrlError::UnsupportedScheme { scheme });
        }

        if rest.contains('?') || rest.contains('#') || rest.contains('\\') {
            return Err(ProxyUrlError::DisallowedComponent);
        }

        let authority = match rest.split_once('/') {
            Some((authority, "")) => authority,
            Some((_, _non_empty_path)) => return Err(ProxyUrlError::DisallowedComponent),
            None => rest,
        };
        if authority.is_empty() {
            return Err(ProxyUrlError::MissingHost);
        }

        let hostport = match authority.rsplit_once('@') {
            Some((_userinfo, hostport)) => hostport,
            None => authority,
        };
        validate_hostport(hostport)?;

        Ok(Self(format!("{scheme}://{rest}")))
    }

    /// Returns the raw validated proxy URL string (may contain userinfo).
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns a diagnostic-safe representation with any URL userinfo redacted.
    #[must_use]
    pub fn redacted(&self) -> String {
        let Some((scheme, rest)) = self.0.split_once("://") else {
            return "<redacted>".to_owned();
        };
        let (authority, suffix) = match rest.strip_suffix('/') {
            Some(authority) => (authority, "/"),
            None => (rest, ""),
        };
        match authority.rsplit_once('@') {
            Some((_userinfo, hostport)) => format!("{scheme}://<redacted>@{hostport}{suffix}"),
            None => self.0.clone(),
        }
    }
}

impl fmt::Debug for ProxyUrl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("ProxyUrl")
            .field(&self.redacted())
            .finish()
    }
}

impl fmt::Display for ProxyUrl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.redacted())
    }
}

/// Outbound HTTP/SOCKS proxy routing policy for Merry HTTP clients.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub enum HttpProxyPolicy {
    /// Inherit standard process proxy environment variables (`HTTP_PROXY`,
    /// `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`).
    #[default]
    SystemEnv,
    /// Ignore process proxy environment variables and connect directly.
    Disabled,
    /// Route all requests through one explicit validated proxy URL while
    /// ignoring process proxy environment variables.
    Explicit(ProxyUrl),
}

impl HttpProxyPolicy {
    /// Convenience constructor for [`Self::Explicit`] with validated URL parsing.
    pub fn explicit(url: impl AsRef<str>) -> Result<Self, ProxyUrlError> {
        ProxyUrl::new(url).map(Self::Explicit)
    }
}

/// Scrubs `userinfo@` credentials from any `scheme://userinfo@host` URLs found
/// inside diagnostic text while keeping schemes, hosts, ports, and surrounding
/// message context intact.
#[must_use]
pub fn redact_url_userinfo_in_text(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0usize;

    while let Some(rel_sep) = text[cursor..].find("://") {
        let sep_idx = cursor + rel_sep;
        let auth_start = sep_idx + 3;
        if !has_valid_scheme_before(bytes, cursor, sep_idx) {
            output.push_str(&text[cursor..auth_start]);
            cursor = auth_start;
            continue;
        }

        let auth_end = find_authority_end(text, auth_start);
        let authority = &text[auth_start..auth_end];
        if let Some((_userinfo, hostport)) = authority.rsplit_once('@') {
            output.push_str(&text[cursor..auth_start]);
            output.push_str("<redacted>@");
            output.push_str(hostport);
            cursor = auth_end;
        } else {
            output.push_str(&text[cursor..auth_end]);
            cursor = auth_end;
        }
    }

    output.push_str(&text[cursor..]);
    output
}

fn has_valid_scheme_before(bytes: &[u8], floor: usize, sep_idx: usize) -> bool {
    if sep_idx == floor {
        return false;
    }
    let mut start = sep_idx;
    while start > floor {
        let b = bytes[start - 1];
        if b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.') {
            start -= 1;
        } else {
            break;
        }
    }
    start < sep_idx && bytes[start].is_ascii_alphabetic()
}

fn find_authority_end(text: &str, start: usize) -> usize {
    for (offset, ch) in text[start..].char_indices() {
        if ch.is_whitespace() || matches!(ch, '/' | '?' | '#') {
            return start + offset;
        }
    }
    text.len()
}

fn validate_hostport(hostport: &str) -> Result<(), ProxyUrlError> {
    if hostport.is_empty() {
        return Err(ProxyUrlError::MissingHost);
    }

    if let Some(after_open) = hostport.strip_prefix('[') {
        let Some((ipv6_host, rest)) = after_open.split_once(']') else {
            return Err(ProxyUrlError::MissingHost);
        };
        if Ipv6Addr::from_str(ipv6_host).is_err() {
            return Err(ProxyUrlError::MissingHost);
        }
        return match rest {
            "" => Ok(()),
            port_part => {
                let Some(port_str) = port_part.strip_prefix(':') else {
                    return Err(ProxyUrlError::InvalidPort);
                };
                validate_port(port_str)
            }
        };
    }

    if hostport.contains('[') || hostport.contains(']') {
        return Err(ProxyUrlError::MissingHost);
    }

    let (host, port_opt) = match hostport.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (hostport, None),
    };
    if !is_valid_non_ipv6_host(host) {
        return Err(ProxyUrlError::MissingHost);
    }
    if let Some(port) = port_opt {
        validate_port(port)?;
    }
    Ok(())
}

fn is_valid_non_ipv6_host(host: &str) -> bool {
    if host.is_empty() || host.starts_with('.') || host.contains("..") {
        return false;
    }
    if !host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
    {
        return false;
    }
    let trimmed = host.strip_suffix('.').unwrap_or(host);
    if trimmed.is_empty() {
        return false;
    }
    // Reject out-of-range numeric IPv4 lookalikes (e.g. `999.999.999.999`).
    if trimmed
        .split('.')
        .all(|label| !label.is_empty() && label.bytes().all(|b| b.is_ascii_digit()))
    {
        return Ipv4Addr::from_str(trimmed).is_ok();
    }
    true
}

fn validate_port(port_str: &str) -> Result<(), ProxyUrlError> {
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ProxyUrlError::InvalidPort);
    }
    let parsed = port_str
        .parse::<u16>()
        .map_err(|_| ProxyUrlError::InvalidPort)?;
    NonZeroU16::new(parsed).ok_or(ProxyUrlError::InvalidPort)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_supported_http_and_socks5_proxy_urls() {
        let cases = [
            ("http://127.0.0.1:8080", "http://127.0.0.1:8080"),
            (
                "https://proxy.example.test:8443/",
                "https://proxy.example.test:8443/",
            ),
            ("socks5://127.0.0.1:1080", "socks5://127.0.0.1:1080"),
            (
                "socks5h://proxy.internal:1080",
                "socks5h://proxy.internal:1080",
            ),
            ("HTTP://proxy.example.test", "http://proxy.example.test"),
            ("socks5h://[::1]:1080", "socks5h://[::1]:1080"),
            (
                "socks5://alice:s3cr3t@127.0.0.1:1080",
                "socks5://alice:s3cr3t@127.0.0.1:1080",
            ),
        ];

        for (input, expected) in cases {
            let parsed = ProxyUrl::new(input).expect("valid proxy URL");
            assert_eq!(parsed.as_str(), expected);
        }
    }

    #[test]
    fn rejects_invalid_or_unsupported_proxy_urls() {
        assert_eq!(ProxyUrl::new(""), Err(ProxyUrlError::Empty));
        assert_eq!(ProxyUrl::new("   "), Err(ProxyUrlError::Empty));
        assert_eq!(
            ProxyUrl::new("http://127.0.0.1:8080\n"),
            Err(ProxyUrlError::ControlChars)
        );
        assert_eq!(
            ProxyUrl::new(" http://127.0.0.1:8080"),
            Err(ProxyUrlError::Whitespace)
        );
        assert_eq!(
            ProxyUrl::new("127.0.0.1:8080"),
            Err(ProxyUrlError::MissingScheme)
        );
        assert_eq!(
            ProxyUrl::new("socks4://127.0.0.1:1080"),
            Err(ProxyUrlError::UnsupportedScheme {
                scheme: "socks4".to_owned(),
            })
        );
        assert_eq!(
            ProxyUrl::new("ftp://proxy.example.test"),
            Err(ProxyUrlError::UnsupportedScheme {
                scheme: "ftp".to_owned(),
            })
        );
        assert_eq!(ProxyUrl::new("http://"), Err(ProxyUrlError::MissingHost));
        assert_eq!(
            ProxyUrl::new("http://alice:pass@"),
            Err(ProxyUrlError::MissingHost)
        );
        assert_eq!(
            ProxyUrl::new("http://[::1"),
            Err(ProxyUrlError::MissingHost)
        );
        assert_eq!(
            ProxyUrl::new("http://::1:1080"),
            Err(ProxyUrlError::MissingHost)
        );
        assert_eq!(
            ProxyUrl::new("http://127.0.0.1:0"),
            Err(ProxyUrlError::InvalidPort)
        );
        assert_eq!(
            ProxyUrl::new("http://127.0.0.1:70000"),
            Err(ProxyUrlError::InvalidPort)
        );
        assert_eq!(
            ProxyUrl::new("http://127.0.0.1:"),
            Err(ProxyUrlError::InvalidPort)
        );
        assert_eq!(
            ProxyUrl::new("http://127.0.0.1:8080/path"),
            Err(ProxyUrlError::DisallowedComponent)
        );
        assert_eq!(
            ProxyUrl::new("http://127.0.0.1:8080?x=1"),
            Err(ProxyUrlError::DisallowedComponent)
        );
        assert_eq!(
            ProxyUrl::new("http://127.0.0.1:8080#frag"),
            Err(ProxyUrlError::DisallowedComponent)
        );
        assert_eq!(
            ProxyUrl::new(r"http://127.0.0.1\secret"),
            Err(ProxyUrlError::DisallowedComponent)
        );
        assert_eq!(
            ProxyUrl::new("http://[::::]:1080"),
            Err(ProxyUrlError::MissingHost)
        );
        assert_eq!(
            ProxyUrl::new("http://[1:2:3:4:5:6:7:8:9]:1080"),
            Err(ProxyUrlError::MissingHost)
        );
        assert_eq!(
            ProxyUrl::new("http://bad\"host:8080"),
            Err(ProxyUrlError::MissingHost)
        );
        assert_eq!(
            ProxyUrl::new("http://foo!bar:8080"),
            Err(ProxyUrlError::MissingHost)
        );
        assert_eq!(
            ProxyUrl::new("http://999.999.999.999:8080"),
            Err(ProxyUrlError::MissingHost)
        );
    }

    #[test]
    fn redacts_proxy_userinfo_in_debug_display_and_diagnostic_text() {
        for raw in [
            "socks5h://alice:hunter2@127.0.0.1:1080",
            "socks5h://alice:p)ss@127.0.0.1:1080",
            "socks5h://alice:a,b;c'd@127.0.0.1:1080",
            "socks5h://alice:q\"r>s@127.0.0.1:1080",
        ] {
            let proxy = ProxyUrl::new(raw).expect("valid URL");
            let debug = format!("{proxy:?}");
            let display = format!("{proxy}");
            assert!(
                !debug.contains("alice"),
                "debug leaked userinfo for {raw}: {debug}"
            );
            assert!(
                !display.contains("alice"),
                "display leaked userinfo for {raw}: {display}"
            );
            assert_eq!(display, "socks5h://<redacted>@127.0.0.1:1080");
        }

        let diagnostic =
            "error sending request via (socks5://bob:p)s,s;x'y@proxy.test:1080): refused";
        assert_eq!(
            redact_url_userinfo_in_text(diagnostic),
            "error sending request via (socks5://<redacted>@proxy.test:1080): refused"
        );
        assert_eq!(
            redact_url_userinfo_in_text("contact ops@example.test for help"),
            "contact ops@example.test for help"
        );
        assert_eq!(
            redact_url_userinfo_in_text("see (https://example.test) or ops@example.test"),
            "see (https://example.test) or ops@example.test"
        );
    }
}
