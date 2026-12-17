//! Pre-execution action policy and process-lane admission evaluator.
//!
//! This module is the pure, synchronous decision layer sitting strictly ahead
//! of tool dispatch: given snapshotted policy/lane inputs and an optional
//! preflight [`ActionProposal`], it returns a deterministic
//! [`ToolAdmissionOutcome`] without locking session state or performing I/O.

use std::sync::Arc;

use super::{process_execution::ProcessExecutionAdmission, state::ProcessExecutionLanes};
use crate::{
    ActionProposal, ActionReviewTrigger, ProcessActionIntent, ProcessPermissionProfileId,
    ToolActionKind,
    action_policy::{
        ActionPolicyDecision, DefaultActionPolicy, classify_tool_action_risk,
        is_local_workspace_effect_process_action_proposal, is_low_risk_apply_patch_proposal,
        is_low_risk_process_action_proposal, is_read_only_shell_process_action_proposal,
    },
    process_tool::process_call_requests_permission,
    tool::ActionProposalEvidence,
};
use merry_core::PendingToolCall;

/// Read-only runtime policy inputs snapshotted before evaluating one tool call.
pub(super) struct ToolAdmissionInput<'a> {
    pub(super) pending: &'a PendingToolCall,
    pub(super) action_kind: ToolActionKind,
    pub(super) low_risk_workspace_patch_lane: bool,
    pub(super) allow_low_risk_workspace_patches: bool,
    pub(super) permissioned_network_lane: bool,
    pub(super) allow_permissioned_network_tools: bool,
    pub(super) plan_mode_active: bool,
    pub(super) deny_trusted_external: bool,
    pub(super) fully_trusted: bool,
    pub(super) process_lanes: &'a ProcessExecutionLanes,
}

/// Deterministic admission outcome consumed by tool execution dispatch.
pub(super) enum ToolAdmissionOutcome {
    /// Blocked by the Plan Mode read-only edit gate.
    DenyPlanModeReadOnly,
    /// Blocked fail-closed because read-only scope denies `TrustedExternal` calls (`mcp_call`).
    DenyReadOnlyTrustedExternal,
    /// Blocked by default action policy with no matching admitted lane.
    DenyActionPolicy,
    /// Admitted to the generic registered [`crate::ToolExecutor`].
    ExecuteGeneric {
        decision: ActionPolicyDecision,
        approved_proposal: Option<ActionProposal>,
    },
    /// Admitted to a concrete process runner lane, optionally requiring a
    /// structured high-risk action review round before execution.
    ExecuteProcess {
        proposal: ActionProposal,
        admission: ProcessExecutionAdmission,
        review_triggers: Vec<ActionReviewTrigger>,
    },
    /// Routed to the permissioned process review and execution service.
    RequireProcessPermissionRequest { intent: ProcessActionIntent },
}

/// Returns whether the runtime must request a read-only [`ActionProposal`]
/// preflight from the tool executor before evaluating admission.
pub(super) fn requires_action_preflight(
    action_kind: ToolActionKind,
    proposals_enabled: bool,
    fully_trusted: bool,
) -> bool {
    if !action_kind.is_mutating() || !proposals_enabled {
        return false;
    }
    let default_allowed = DefaultActionPolicy.decide(action_kind).is_allowed();
    !default_allowed || (fully_trusted && action_kind != ToolActionKind::Network)
}

/// Returns whether a workspace patch proposal modifies ONLY workspace-relative
/// Markdown planning documents allowed during Plan Mode.
pub(super) fn is_plan_mode_allowed_doc_patch(proposal: &ActionProposal) -> bool {
    let ActionProposalEvidence::WorkspacePatch(patch) = proposal.evidence() else {
        return false;
    };
    !patch.changes().is_empty()
        && patch
            .changes()
            .iter()
            .all(|change| crate::plan::is_plan_mode_allowed_doc_path(change.relative_path()))
}

/// Evaluates hard policy, Plan Mode edit gating, and configured execution lanes.
pub(super) fn evaluate_tool_admission(
    input: &ToolAdmissionInput<'_>,
    proposal: Option<ActionProposal>,
) -> ToolAdmissionOutcome {
    // Read-only subagent fail-closed gate: deny `TrustedExternal` (e.g.
    // `mcp_call`) even under fully-trusted permission mode while keeping
    // read-only discovery (`mcp_search`) admitted and tool specs static.
    if input.action_kind == ToolActionKind::TrustedExternal && input.deny_trusted_external {
        return ToolAdmissionOutcome::DenyReadOnlyTrustedExternal;
    }

    // Plan Mode edit gate: allow `apply_patch` ONLY on workspace-relative
    // Markdown docs under `.merry/plans/`, and block all other workspace
    // mutations even under fully-trusted mode.
    if input.action_kind == ToolActionKind::WorkspaceWrite
        && input.plan_mode_active
        && !proposal
            .as_ref()
            .is_some_and(is_plan_mode_allowed_doc_patch)
    {
        return ToolAdmissionOutcome::DenyPlanModeReadOnly;
    }

    let default_decision = DefaultActionPolicy.decide(input.action_kind);
    if default_decision.is_allowed()
        && (!input.fully_trusted
            || !input.action_kind.is_mutating()
            || input.action_kind == ToolActionKind::Network
            || proposal.is_none())
    {
        let decision = if input.fully_trusted {
            ActionPolicyDecision::allow_fully_trusted_action(input.action_kind)
        } else {
            default_decision
        };
        return ToolAdmissionOutcome::ExecuteGeneric {
            decision,
            approved_proposal: None,
        };
    }

    // Unified permissioned network lane (`web_fetch`, `browser_tab`,
    // `browser_network`): executors enforce SSRF + `LivePolicyHandle`
    // and escalate unapproved external domains through runtime review.
    if input.action_kind == ToolActionKind::Network
        && input.permissioned_network_lane
        && input.allow_permissioned_network_tools
    {
        return ToolAdmissionOutcome::ExecuteGeneric {
            decision: ActionPolicyDecision::allow_permissioned_network_action(),
            approved_proposal: None,
        };
    }

    let Some(proposal) = proposal else {
        return if input.fully_trusted {
            ToolAdmissionOutcome::ExecuteGeneric {
                decision: ActionPolicyDecision::allow_fully_trusted_action(input.action_kind),
                approved_proposal: None,
            }
        } else {
            ToolAdmissionOutcome::DenyActionPolicy
        };
    };

    if let ActionProposalEvidence::ProcessAction(intent) = proposal.evidence()
        && process_call_requests_permission(input.pending)
    {
        return ToolAdmissionOutcome::RequireProcessPermissionRequest {
            intent: intent.clone(),
        };
    }

    if input.allow_low_risk_workspace_patches
        && input.low_risk_workspace_patch_lane
        && is_low_risk_apply_patch_proposal(input.action_kind, &proposal)
    {
        return ToolAdmissionOutcome::ExecuteGeneric {
            decision: ActionPolicyDecision::allow_low_risk_apply_patch(),
            approved_proposal: Some(proposal),
        };
    }

    if let Some(runner) = input.process_lanes.low_risk_runner.as_ref()
        && is_low_risk_process_action_proposal(input.action_kind, &proposal)
    {
        return ToolAdmissionOutcome::ExecuteProcess {
            proposal,
            admission: ProcessExecutionAdmission::new(
                ActionPolicyDecision::allow_low_risk_process_action(),
                ProcessPermissionProfileId::READ_ONLY,
                Arc::clone(runner),
                false,
            ),
            review_triggers: Vec::new(),
        };
    }

    if let Some(runner) = input.process_lanes.read_only_shell_runner.as_ref()
        && is_read_only_shell_process_action_proposal(input.action_kind, &proposal)
    {
        return ToolAdmissionOutcome::ExecuteProcess {
            proposal,
            admission: ProcessExecutionAdmission::new(
                ActionPolicyDecision::allow_read_only_shell_process_action(),
                ProcessPermissionProfileId::SHELL_READ_ONLY,
                Arc::clone(runner),
                false,
            ),
            review_triggers: Vec::new(),
        };
    }

    if let Some(accepted) = input.process_lanes.accepted_local_workspace_runner.as_ref()
        && is_local_workspace_effect_process_action_proposal(
            input.action_kind,
            &proposal,
            accepted.admission,
        )
    {
        return ToolAdmissionOutcome::ExecuteProcess {
            proposal,
            admission: ProcessExecutionAdmission::new(
                ActionPolicyDecision::allow_accepted_local_workspace_process_action(),
                accepted.admission.permission_profile_id(),
                Arc::clone(&accepted.runner),
                false,
            ),
            review_triggers: Vec::new(),
        };
    }

    if let Some(accepted) = input.process_lanes.accepted_local_workspace_runner.as_ref()
        && input.action_kind == ToolActionKind::CommandExec
        && proposal.action_kind() == ToolActionKind::CommandExec
        && let ActionProposalEvidence::ProcessAction(intent) = proposal.evidence()
        && accepted.admission.matches_intent(intent)
    {
        // The classifier is an audit/risk signal. The configured runner
        // boundary, rather than a command allowlist, decides which capabilities
        // the process actually receives.
        let risk_tier = classify_tool_action_risk(input.action_kind, Some(&proposal));
        let policy_decision = if input.fully_trusted {
            ActionPolicyDecision::allow_fully_trusted_action(input.action_kind)
                .with_risk_tier(risk_tier)
        } else {
            ActionPolicyDecision::allow_configured_process_action().with_risk_tier(risk_tier)
        };
        let review_triggers = if input.fully_trusted {
            Vec::new()
        } else {
            crate::process::classify_process_action_review_triggers(intent)
        };
        return ToolAdmissionOutcome::ExecuteProcess {
            proposal,
            admission: ProcessExecutionAdmission::new(
                policy_decision,
                accepted.admission.permission_profile_id(),
                Arc::clone(&accepted.runner),
                false,
            ),
            review_triggers,
        };
    }

    if input.fully_trusted {
        let decision =
            ActionPolicyDecision::allow_fully_trusted_action(input.action_kind).with_risk_tier(
                classify_tool_action_risk(input.action_kind, Some(&proposal)),
            );
        return ToolAdmissionOutcome::ExecuteGeneric {
            decision,
            approved_proposal: Some(proposal),
        };
    }

    ToolAdmissionOutcome::DenyActionPolicy
}

#[cfg(test)]
mod tests {
    use super::{
        ToolAdmissionInput, ToolAdmissionOutcome, evaluate_tool_admission,
        requires_action_preflight,
    };
    use crate::{
        AcceptedLocalWorkspaceProcessAdmission, ActionProposal, ActionProposalEvidence,
        ProcessActionIntent, ProcessEnvPolicy, ProcessRunner, ProcessRunnerContext,
        ProcessRunnerError, ProcessRunnerFuture, ToolActionKind, WorkspacePatchChangeEvidence,
        WorkspacePatchProposal,
        runtime::state::{AcceptedLocalWorkspaceProcessRunner, ProcessExecutionLanes},
    };
    use merry_core::{PendingToolCall, ToolCallArguments, ToolCallId, ToolName};
    use serde_json::json;
    use std::sync::Arc;

    struct NoopRunner;

    impl ProcessRunner for NoopRunner {
        fn run<'a>(
            &'a self,
            _intent: ProcessActionIntent,
            _context: ProcessRunnerContext,
        ) -> ProcessRunnerFuture<'a> {
            Box::pin(async { Err(ProcessRunnerError::infrastructure("unused in pure test")) })
        }
    }

    fn call(name: &str, args: serde_json::Value) -> PendingToolCall {
        PendingToolCall::new(
            ToolCallId::new("call-1").expect("valid call id"),
            ToolName::new(name).expect("valid tool name"),
            ToolCallArguments::try_from(args).expect("valid args"),
        )
    }

    fn patch_proposal_for_paths(pending: &PendingToolCall, paths: &[&str]) -> ActionProposal {
        let changes = paths
            .iter()
            .map(|path| {
                WorkspacePatchChangeEvidence::new(
                    *path,
                    1,
                    1,
                    10,
                    10,
                    "fnv1a64:0000000000000001",
                    "fnv1a64:0000000000000002",
                )
                .expect("patch change")
            })
            .collect();
        let patch = WorkspacePatchProposal::from_changes(changes).expect("patch proposal");
        ActionProposal::new(
            pending,
            ToolActionKind::WorkspaceWrite,
            "workspace patch",
            paths[0],
            format!("Edit {}", paths[0]),
            ActionProposalEvidence::WorkspacePatch(patch),
        )
        .expect("action proposal")
    }

    fn plan_mode_write_input<'a>(
        pending: &'a PendingToolCall,
        lanes: &'a ProcessExecutionLanes,
        fully_trusted: bool,
    ) -> ToolAdmissionInput<'a> {
        ToolAdmissionInput {
            pending,
            action_kind: ToolActionKind::WorkspaceWrite,
            low_risk_workspace_patch_lane: true,
            allow_low_risk_workspace_patches: true,
            permissioned_network_lane: false,
            allow_permissioned_network_tools: false,
            plan_mode_active: true,
            deny_trusted_external: false,
            fully_trusted,
            process_lanes: lanes,
        }
    }

    fn plan_mode_command_input<'a>(
        pending: &'a PendingToolCall,
        lanes: &'a ProcessExecutionLanes,
        fully_trusted: bool,
    ) -> ToolAdmissionInput<'a> {
        ToolAdmissionInput {
            pending,
            action_kind: ToolActionKind::CommandExec,
            low_risk_workspace_patch_lane: false,
            allow_low_risk_workspace_patches: false,
            permissioned_network_lane: false,
            allow_permissioned_network_tools: false,
            plan_mode_active: true,
            deny_trusted_external: false,
            fully_trusted,
            process_lanes: lanes,
        }
    }

    fn process_proposal(pending: &PendingToolCall, argv: &[&str]) -> ActionProposal {
        let intent = ProcessActionIntent::new(
            argv.iter().map(|part| (*part).to_owned()).collect(),
            Some(".".to_owned()),
            ProcessEnvPolicy::empty(),
            None,
            1024,
            1024,
        )
        .expect("intent");
        ActionProposal::new(
            pending,
            ToolActionKind::CommandExec,
            "process",
            argv.join(" "),
            "Run command",
            ActionProposalEvidence::ProcessAction(intent),
        )
        .expect("proposal")
    }

    #[test]
    fn plan_mode_enforces_strict_doc_path_allowlist_even_when_fully_trusted() {
        assert!(requires_action_preflight(
            ToolActionKind::WorkspaceWrite,
            true,
            true
        ));
        let pending = call("apply_patch", json!({ "patch": "*** Begin Patch" }));
        let lanes = ProcessExecutionLanes::default();

        // Allowed workspace-relative planning Markdown docs (`.merry/plans/**` only).
        for allowed_path in [
            ".merry/plans/20261217-120000-foo.md",
            ".merry/plans/nested/sub-plan.md",
        ] {
            for fully_trusted in [false, true] {
                let outcome = evaluate_tool_admission(
                    &plan_mode_write_input(&pending, &lanes, fully_trusted),
                    Some(patch_proposal_for_paths(&pending, &[allowed_path])),
                );
                assert!(
                    matches!(outcome, ToolAdmissionOutcome::ExecuteGeneric { .. }),
                    "expected {allowed_path} (fully_trusted={fully_trusted}) to be allowed in Plan Mode"
                );
            }
        }

        // Denied paths (outside-workspace absolute `.md`, repo/local docs, sensitive files, code, scripts).
        for denied_path in [
            "/tmp/outside.md",
            "docs/design.md",
            "local_docs/note.md",
            "AGENTS.md",
            ".merry/roles/x.toml",
            ".merry/prompts/x.md",
            ".merry/config.toml",
            "src/lib.rs",
            ".merry/plans/run.sh",
            ".env",
        ] {
            let outcome = evaluate_tool_admission(
                &plan_mode_write_input(&pending, &lanes, true),
                Some(patch_proposal_for_paths(&pending, &[denied_path])),
            );
            assert!(
                matches!(outcome, ToolAdmissionOutcome::DenyPlanModeReadOnly),
                "expected {denied_path} to be denied in Plan Mode even when fully_trusted"
            );
        }

        // Mixed multi-file patch (allowed plan + disallowed source) must be rejected.
        let mixed = evaluate_tool_admission(
            &plan_mode_write_input(&pending, &lanes, true),
            Some(patch_proposal_for_paths(
                &pending,
                &[".merry/plans/a.md", "src/lib.rs"],
            )),
        );
        assert!(matches!(mixed, ToolAdmissionOutcome::DenyPlanModeReadOnly));

        // Proposal-less workspace write in Plan Mode must fail closed.
        let no_proposal =
            evaluate_tool_admission(&plan_mode_write_input(&pending, &lanes, true), None);
        assert!(matches!(
            no_proposal,
            ToolAdmissionOutcome::DenyPlanModeReadOnly
        ));

        // Direct validator rejects traversal, backslashes, and control chars.
        for traversal in [
            ".merry/plans/../../src/lib.rs",
            ".merry/plans/..\\evil.md",
            "/tmp/outside.md",
            ".merry/plans/bad\0name.md",
        ] {
            assert!(
                !crate::plan::is_plan_mode_allowed_doc_path(traversal),
                "expected {traversal:?} to be rejected by shared doc validator"
            );
        }
    }

    #[test]
    fn process_call_with_permissions_routes_to_permission_request_service() {
        let pending = call(
            "run_process",
            json!({ "command": "curl https://example.com", "permissions": { "network": true } }),
        );
        let lanes = ProcessExecutionLanes::default();
        let outcome = evaluate_tool_admission(
            &ToolAdmissionInput {
                pending: &pending,
                action_kind: ToolActionKind::CommandExec,
                low_risk_workspace_patch_lane: false,
                allow_low_risk_workspace_patches: false,
                permissioned_network_lane: false,
                allow_permissioned_network_tools: false,
                plan_mode_active: false,
                deny_trusted_external: false,
                fully_trusted: false,
                process_lanes: &lanes,
            },
            Some(process_proposal(
                &pending,
                &["sh", "-c", "curl https://example.com"],
            )),
        );
        assert!(matches!(
            outcome,
            ToolAdmissionOutcome::RequireProcessPermissionRequest { .. }
        ));
    }

    #[test]
    fn high_risk_process_requests_review_unless_fully_trusted() {
        let pending = call("run_process", json!({ "command": "rm -rf target" }));
        let runner: Arc<dyn ProcessRunner> = Arc::new(NoopRunner);
        let lanes = ProcessExecutionLanes {
            accepted_local_workspace_runner: Some(AcceptedLocalWorkspaceProcessRunner {
                admission: AcceptedLocalWorkspaceProcessAdmission::accept_local_workspace(),
                runner,
            }),
            ..ProcessExecutionLanes::default()
        };

        let reviewed = evaluate_tool_admission(
            &ToolAdmissionInput {
                pending: &pending,
                action_kind: ToolActionKind::CommandExec,
                low_risk_workspace_patch_lane: false,
                allow_low_risk_workspace_patches: false,
                permissioned_network_lane: false,
                allow_permissioned_network_tools: false,
                plan_mode_active: false,
                deny_trusted_external: false,
                fully_trusted: false,
                process_lanes: &lanes,
            },
            Some(process_proposal(&pending, &["sh", "-c", "rm -rf target"])),
        );
        assert!(matches!(
            reviewed,
            ToolAdmissionOutcome::ExecuteProcess {
                review_triggers,
                ..
            } if !review_triggers.is_empty()
        ));

        let trusted = evaluate_tool_admission(
            &ToolAdmissionInput {
                pending: &pending,
                action_kind: ToolActionKind::CommandExec,
                low_risk_workspace_patch_lane: false,
                allow_low_risk_workspace_patches: false,
                permissioned_network_lane: false,
                allow_permissioned_network_tools: false,
                plan_mode_active: false,
                deny_trusted_external: false,
                fully_trusted: true,
                process_lanes: &lanes,
            },
            Some(process_proposal(&pending, &["sh", "-c", "rm -rf target"])),
        );
        assert!(matches!(
            trusted,
            ToolAdmissionOutcome::ExecuteProcess {
                review_triggers,
                ..
            } if review_triggers.is_empty()
        ));
    }

    #[test]
    fn plan_mode_routes_commands_and_permissions_through_normal_process_lanes() {
        let runner: Arc<dyn ProcessRunner> = Arc::new(NoopRunner);
        let lanes = ProcessExecutionLanes {
            low_risk_runner: Some(Arc::clone(&runner)),
            read_only_shell_runner: Some(Arc::clone(&runner)),
            accepted_local_workspace_runner: Some(AcceptedLocalWorkspaceProcessRunner {
                admission: AcceptedLocalWorkspaceProcessAdmission::accept_local_workspace(),
                runner,
            }),
            ..ProcessExecutionLanes::default()
        };

        let direct_read_only = call("run_process", json!({ "command": "git status" }));
        let direct_read_outcome = evaluate_tool_admission(
            &plan_mode_command_input(&direct_read_only, &lanes, false),
            Some(process_proposal(&direct_read_only, &["git", "status"])),
        );
        assert!(matches!(
            direct_read_outcome,
            ToolAdmissionOutcome::ExecuteProcess { .. }
        ));

        // Unclassified / modern inspection shell commands (`fd`, `jq`, pipelines)
        // flow through normal accepted local workspace lanes without a Plan Mode hard block.
        let unclassified_shell = call("run_process", json!({ "command": "fd -e rs | jq -R ." }));
        let unclassified_outcome = evaluate_tool_admission(
            &plan_mode_command_input(&unclassified_shell, &lanes, false),
            Some(process_proposal(
                &unclassified_shell,
                &["sh", "-c", "fd -e rs | jq -R ."],
            )),
        );
        assert!(matches!(
            unclassified_outcome,
            ToolAdmissionOutcome::ExecuteProcess { .. }
        ));

        // Permissioned commands route to normal permission review instead of Plan Mode denial.
        let permissioned = call(
            "run_process",
            json!({ "command": "curl https://example.com", "permissions": { "network": true } }),
        );
        let perm_outcome = evaluate_tool_admission(
            &plan_mode_command_input(&permissioned, &lanes, false),
            Some(process_proposal(
                &permissioned,
                &["sh", "-c", "curl https://example.com"],
            )),
        );
        assert!(matches!(
            perm_outcome,
            ToolAdmissionOutcome::RequireProcessPermissionRequest { .. }
        ));
    }

    #[test]
    fn read_only_trusted_external_gate_denies_mcp_call_even_when_fully_trusted() {
        let lanes = ProcessExecutionLanes::default();
        let mcp_call = call("mcp_call", json!({ "server": "s", "tool": "mutate" }));
        let denied = evaluate_tool_admission(
            &ToolAdmissionInput {
                pending: &mcp_call,
                action_kind: ToolActionKind::TrustedExternal,
                low_risk_workspace_patch_lane: false,
                allow_low_risk_workspace_patches: false,
                permissioned_network_lane: false,
                allow_permissioned_network_tools: false,
                plan_mode_active: false,
                deny_trusted_external: true,
                fully_trusted: true,
                process_lanes: &lanes,
            },
            None,
        );
        assert!(matches!(
            denied,
            ToolAdmissionOutcome::DenyReadOnlyTrustedExternal
        ));

        let mcp_search = call("mcp_search", json!({ "query": "files" }));
        let allowed = evaluate_tool_admission(
            &ToolAdmissionInput {
                pending: &mcp_search,
                action_kind: ToolActionKind::ReadOnly,
                low_risk_workspace_patch_lane: false,
                allow_low_risk_workspace_patches: false,
                permissioned_network_lane: false,
                allow_permissioned_network_tools: false,
                plan_mode_active: false,
                deny_trusted_external: true,
                fully_trusted: false,
                process_lanes: &lanes,
            },
            None,
        );
        assert!(matches!(
            allowed,
            ToolAdmissionOutcome::ExecuteGeneric { .. }
        ));
    }
}
