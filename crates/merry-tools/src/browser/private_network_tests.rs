use super::{
    BROWSER_TAB_TOOL, BrowserConfig, BrowserSessionManager, BrowserTabTool,
    cdp::{BlockedNavigationReason, CdpNetworkGuard, evaluate_cdp_fetch_url},
};
use merry_core::{
    CapabilityPolicy, PendingToolCall, ToolCallArguments, ToolCallId, ToolCallResultStatus,
    ToolName,
};
use merry_runtime::{
    LivePolicyBaseline, LivePolicyHandle, NetworkAccessPolicy, PermissionedAction,
    RequestedCapability, ToolExecutionContext, ToolExecutionError, ToolExecutor,
};
use serde_json::json;
use std::sync::{Arc, Mutex as StdMutex};
use tokio_util::sync::CancellationToken;

fn open_call(url: &str) -> PendingToolCall {
    PendingToolCall::new(
        ToolCallId::try_from("call-private-1").expect("id"),
        ToolName::try_from(BROWSER_TAB_TOOL).expect("name"),
        ToolCallArguments::try_from(json!({ "action": "open", "url": url })).expect("args"),
    )
}

fn tab_tool_with_policy(policy: CapabilityPolicy) -> BrowserTabTool {
    let live_policy = LivePolicyHandle::for_network(NetworkAccessPolicy::new(policy, true));
    BrowserTabTool::new(Arc::new(BrowserSessionManager::new(
        BrowserConfig::default().with_live_network_policy(live_policy),
    )))
}

#[tokio::test]
async fn browser_tab_routes_private_networks_through_network_policy_and_keeps_metadata_blocked() {
    // 1. network = "ask" prompts per private host (RFC 1918, Tailscale IPv4, IPv6 ULA).
    let ask_tool = tab_tool_with_policy(CapabilityPolicy::Ask);
    for (url, expected_host) in [
        ("http://192.168.1.10:8080/", "192.168.1.10"),
        ("http://100.64.0.5:3000/ui", "100.64.0.5"),
        ("http://[fd7a:115c:a1e0::1]:8080/", "fd7a:115c:a1e0::1"),
    ] {
        let err = ask_tool
            .execute(
                open_call(url),
                ToolExecutionContext::new(CancellationToken::new()),
            )
            .await
            .expect_err("private host under network=ask must require approval");
        match err {
            ToolExecutionError::PermissionRequired(requirement) => {
                assert_eq!(
                    requirement.action(),
                    &PermissionedAction::NetworkUrl {
                        tool: BROWSER_TAB_TOOL.to_owned(),
                        url: url.to_owned(),
                        host: expected_host.to_owned(),
                    }
                );
                assert_eq!(
                    requirement.requested(),
                    &[RequestedCapability::NetworkDomain(expected_host.to_owned())]
                );
            }
            other => panic!("expected PermissionRequired for {url}, got {other:?}"),
        }
    }

    // 2. network = "deny" denies private hosts cleanly via network policy.
    let deny_tool = tab_tool_with_policy(CapabilityPolicy::Deny);
    let denied = deny_tool
        .execute(
            open_call("http://10.0.0.5:8080/"),
            ToolExecutionContext::new(CancellationToken::new()),
        )
        .await
        .expect("network deny returns failed outcome");
    assert_eq!(denied.status(), ToolCallResultStatus::Failed);
    assert_eq!(
        denied.diagnostic().expect("diag").code(),
        "browser_tab_network_denied"
    );

    // 3. Cloud metadata remains hard-blocked even when network = "allow".
    let allow_tool = tab_tool_with_policy(CapabilityPolicy::Allow);
    for metadata in [
        "http://100.100.100.200/latest/meta-data",
        "http://[fd00:ec2::254]/latest/meta-data",
    ] {
        let blocked = allow_tool
            .execute(
                open_call(metadata),
                ToolExecutionContext::new(CancellationToken::new()),
            )
            .await
            .expect("metadata returns failed outcome");
        assert_eq!(blocked.status(), ToolCallResultStatus::Failed);
        assert_eq!(
            blocked.diagnostic().expect("diag").code(),
            "browser_tab_ssrf_blocked",
            "expected metadata URL {metadata} to remain SSRF-blocked"
        );
    }
}

#[tokio::test]
async fn cdp_fetch_blocks_unapproved_private_subresources_and_allows_authorized_private_host() {
    let policy =
        LivePolicyHandle::for_network(NetworkAccessPolicy::new(CapabilityPolicy::Ask, true));
    let active_host = Arc::new(StdMutex::new(Some("docs.example.com".to_owned())));
    let guard = CdpNetworkGuard {
        allow_local: true,
        live_network_policy: Some(policy.clone()),
        once_domains: Arc::new(StdMutex::new(Vec::new())),
        active_authorized_host: Arc::clone(&active_host),
    };

    // Unapproved private subresources from a public page must stay blocked by SSRF.
    assert!(matches!(
        evaluate_cdp_fetch_url("http://192.168.1.1/api", false, &guard).await,
        Some(BlockedNavigationReason::Ssrf(_))
    ));
    assert!(matches!(
        evaluate_cdp_fetch_url("http://100.64.0.5/api", false, &guard).await,
        Some(BlockedNavigationReason::Ssrf(_))
    ));

    // Top-level navigation to an unapproved private IP requests domain approval.
    assert_eq!(
        evaluate_cdp_fetch_url("http://192.168.1.10:8080/", true, &guard).await,
        Some(BlockedNavigationReason::RequireReview {
            host: "192.168.1.10".to_owned(),
        })
    );

    // Once a private host is the active authorized tab, its own subresources proceed.
    *active_host.lock().expect("lock") = Some("192.168.1.10".to_owned());
    assert_eq!(
        evaluate_cdp_fetch_url("http://192.168.1.10:8080/app.js", false, &guard).await,
        None
    );
    // Cross-host private subresources on another unapproved IP stay blocked.
    assert!(matches!(
        evaluate_cdp_fetch_url("http://192.168.1.20:8080/api", false, &guard).await,
        Some(BlockedNavigationReason::Ssrf(_))
    ));

    // Without a live network policy installed, private targets stay fail-closed.
    let no_policy_guard = CdpNetworkGuard {
        allow_local: true,
        live_network_policy: None,
        once_domains: Arc::new(StdMutex::new(Vec::new())),
        active_authorized_host: Arc::new(StdMutex::new(None)),
    };
    assert!(matches!(
        evaluate_cdp_fetch_url("http://192.168.1.10:8080/", true, &no_policy_guard).await,
        Some(BlockedNavigationReason::Ssrf(_))
    ));

    // Cloud metadata stays blocked even when network = "allow".
    policy.replace_baseline(LivePolicyBaseline::new(
        false,
        None,
        Vec::new(),
        NetworkAccessPolicy::new(CapabilityPolicy::Allow, true),
    ));
    assert!(matches!(
        evaluate_cdp_fetch_url("http://100.100.100.200/latest/meta-data", true, &guard).await,
        Some(BlockedNavigationReason::Ssrf(_))
    ));
}
