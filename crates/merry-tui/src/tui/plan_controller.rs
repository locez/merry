//! Plan Mode & Plan Review command/effect translation for the TUI controller.

use super::{
    controller::{ControllerEffect, ControllerExit},
    handoff_launch::{HandoffLaunchMode, HandoffLaunchSpec},
    overlay::PaletteCommand,
    runtime::TuiRuntimeSession,
    state::{TimelineItem, TuiState},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlanEffect {
    SetMode {
        enabled: bool,
        initial_prompt: Option<String>,
    },
    RefreshPlans,
    Approve {
        plan_id: merry::events::PlanId,
        note: Option<String>,
        handoff: bool,
        launch_mode: HandoffLaunchMode,
    },
    RequestChanges {
        plan_id: merry::events::PlanId,
        feedback: String,
    },
    Abandon(merry::events::PlanId),
}

pub(crate) fn palette_effect(
    command: PaletteCommand,
    state: &mut TuiState,
) -> Option<ControllerEffect> {
    let effect = match command {
        PaletteCommand::TogglePlanMode => {
            state.close_overlay();
            ControllerEffect::Plan(PlanEffect::SetMode {
                enabled: !state.plan().is_plan_mode_on(),
                initial_prompt: None,
            })
        }
        PaletteCommand::ViewPlans => {
            state.close_overlay();
            if state.plan().has_plans() {
                state.open_plan_view(None);
                ControllerEffect::Plan(PlanEffect::RefreshPlans)
            } else {
                state.push_timeline_item(TimelineItem::Muted {
                    title: "Plans".to_owned(),
                    detail:
                        "No plans in this session yet. Use /plan or Shift+Tab to enter Plan Mode."
                            .to_owned(),
                });
                ControllerEffect::None
            }
        }
        _ => return None,
    };
    Some(effect)
}

pub(crate) async fn dispatch_effect(
    effect: PlanEffect,
    session: &mut TuiRuntimeSession,
    state: &mut TuiState,
) -> Option<ControllerExit> {
    match effect {
        PlanEffect::SetMode {
            enabled,
            initial_prompt,
        } => {
            if let Err(error) = session.control.set_plan_mode(enabled).await {
                state.show_error_dialog("Plan Mode failed", error.to_string());
                return None;
            }
            if let Some(prompt) = initial_prompt
                && let Ok(message) = merry::events::UserMessageInput::text_only(&prompt)
            {
                if let Err(error) = session.submit_message(message, &prompt).await {
                    state.show_error_dialog("Plan prompt failed", error.to_string());
                } else {
                    state.follow_latest_if_detached();
                    if !state.is_active_run() && !state.queue_preview().paused {
                        state.push_local_user_echo(prompt);
                        state.project_local_run_start();
                    }
                }
            }
            None
        }
        PlanEffect::RefreshPlans => {
            let selected_id = match state.overlay() {
                Some(super::overlay::Overlay::PlanView(view)) => {
                    Some(view.selected_plan_id().clone())
                }
                _ => None,
            };
            let previous = selected_id
                .as_ref()
                .and_then(|id| state.plan().plan_by_id(id))
                .cloned();
            let snapshot = session.plan_session_snapshot().await;
            let docs = session.plan_documents().await;
            state.plan_mut().hydrate(snapshot, docs);
            if let Some(selected_id) = selected_id {
                if let Some(fresh) = state.plan().plan_by_id(&selected_id).cloned() {
                    if previous.as_ref() != Some(&fresh) {
                        state.refresh_open_plan_view(&fresh);
                    }
                } else if state.plan().has_plans() {
                    state.open_plan_view(None);
                } else {
                    state.close_overlay();
                }
            }
            None
        }
        PlanEffect::Approve {
            plan_id,
            note,
            handoff,
            launch_mode,
        } => {
            if let Err(error) = session
                .control
                .resolve_plan_review(
                    plan_id.clone(),
                    merry::events::PlanReviewDecision::Approved {
                        note: note.clone(),
                        handoff,
                    },
                )
                .await
            {
                state.show_error_dialog("Plan approval failed", error.to_string());
                return None;
            }
            if !handoff {
                return None;
            }
            // Re-read latest approved plan from runtime/disk — zero copy to `.merry/handoffs/`.
            let doc = session
                .plan_documents()
                .await
                .into_iter()
                .find(|doc| doc.summary.id == plan_id)
                .or_else(|| state.plan().plan_by_id(&plan_id).cloned());
            let Some(doc) = doc else {
                state.show_error_dialog(
                    "Plan handoff failed",
                    format!("Approved plan `{plan_id}` could not be reloaded for handoff."),
                );
                return None;
            };
            let source_is_workspace_file = doc.summary.workspace_path.is_some();
            let source_file = doc
                .summary
                .workspace_path
                .clone()
                .unwrap_or_else(|| doc.summary.file_name.clone());
            Some(ControllerExit::Handoff(HandoffLaunchSpec {
                source_session_id: session.metadata.session_id.clone(),
                source_file,
                source_is_workspace_file,
                title: doc.summary.title,
                content: doc.content,
                user_note: note,
                launch_mode,
            }))
        }
        PlanEffect::RequestChanges { plan_id, feedback } => {
            if let Err(error) = session
                .control
                .resolve_plan_review(
                    plan_id,
                    merry::events::PlanReviewDecision::ChangesRequested { feedback },
                )
                .await
            {
                state.show_error_dialog("Plan revision failed", error.to_string());
            }
            None
        }
        PlanEffect::Abandon(plan_id) => {
            if let Err(error) = session
                .control
                .resolve_plan_review(plan_id, merry::events::PlanReviewDecision::Abandoned)
                .await
            {
                state.show_error_dialog("Plan abandon failed", error.to_string());
            }
            None
        }
    }
}
