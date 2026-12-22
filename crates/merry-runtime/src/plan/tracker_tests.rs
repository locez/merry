use super::*;

#[test]
fn user_toggle_and_prompt_lifecycle() {
    let mut state = PlanSessionState::default();
    assert_eq!(state.mode(), PlanModeState::Inactive);
    assert_eq!(state.dynamic_prompt_reminder(true), None);

    assert_eq!(
        state.set_mode_from_user(true, false),
        Some(PlanModeState::Pending)
    );
    assert!(!state.is_active());
    assert_eq!(state.activate_on_user_prompt(), Some(PlanModeState::Active));
    assert!(state.is_active());
    let writable_reminder = state.dynamic_prompt_reminder(true).expect("full reminder");
    assert!(writable_reminder.contains(".merry/plans/"));
    assert!(writable_reminder.contains("apply_patch"));
    assert!(!writable_reminder.contains("currently read-only"));

    let readonly_reminder = state
        .dynamic_prompt_reminder(false)
        .expect("readonly reminder");
    assert!(readonly_reminder.contains("currently read-only"));

    state.record_prompt_delivered();
    assert!(
        state
            .dynamic_prompt_reminder(true)
            .expect("sparse reminder")
            .contains("still active")
    );

    assert_eq!(
        state.set_mode_from_user(false, true),
        Some(PlanModeState::ExitPending)
    );
    assert_eq!(
        state.complete_deferred_exit(),
        Some(PlanModeState::Inactive)
    );
    assert!(
        state
            .dynamic_prompt_reminder(true)
            .expect("exit reminder")
            .contains("exited Plan Mode")
    );
    state.record_prompt_delivered();
    assert_eq!(state.dynamic_prompt_reminder(true), None);
}

#[test]
fn workspace_plans_upsert_revisions_derive_title_and_clear_on_approve() {
    let mut state = PlanSessionState::default();
    state.activate_from_tool();
    state.record_workspace_plan_written(".merry/plans/20261217-120000-auth.md".to_owned());
    assert_eq!(
        state.resolve_default_submission_path(),
        Some(".merry/plans/20261217-120000-auth.md")
    );

    let p1 = state
        .submit_workspace_plan_for_approval(
            ".merry/plans/20261217-120000-auth.md".to_owned(),
            None,
            "```sh\n# not a heading\n```\n# Auth Architecture\n\nDetails.\n".to_owned(),
            100,
        )
        .expect("plan 1");
    assert_eq!(p1.summary.id.as_str(), "plan-1");
    assert_eq!(p1.summary.title, "Auth Architecture");
    assert_eq!(p1.summary.file_name, "20261217-120000-auth.md");
    assert_eq!(
        p1.summary.workspace_path.as_deref(),
        Some(".merry/plans/20261217-120000-auth.md")
    );
    assert_eq!(p1.summary.revision, 1);
    assert_eq!(p1.summary.status, PlanDocumentStatus::AwaitingApproval);

    // Re-submitting the same editable workspace_path bumps revision in place.
    let p1_v2 = state
        .submit_workspace_plan_for_approval(
            ".merry/plans/20261217-120000-auth.md".to_owned(),
            Some("Auth Architecture v2"),
            "# Auth Architecture\n\nRevised.\n".to_owned(),
            200,
        )
        .expect("plan 1 v2");
    assert_eq!(p1_v2.summary.id, p1.summary.id);
    assert_eq!(p1_v2.summary.title, "Auth Architecture v2");
    assert_eq!(p1_v2.summary.revision, 2);

    let (approved, decision) = state
        .approve_plan(&p1.summary.id, Some("ship it".to_owned()), false, 300)
        .expect("approve");
    assert_eq!(approved.summary.status, PlanDocumentStatus::Approved);
    assert!(matches!(
        decision,
        PlanReviewDecision::Approved {
            note: Some(_),
            handoff: false,
        }
    ));
    assert_eq!(state.mode(), PlanModeState::Inactive);
    assert_eq!(state.resolve_default_submission_path(), None);

    // Terminal plans reject repeat approval, abandon, and change requests.
    assert!(matches!(
        state.approve_plan(&p1.summary.id, None, false, 350),
        Err(PlanError::PlanNotEditable {
            status: PlanDocumentStatus::Approved,
            ..
        })
    ));
    assert!(matches!(
        state.abandon_plan(&p1.summary.id, 350),
        Err(PlanError::PlanNotEditable {
            status: PlanDocumentStatus::Approved,
            ..
        })
    ));
    assert!(matches!(
        state.request_changes(&p1.summary.id, "revise".to_owned(), 350),
        Err(PlanError::PlanNotEditable {
            status: PlanDocumentStatus::Approved,
            ..
        })
    ));

    // Next planning cycle starts a fresh plan id and falls back to filename stem if no H1.
    state.activate_from_tool();
    let p2 = state
        .submit_workspace_plan_for_approval(
            ".merry/plans/20261217-130000-panel.md".to_owned(),
            None,
            "Plain body without heading.\n".to_owned(),
            400,
        )
        .expect("plan 2");
    assert_eq!(p2.summary.id.as_str(), "plan-2");
    assert_eq!(p2.summary.title, "20261217-130000-panel");
    assert_eq!(state.snapshot().plans.len(), 2);
}

#[test]
fn reload_collapses_transient_states() {
    let persisted = PersistedPlanModeState {
        mode: PlanModeState::ExitPending,
        ..Default::default()
    };
    let restored = PlanSessionState::from_persisted(persisted);
    assert_eq!(restored.mode(), PlanModeState::Inactive);
    assert!(restored.dynamic_prompt_reminder(true).is_some());
}

#[test]
fn explicit_submission_updates_default_path_and_blocks_unsubmitted_approval() {
    let mut state = PlanSessionState::default();
    state.activate_from_tool();
    state.record_workspace_plan_written(".merry/plans/20261217-scratch.md".to_owned());
    state
        .submit_workspace_plan_for_approval(
            ".merry/plans/20261217-final-plan.md".to_owned(),
            None,
            "# Final Plan\n\nBody.\n".to_owned(),
            100,
        )
        .expect("submit explicit plan path");
    assert_eq!(
        state.resolve_default_submission_path(),
        Some(".merry/plans/20261217-final-plan.md"),
        "most recently submitted plan must become default over earlier scratch write"
    );
    let err = state
        .approve_workspace_plan_from_tool(
            ".merry/plans/20261217-scratch.md".to_owned(),
            None,
            "# Scratch\n".to_owned(),
            None,
            false,
            200,
        )
        .expect_err("unsubmitted scratch file must not be approvable");
    assert!(matches!(err, PlanError::PlanNotSubmitted { .. }));
}

#[test]
fn resolve_fallback_file_name_terminates_at_u32_max_sequence() {
    let mut state = PlanSessionState::from_persisted(PersistedPlanModeState {
        next_plan_sequence: u32::MAX,
        ..Default::default()
    });
    state.activate_from_tool();
    let first = state
        .submit_workspace_plan_for_approval(
            ".merry/plans/a/same.md".to_owned(),
            None,
            "# First\n".to_owned(),
            100,
        )
        .expect("first plan");
    state
        .approve_plan(&first.summary.id, None, false, 101)
        .expect("approve");
    let second_name = state
        .resolve_fallback_file_name(".merry/plans/b/same.md")
        .expect("disambiguates cleanly without looping");
    assert!(second_name.ends_with("-same.md"), "{second_name}");
}

#[test]
fn approve_workspace_plan_emits_pre_approval_saved_doc_and_bumps_revision_on_title_change() {
    let mut state = PlanSessionState::default();
    state.activate_from_tool();
    let submitted = state
        .submit_workspace_plan_for_approval(
            ".merry/plans/20261217-title-rev.md".to_owned(),
            Some("Initial Title"),
            "# Initial Title\n\nBody.\n".to_owned(),
            100,
        )
        .expect("submit plan");
    assert_eq!(submitted.summary.revision, 1);

    // Title-only change during approval bumps revision and returns pre-approval saved_doc.
    let (approved, decision, saved_doc) = state
        .approve_workspace_plan_from_tool(
            ".merry/plans/20261217-title-rev.md".to_owned(),
            Some("Updated Title"),
            "# Initial Title\n\nBody.\n".to_owned(),
            None,
            true,
            200,
        )
        .expect("approve with updated title");
    assert_eq!(approved.summary.status, PlanDocumentStatus::Approved);
    assert_eq!(approved.summary.revision, 2);
    assert_eq!(approved.summary.title, "Updated Title");
    assert!(matches!(
        decision,
        PlanReviewDecision::Approved { handoff: true, .. }
    ));
    let saved = saved_doc.expect("title change must emit PlanSaved");
    assert_eq!(
        saved.summary.status,
        PlanDocumentStatus::AwaitingApproval,
        "PlanSaved emitted before PlanReviewed must carry pre-approval status"
    );
    assert_eq!(saved.summary.revision, 2);
    assert_eq!(saved.summary.title, "Updated Title");

    // First-time direct handoff without prior submit emits Draft in saved_doc.
    state.activate_from_tool();
    let (direct_approved, _, direct_saved) = state
        .approve_workspace_plan_from_tool(
            ".merry/plans/20261217-direct.md".to_owned(),
            None,
            "# Direct Handoff\n\nSteps.\n".to_owned(),
            None,
            true,
            300,
        )
        .expect("direct handoff approval");
    assert_eq!(direct_approved.summary.status, PlanDocumentStatus::Approved);
    let direct_saved = direct_saved.expect("newly inserted plan emits PlanSaved");
    assert_eq!(direct_saved.summary.status, PlanDocumentStatus::Draft);
}

#[test]
fn cold_resume_workspace_approval_populates_cache_without_spurious_revision_bump() {
    let mut initial = PlanSessionState::default();
    initial.activate_from_tool();
    let submitted = initial
        .submit_workspace_plan_for_approval(
            ".merry/plans/20261217-resume.md".to_owned(),
            None,
            "# Resume Plan\n\nBody.\n".to_owned(),
            100,
        )
        .expect("submit plan");
    assert_eq!(submitted.summary.revision, 1);

    let persisted = initial.persisted().expect("persisted state");
    let mut resumed = PlanSessionState::from_persisted(persisted);
    assert!(resumed.documents()[0].content.is_empty());

    let (approved, decision, saved_doc) = resumed
        .approve_workspace_plan_from_tool(
            ".merry/plans/20261217-resume.md".to_owned(),
            None,
            "# Resume Plan\n\nBody.\n".to_owned(),
            None,
            false,
            200,
        )
        .expect("cold-resume approval succeeds");
    assert_eq!(approved.summary.status, PlanDocumentStatus::Approved);
    assert_eq!(approved.summary.revision, 1);
    assert_eq!(approved.content, "# Resume Plan\n\nBody.\n");
    assert_eq!(resumed.documents()[0].content, "# Resume Plan\n\nBody.\n");
    assert!(saved_doc.is_none());
    assert!(matches!(
        decision,
        PlanReviewDecision::Approved { handoff: false, .. }
    ));
}
