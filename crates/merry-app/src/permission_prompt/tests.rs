use super::*;
use merry::events::{PendingToolCall, ToolCallArguments, ToolCallId, ToolName};
use merry::permissions::{
    ChannelPermissionAdmissionSource, PermissionAdmissionContext, PermissionAdmissionDecision,
    PermissionAdmissionSource, parse_permission_request,
};
use tokio_util::sync::CancellationToken;

fn capture_review_request(
    args: serde_json::Value,
    fallback: Option<HostFallbackReason>,
) -> PermissionReviewRequest {
    let call = PendingToolCall::new(
        ToolCallId::new("call-view-test").expect("valid id"),
        ToolName::new("request_permissions").expect("valid name"),
        ToolCallArguments::try_from(args).expect("valid args"),
    );
    let req = parse_permission_request(&call).expect("parse request");
    let (source, mut rx) = ChannelPermissionAdmissionSource::channel(1);
    let mut ctx = PermissionAdmissionContext::new(CancellationToken::new());
    if let Some(reason) = fallback {
        ctx = ctx.with_host_fallback_reason(reason);
    }
    let fut = source.review(req, ctx);
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("rt");
    rt.block_on(async {
        let mut fut = std::pin::pin!(fut);
        tokio::select! {
            _ = &mut fut => panic!("should wait for host response"),
            pending = rx.recv() => pending.expect("request arrived"),
        }
    })
}

#[test]
fn view_builds_dynamic_titles_human_labels_sandbox_badges_and_safe_defaults() {
    // 1. Network request in Ask mode -> Allow once default, Allow for session present, no AI reviewer hint.
    let net_req = capture_review_request(
        serde_json::json!({
            "reason": "Fetch dependencies",
            "requested": { "network": true },
            "for_action": { "command": "cargo fetch", "cwd": "." }
        }),
        None,
    );
    let net_view = PermissionReviewView::from_request_with_presentation(
        &net_req,
        1,
        PermissionReviewPresentation::new(
            Some(PermissionSandboxSummary::from_mode(
                SandboxMode::Workspace,
                true,
            )),
            false,
        ),
    );
    assert_eq!(net_view.title, "Network access");
    assert_eq!(
        net_view.sandbox_badge.as_deref(),
        Some("Sandbox: workspace (rw)")
    );
    assert!(net_view.allows_session_scope);
    assert_eq!(net_view.options.len(), 3);
    assert_eq!(
        net_view.options[net_view.default_option_index()].action,
        PermissionOptionAction::AllowOnce
    );
    assert!(
        !net_view
            .note_placeholder(PermissionOptionAction::AllowOnce)
            .contains("AI reviewer")
    );
    assert!(
        net_view
            .note_placeholder(PermissionOptionAction::Deny)
            .contains("tell the agent")
    );

    // 2. Host integration + AI hold -> high risk, defaults to Deny, title reflects integration.
    let ssh_req = capture_review_request(
        serde_json::json!({
            "reason": "Push branch",
            "requested": { "host_integrations": ["ssh-agent"] },
            "for_action": { "command": "git push origin feat/x", "cwd": "." }
        }),
        Some(HostFallbackReason::ModelDenied(
            match PermissionAdmissionDecision::denied("Requires explicit push confirmation.") {
                PermissionAdmissionDecision::Denied(review) => review,
                PermissionAdmissionDecision::Approved(_) => unreachable!(),
            },
        )),
    );
    let ssh_view = PermissionReviewView::from_request_with_presentation(
        &ssh_req,
        2,
        PermissionReviewPresentation::new(
            Some(PermissionSandboxSummary::from_mode(SandboxMode::Off, true)),
            true,
        ),
    );
    assert_eq!(ssh_view.title, "Host integration: ssh-agent");
    assert_eq!(
        ssh_view.sandbox_badge.as_deref(),
        Some("Sandbox: off (unrestricted)")
    );
    assert!(ssh_view.is_high_risk);
    assert_eq!(
        ssh_view.options[ssh_view.default_option_index()].action,
        PermissionOptionAction::Deny
    );
    assert!(
        ssh_view
            .note_placeholder(PermissionOptionAction::AllowOnce)
            .contains("AI reviewer")
    );
    let lines = permission_review_lines_for_view(&ssh_view).join("\n");
    assert!(lines.contains("+ Host integration: ssh-agent"), "{lines}");
    assert!(!lines.contains("auth:"), "{lines}");

    // 3. External path read and write requests produce explicit titles and capability labels.
    let read_req = capture_review_request(
        serde_json::json!({
            "reason": "Inspect hosts file",
            "requested": { "paths": [{ "path": "/etc/hosts", "access": "ro" }] },
            "for_action": { "command": "cat /etc/hosts", "cwd": "." }
        }),
        None,
    );
    let read_view = PermissionReviewView::from_request(&read_req, 1);
    assert_eq!(read_view.title, "External file read");
    assert!(read_view.allows_session_scope);
    assert_eq!(
        read_view.options[read_view.default_option_index()].action,
        PermissionOptionAction::AllowOnce
    );

    let write_req = capture_review_request(
        serde_json::json!({
            "reason": "Write report",
            "requested": { "paths": [{ "path": "/tmp/out.txt", "access": "rw" }] },
            "for_action": { "command": "touch /tmp/out.txt", "cwd": "." }
        }),
        None,
    );
    let write_view = PermissionReviewView::from_request(&write_req, 1);
    assert_eq!(write_view.title, "External file write");

    // 4. Destructive git command defaults to Deny and disables session scope.
    let destructive_req = capture_review_request(
        serde_json::json!({
            "reason": "Reset working tree",
            "requested": { "network": true },
            "for_action": { "command": "git reset --hard HEAD", "cwd": "." }
        }),
        None,
    );
    let destructive_view = PermissionReviewView::from_request(&destructive_req, 1);
    assert_eq!(destructive_view.title, "Destructive action");
    assert!(destructive_view.is_high_risk);
    assert!(!destructive_view.allows_session_scope);
    assert_eq!(destructive_view.options.len(), 2);
    assert_eq!(
        destructive_view.options[destructive_view.default_option_index()].action,
        PermissionOptionAction::Deny
    );

    // 5. Note validation and UTF-8-safe TUI sanitization honor runtime bounds.
    assert!(validate_host_user_note(&"x".repeat(2049)).is_err());
    assert!(validate_host_user_note("bad\u{0000}note").is_err());
    let long_utf8 = "中".repeat(800); // 2400 bytes > 2048
    let sanitized = sanitize_tui_user_note(&format!("  {long_utf8}\u{0007}  "))
        .expect("sanitized note should remain non-empty");
    assert!(sanitized.len() <= merry::permissions::MAX_PERMISSION_USER_NOTE_BYTES);
    assert!(!sanitized.contains('\u{0007}'));
}

#[test]
fn workspace_persistence_option_enforces_redlines_for_protected_git_host_and_critical() {
    let presentation =
        PermissionReviewPresentation::new(Some(PermissionSandboxSummary::WorkspaceReadWrite), true)
            .with_workspace_persistence(true);

    // 1. Ordinary network request offers AllowWorkspace (4 options).
    let net_req = capture_review_request(
        serde_json::json!({
            "requested": { "network": true },
            "for_action": { "command": "curl https://docs.rs", "cwd": "." }
        }),
        None,
    );
    let net_view = PermissionReviewView::from_request_with_presentation(&net_req, 1, presentation);
    assert!(net_view.allows_workspace_persistence);
    assert_eq!(net_view.options.len(), 4);
    assert_eq!(
        net_view.options[2].action,
        PermissionOptionAction::AllowWorkspace
    );
    assert!(headless_choice_prompt(&net_view).contains("3=workspace"));

    // 2. Host integration offers AllowSession but NEVER AllowWorkspace.
    let ssh_req = capture_review_request(
        serde_json::json!({
            "requested": { "host_integrations": ["ssh-agent"] },
            "for_action": { "command": "ssh-add -l", "cwd": "." }
        }),
        None,
    );
    let ssh_view = PermissionReviewView::from_request_with_presentation(&ssh_req, 1, presentation);
    assert!(ssh_view.allows_session_scope);
    assert!(!ssh_view.allows_workspace_persistence);
    assert!(
        ssh_view
            .options
            .iter()
            .all(|o| o.action != PermissionOptionAction::AllowWorkspace)
    );

    // 3. .git path NEVER offers AllowWorkspace or AllowSession.
    let git_req = capture_review_request(
        serde_json::json!({
            "requested": { "paths": [{ "path": ".git/config", "access": "rw" }] },
            "for_action": { "command": "cat .git/config", "cwd": "." }
        }),
        None,
    );
    let git_view = PermissionReviewView::from_request_with_presentation(&git_req, 1, presentation);
    assert!(!git_view.allows_session_scope);
    assert!(!git_view.allows_workspace_persistence);

    // 4. Protected target / destructive triggers and disabled presentation
    //    never offer AllowWorkspace and default to Deny.
    let model_denied_req = capture_review_request(
        serde_json::json!({
            "requested": { "network": true },
            "for_action": { "command": "curl https://evil.invalid", "cwd": "." }
        }),
        Some(HostFallbackReason::ModelDenied(
            match PermissionAdmissionDecision::denied("Blocked exfiltration") {
                PermissionAdmissionDecision::Denied(review) => review,
                PermissionAdmissionDecision::Approved(_) => unreachable!(),
            },
        )),
    );
    let denied_view = PermissionReviewView::from_request_with_presentation(
        &model_denied_req,
        1,
        presentation.with_workspace_persistence(false),
    );
    assert!(!denied_view.allows_workspace_persistence);
    assert_eq!(
        denied_view.options[denied_view.default_option_index()].action,
        PermissionOptionAction::Deny
    );

    let protected_req = capture_review_request(
        serde_json::json!({
            "requested": { "paths": [{ "path": "/tmp/file.txt", "access": "rw" }] },
            "for_action": { "command": "git reset --hard HEAD", "cwd": "." }
        }),
        None,
    );
    let protected_view =
        PermissionReviewView::from_request_with_presentation(&protected_req, 1, presentation);
    assert!(!protected_view.allows_session_scope);
    assert!(!protected_view.allows_workspace_persistence);
    assert_eq!(
        protected_view.options[protected_view.default_option_index()].action,
        PermissionOptionAction::Deny
    );
}

#[test]
fn network_domain_review_view_uses_domain_labels_target_section_and_four_options() {
    use merry::permissions::PermissionRequest;

    let call = PendingToolCall::new(
        ToolCallId::new("call-domain-view").expect("valid id"),
        ToolName::new("web_fetch").expect("valid name"),
        ToolCallArguments::try_from(serde_json::json!({ "url": "https://docs.rs/tokio" }))
            .expect("valid args"),
    );
    let req = PermissionRequest::for_network_url(
        &call,
        "web_fetch",
        "https://docs.rs/tokio",
        "docs.rs",
        Some("Fetch docs.rs page".to_owned()),
    )
    .expect("valid network domain request");

    let (source, mut rx) = ChannelPermissionAdmissionSource::channel(1);
    let fut = source.review(
        req,
        PermissionAdmissionContext::new(CancellationToken::new()),
    );
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("rt");
    let pending = rt.block_on(async {
        let mut fut = std::pin::pin!(fut);
        tokio::select! {
            _ = &mut fut => panic!("should wait for host response"),
            pending = rx.recv() => pending.expect("request arrived"),
        }
    });

    let presentation = PermissionReviewPresentation::new(
        Some(PermissionSandboxSummary::from_mode(
            SandboxMode::Workspace,
            true,
        )),
        false,
    )
    .with_workspace_persistence(true);
    let view = PermissionReviewView::from_request_with_presentation(&pending, 1, presentation);

    assert_eq!(view.title, "Network domain: docs.rs");
    assert!(view.is_file_action);
    assert_eq!(view.command, "web_fetch https://docs.rs/tokio");
    assert_eq!(
        view.capabilities,
        vec![PermissionCapabilityBadge::NetworkDomain(
            "docs.rs".to_owned()
        )]
    );
    let labels: Vec<&str> = view.options.iter().map(|o| o.label.as_str()).collect();
    assert_eq!(
        labels,
        vec![
            "Allow once",
            "Allow domain docs.rs for this session",
            "Allow domain docs.rs for workspace",
            "Deny",
        ]
    );
    let lines = permission_review_lines_for_view(&view).join("\n");
    assert!(lines.contains("+ Network domain: docs.rs"), "{lines}");
    assert!(
        lines.contains("Target:   web_fetch https://docs.rs/tokio"),
        "{lines}"
    );
    assert!(!lines.contains("Cwd:"), "{lines}");
}
