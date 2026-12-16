//! Plan Mode & Plan Review command/effect translation for the TUI controller.

use super::{
    controller::ControllerEffect,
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
    Approve {
        plan_id: merry::events::PlanId,
        note: Option<String>,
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
            } else {
                state.push_timeline_item(TimelineItem::Muted {
                    title: "Plans".to_owned(),
                    detail:
                        "No plans in this session yet. Use /plan or Shift+Tab to enter Plan Mode."
                            .to_owned(),
                });
            }
            ControllerEffect::None
        }
        _ => return None,
    };
    Some(effect)
}

pub(crate) async fn dispatch_effect(
    effect: PlanEffect,
    session: &mut TuiRuntimeSession,
    state: &mut TuiState,
) {
    match effect {
        PlanEffect::SetMode {
            enabled,
            initial_prompt,
        } => {
            if let Err(error) = session.control.set_plan_mode(enabled).await {
                state.show_error_dialog("Plan Mode failed", error.to_string());
                return;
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
        }
        PlanEffect::Approve { plan_id, note } => {
            if let Err(error) = session
                .control
                .resolve_plan_review(
                    plan_id,
                    merry::events::PlanReviewDecision::Approved { note },
                )
                .await
            {
                state.show_error_dialog("Plan approval failed", error.to_string());
            }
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
        }
        PlanEffect::Abandon(plan_id) => {
            if let Err(error) = session
                .control
                .resolve_plan_review(plan_id, merry::events::PlanReviewDecision::Abandoned)
                .await
            {
                state.show_error_dialog("Plan abandon failed", error.to_string());
            }
        }
    }
}
