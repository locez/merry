//! Footer 4-action bar layout, focus-aware highlighting, hints, and pointer
//! hit-testing for [`PlanViewOverlay`].

use super::{PlanReviewAction, PlanViewFocus, PlanViewOverlay, PlanViewPointer};
use crate::tui::{
    modal_frame::{ChipSpec, LaidOutChip, chip_pointer_at, layout_chip_rows, render_chip_rows},
    state::TuiState,
    theme::SemanticColor,
};
use ratatui::{
    Frame,
    layout::{Position, Rect},
};

const COMPACT_FOOTER_WIDTH: u16 = 84;
const TIGHT_CHIP_GAP_WIDTH: u16 = 72;

fn with_count(base: &str, count: usize) -> String {
    if count > 0 {
        format!("{base} ({count})")
    } else {
        base.to_owned()
    }
}

fn footer_chips(
    view: &PlanViewOverlay,
    can_review: bool,
    compact: bool,
) -> Vec<ChipSpec<PlanViewPointer>> {
    let comment_count = view.child_state().comment_count();
    let commenting = view.child_state().is_commenting();
    let actions_focused = can_review && view.focus() == PlanViewFocus::Actions;
    let selected_action = view.selected_action();
    let is_selected = |action| actions_focused && selected_action == action;

    let mut chips = Vec::new();
    if can_review {
        let handoff_base = match (compact, view.handoff_mode()) {
            (true, crate::tui::handoff_launch::HandoffLaunchMode::Orchestrate) => "Handoff",
            (true, crate::tui::handoff_launch::HandoffLaunchMode::Direct) => "Handoff: Direct",
            (false, crate::tui::handoff_launch::HandoffLaunchMode::Orchestrate) => {
                "Approve & Handoff"
            }
            (false, crate::tui::handoff_launch::HandoffLaunchMode::Direct) => {
                "Approve & Handoff · Direct"
            }
        };
        chips.extend([
            ChipSpec {
                label: with_count(handoff_base, comment_count),
                color: SemanticColor::Success,
                selected: is_selected(PlanReviewAction::ApproveHandoff),
                payload: PlanViewPointer::ApproveHandoff,
            },
            ChipSpec {
                label: with_count(
                    if compact {
                        "Approve"
                    } else {
                        "Approve in-place"
                    },
                    comment_count,
                ),
                color: SemanticColor::Focus,
                selected: is_selected(PlanReviewAction::ApproveInPlace),
                payload: PlanViewPointer::Approve,
            },
            ChipSpec {
                label: if compact { "Revise" } else { "Revise (r)" }.to_owned(),
                color: SemanticColor::Warning,
                selected: is_selected(PlanReviewAction::Revise),
                payload: PlanViewPointer::RequestChanges,
            },
            ChipSpec {
                label: if compact { "Abandon" } else { "Abandon (q)" }.to_owned(),
                color: SemanticColor::Error,
                selected: is_selected(PlanReviewAction::Abandon),
                payload: PlanViewPointer::Abandon,
            },
        ]);
    }

    let comment_prefix = if compact { "Comment" } else { "Alt+C Comment" };
    let comment_label = if comment_count > 0 {
        format!("{comment_prefix} ({comment_count})")
    } else if commenting {
        format!("{comment_prefix} ●")
    } else {
        comment_prefix.to_owned()
    };
    chips.extend([
        ChipSpec {
            label: comment_label,
            color: if commenting {
                SemanticColor::Focus
            } else {
                SemanticColor::Muted
            },
            selected: false,
            payload: PlanViewPointer::ToggleComment,
        },
        ChipSpec {
            label: "Copy".to_owned(),
            color: SemanticColor::Muted,
            selected: false,
            payload: PlanViewPointer::CopyPlan,
        },
        ChipSpec {
            label: if compact { "Back" } else { "← Back" }.to_owned(),
            color: SemanticColor::Muted,
            selected: false,
            payload: PlanViewPointer::Close,
        },
    ]);
    chips
}

pub(super) fn layout_footer_rows(
    view: &PlanViewOverlay,
    can_review: bool,
    avail_width: u16,
) -> Vec<Vec<LaidOutChip<PlanViewPointer>>> {
    let chips = footer_chips(view, can_review, avail_width < COMPACT_FOOTER_WIDTH);
    let preferred_gap = if avail_width < TIGHT_CHIP_GAP_WIDTH {
        1
    } else {
        2
    };
    layout_chip_rows(chips, avail_width, preferred_gap)
}

fn footer_hint(view: &PlanViewOverlay, can_review: bool) -> &'static str {
    match view.focus() {
        PlanViewFocus::Feedback => {
            if view.child_state().pending_comment_quote().is_some() {
                "Enter Pin comment · Esc Cancel quote"
            } else if can_review {
                "Enter Send revision · Ctrl+A Approve · Esc Actions"
            } else {
                "Esc Actions"
            }
        }
        PlanViewFocus::Actions => {
            if can_review {
                match view.handoff_mode() {
                    crate::tui::handoff_launch::HandoffLaunchMode::Orchestrate => {
                        "←→/Tab Action · Enter Confirm · m Mode: Orchestrate · h/a/r/q · Esc Back"
                    }
                    crate::tui::handoff_launch::HandoffLaunchMode::Direct => {
                        "←→/Tab Action · Enter Confirm · m Mode: Direct · h/a/r/q · Esc Back"
                    }
                }
            } else {
                "y Copy · ↑↓ Scroll · Esc Back"
            }
        }
    }
}

pub(super) fn render_plan_footer(
    frame: &mut Frame<'_>,
    state: &TuiState,
    view: &PlanViewOverlay,
    can_review: bool,
    area: Rect,
) {
    let rows = layout_footer_rows(view, can_review, area.width);
    render_chip_rows(
        frame,
        state,
        &rows,
        area,
        Some(footer_hint(view, can_review)),
    );
}

pub(super) fn footer_pointer_at(
    view: &PlanViewOverlay,
    can_review: bool,
    footer: Rect,
    position: Position,
) -> Option<PlanViewPointer> {
    let rows = layout_footer_rows(view, can_review, footer.width);
    chip_pointer_at(&rows, footer, position)
}
