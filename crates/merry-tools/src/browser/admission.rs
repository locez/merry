//! Unified browser URL admission (static SSRF, data URLs, live network policy, and DNS SSRF).

use crate::ssrf::{
    SsrfPolicy, check_ssrf_url, check_ssrf_url_static, effective_allow_local,
    validate_browser_data_url,
};
use merry_runtime::{LivePolicyHandle, NetworkAccessDecision, normalize_network_domain};
use std::time::Duration;
use url::Url;

/// Reason a browser URL failed admission before or after navigation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BrowserUrlAdmissionError {
    /// A `data:` URL violated the safe HTML/text allowlist or size budget.
    InvalidDataUrl(String),
    /// Blocked by static or DNS-resolved SSRF checks.
    Ssrf(String),
    /// Denied by network policy or disabled `browser.allow_local`.
    NetworkDenied(String),
    /// Requires interactive domain approval before proceeding.
    RequireReview { host: String },
}

/// Policy and mode parameters for [`evaluate_browser_url_admission`].
pub(crate) struct BrowserUrlAdmissionContext<'a> {
    pub(crate) allow_local: bool,
    pub(crate) live_network_policy: Option<&'a LivePolicyHandle>,
    pub(crate) once_domains: &'a [String],
    pub(crate) active_authorized_host: Option<&'a str>,
    pub(crate) is_document: bool,
    pub(crate) skip_dns_on_active_host: bool,
    pub(crate) dns_timeout: Option<Duration>,
    pub(crate) deny_subject: &'static str,
}

/// Evaluates network host admission for an already-open tab, treating the tab's
/// `active_authorized_host` (if matching `raw_host`) as an active once-grant
/// while still enforcing live `CapabilityPolicy::Deny` floors.
pub(crate) fn evaluate_network_host_with_active_tab(
    policy: &LivePolicyHandle,
    raw_host: &str,
    once_domains: &[String],
    active_authorized_host: Option<&str>,
) -> NetworkAccessDecision {
    if let Some(active) = active_authorized_host.and_then(normalize_network_domain)
        && normalize_network_domain(raw_host).as_deref() == Some(active.as_str())
    {
        let active_once = [active];
        return policy.evaluate_network_host(raw_host, &active_once);
    }
    policy.evaluate_network_host(raw_host, once_domains)
}

/// Runs the full browser URL admission pipeline:
/// 1. `data:` allowlist + `effective_allow_local`
/// 2. Unbypassable static SSRF check
/// 3. Live network host policy (with optional active-tab grant and document/subresource semantics)
/// 4. DNS-resolving SSRF gate (with optional timeout and active-host skip for same-host snapshots)
pub(crate) async fn evaluate_browser_url_admission(
    parsed: &Url,
    raw_url: &str,
    ctx: &BrowserUrlAdmissionContext<'_>,
) -> Result<(), BrowserUrlAdmissionError> {
    let allow_local = effective_allow_local(ctx.allow_local, ctx.live_network_policy);
    if parsed.scheme() == "data" {
        validate_browser_data_url(raw_url).map_err(BrowserUrlAdmissionError::InvalidDataUrl)?;
        if !allow_local {
            return Err(BrowserUrlAdmissionError::NetworkDenied(
                "local browser data: documents are disabled by browser.allow_local".to_owned(),
            ));
        }
        return Ok(());
    }

    let static_ssrf = SsrfPolicy::new(allow_local, ctx.live_network_policy.is_some());
    check_ssrf_url_static(parsed, static_ssrf).map_err(BrowserUrlAdmissionError::Ssrf)?;

    let allow_private = if let Some(raw_host) = parsed.host_str()
        && let Some(policy) = ctx.live_network_policy
    {
        match evaluate_network_host_with_active_tab(
            policy,
            raw_host,
            ctx.once_domains,
            ctx.active_authorized_host,
        ) {
            NetworkAccessDecision::Allow => true,
            NetworkAccessDecision::Deny => {
                return Err(BrowserUrlAdmissionError::NetworkDenied(format!(
                    "{} to {raw_host:?} is denied by current network policy",
                    ctx.deny_subject
                )));
            }
            NetworkAccessDecision::RequireReview => {
                // Under `network = "ask"`, top-level document navigations require
                // explicit approval; subresources on an already-authorized page may
                // load public CDN hosts only (private-network subresources remain
                // blocked by the DNS SSRF gate below).
                if ctx.is_document {
                    let host =
                        normalize_network_domain(raw_host).unwrap_or_else(|| raw_host.to_owned());
                    return Err(BrowserUrlAdmissionError::RequireReview { host });
                }
                false
            }
        }
    } else {
        false
    };

    let normalized_active = ctx
        .active_authorized_host
        .and_then(normalize_network_domain);
    let matches_active_authorized = ctx.skip_dns_on_active_host
        && normalized_active.is_some()
        && parsed.host_str().and_then(normalize_network_domain) == normalized_active;
    if !matches_active_authorized {
        let dns_ssrf = SsrfPolicy::new(allow_local, allow_private);
        if let Some(timeout) = ctx.dns_timeout {
            match tokio::time::timeout(timeout, check_ssrf_url(parsed, dns_ssrf)).await {
                Ok(Ok(_)) => {}
                Ok(Err(reason)) => return Err(BrowserUrlAdmissionError::Ssrf(reason)),
                Err(_) => {
                    return Err(BrowserUrlAdmissionError::Ssrf(format!(
                        "DNS resolution timed out during SSRF validation for {raw_url:?}"
                    )));
                }
            }
        } else {
            check_ssrf_url(parsed, dns_ssrf)
                .await
                .map_err(BrowserUrlAdmissionError::Ssrf)?;
        }
    }

    Ok(())
}
