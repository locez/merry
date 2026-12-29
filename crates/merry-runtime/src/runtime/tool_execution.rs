use crate::{
    ActionExecutionEvidence, ActionProposal, RuntimeError, ToolOutput,
    action_policy::{ActionPolicyDecision, is_low_risk_apply_patch_proposal},
    runtime::{
        DIAGNOSTIC_TOOL_ACTION_POLICY_DENIED, DIAGNOSTIC_TOOL_NOT_REGISTERED, RuntimeInner,
        TOOL_ACTION_POLICY_DENIED_MESSAGE,
        admission::{
            ToolAdmissionInput, ToolAdmissionOutcome, evaluate_tool_admission,
            requires_action_preflight,
        },
        diagnostic_from_text,
        diagnostics::DIAGNOSTIC_TOOL_NOT_ADMITTED,
        permission_execution::{
            HighRiskActionReview, ToolPermissionReviewOutcome,
            execute_permission_request_tool_call, execute_process_permission_request_tool_call,
            review_process_action, review_tool_permission_requirement,
            try_execute_inferred_external_path_request,
        },
        plan_tool_execution::execute_plan_or_todo_tool_call,
        process_execution::execute_admitted_process_action,
    },
    tool::{
        ActionProposalEvidence, RuntimeIntrinsicTool, ToolActionPreflight, ToolActionProposalMode,
        ToolExecutionContext, ToolExecutionError,
    },
};
use merry_core::{
    CoreError, PendingToolCall, RuntimeJournalEvent, SessionId, ToolCallId, ToolCallResult,
    ToolCallResultStatus,
};
use std::sync::Arc;

pub(super) async fn execute_tool_call_with_active_permit(
    inner: &Arc<RuntimeInner>,
    call_id: &ToolCallId,
    context: ToolExecutionContext,
) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
    if context.cancellation_token().is_cancelled() {
        return Err(RuntimeError::ToolExecutionCancelled {
            session_id: inner.session_id.clone(),
            call_id: call_id.clone(),
        });
    }

    let pending = {
        let session = inner.session.lock().await;
        session
            .pending_tool_call(call_id)
            .ok_or_else(|| RuntimeError::UnknownToolCall {
                session_id: inner.session_id.clone(),
                call_id: call_id.clone(),
            })?
    };

    if inner
        .tools
        .admission
        .as_ref()
        .is_some_and(|admission| !admission.allows(pending.name()))
    {
        return resolve_tool_admission_denial(inner, &pending, context).await;
    }

    let Some(registered_tool) = inner.tools.registry.registered_tool(pending.name()) else {
        if context.cancellation_token().is_cancelled() {
            return Err(RuntimeError::ToolExecutionCancelled {
                session_id: inner.session_id.clone(),
                call_id: call_id.clone(),
            });
        }

        let diagnostic = diagnostic_from_text(
            DIAGNOSTIC_TOOL_NOT_REGISTERED,
            format!("tool {} is not registered", pending.name()),
        );
        let content = ToolOutput::json(format!(
            r#"{{"error":"tool_not_registered","tool":"{}"}}"#,
            pending.name()
        ));
        let events = {
            let mut session = inner.session.lock().await;
            if context.cancellation_token().is_cancelled() {
                return Err(RuntimeError::ToolExecutionCancelled {
                    session_id: inner.session_id.clone(),
                    call_id: call_id.clone(),
                });
            }
            session.submit_tool_execution_outcome(
                call_id,
                ToolCallResultStatus::Failed,
                content,
                Some(diagnostic),
                None,
            )?
        };
        return Ok(events);
    };

    if let Some(RuntimeIntrinsicTool::Plan(intrinsic)) = registered_tool.runtime_intrinsic() {
        return execute_plan_or_todo_tool_call(inner, intrinsic, &pending, &context).await;
    }

    if let Some(Err(error)) = inner.tools.registry.validate_tool_input(&pending) {
        if context.cancellation_token().is_cancelled() {
            return Err(RuntimeError::ToolExecutionCancelled {
                session_id: inner.session_id.clone(),
                call_id: call_id.clone(),
            });
        }

        let content = error.content_for_call(&pending);
        let diagnostic = error.diagnostic();
        let events = {
            let mut session = inner.session.lock().await;
            if context.cancellation_token().is_cancelled() {
                return Err(RuntimeError::ToolExecutionCancelled {
                    session_id: inner.session_id.clone(),
                    call_id: call_id.clone(),
                });
            }
            session.submit_tool_execution_outcome(
                call_id,
                ToolCallResultStatus::Failed,
                content,
                Some(diagnostic),
                None,
            )?
        };
        return Ok(events);
    }

    match registered_tool.runtime_intrinsic() {
        Some(RuntimeIntrinsicTool::RequestPermissions) => {
            return execute_permission_request_tool_call(inner, &pending, context, false).await;
        }
        Some(RuntimeIntrinsicTool::ReadBackgroundProcess) => {
            return crate::process_background_tool::execute_read_background_process_tool_call(
                inner, &pending, context,
            )
            .await;
        }
        Some(RuntimeIntrinsicTool::StopBackgroundProcess) => {
            return crate::process_background_tool::execute_stop_background_process_tool_call(
                inner, &pending, context,
            )
            .await;
        }
        _ => {}
    }

    let plan_mode_active = if matches!(
        registered_tool.action_kind(),
        crate::ToolActionKind::WorkspaceWrite | crate::ToolActionKind::RuntimeControl
    ) {
        inner.session.lock().await.plan_state().is_active()
    } else {
        false
    };

    let fully_trusted = inner
        .permissions
        .governance
        .effective_review_mode()
        .is_fully_trusted();
    let deny_trusted_external = inner
        .tools
        .admission
        .as_ref()
        .is_some_and(crate::ToolAdmission::denies_trusted_external);
    let mut context = context.with_plan_mode_read_only(plan_mode_active);
    let proposal = if requires_action_preflight(
        registered_tool.action_kind(),
        registered_tool.proposals_enabled(),
        fully_trusted,
    ) {
        if context.cancellation_token().is_cancelled() {
            return Err(RuntimeError::ToolExecutionCancelled {
                session_id: inner.session_id.clone(),
                call_id: call_id.clone(),
            });
        }

        let proposer = registered_tool.executor();
        let mut proposed = tokio::select! {
            biased;
            () = context.cancellation_token().cancelled() => {
                return Err(RuntimeError::ToolExecutionCancelled {
                    session_id: inner.session_id.clone(),
                    call_id: call_id.clone(),
                });
            }
            proposed = proposer.propose(pending.clone(), context.clone()) => proposed,
        };

        if let Err(ToolExecutionError::PermissionRequired(requirement)) = proposed {
            if plan_mode_active
                && registered_tool.action_kind() == crate::ToolActionKind::WorkspaceWrite
            {
                return resolve_plan_mode_read_only_denial(inner, &pending).await;
            }
            let empty_fingerprints = std::collections::BTreeSet::new();
            match review_tool_permission_requirement(
                inner,
                &pending,
                *requirement,
                &context,
                &empty_fingerprints,
            )
            .await?
            {
                ToolPermissionReviewOutcome::Approved {
                    once_grants,
                    once_domains,
                    ..
                } => {
                    context = context
                        .with_approved_path_grants(once_grants)
                        .with_approved_network_domains(once_domains);
                    proposed = tokio::select! {
                        biased;
                        () = context.cancellation_token().cancelled() => {
                            return Err(RuntimeError::ToolExecutionCancelled {
                                session_id: inner.session_id.clone(),
                                call_id: call_id.clone(),
                            });
                        }
                        proposed = proposer.propose(pending.clone(), context.clone()) => proposed,
                    };
                }
                ToolPermissionReviewOutcome::Resolved(events) => return Ok(events),
            }
        }

        if context.cancellation_token().is_cancelled() {
            return Err(RuntimeError::ToolExecutionCancelled {
                session_id: inner.session_id.clone(),
                call_id: call_id.clone(),
            });
        }

        match proposed {
            Ok(ToolActionPreflight::Proposal(proposal)) => {
                validate_action_proposal(
                    &proposal,
                    &pending,
                    registered_tool.action_kind(),
                    &inner.session_id,
                )?;
                Some(proposal)
            }
            Ok(ToolActionPreflight::NoProposal) => None,
            Ok(ToolActionPreflight::Outcome(outcome)) => {
                let (status, content, diagnostic, execution_evidence) = outcome.into_parts();
                if status != ToolCallResultStatus::Failed {
                    return Err(RuntimeError::Core {
                        source: CoreError::InvalidToolCallResult {
                            reason: "preflight tool outcome must be failed",
                        },
                    });
                }
                debug_assert!(execution_evidence.is_none());
                let events = {
                    let mut session = inner.session.lock().await;
                    if context.cancellation_token().is_cancelled() {
                        return Err(RuntimeError::ToolExecutionCancelled {
                            session_id: inner.session_id.clone(),
                            call_id: call_id.clone(),
                        });
                    }
                    session
                        .submit_tool_execution_outcome(call_id, status, content, diagnostic, None)?
                };
                return Ok(events);
            }
            Err(ToolExecutionError::Cancelled) => {
                return Err(RuntimeError::ToolExecutionCancelled {
                    session_id: inner.session_id.clone(),
                    call_id: call_id.clone(),
                });
            }
            Err(ToolExecutionError::PermissionRequired(_)) => {
                return Err(RuntimeError::ToolExecutionFailed {
                    session_id: inner.session_id.clone(),
                    call_id: call_id.clone(),
                    message: "tool preflight still required permission after approval".to_owned(),
                });
            }
            Err(ToolExecutionError::Infrastructure { message }) => {
                return Err(RuntimeError::ToolExecutionFailed {
                    session_id: inner.session_id.clone(),
                    call_id: call_id.clone(),
                    message,
                });
            }
        }
    } else {
        None
    };

    if context.cancellation_token().is_cancelled() {
        return Err(RuntimeError::ToolExecutionCancelled {
            session_id: inner.session_id.clone(),
            call_id: call_id.clone(),
        });
    }

    let process_lanes = inner.process_lanes.read().await.clone();
    let (policy_decision, allowed_proposal) = match evaluate_tool_admission(
        &ToolAdmissionInput {
            pending: &pending,
            action_kind: registered_tool.action_kind(),
            low_risk_workspace_patch_lane: registered_tool.low_risk_workspace_patch_lane(),
            allow_low_risk_workspace_patches: inner.tools.allow_low_risk_workspace_patches,
            permissioned_network_lane: registered_tool.permissioned_network_lane(),
            allow_permissioned_network_tools: inner.tools.allow_permissioned_network_tools,
            plan_mode_active,
            deny_trusted_external,
            fully_trusted,
            process_lanes: &process_lanes,
        },
        proposal,
    ) {
        ToolAdmissionOutcome::DenyPlanModeReadOnly => {
            return resolve_plan_mode_read_only_denial(inner, &pending).await;
        }
        ToolAdmissionOutcome::DenyReadOnlyTrustedExternal => {
            return resolve_read_only_trusted_external_denial(inner, &pending, context).await;
        }
        ToolAdmissionOutcome::DenyActionPolicy => {
            return resolve_policy_denial(inner, &pending, &context).await;
        }
        ToolAdmissionOutcome::RequireProcessPermissionRequest { intent } => {
            return execute_process_permission_request_tool_call(
                inner, &pending, &intent, context, false,
            )
            .await;
        }
        ToolAdmissionOutcome::ExecuteProcess {
            proposal,
            mut admission,
            review_triggers,
        } => {
            if let Some(events) = try_execute_inferred_external_path_request(
                inner,
                &pending,
                &proposal,
                context.clone(),
            )
            .await?
            {
                return Ok(events);
            }
            if !review_triggers.is_empty() {
                match review_process_action(inner, &pending, &proposal, &context, review_triggers)
                    .await?
                {
                    HighRiskActionReview::Approved(review) => {
                        admission = admission.with_permission_review(review);
                    }
                    HighRiskActionReview::Resolved(events) => return Ok(events),
                }
            }
            return execute_admitted_process_action(inner, &pending, proposal, admission, context)
                .await;
        }
        ToolAdmissionOutcome::ExecuteGeneric {
            decision,
            approved_proposal,
        } => (decision, approved_proposal),
    };

    if let Err(error) = admit_action_to_generic_executor(
        &pending,
        registered_tool.action_kind(),
        registered_tool.proposal_mode(),
        &policy_decision,
        allowed_proposal.as_ref(),
        &inner.session_id,
    ) {
        if context.cancellation_token().is_cancelled() {
            return Err(RuntimeError::ToolExecutionCancelled {
                session_id: inner.session_id.clone(),
                call_id: call_id.clone(),
            });
        }
        return Err(error);
    }

    if registered_tool.action_kind() == crate::ToolActionKind::WorkspaceWrite
        && proposal_targets_merry_plans(allowed_proposal.as_ref())
    {
        inner.ensure_merry_git_excludes().await;
    }

    let mut execution_context =
        context_with_approved_proposal(context.clone(), allowed_proposal.as_ref());
    let executor = registered_tool.executor();
    let preserves_control_state =
        registered_tool.action_kind() == crate::ToolActionKind::RuntimeControl;
    let mut execution = run_generic_tool_executor(
        inner,
        call_id,
        &pending,
        &executor,
        execution_context.clone(),
        allowed_proposal.is_some() || preserves_control_state,
    )
    .await?;

    const MAX_PERMISSION_REVIEW_ROUNDS: usize = 4;
    let mut approved_fingerprints = std::collections::BTreeSet::new();
    for _ in 0..MAX_PERMISSION_REVIEW_ROUNDS {
        let Err(ToolExecutionError::PermissionRequired(requirement)) = execution else {
            break;
        };
        match review_tool_permission_requirement(
            inner,
            &pending,
            *requirement,
            &context,
            &approved_fingerprints,
        )
        .await?
        {
            ToolPermissionReviewOutcome::Approved {
                fingerprint,
                once_grants,
                once_domains,
            } => {
                approved_fingerprints.insert(fingerprint);
                execution_context = execution_context
                    .with_approved_path_grants(once_grants)
                    .with_approved_network_domains(once_domains);
                execution = run_generic_tool_executor(
                    inner,
                    call_id,
                    &pending,
                    &executor,
                    execution_context.clone(),
                    allowed_proposal.is_some() || preserves_control_state,
                )
                .await?;
            }
            ToolPermissionReviewOutcome::Resolved(events) => return Ok(events),
        }
    }

    let outcome = match execution {
        Ok(outcome) => {
            if context.cancellation_token().is_cancelled()
                && allowed_proposal.is_none()
                && !preserves_control_state
            {
                return Err(RuntimeError::ToolExecutionCancelled {
                    session_id: inner.session_id.clone(),
                    call_id: call_id.clone(),
                });
            }
            outcome
        }
        Err(ToolExecutionError::Cancelled) => {
            return Err(RuntimeError::ToolExecutionCancelled {
                session_id: inner.session_id.clone(),
                call_id: call_id.clone(),
            });
        }
        Err(ToolExecutionError::PermissionRequired(_)) => {
            return Err(RuntimeError::ToolExecutionFailed {
                session_id: inner.session_id.clone(),
                call_id: call_id.clone(),
                message: "tool execution still required permission after approval".to_owned(),
            });
        }
        Err(ToolExecutionError::Infrastructure { message }) => {
            if context.cancellation_token().is_cancelled() {
                return Err(RuntimeError::ToolExecutionCancelled {
                    session_id: inner.session_id.clone(),
                    call_id: call_id.clone(),
                });
            }
            return Err(RuntimeError::ToolExecutionFailed {
                session_id: inner.session_id.clone(),
                call_id: call_id.clone(),
                message,
            });
        }
    };

    let (status, content, diagnostic, execution_evidence) = outcome.into_parts();
    let plan_patch_updates: Vec<(String, bool)> = if registered_tool.action_kind()
        == crate::ToolActionKind::WorkspaceWrite
        && status == ToolCallResultStatus::Succeeded
        && let Some(ActionExecutionEvidence::WorkspacePatch(patch)) = execution_evidence.as_ref()
    {
        patch
            .changes()
            .iter()
            .filter_map(|change| {
                crate::plan::validate_plan_mode_doc_path(change.relative_path())
                    .ok()
                    .map(|path| (path, change.file_bytes_after() > 0))
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut content = content;
    if !content.media().is_empty() {
        let mut ingested = Vec::with_capacity(content.media().len());
        for item in content.media().to_vec() {
            let s = crate::media::ingest_media_into_runtime(inner, item, true)
                .await?
                .summary;
            let id = s.artifact_id.expect("ingested media has artifact_id");
            ingested.push(crate::UserMediaInput::from_artifact(
                &s.label,
                s.mime_type,
                id,
            )?);
        }
        content.replace_media(ingested);
    }
    let events = if let Some(proposal) = allowed_proposal {
        if status == ToolCallResultStatus::Succeeded && execution_evidence.is_none() {
            return Err(RuntimeError::MissingActionExecutionEvidence {
                session_id: inner.session_id.clone(),
                call_id: call_id.clone(),
                action_kind: registered_tool.action_kind(),
            });
        }
        if status == ToolCallResultStatus::Succeeded
            && let Some(evidence) = execution_evidence.as_ref()
        {
            if !evidence.matches_action_kind(registered_tool.action_kind()) {
                return Err(RuntimeError::ToolExecutionFailed {
                    session_id: inner.session_id.clone(),
                    call_id: call_id.clone(),
                    message: "admitted action execution evidence did not match the registered action kind"
                        .to_owned(),
                });
            }
            if !action_execution_evidence_matches_proposal(&proposal, evidence) {
                return Err(RuntimeError::ToolExecutionFailed {
                    session_id: inner.session_id.clone(),
                    call_id: call_id.clone(),
                    message:
                        "admitted workspace patch execution evidence did not match the approved proposal"
                            .to_owned(),
                });
            }
        }
        let mut session = inner.session.lock().await;
        let result = ToolCallResult::new(proposal.tool_call_id().clone(), status, diagnostic)?;
        let events = session.submit_tool_result(result, content)?;
        apply_plan_patch_updates(session.plan_state_mut(), plan_patch_updates);
        events
    } else {
        let mut session = inner.session.lock().await;
        if context.cancellation_token().is_cancelled() && !preserves_control_state {
            return Err(RuntimeError::ToolExecutionCancelled {
                session_id: inner.session_id.clone(),
                call_id: call_id.clone(),
            });
        }
        let events = session.submit_tool_execution_outcome(
            call_id,
            status,
            content,
            diagnostic,
            execution_evidence,
        )?;
        apply_plan_patch_updates(session.plan_state_mut(), plan_patch_updates);
        events
    };
    Ok(events)
}

fn apply_plan_patch_updates(
    plan_state: &mut crate::plan::PlanSessionState,
    updates: Vec<(String, bool)>,
) {
    for (path, has_content) in updates {
        if has_content {
            plan_state.record_workspace_plan_written(path);
        } else {
            plan_state.clear_workspace_plan_written_if_matching(&path);
        }
    }
}

fn proposal_targets_merry_plans(proposal: Option<&ActionProposal>) -> bool {
    matches!(
        proposal.map(ActionProposal::evidence),
        Some(ActionProposalEvidence::WorkspacePatch(patch))
            if patch
                .changes()
                .iter()
                .any(|change| crate::plan::is_merry_plans_path(change.relative_path()))
    )
}

async fn resolve_tool_admission_denial(
    inner: &Arc<RuntimeInner>,
    pending: &PendingToolCall,
    context: ToolExecutionContext,
) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
    resolve_admission_denial_with_message(
        inner,
        pending,
        context,
        format!(
            "tool {} is not admitted for this runtime scope",
            pending.name()
        ),
    )
    .await
}

async fn resolve_read_only_trusted_external_denial(
    inner: &Arc<RuntimeInner>,
    pending: &PendingToolCall,
    context: ToolExecutionContext,
) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
    resolve_admission_denial_with_message(
        inner,
        pending,
        context,
        format!(
            "tool {} (trusted external action) is denied fail-closed for read-only subagent scope",
            pending.name()
        ),
    )
    .await
}

async fn resolve_admission_denial_with_message(
    inner: &Arc<RuntimeInner>,
    pending: &PendingToolCall,
    context: ToolExecutionContext,
    message: String,
) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
    if context.cancellation_token().is_cancelled() {
        return Err(RuntimeError::ToolExecutionCancelled {
            session_id: inner.session_id.clone(),
            call_id: pending.id().clone(),
        });
    }

    let diagnostic = diagnostic_from_text(DIAGNOSTIC_TOOL_NOT_ADMITTED, message);
    let content = ToolOutput::json(
        serde_json::json!({
            "error": DIAGNOSTIC_TOOL_NOT_ADMITTED,
            "tool": pending.name().as_str(),
            "message": diagnostic.message(),
        })
        .to_string(),
    );
    let events = {
        let mut session = inner.session.lock().await;
        if context.cancellation_token().is_cancelled() {
            return Err(RuntimeError::ToolExecutionCancelled {
                session_id: inner.session_id.clone(),
                call_id: pending.id().clone(),
            });
        }
        session.submit_tool_execution_outcome(
            pending.id(),
            ToolCallResultStatus::Failed,
            content,
            Some(diagnostic),
            None,
        )?
    };
    Ok(events)
}

async fn resolve_policy_denial(
    inner: &RuntimeInner,
    pending: &PendingToolCall,
    context: &ToolExecutionContext,
) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
    let outcome = denied_tool_action_outcome(pending);
    let (status, content, diagnostic, execution_evidence) = outcome.into_parts();
    debug_assert_eq!(status, ToolCallResultStatus::Failed);
    debug_assert!(execution_evidence.is_none());
    let diagnostic = diagnostic.ok_or(RuntimeError::Core {
        source: CoreError::InvalidToolCallResult {
            reason: "denied tool action outcome must include a diagnostic",
        },
    })?;
    let events = {
        let mut session = inner.session.lock().await;
        if context.cancellation_token().is_cancelled() {
            return Err(RuntimeError::ToolExecutionCancelled {
                session_id: inner.session_id.clone(),
                call_id: pending.id().clone(),
            });
        }
        let result = ToolCallResult::failed(pending.id().clone(), diagnostic);
        session.submit_tool_result(result, content)?
    };
    trace_denied_tool_execution(inner.session_id.as_str(), pending, &events);
    Ok(events)
}

pub(super) async fn resolve_plan_mode_read_only_denial(
    inner: &RuntimeInner,
    pending: &PendingToolCall,
) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
    let message = "Rejected: Plan Mode only allows `apply_patch` on workspace-relative Markdown docs under `.merry/plans/**/*.md`. Draft or revise your plan under `.merry/plans/<YYYYMMDD-HHMMSS>-<slug>.md` and call `exit_plan_mode` when ready for user approval.";
    let diagnostic = diagnostic_from_text("plan_mode_read_only", message);
    let content = ToolOutput::json(
        serde_json::json!({
            "ok": false,
            "tool": pending.name().as_str(),
            "error": {
                "code": "plan_mode_read_only",
                "message": message,
            }
        })
        .to_string(),
    );
    let events = {
        let mut session = inner.session.lock().await;
        session.submit_tool_execution_outcome(
            pending.id(),
            ToolCallResultStatus::Failed,
            content,
            Some(diagnostic),
            None,
        )?
    };
    Ok(events)
}

pub(super) fn denied_tool_action_outcome(pending: &PendingToolCall) -> crate::ToolExecutionOutcome {
    let diagnostic = diagnostic_from_text(
        DIAGNOSTIC_TOOL_ACTION_POLICY_DENIED,
        TOOL_ACTION_POLICY_DENIED_MESSAGE,
    );
    let payload = serde_json::json!({
        "ok": false,
        "tool": pending.name().as_str(),
        "error": {
            "code": DIAGNOSTIC_TOOL_ACTION_POLICY_DENIED,
            "message": TOOL_ACTION_POLICY_DENIED_MESSAGE
        }
    });

    crate::ToolExecutionOutcome::failed_json(payload.to_string(), diagnostic)
}

pub(super) fn trace_denied_tool_execution(
    session_id: &str,
    pending: &PendingToolCall,
    _events: &[RuntimeJournalEvent],
) {
    tracing::info!(
        event = "runtime.tool.execute.finish",
        session_id,
        tool_call_id = pending.id().as_str(),
        tool_name = pending.name().as_str(),
        status = "denied",
        diagnostic_code = DIAGNOSTIC_TOOL_ACTION_POLICY_DENIED,
        "runtime tool execution denied"
    );
}

pub(super) fn trace_review_denied_tool_execution(
    session_id: &str,
    pending: &PendingToolCall,
    _events: &[RuntimeJournalEvent],
    status: &'static str,
) {
    tracing::info!(
        event = "runtime.tool.execute.finish",
        session_id,
        tool_call_id = pending.id().as_str(),
        tool_name = pending.name().as_str(),
        status,
        diagnostic_code = if status == "review_failed" {
            "permission_review_failed"
        } else {
            "permission_request_denied"
        },
        "runtime tool execution stopped by high-risk action review"
    );
}

pub(super) fn validate_action_proposal(
    proposal: &ActionProposal,
    pending: &PendingToolCall,
    action_kind: crate::ToolActionKind,
    session_id: &SessionId,
) -> Result<(), RuntimeError> {
    proposal
        .validate_for_call(pending, action_kind)
        .map_err(|reason| RuntimeError::ToolExecutionFailed {
            session_id: session_id.clone(),
            call_id: pending.id().clone(),
            message: reason.to_owned(),
        })
}

pub(super) fn context_with_approved_proposal(
    context: ToolExecutionContext,
    proposal: Option<&ActionProposal>,
) -> ToolExecutionContext {
    match proposal.map(ActionProposal::evidence) {
        Some(ActionProposalEvidence::WorkspacePatch(patch)) => {
            context.with_approved_apply_patch(patch.clone())
        }
        Some(ActionProposalEvidence::ProcessAction(_)) | None => context,
    }
}

pub(super) fn action_execution_evidence_matches_proposal(
    proposal: &ActionProposal,
    execution_evidence: &ActionExecutionEvidence,
) -> bool {
    match (proposal.evidence(), execution_evidence) {
        (
            ActionProposalEvidence::WorkspacePatch(proposed),
            ActionExecutionEvidence::WorkspacePatch(executed),
        ) => proposed.changes() == executed.changes(),
        (
            ActionProposalEvidence::ProcessAction(proposed),
            ActionExecutionEvidence::ProcessAction(executed),
        ) => executed.matches_intent(proposed),
        _ => false,
    }
}

pub(super) fn admit_action_to_generic_executor(
    pending: &PendingToolCall,
    action_kind: crate::ToolActionKind,
    proposal_mode: ToolActionProposalMode,
    decision: &ActionPolicyDecision,
    proposal: Option<&ActionProposal>,
    session_id: &SessionId,
) -> Result<(), RuntimeError> {
    if !action_kind.is_mutating() {
        return Ok(());
    }

    if decision.is_fully_trusted() {
        return Ok(());
    }

    let low_risk_apply_patch_admitted = decision.is_allowed()
        && decision.action_kind() == crate::ToolActionKind::WorkspaceWrite
        && decision.risk_tier() == crate::action_policy::ActionRiskTier::EditLow
        && proposal_mode == ToolActionProposalMode::LowRiskWorkspacePatch
        && action_kind == crate::ToolActionKind::WorkspaceWrite
        && proposal.is_some_and(|proposal| is_low_risk_apply_patch_proposal(action_kind, proposal));

    let permissioned_network_admitted = decision.is_allowed()
        && decision.action_kind() == crate::ToolActionKind::Network
        && decision.risk_tier() == crate::action_policy::ActionRiskTier::Network
        && action_kind == crate::ToolActionKind::Network;

    if !low_risk_apply_patch_admitted && !permissioned_network_admitted {
        return Err(RuntimeError::MutatingActionCommitLifecycleRequired {
            session_id: session_id.clone(),
            call_id: pending.id().clone(),
            action_kind,
        });
    }

    Ok(())
}

async fn run_generic_tool_executor(
    inner: &Arc<RuntimeInner>,
    call_id: &ToolCallId,
    pending: &PendingToolCall,
    executor: &Arc<dyn crate::ToolExecutor>,
    execution_context: ToolExecutionContext,
    preserve_uninterruptible: bool,
) -> Result<crate::ToolExecutionResult, RuntimeError> {
    if preserve_uninterruptible {
        if execution_context.cancellation_token().is_cancelled() {
            return Err(RuntimeError::ToolExecutionCancelled {
                session_id: inner.session_id.clone(),
                call_id: call_id.clone(),
            });
        }
        return Ok(executor.execute(pending.clone(), execution_context).await);
    }
    let token = execution_context.cancellation_token().clone();
    tokio::select! {
        biased;
        () = token.cancelled() => Err(RuntimeError::ToolExecutionCancelled {
            session_id: inner.session_id.clone(),
            call_id: call_id.clone(),
        }),
        execution = executor.execute(pending.clone(), execution_context) => Ok(execution),
    }
}
