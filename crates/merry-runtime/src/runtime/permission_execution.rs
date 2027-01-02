use super::RuntimeInner;
use super::process_execution::{ProcessExecutionAdmission, execute_admitted_process_action};
use crate::{
    ActionProposal, ActionReviewTrigger, PathAccessRule, PathAccessRuleSource, ProcessActionIntent,
    ProcessPathGrant, ProcessPathGrantConstraint, ProcessPermissionProfileId, RequestedCapability,
    RuntimeError, RuntimeModelRole,
    action_policy::ActionPolicyDecision,
    permission::{
        HostFallbackReason, ModelBackedPermissionAdmissionSource, PermissionAdmissionContext,
        PermissionAdmissionResult, PermissionAdmissionReview, PermissionAdmissionSource,
        PermissionRequest, PermissionedAction, host_approval_user_note, permission_blocked_outcome,
        permission_denied_outcome, permission_invalid_arguments_outcome,
        permission_request_from_call, permission_request_from_process_call,
        permission_review_error_outcome, probe_environment_metadata,
    },
    tool::{ActionProposalEvidence, ToolExecutionContext, ToolPermissionRequirement},
};
use merry_core::{ApprovalScope, PendingToolCall, RuntimeJournalEvent};
use std::sync::Arc;

pub(super) async fn execute_permission_request_tool_call(
    inner: &Arc<RuntimeInner>,
    pending: &PendingToolCall,
    context: ToolExecutionContext,
    attribute_plan_effect: bool,
) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
    if context.cancellation_token().is_cancelled() {
        return Err(RuntimeError::ToolExecutionCancelled {
            session_id: inner.session_id.clone(),
            call_id: pending.id().clone(),
        });
    }

    let review_context = {
        let session = inner.session.lock().await;
        session.permission_review_context_snapshot()?
    };
    let request = match permission_request_from_call(pending, review_context) {
        Ok(request) => request,
        Err(error) => {
            let outcome = permission_invalid_arguments_outcome(pending.name().as_str(), error);
            let (status, content, diagnostic, execution_evidence) = outcome.into_parts();
            debug_assert!(execution_evidence.is_none());
            let events = {
                let mut session = inner.session.lock().await;
                session.submit_tool_execution_outcome(
                    pending.id(),
                    status,
                    content,
                    diagnostic,
                    None,
                )?
            };
            return Ok(events);
        }
    };

    execute_permissioned_process_request(inner, pending, request, context, attribute_plan_effect)
        .await
}

pub(super) async fn execute_process_permission_request_tool_call(
    inner: &Arc<RuntimeInner>,
    pending: &PendingToolCall,
    intent: &ProcessActionIntent,
    context: ToolExecutionContext,
    attribute_plan_effect: bool,
) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
    let review_context = {
        let session = inner.session.lock().await;
        session.permission_review_context_snapshot()?
    };
    let mut request =
        match permission_request_from_process_call(pending, intent.clone(), review_context) {
            Ok(request) => request,
            Err(error) => {
                let outcome = permission_invalid_arguments_outcome(pending.name().as_str(), error);
                let (status, content, diagnostic, execution_evidence) = outcome.into_parts();
                debug_assert!(execution_evidence.is_none());
                let events = {
                    let mut session = inner.session.lock().await;
                    session.submit_tool_execution_outcome(
                        pending.id(),
                        status,
                        content,
                        diagnostic,
                        None,
                    )?
                };
                return Ok(events);
            }
        };

    request.extend_requested_paths(infer_missing_paths_for_review(inner, intent).await);

    execute_permissioned_process_request(inner, pending, request, context, attribute_plan_effect)
        .await
}

async fn infer_missing_paths_for_review(
    inner: &RuntimeInner,
    intent: &ProcessActionIntent,
) -> Vec<crate::RequestedPathCapability> {
    let mode = inner.permissions.governance.effective_review_mode();
    if mode.is_fully_trusted() || mode.is_deny_all() {
        return Vec::new();
    }
    inner
        .process_lanes
        .read()
        .await
        .permissioned_runner_factory
        .as_ref()
        .and_then(|f| f.infer_missing_path_capabilities(intent).ok())
        .unwrap_or_default()
}

pub(super) async fn try_execute_inferred_external_path_request(
    inner: &Arc<RuntimeInner>,
    pending: &PendingToolCall,
    proposal: &ActionProposal,
    context: ToolExecutionContext,
) -> Result<Option<Vec<RuntimeJournalEvent>>, RuntimeError> {
    let ActionProposalEvidence::ProcessAction(intent) = proposal.evidence() else {
        return Ok(None);
    };
    let inferred = infer_missing_paths_for_review(inner, intent).await;
    if inferred.is_empty() {
        return Ok(None);
    }
    let review_context = inner
        .session
        .lock()
        .await
        .permission_review_context_snapshot()?;
    let requested = inferred
        .into_iter()
        .map(RequestedCapability::Path)
        .collect();
    let Ok(request) = PermissionRequest::new(
        pending,
        Some("Command references path(s) outside the workspace sandbox".to_owned()),
        requested,
        PermissionedAction::Process(intent.clone()),
        review_context,
    ) else {
        return Ok(None);
    };
    execute_permissioned_process_request(inner, pending, request, context, false)
        .await
        .map(Some)
}

async fn execute_permissioned_process_request(
    inner: &Arc<RuntimeInner>,
    pending: &PendingToolCall,
    mut request: crate::PermissionRequest,
    context: ToolExecutionContext,
    attribute_plan_effect: bool,
) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
    let Some(runner_factory) = inner
        .process_lanes
        .read()
        .await
        .permissioned_runner_factory
        .clone()
    else {
        let outcome = permission_blocked_outcome(
            pending,
            "permissioned process execution is not configured for this runtime",
            None,
        );
        let (status, content, diagnostic, execution_evidence) = outcome.into_parts();
        debug_assert!(execution_evidence.is_none());
        let events = {
            let mut session = inner.session.lock().await;
            session.submit_tool_execution_outcome(
                pending.id(),
                status,
                content,
                diagnostic,
                None,
            )?
        };
        return Ok(events);
    };

    if let Err(error) = runner_factory.validate_request(&request) {
        let outcome = permission_blocked_outcome(pending, &error.to_string(), Some(&request));
        let (status, content, diagnostic, execution_evidence) = outcome.into_parts();
        debug_assert!(execution_evidence.is_none());
        let events = {
            let mut session = inner.session.lock().await;
            session.submit_tool_execution_outcome(
                pending.id(),
                status,
                content,
                diagnostic,
                None,
            )?
        };
        return Ok(events);
    }

    if runner_factory.targets_protected_metadata(&request) {
        request = request.with_protected_target();
    }

    let capabilities_are_satisfied = match runner_factory
        .request_capabilities_are_satisfied(&request)
    {
        Ok(satisfied) => satisfied,
        Err(error) => {
            let outcome = permission_blocked_outcome(pending, &error.to_string(), Some(&request));
            let (status, content, diagnostic, execution_evidence) = outcome.into_parts();
            debug_assert!(execution_evidence.is_none());
            let events = {
                let mut session = inner.session.lock().await;
                session.submit_tool_execution_outcome(
                    pending.id(),
                    status,
                    content,
                    diagnostic,
                    None,
                )?
            };
            return Ok(events);
        }
    };
    let action_requires_unapproved_review = match request.action() {
        PermissionedAction::Process(intent) => {
            !crate::process::classify_process_action_review_triggers(intent).is_empty()
        }
        PermissionedAction::FileRead { .. }
        | PermissionedAction::FileWrite { .. }
        | PermissionedAction::NetworkUrl { .. }
        | PermissionedAction::SessionHandoff { .. } => false,
    };
    let review_mode = inner.permissions.governance.effective_review_mode();
    let may_reuse_existing_grant = capabilities_are_satisfied
        && !action_requires_unapproved_review
        && review_mode_may_reuse_session_grant(review_mode);
    let admission = if may_reuse_existing_grant {
        Ok(crate::PermissionAdmissionDecision::approved_existing_grant())
    } else {
        review_permission_request(inner, request.clone(), &context).await
    };
    let decision = match admission {
        Ok(decision) => decision,
        Err(error) => {
            if matches!(error, crate::PermissionAdmissionError::Cancelled)
                || context.cancellation_token().is_cancelled()
            {
                return Err(RuntimeError::ToolExecutionCancelled {
                    session_id: inner.session_id.clone(),
                    call_id: pending.id().clone(),
                });
            }
            let outcome = permission_review_error_outcome(pending, &request, &error);
            let (status, content, diagnostic, execution_evidence) = outcome.into_parts();
            debug_assert!(execution_evidence.is_none());
            let events = {
                let mut session = inner.session.lock().await;
                session.submit_tool_execution_outcome(
                    pending.id(),
                    status,
                    content,
                    diagnostic,
                    None,
                )?
            };
            return Ok(events);
        }
    };

    if !decision.is_approved() {
        let outcome = permission_denied_outcome(pending, &request, Some(decision.review()));
        let (status, content, diagnostic, execution_evidence) = outcome.into_parts();
        debug_assert!(execution_evidence.is_none());
        let events = {
            let mut session = inner.session.lock().await;
            session.submit_tool_execution_outcome(
                pending.id(),
                status,
                content,
                diagnostic,
                None,
            )?
        };
        return Ok(events);
    }

    let effective_scope = clamp_approval_scope(&request, &decision);
    let runner = runner_factory.runner_for_decision(&request, effective_scope);
    let PermissionedAction::Process(intent) = request.action().clone() else {
        return Err(RuntimeError::ToolExecutionFailed {
            session_id: inner.session_id.clone(),
            call_id: pending.id().clone(),
            message: "permissioned process execution received a non-process action".to_owned(),
        });
    };
    let proposal = ActionProposal::new(
        pending,
        crate::ToolActionKind::CommandExec,
        "permissioned process",
        "approved permission request",
        "Run the exact shell command after permission admission review",
        ActionProposalEvidence::ProcessAction(intent),
    )
    .map_err(|error| RuntimeError::ToolExecutionFailed {
        session_id: inner.session_id.clone(),
        call_id: pending.id().clone(),
        message: error.to_string(),
    })?;
    execute_admitted_process_action(
        inner,
        pending,
        proposal,
        ProcessExecutionAdmission::new(
            ActionPolicyDecision::allow_permissioned_process_action(),
            ProcessPermissionProfileId::APPROVED_PERMISSION_REQUEST,
            runner,
            attribute_plan_effect,
        )
        .with_permission_review(decision.review().clone()),
        context,
    )
    .await
}

/// Result of reviewing a high-risk action without changing session grants.
pub(super) enum HighRiskActionReview {
    /// The action may continue through its already-selected process runner.
    Approved(PermissionAdmissionReview),
    /// The original tool call was durably resolved as denied or review-failed.
    Resolved(Vec<RuntimeJournalEvent>),
}

/// Reviews one process action through the normal permission source.
///
/// This is separate from `request_permissions`: an action review has no
/// requested filesystem or network capability and therefore cannot grant or
/// retain a path, network, or host-integration capability as a side effect.
pub(super) async fn review_process_action(
    inner: &Arc<RuntimeInner>,
    pending: &PendingToolCall,
    proposal: &ActionProposal,
    context: &ToolExecutionContext,
    triggers: Vec<ActionReviewTrigger>,
) -> Result<HighRiskActionReview, RuntimeError> {
    if context.cancellation_token().is_cancelled() {
        return Err(RuntimeError::ToolExecutionCancelled {
            session_id: inner.session_id.clone(),
            call_id: pending.id().clone(),
        });
    }

    let crate::tool::ActionProposalEvidence::ProcessAction(intent) = proposal.evidence() else {
        return Err(RuntimeError::ToolExecutionFailed {
            session_id: inner.session_id.clone(),
            call_id: pending.id().clone(),
            message: "high-risk process review received a non-process proposal".to_owned(),
        });
    };
    let review_context = {
        let session = inner.session.lock().await;
        session.permission_review_context_snapshot()?
    };
    let reason = crate::process::summarize_action_review_triggers(&triggers);
    let request = PermissionRequest::for_action_review(
        pending,
        reason,
        PermissionedAction::Process(intent.clone()),
        review_context,
        triggers.clone(),
    );
    let admission = review_permission_request(inner, request.clone(), context).await;
    let decision = match admission {
        Ok(decision) => decision,
        Err(error) => {
            if matches!(error, crate::PermissionAdmissionError::Cancelled)
                || context.cancellation_token().is_cancelled()
            {
                return Err(RuntimeError::ToolExecutionCancelled {
                    session_id: inner.session_id.clone(),
                    call_id: pending.id().clone(),
                });
            }
            let outcome = permission_review_error_outcome(pending, &request, &error);
            let (_status, content, diagnostic, execution_evidence) = outcome.into_parts();
            debug_assert!(execution_evidence.is_none());
            let diagnostic = diagnostic.ok_or(RuntimeError::Core {
                source: merry_core::CoreError::InvalidToolCallResult {
                    reason: "permission review failure must include a diagnostic",
                },
            })?;
            let events = {
                let mut session = inner.session.lock().await;
                let result = merry_core::ToolCallResult::failed(pending.id().clone(), diagnostic);
                session.submit_tool_result(result, content)?
            };
            super::tool_execution::trace_review_denied_tool_execution(
                inner.session_id.as_str(),
                pending,
                &events,
                "review_failed",
            );
            return Ok(HighRiskActionReview::Resolved(events));
        }
    };

    if !decision.is_approved() {
        let outcome = permission_denied_outcome(pending, &request, Some(decision.review()));
        let (_status, content, diagnostic, execution_evidence) = outcome.into_parts();
        debug_assert!(execution_evidence.is_none());
        let diagnostic = diagnostic.ok_or(RuntimeError::Core {
            source: merry_core::CoreError::InvalidToolCallResult {
                reason: "permission denial must include a diagnostic",
            },
        })?;
        let events = {
            let mut session = inner.session.lock().await;
            let result = merry_core::ToolCallResult::failed(pending.id().clone(), diagnostic);
            session.submit_tool_result(result, content)?
        };
        super::tool_execution::trace_review_denied_tool_execution(
            inner.session_id.as_str(),
            pending,
            &events,
            "denied",
        );
        return Ok(HighRiskActionReview::Resolved(events));
    }

    Ok(HighRiskActionReview::Approved(decision.review().clone()))
}

/// Result of reviewing a permission requirement raised by an in-process tool.
pub(super) enum ToolPermissionReviewOutcome {
    /// Approved; retry the tool call with these single-action path/domain grants.
    Approved {
        fingerprint: String,
        once_grants: Vec<PathAccessRule>,
        once_domains: Vec<String>,
        user_note: Option<String>,
    },
    /// Denied or failed; the pending tool call was durably resolved.
    Resolved(Vec<RuntimeJournalEvent>),
}

/// Reviews an external capability requirement raised by an in-process tool
/// (such as `read_file` or `apply_patch` targeting a path outside the active
/// [`crate::WorkspaceAccessPolicy`]).
pub(super) async fn review_tool_permission_requirement(
    inner: &Arc<RuntimeInner>,
    pending: &PendingToolCall,
    requirement: ToolPermissionRequirement,
    context: &ToolExecutionContext,
    approved_fingerprints: &std::collections::BTreeSet<String>,
) -> Result<ToolPermissionReviewOutcome, RuntimeError> {
    if context.cancellation_token().is_cancelled() {
        return Err(RuntimeError::ToolExecutionCancelled {
            session_id: inner.session_id.clone(),
            call_id: pending.id().clone(),
        });
    }

    let review_context = {
        let session = inner.session.lock().await;
        session.permission_review_context_snapshot()?
    };
    let (action, requested, reason, protected_target) = requirement.into_parts();
    let request = match PermissionRequest::new(pending, reason, requested, action, review_context) {
        Ok(request) if protected_target => request.with_protected_target(),
        Ok(request) => request,
        Err(error) => {
            let outcome = permission_invalid_arguments_outcome(pending.name().as_str(), error);
            let (status, content, diagnostic, execution_evidence) = outcome.into_parts();
            debug_assert!(execution_evidence.is_none());
            let events = {
                let mut session = inner.session.lock().await;
                session.submit_tool_execution_outcome(
                    pending.id(),
                    status,
                    content,
                    diagnostic,
                    None,
                )?
            };
            return Ok(ToolPermissionReviewOutcome::Resolved(events));
        }
    };
    let fingerprint = request.fingerprint();
    if approved_fingerprints.contains(&fingerprint) {
        return Err(RuntimeError::ToolExecutionFailed {
            session_id: inner.session_id.clone(),
            call_id: pending.id().clone(),
            message: "tool execution repeatedly required permission after approval".to_owned(),
        });
    }

    let decision = match review_permission_request(inner, request.clone(), context).await {
        Ok(decision) => decision,
        Err(error) => {
            if matches!(error, crate::PermissionAdmissionError::Cancelled)
                || context.cancellation_token().is_cancelled()
            {
                return Err(RuntimeError::ToolExecutionCancelled {
                    session_id: inner.session_id.clone(),
                    call_id: pending.id().clone(),
                });
            }
            let outcome = permission_review_error_outcome(pending, &request, &error);
            let (status, content, diagnostic, execution_evidence) = outcome.into_parts();
            debug_assert!(execution_evidence.is_none());
            let events = {
                let mut session = inner.session.lock().await;
                session.submit_tool_execution_outcome(
                    pending.id(),
                    status,
                    content,
                    diagnostic,
                    None,
                )?
            };
            return Ok(ToolPermissionReviewOutcome::Resolved(events));
        }
    };

    if !decision.is_approved() {
        let outcome = permission_denied_outcome(pending, &request, Some(decision.review()));
        let (status, content, diagnostic, execution_evidence) = outcome.into_parts();
        debug_assert!(execution_evidence.is_none());
        let events = {
            let mut session = inner.session.lock().await;
            session.submit_tool_execution_outcome(
                pending.id(),
                status,
                content,
                diagnostic,
                None,
            )?
        };
        return Ok(ToolPermissionReviewOutcome::Resolved(events));
    }

    let effective_scope = clamp_approval_scope(&request, &decision);
    let mut once_grants = Vec::new();
    let mut session_grants = Vec::new();
    let mut once_domains = Vec::new();
    let mut session_domains = Vec::new();
    for capability in request.requested() {
        match capability {
            RequestedCapability::Path(path) => {
                let rule = PathAccessRule::new(
                    path.path(),
                    path.access(),
                    PathAccessRuleSource::PermissionReview,
                );
                once_grants.push(rule.clone());
                let is_git = crate::is_git_metadata_path(std::path::Path::new(path.path()));
                let constraint = if protected_target || is_git {
                    ProcessPathGrantConstraint::ProtectedMetadata
                } else {
                    ProcessPathGrantConstraint::Ordinary
                };
                session_grants.push(ProcessPathGrant::new(rule, constraint));
            }
            RequestedCapability::NetworkDomain(domain) => {
                once_domains.push(domain.clone());
                if !protected_target {
                    session_domains.push(domain.clone());
                }
            }
            RequestedCapability::Network | RequestedCapability::HostIntegration(_) => {}
        }
    }
    if effective_scope == ApprovalScope::Session {
        if !session_grants.is_empty() {
            inner
                .permissions
                .session_permissions
                .retain_path_grants(session_grants)
                .map_err(|error| RuntimeError::ToolExecutionFailed {
                    session_id: inner.session_id.clone(),
                    call_id: pending.id().clone(),
                    message: error.to_string(),
                })?;
        }
        if !session_domains.is_empty() {
            inner
                .permissions
                .session_permissions
                .retain_domain_grants(session_domains)
                .map_err(|error| RuntimeError::ToolExecutionFailed {
                    session_id: inner.session_id.clone(),
                    call_id: pending.id().clone(),
                    message: error.to_string(),
                })?;
        }
    }

    Ok(ToolPermissionReviewOutcome::Approved {
        fingerprint,
        once_grants,
        once_domains,
        user_note: host_approval_user_note(decision.review()).map(str::to_owned),
    })
}

fn review_mode_may_reuse_session_grant(mode: crate::PermissionReviewMode) -> bool {
    matches!(
        mode,
        crate::PermissionReviewMode::DefaultForTrust
            | crate::PermissionReviewMode::ModelThenHostFallback
            | crate::PermissionReviewMode::HostDecisionOnly
    )
}

fn clamp_approval_scope(
    request: &PermissionRequest,
    decision: &crate::PermissionAdmissionDecision,
) -> ApprovalScope {
    if decision.approval_scope() == ApprovalScope::Session
        && request.allows_session_scope()
        && decision.review().risk() != crate::PermissionReviewRisk::Critical
    {
        ApprovalScope::Session
    } else {
        ApprovalScope::Once
    }
}

pub(super) async fn review_permission_request(
    inner: &RuntimeInner,
    request: crate::PermissionRequest,
    context: &ToolExecutionContext,
) -> PermissionAdmissionResult {
    let mode = inner.permissions.governance.effective_review_mode();
    if mode.is_fully_trusted() {
        return Ok(crate::PermissionAdmissionDecision::approved(
            "explicit fully trusted mode admitted this configured action",
        ));
    }
    if mode.is_deny_all() {
        return Ok(crate::PermissionAdmissionDecision::denied(
            "deny-all approval policy rejects every permission request",
        ));
    }

    let result = if mode.requires_model_review(inner.permissions.trust_level) {
        if let Some(model_config) = inner
            .model_config_with_primary_fallback(RuntimeModelRole::ApprovalReview)
            .await
        {
            let recorded_decisions = inner.permissions.recorded_decisions_snapshot().await;
            let review_guidance = inner.permissions.review_guidance_snapshot();
            let workspace_review_notes = inner.permissions.workspace_review_notes_snapshot();
            let environment = match inner.permissions.review_workspace_root.as_deref() {
                Some(workspace_root) => {
                    probe_environment_metadata(
                        workspace_root,
                        &request,
                        context.cancellation_token(),
                    )
                    .await
                }
                None => None,
            };
            let source = ModelBackedPermissionAdmissionSource::from_config_with_context(
                model_config,
                inner.permissions.governance.review_rules().clone(),
                recorded_decisions,
                review_guidance,
                workspace_review_notes,
                environment,
            )?
            .with_wait_tracker(Arc::clone(&inner.wait_tracker));
            let model_result = source
                .review(
                    request.clone(),
                    permission_admission_context(inner, context),
                )
                .await;
            match model_result {
                Ok(decision)
                    if !decision.is_approved()
                        && matches!(mode, crate::PermissionReviewMode::ModelThenHostFallback) =>
                {
                    // The model is a first pass under this mode: a denial or an
                    // uncertain approval hands the final decision to the host,
                    // together with the review that produced it.
                    let reason = HostFallbackReason::ModelDenied(decision.review().clone());
                    host_fallback_or_error(inner, mode, request.clone(), context, reason).await
                }
                Ok(decision) => Ok(decision),
                Err(error) if matches!(error, crate::PermissionAdmissionError::Cancelled) => {
                    Err(error)
                }
                Err(error)
                    if matches!(mode, crate::PermissionReviewMode::ModelThenHostFallback) =>
                {
                    let reason = HostFallbackReason::ReviewFailed {
                        message: error.to_string(),
                    };
                    match host_fallback_or_error(inner, mode, request.clone(), context, reason)
                        .await
                    {
                        Ok(decision) => Ok(decision),
                        Err(fallback_error @ crate::PermissionAdmissionError::Cancelled) => {
                            Err(fallback_error)
                        }
                        Err(fallback_error) => Err(crate::PermissionAdmissionError::ReviewFailed {
                            message: format!(
                                "AI approval review failed: {error}; human fallback failed: {fallback_error}"
                            ),
                        }),
                    }
                }
                Err(error) => Err(error),
            }
        } else {
            host_fallback_or_error(
                inner,
                mode,
                request.clone(),
                context,
                HostFallbackReason::ReviewModelUnavailable,
            )
            .await
        }
    } else {
        let Some(source) = inner.permissions.governance.admission_source() else {
            return Err(crate::PermissionAdmissionError::ReviewModelUnavailable);
        };
        let _wait_guard = super::ExternalWaitGuard::enter(&inner.wait_tracker);
        source
            .review(
                request.clone(),
                permission_admission_context(inner, context),
            )
            .await
    };

    if let Ok(decision) = &result {
        inner.permissions.record_decision(&request, decision).await;
    }
    result
}

async fn host_fallback_or_error(
    inner: &RuntimeInner,
    mode: crate::PermissionReviewMode,
    request: crate::PermissionRequest,
    context: &ToolExecutionContext,
    reason: HostFallbackReason,
) -> PermissionAdmissionResult {
    if !matches!(mode, crate::PermissionReviewMode::ModelThenHostFallback) {
        return Err(crate::PermissionAdmissionError::ReviewModelUnavailable);
    }
    let Some(source) = inner.permissions.governance.admission_source() else {
        return Err(crate::PermissionAdmissionError::ReviewModelUnavailable);
    };
    let review_context =
        permission_admission_context(inner, context).with_host_fallback_reason(reason);
    let _wait_guard = super::ExternalWaitGuard::enter(&inner.wait_tracker);
    source.review(request, review_context).await
}

fn permission_admission_context(
    inner: &RuntimeInner,
    context: &ToolExecutionContext,
) -> PermissionAdmissionContext {
    PermissionAdmissionContext::new(context.cancellation_token().clone())
        .with_actor(inner.permissions.actor.clone())
        .with_session_id(inner.session_id.clone())
}
