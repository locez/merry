//! Release tag resolution, allowlisted HTTPS fetching, and streaming SHA-256
//! download verification.

use super::enabled::UpdateError;
use reqwest::{Client, Url, header, redirect};
use semver::Version;
use sha2::{Digest, Sha256};
use std::{path::Path, time::Duration};
use tokio::{fs::File, io::AsyncWriteExt};
use tokio_util::sync::CancellationToken;

pub(super) const DEFAULT_RELEASE_BASE_URL: &str = "https://github.com/locez/merry";
pub(super) const MAX_SHA256SUMS_BYTES: u64 = 64 * 1024;
pub(super) const MAX_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const USER_AGENT: &str = concat!("merry-cli/", env!("CARGO_PKG_VERSION"));

const ALLOWED_DOWNLOAD_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

#[derive(Debug, Clone)]
pub(super) struct ReleaseSource {
    base_url: Url,
    allow_insecure_loopback: bool,
    allowed_hosts: Vec<String>,
}

impl ReleaseSource {
    pub(super) fn github_default() -> Self {
        Self {
            base_url: Url::parse(DEFAULT_RELEASE_BASE_URL)
                .expect("default GitHub release URL should be valid"),
            allow_insecure_loopback: false,
            allowed_hosts: ALLOWED_DOWNLOAD_HOSTS
                .iter()
                .map(|host| (*host).to_owned())
                .collect(),
        }
    }

    #[cfg(test)]
    pub(super) fn for_test_server(base_url: &str) -> Self {
        let parsed = Url::parse(base_url).expect("test server base URL should be valid");
        let host = parsed
            .host_str()
            .expect("test server base URL should have a host")
            .to_owned();
        Self {
            base_url: parsed,
            allow_insecure_loopback: true,
            allowed_hosts: vec![host],
        }
    }

    pub(super) fn latest_release_url(&self) -> Result<Url, UpdateError> {
        let base = self.base_url.as_str().trim_end_matches('/');
        Url::parse(&format!("{base}/releases/latest"))
            .map_err(|source| UpdateError::Network(format!("invalid release URL: {source}")))
    }

    pub(super) fn release_asset_url(
        &self,
        tag: &str,
        asset_name: &str,
    ) -> Result<Url, UpdateError> {
        let base = self.base_url.as_str().trim_end_matches('/');
        Url::parse(&format!("{base}/releases/download/{tag}/{asset_name}"))
            .map_err(|source| UpdateError::Network(format!("invalid asset URL: {source}")))
    }

    pub(super) fn validate_url(&self, url: &Url) -> Result<(), UpdateError> {
        let scheme_ok = url.scheme() == "https"
            || (self.allow_insecure_loopback
                && url.scheme() == "http"
                && matches!(url.host_str(), Some("127.0.0.1" | "localhost")));
        if !scheme_ok {
            return Err(UpdateError::DisallowedUrl {
                url: url.to_string(),
                reason: format!("scheme `{}` is not allowed", url.scheme()),
            });
        }
        let Some(host) = url.host_str() else {
            return Err(UpdateError::DisallowedUrl {
                url: url.to_string(),
                reason: "URL is missing a host".to_owned(),
            });
        };
        if !self
            .allowed_hosts
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(host))
        {
            return Err(UpdateError::DisallowedUrl {
                url: url.to_string(),
                reason: format!("host `{host}` is not in the release download allowlist"),
            });
        }
        Ok(())
    }

    fn build_client(
        &self,
        timeout: Duration,
        follow_redirects: bool,
    ) -> Result<Client, UpdateError> {
        let policy = if follow_redirects {
            let source = self.clone();
            redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() >= MAX_REDIRECTS {
                    return attempt.error("too many HTTP redirects");
                }
                if let Err(error) = source.validate_url(attempt.url()) {
                    return attempt.error(error);
                }
                attempt.follow()
            })
        } else {
            redirect::Policy::none()
        };

        Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(10).min(timeout))
            .timeout(timeout)
            .redirect(policy)
            .build()
            .map_err(|source| {
                UpdateError::Network(format!("failed to build HTTP client: {source}"))
            })
    }

    /// Resolves the latest release tag by inspecting `/releases/latest` redirects
    /// without consuming GitHub API rate limits or downloading the HTML page.
    pub(super) async fn resolve_latest_version(
        &self,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Version, UpdateError> {
        let client = self.build_client(timeout, false)?;
        let mut current_url = self.latest_release_url()?;
        self.validate_url(&current_url)?;

        for _ in 0..=MAX_REDIRECTS {
            let response = tokio::select! {
                _ = cancel.cancelled() => return Err(UpdateError::Cancelled),
                res = client.get(current_url.clone()).send() => {
                    res.map_err(|source| UpdateError::Network(format!("failed to query latest release: {source}")))?
                }
            };

            if response.status().is_redirection() {
                let Some(location) = response
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                else {
                    return Err(UpdateError::Network(
                        "latest release redirect did not include a Location header".to_owned(),
                    ));
                };
                let next_url = current_url.join(location).map_err(|source| {
                    UpdateError::Network(format!(
                        "invalid redirect Location `{location}`: {source}"
                    ))
                })?;
                self.validate_url(&next_url)?;
                if let Some(tag) = extract_release_tag_from_url(&next_url) {
                    return parse_release_version(tag);
                }
                current_url = next_url;
                continue;
            }

            if !response.status().is_success() {
                return Err(UpdateError::Network(format!(
                    "latest release check returned HTTP {}",
                    response.status()
                )));
            }
            if let Some(tag) = extract_release_tag_from_url(response.url()) {
                return parse_release_version(tag);
            }
            return Err(UpdateError::Network(format!(
                "could not resolve release tag from {}",
                response.url()
            )));
        }

        Err(UpdateError::Network(
            "too many redirects while resolving latest Merry release".to_owned(),
        ))
    }

    /// Downloads `SHA256SUMS.txt` for `tag` with a strict byte cap.
    pub(super) async fn download_sha256sums(
        &self,
        tag: &str,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<String, UpdateError> {
        let client = self.build_client(timeout, true)?;
        let url = self.release_asset_url(tag, "SHA256SUMS.txt")?;
        self.validate_url(&url)?;

        let mut response = tokio::select! {
            _ = cancel.cancelled() => return Err(UpdateError::Cancelled),
            res = client.get(url.clone()).send() => {
                res.map_err(|source| map_reqwest_error("failed to download SHA256SUMS.txt", source))?
            }
        };
        if !response.status().is_success() {
            return Err(UpdateError::Network(format!(
                "downloading SHA256SUMS.txt failed with HTTP {}",
                response.status()
            )));
        }
        if response
            .content_length()
            .is_some_and(|len| len > MAX_SHA256SUMS_BYTES)
        {
            return Err(UpdateError::ResponseTooLarge {
                asset: "SHA256SUMS.txt".to_owned(),
                max_bytes: MAX_SHA256SUMS_BYTES,
            });
        }

        let mut bytes = Vec::new();
        while let Some(chunk) = tokio::select! {
            _ = cancel.cancelled() => return Err(UpdateError::Cancelled),
            next = response.chunk() => {
                next.map_err(|source| {
                    UpdateError::Network(format!("error reading SHA256SUMS.txt stream: {source}"))
                })?
            }
        } {
            if (bytes.len() as u64).saturating_add(chunk.len() as u64) > MAX_SHA256SUMS_BYTES {
                return Err(UpdateError::ResponseTooLarge {
                    asset: "SHA256SUMS.txt".to_owned(),
                    max_bytes: MAX_SHA256SUMS_BYTES,
                });
            }
            bytes.extend_from_slice(&chunk);
        }

        String::from_utf8(bytes)
            .map_err(|_| UpdateError::Network("SHA256SUMS.txt is not valid UTF-8".to_owned()))
    }

    /// Streams `archive_name` to `dest_path`, enforcing `max_bytes` and
    /// verifying its SHA-256 digest against `expected_sha256`.
    pub(super) async fn download_archive_and_verify(
        &self,
        tag: &str,
        archive_name: &str,
        expected_sha256: &str,
        dest_path: &Path,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<u64, UpdateError> {
        let client = self.build_client(timeout, true)?;
        let url = self.release_asset_url(tag, archive_name)?;
        self.validate_url(&url)?;

        let mut response = tokio::select! {
            _ = cancel.cancelled() => return Err(UpdateError::Cancelled),
            res = client.get(url.clone()).send() => {
                res.map_err(|source| map_reqwest_error("failed to download release archive", source))?
            }
        };
        if !response.status().is_success() {
            return Err(UpdateError::Network(format!(
                "downloading {archive_name} failed with HTTP {}",
                response.status()
            )));
        }
        if response
            .content_length()
            .is_some_and(|len| len > MAX_ARCHIVE_BYTES)
        {
            return Err(UpdateError::ResponseTooLarge {
                asset: archive_name.to_owned(),
                max_bytes: MAX_ARCHIVE_BYTES,
            });
        }

        let mut file = File::create(dest_path).await.map_err(|source| {
            UpdateError::Network(format!(
                "failed to create temp archive {}: {source}",
                dest_path.display()
            ))
        })?;
        let mut hasher = Sha256::new();
        let mut downloaded = 0_u64;

        while let Some(chunk) = tokio::select! {
            _ = cancel.cancelled() => return Err(UpdateError::Cancelled),
            next = response.chunk() => {
                next.map_err(|source| {
                    UpdateError::Network(format!("error streaming {archive_name}: {source}"))
                })?
            }
        } {
            downloaded = downloaded.saturating_add(chunk.len() as u64);
            if downloaded > MAX_ARCHIVE_BYTES {
                return Err(UpdateError::ResponseTooLarge {
                    asset: archive_name.to_owned(),
                    max_bytes: MAX_ARCHIVE_BYTES,
                });
            }
            hasher.update(&chunk);
            file.write_all(&chunk).await.map_err(|source| {
                UpdateError::Network(format!(
                    "failed writing downloaded archive {}: {source}",
                    dest_path.display()
                ))
            })?;
        }
        file.flush().await.map_err(|source| {
            UpdateError::Network(format!(
                "failed flushing downloaded archive {}: {source}",
                dest_path.display()
            ))
        })?;

        let actual = hex_encode_lower(&hasher.finalize());
        if !actual.eq_ignore_ascii_case(expected_sha256) {
            return Err(UpdateError::ChecksumMismatch {
                asset: archive_name.to_owned(),
                expected: expected_sha256.to_ascii_lowercase(),
                actual,
            });
        }

        Ok(downloaded)
    }
}

/// Parses a `SHA256SUMS.txt` file and returns the 64-character lowercase hex
/// digest matching `archive_name`.
pub(super) fn parse_sha256sum(contents: &str, archive_name: &str) -> Result<String, UpdateError> {
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(file) = parts.next() else {
            continue;
        };
        let file = file.strip_prefix('*').unwrap_or(file);
        let file = file.strip_prefix("./").unwrap_or(file);
        if file == archive_name {
            if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(UpdateError::Network(format!(
                    "malformed SHA-256 checksum for `{archive_name}` in SHA256SUMS.txt"
                )));
            }
            return Ok(hash.to_ascii_lowercase());
        }
    }
    Err(UpdateError::ChecksumMissing {
        asset: archive_name.to_owned(),
    })
}

/// Parses a release version string with or without a leading `v`.
pub(super) fn parse_release_version(raw: &str) -> Result<Version, UpdateError> {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix('v').unwrap_or(trimmed);
    Version::parse(stripped).map_err(|_| UpdateError::InvalidVersion {
        raw: raw.to_owned(),
    })
}

fn extract_release_tag_from_url(url: &Url) -> Option<&str> {
    let segments: Vec<&str> = url.path_segments()?.collect();
    let tag_pos = segments.iter().rposition(|&seg| seg == "tag")?;
    let tag = *segments.get(tag_pos + 1)?;
    (!tag.is_empty()).then_some(tag)
}

fn map_reqwest_error(context: &str, source: reqwest::Error) -> UpdateError {
    // Preserve typed disallowed-URL failures raised inside the redirect policy.
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(&source);
    while let Some(err) = current {
        if let Some(update_err) = err.downcast_ref::<UpdateError>() {
            return match update_err {
                UpdateError::DisallowedUrl { url, reason } => UpdateError::DisallowedUrl {
                    url: url.clone(),
                    reason: reason.clone(),
                },
                _ => UpdateError::Network(format!("{context}: {source}")),
            };
        }
        current = err.source();
    }
    UpdateError::Network(format!("{context}: {source}"))
}

fn hex_encode_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}
