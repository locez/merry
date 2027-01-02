//! Pointer targets for the cockpit.
//!
//! Hit rectangles come from the same layout functions as the renderers, so a
//! click lands on the control the current state would draw.

use crate::tui::{
    overlay_render::overlay_pointer,
    render::{self, cockpit_rects},
    settings_permissions::PermissionBadgeSeverity,
    state::TuiState,
};
use ratatui::{
    layout::{Position, Rect, Size},
    style::Modifier,
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

pub(crate) use super::text_wrap::truncate_columns;
use super::{text_wrap::semantic_style, theme::SemanticColor};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StatusAction {
    Commands,
    Permissions,
    Agents,
    PlanMode,
    Plan,
    Follow,
    Stop,
    Comment,
    SendComments,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StatusChip {
    pub(crate) action: StatusAction,
    pub(crate) rect: Rect,
    pub(crate) label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OverlayPointer {
    CloseModal,
    Palette(usize),
    PaletteClearQuery,
    Skill(crate::tui::skills_overlay::SkillsPointer),
    SessionPicker(crate::tui::session_picker::SessionPickerPointer),
    Settings(crate::tui::settings_render::SettingsPointer),
    PlanView(crate::tui::plan_view::PlanViewPointer),
    HandoffPreview(crate::tui::handoff_view::HandoffPreviewPointer),
    DialogClose,
    ProviderWorkbench(crate::tui::provider_render::ProviderWorkbenchPointer),
    Model(usize),
    ModelManual,
    ModelProviderFilter(Option<usize>),
    ModelClearQuery,
    Reasoning(usize),
    CommandPrevious,
    CommandNext,
    CommandCopyCommand,
    CommandCopyOutput,
    CommandUnstageShell,
    CommandQuoteShell,
    CommandClose,
    CommandBackToList,
    CommandSelect(usize),
    CommandFocusPane(crate::tui::command_details::StreamPane),
    Subagent(crate::tui::subagent_view::SubagentTakeoverPointer),
    BackgroundTask(crate::tui::task_dock::BackgroundTaskPointer),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PointerTarget {
    Passthrough,
    Consumed,
    Model,
    Reasoning,
    Status(StatusAction),
    StatusTip,
    Composer,
    PlanBanner,
    PendingQueue(crate::tui::render::PendingQueuePointer),
    Completion(usize),
    PermissionDock(crate::tui::permission_render::PermissionDockPointer),
    Overlay(OverlayPointer),
}

pub(crate) fn pointer_target(state: &TuiState, size: Size, position: Position) -> PointerTarget {
    if state.overlay().is_some() {
        let area = Rect::new(0, 0, size.width, size.height);
        return match overlay_pointer(state, area, position) {
            Some(pointer) => PointerTarget::Overlay(pointer),
            None => PointerTarget::Consumed,
        };
    }

    let rects = cockpit_rects(size, state);
    if let Some(dock) = state.permission_dock() {
        use crate::tui::permission_dock::PermissionDockMode;
        if dock.mode() != PermissionDockMode::MinimizedPeek {
            let dock_rect = rects
                .permission_dock
                .unwrap_or_else(|| Rect::new(0, 0, size.width, size.height));
            if dock.mode() == PermissionDockMode::FullScreen || dock_rect.contains(position) {
                return crate::tui::permission_render::permission_dock_pointer(
                    rects.profile,
                    dock_rect,
                    dock,
                    position,
                )
                .map_or(PointerTarget::Consumed, PointerTarget::PermissionDock);
            }
            return if rects.timeline.contains(position) {
                PointerTarget::Passthrough
            } else {
                PointerTarget::Consumed
            };
        }
    }

    if let Some(action) = status_action_at(state, rects.status, position) {
        return PointerTarget::Status(action);
    }
    if render::status_tip_rect(state, rects.status).is_some_and(|tip| tip.contains(position)) {
        return PointerTarget::StatusTip;
    }
    if header_reasoning_rect(rects.header, state)
        .is_some_and(|reasoning| reasoning.contains(position))
    {
        return PointerTarget::Reasoning;
    }
    if header_model_rect(rects.header, state).is_some_and(|model| model.contains(position)) {
        return PointerTarget::Model;
    }
    if state.permission_dock().is_some() {
        if rects
            .permission_dock
            .is_some_and(|dock_rect| dock_rect.contains(position))
        {
            return PointerTarget::PermissionDock(
                crate::tui::permission_render::PermissionDockPointer::Expand,
            );
        }
        if let Some(banner) = rects.plan_banner
            && banner.contains(position)
        {
            return PointerTarget::PlanBanner;
        }
        return PointerTarget::Passthrough;
    }
    if let Some(queue) = rects.queue
        && queue.contains(position)
    {
        return render::pending_queue_pointer_at(state, queue, position)
            .map(PointerTarget::PendingQueue)
            .unwrap_or(PointerTarget::Consumed);
    }
    if rects.completion.contains(position) {
        return completion_index(state, rects.completion, position)
            .map(PointerTarget::Completion)
            .unwrap_or(PointerTarget::Consumed);
    }
    if let Some(banner) = rects.plan_banner
        && banner.contains(position)
    {
        return PointerTarget::PlanBanner;
    }
    if rects.input.contains(position) {
        return PointerTarget::Composer;
    }
    PointerTarget::Passthrough
}

pub(crate) fn status_actions(state: &TuiState) -> Vec<StatusAction> {
    let permission_pending = state.permission_dock().is_some();
    let mut actions = vec![StatusAction::Commands];
    if !permission_pending && state.is_commenting() {
        actions.push(StatusAction::Comment);
    }
    if state.permission_status_badge().is_some() {
        actions.push(StatusAction::Permissions);
    }
    if !state.subagents().is_empty() {
        actions.push(StatusAction::Agents);
    }
    if !permission_pending && state.plan().mode() != merry::events::PlanModeState::Inactive {
        actions.push(StatusAction::PlanMode);
    }
    if state.plan().is_awaiting_approval() {
        actions.push(StatusAction::Plan);
    }
    if state.is_timeline_detached() {
        actions.push(StatusAction::Follow);
    }
    if !permission_pending && (state.can_interrupt_run() || state.is_distilling_handoff()) {
        actions.push(StatusAction::Stop);
    }
    if !permission_pending && state.can_send_comments() {
        actions.push(StatusAction::SendComments);
    }
    actions
}

fn status_action_label(
    state: &TuiState,
    action: &StatusAction,
    compact_permissions: bool,
) -> String {
    match action {
        StatusAction::Commands => "commands".to_owned(),
        StatusAction::Permissions => state
            .permission_status_badge()
            .map(|badge| {
                if compact_permissions {
                    badge.compact_label.unwrap_or(badge.label)
                } else {
                    badge.label
                }
            })
            .unwrap_or_else(|| "perms".to_owned()),
        StatusAction::Agents => {
            let count = state.subagents().len();
            if count == 1 {
                "1 agent".to_owned()
            } else {
                format!("{count} agents")
            }
        }
        StatusAction::PlanMode => match state.plan().mode() {
            merry::events::PlanModeState::Pending => "PLAN (pending)".to_owned(),
            merry::events::PlanModeState::Active => "PLAN".to_owned(),
            merry::events::PlanModeState::ExitPending => "PLAN (exiting)".to_owned(),
            merry::events::PlanModeState::Inactive => "plan mode".to_owned(),
        },
        StatusAction::Plan => "Review Plan".to_owned(),
        StatusAction::Follow => "follow".to_owned(),
        StatusAction::Stop => "stop".to_owned(),
        StatusAction::Comment => "commenting".to_owned(),
        StatusAction::SendComments => "send".to_owned(),
    }
}

pub(crate) fn status_chips_layout(
    state: &TuiState,
    region: Rect,
    actions: &[StatusAction],
) -> Vec<StatusChip> {
    if region.height == 0 || region.width == 0 {
        return Vec::new();
    }
    let right_pad: u16 = if region.width >= 40 { 1 } else { 0 };
    let usable_width = region.width.saturating_sub(right_pad);
    // Protect left status text from being crushed by secondary chips on narrow viewports.
    let min_left_status: u16 = if region.width >= 28 {
        16
    } else if region.width >= 18 {
        10
    } else {
        0
    };
    let chip_budget = if min_left_status > 0 {
        usable_width.saturating_sub(min_left_status.saturating_add(1))
    } else {
        usable_width
    };
    let mut shown = actions.to_vec();
    let mut compact_permissions = false;
    let can_compact_permissions = state
        .permission_status_badge()
        .is_some_and(|badge| badge.compact_label.is_some());
    while !shown.is_empty()
        && chip_row_width(&chip_labels(state, &shown, compact_permissions))
            > usize::from(chip_budget)
    {
        let evict_index = shown
            .iter()
            .enumerate()
            .min_by_key(|(idx, action)| (status_action_eviction_rank(**action), *idx))
            .map_or(0, |(idx, _)| idx);
        if shown[evict_index] == StatusAction::Permissions
            && can_compact_permissions
            && !compact_permissions
        {
            compact_permissions = true;
            continue;
        }
        shown.remove(evict_index);
    }
    let labels = chip_labels(state, &shown, compact_permissions);
    let width = chip_row_width(&labels);
    let origin_x = region
        .x
        .saturating_add(usable_width.saturating_sub(u16::try_from(width).unwrap_or(usable_width)));
    chip_rects(origin_x, region.y, &labels)
        .into_iter()
        .zip(shown)
        .zip(labels)
        .map(|((rect, action), label)| StatusChip {
            action,
            rect,
            label,
        })
        .collect()
}

pub(crate) fn status_chips(
    state: &TuiState,
    region: Rect,
    actions: &[StatusAction],
) -> Vec<(StatusAction, Rect)> {
    status_chips_layout(state, region, actions)
        .into_iter()
        .map(|chip| (chip.action, chip.rect))
        .collect()
}

/// Lower rank is evicted first when the status bar narrows, keeping essential
/// `[stop]` and `[commands]` controls visible ahead of secondary chips.
fn status_action_eviction_rank(action: StatusAction) -> u8 {
    match action {
        StatusAction::Comment => 0,
        StatusAction::PlanMode => 1,
        StatusAction::Agents => 2,
        StatusAction::Follow => 3,
        StatusAction::SendComments => 4,
        StatusAction::Plan => 5,
        StatusAction::Permissions => 6,
        StatusAction::Commands => 7,
        StatusAction::Stop => 8,
    }
}

pub(crate) fn status_action_at(
    state: &TuiState,
    region: Rect,
    position: Position,
) -> Option<StatusAction> {
    if state.clipboard_feedback().is_some() {
        return None;
    }
    status_chips(state, region, &status_actions(state))
        .into_iter()
        .find(|(_, rect)| rect.contains(position))
        .map(|(action, _)| action)
}

pub(crate) fn header_model_rect(region: Rect, state: &TuiState) -> Option<Rect> {
    header_range_rect(
        region,
        crate::tui::status::build_header_layout_for_state(state, region.width).model_range,
    )
}

pub(crate) fn header_reasoning_rect(region: Rect, state: &TuiState) -> Option<Rect> {
    header_range_rect(
        region,
        crate::tui::status::build_header_layout_for_state(state, region.width).reasoning_range,
    )
}

fn header_range_rect(region: Rect, range: Option<(u16, u16)>) -> Option<Rect> {
    if region.height == 0 || region.width == 0 {
        return None;
    }
    let (offset, width) = range?;
    if offset >= region.width || width == 0 {
        return None;
    }
    let clamped = width.min(region.width.saturating_sub(offset));
    Some(Rect::new(
        region.x.saturating_add(offset),
        region.y,
        clamped,
        1,
    ))
}

pub(crate) fn status_chip_line(state: &TuiState, chips: &[StatusChip]) -> Line<'static> {
    let chip_bg = state.theme().bg_color(SemanticColor::ChipBackground);
    let ambient_risk = state
        .permission_status_badge()
        .is_some_and(|badge| badge.severity == PermissionBadgeSeverity::AmbientRisk);
    let mut spans = Vec::new();
    for (index, chip) in chips.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw("  "));
        }
        let mut style = match chip.action {
            StatusAction::Permissions if ambient_risk => semantic_style(state, SemanticColor::Risk)
                .add_modifier(Modifier::BOLD | Modifier::REVERSED),
            StatusAction::Permissions => {
                semantic_style(state, SemanticColor::Warning).add_modifier(Modifier::BOLD)
            }
            _ => semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD),
        };
        if let Some(bg) = chip_bg {
            style = style.bg(bg);
        }
        spans.push(Span::styled(format!("[{}]", chip.label), style));
    }
    Line::from(spans)
}

pub(crate) fn chip_line(state: &TuiState, labels: &[impl AsRef<str>]) -> Line<'static> {
    let mut style = semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD);
    if let Some(bg) = state.theme().bg_color(SemanticColor::ChipBackground) {
        style = style.bg(bg);
    }
    let mut spans = Vec::new();
    for (index, label) in labels.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw("  "));
        }
        spans.push(Span::styled(format!("[{}]", label.as_ref()), style));
    }
    Line::from(spans)
}

pub(crate) fn chip_hit(
    origin: Position,
    labels: &[impl AsRef<str>],
    position: Position,
) -> Option<usize> {
    chip_rects(origin.x, origin.y, labels)
        .into_iter()
        .position(|rect| rect.contains(position))
}

fn chip_labels(
    state: &TuiState,
    actions: &[StatusAction],
    compact_permissions: bool,
) -> Vec<String> {
    actions
        .iter()
        .map(|action| status_action_label(state, action, compact_permissions))
        .collect()
}

fn chip_rects(origin_x: u16, y: u16, labels: &[impl AsRef<str>]) -> Vec<Rect> {
    let mut x = origin_x;
    let mut rects = Vec::with_capacity(labels.len());
    for (index, label) in labels.iter().enumerate() {
        if index > 0 {
            x = x.saturating_add(2);
        }
        let width = u16::try_from(UnicodeWidthStr::width(
            format!("[{}]", label.as_ref()).as_str(),
        ))
        .unwrap_or(u16::MAX);
        rects.push(Rect::new(x, y, width, 1));
        x = x.saturating_add(width);
    }
    rects
}

fn chip_row_width(labels: &[impl AsRef<str>]) -> usize {
    labels
        .iter()
        .map(|label| UnicodeWidthStr::width(format!("[{}]", label.as_ref()).as_str()))
        .sum::<usize>()
        .saturating_add(labels.len().saturating_sub(1).saturating_mul(2))
}

fn completion_index(state: &TuiState, region: Rect, position: Position) -> Option<usize> {
    if let Some(search) = state.history_search() {
        let index = usize::from(position.y.saturating_sub(region.y));
        let (start, end) = search.visible_window(usize::from(region.height).max(1));
        return (index < usize::from(region.height) && start + index < end).then_some(index);
    }
    let menu = state.completion_menu()?;
    let row = usize::from(position.y.saturating_sub(region.y));
    let (start, end) = menu.visible_window(usize::from(region.height));
    (row < usize::from(region.height) && start + row < end).then_some(start + row)
}
