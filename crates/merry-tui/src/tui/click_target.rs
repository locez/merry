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

#[cfg(test)]
pub(crate) fn status_action_label(state: &TuiState, action: &StatusAction) -> String {
    status_action_label_with_compact(state, action, false)
}

fn status_action_label_with_compact(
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

fn has_ambient_risk(state: &TuiState) -> bool {
    state
        .permission_status_badge()
        .is_some_and(|badge| badge.severity == PermissionBadgeSeverity::AmbientRisk)
}

/// Returns the status-bar chips currently rendered for `state`, preserving an
/// active ambient-risk badge while transient clipboard/toast feedback occupies
/// the left side of the status bar.
pub(crate) fn visible_status_chips(state: &TuiState, region: Rect) -> Vec<StatusChip> {
    if state.clipboard_feedback().is_some() {
        return if has_ambient_risk(state) {
            status_chips_layout(state, region, &[StatusAction::Permissions])
        } else {
            Vec::new()
        };
    }
    status_chips_layout(state, region, &status_actions(state))
}

pub(crate) fn status_chips_layout(
    state: &TuiState,
    region: Rect,
    actions: &[StatusAction],
) -> Vec<StatusChip> {
    layout_status_chips(state, region, actions, |action, compact| {
        status_action_label_with_compact(state, action, compact)
    })
}

fn layout_status_chips<F>(
    state: &TuiState,
    region: Rect,
    actions: &[StatusAction],
    label_for: F,
) -> Vec<StatusChip>
where
    F: Fn(&StatusAction, bool) -> String,
{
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
    let ambient_risk = has_ambient_risk(state);
    let mut shown = actions.to_vec();
    let mut compact_permissions = false;
    let can_compact_permissions = state
        .permission_status_badge()
        .is_some_and(|badge| badge.compact_label.is_some());
    let labels_for = |shown: &[StatusAction], compact: bool| -> Vec<String> {
        shown
            .iter()
            .map(|action| label_for(action, compact))
            .collect()
    };
    while !shown.is_empty()
        && chip_row_width(&labels_for(&shown, compact_permissions)) > usize::from(chip_budget)
    {
        let evict_index = shown
            .iter()
            .enumerate()
            .min_by_key(|(idx, action)| (status_action_eviction_rank(**action, ambient_risk), *idx))
            .map_or(0, |(idx, _)| idx);
        let evict_rank = status_action_eviction_rank(shown[evict_index], ambient_risk);
        if can_compact_permissions
            && !compact_permissions
            && shown.contains(&StatusAction::Permissions)
            && (shown[evict_index] == StatusAction::Permissions
                || evict_rank >= status_action_eviction_rank(StatusAction::Commands, ambient_risk))
        {
            compact_permissions = true;
            continue;
        }
        shown.remove(evict_index);
    }
    let labels = labels_for(&shown, compact_permissions);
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

#[cfg(test)]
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
/// `[stop]`, active ambient-risk badges, and `[commands]` visible ahead of
/// secondary chips.
fn status_action_eviction_rank(action: StatusAction, ambient_risk: bool) -> u8 {
    match action {
        StatusAction::Comment => 0,
        StatusAction::PlanMode => 1,
        StatusAction::Agents => 2,
        StatusAction::Follow => 3,
        StatusAction::SendComments => 4,
        StatusAction::Plan => 5,
        StatusAction::Permissions if !ambient_risk => 6,
        StatusAction::Commands => 7,
        StatusAction::Permissions => 8,
        StatusAction::Stop => 9,
    }
}

pub(crate) fn status_action_at(
    state: &TuiState,
    region: Rect,
    position: Position,
) -> Option<StatusAction> {
    visible_status_chips(state, region)
        .into_iter()
        .find(|chip| chip.rect.contains(position))
        .map(|chip| chip.action)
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
    let ambient_risk = has_ambient_risk(state);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        coding::{PermissionMode, SandboxMode},
        tui::{
            config::TuiFlagOverrides,
            keymap::Keymap,
            preferences::{TuiPreferences, TuiSettingsDefaults},
            theme::TuiTheme,
        },
    };
    use merry::{
        events::AgentRunState,
        permissions::{
            ActivePermissionGrants, HostIntegration, PathAccess, SessionGrantId,
            SessionPermissionGrant, SessionPermissionGrantKind,
        },
    };
    use std::path::PathBuf;

    #[test]
    fn narrow_60x20_prioritizes_ambient_risk_and_long_stop_over_commands() {
        let mut state = TuiState::new(
            "/repo".into(),
            "gpt-5".to_owned(),
            Keymap::default(),
            TuiTheme::default(),
        );
        state.configure_preferences(
            TuiPreferences::default(),
            TuiSettingsDefaults {
                sandbox: SandboxMode::Workspace,
                permission_mode: PermissionMode::Ask,
                ..TuiSettingsDefaults::default()
            }
            .with_explicit_cli_flags(TuiFlagOverrides {
                sandbox: Some(SandboxMode::Off),
                permission_mode: Some(PermissionMode::AlwaysApprove),
                auto_fallback: None,
            }),
        );
        state.set_run_state(AgentRunState::RunningModel);

        // Simulate a longer stop chip label (e.g. `[Ctrl+C stop]`, 13 cols):
        // `[commands]` (10) + 2 + `[SANDBOX OFF+AUTO]` (18) + 2 + `[Ctrl+C stop]` (13) = 45 > 42.
        let region = Rect::new(0, 19, 60, 1);
        let actions = status_actions(&state);
        let chips = layout_status_chips(&state, region, &actions, |action, compact| match action {
            StatusAction::Stop => "Ctrl+C stop".to_owned(),
            other => status_action_label_with_compact(&state, other, compact),
        });
        let shown: Vec<StatusAction> = chips.iter().map(|c| c.action).collect();
        assert_eq!(shown, [StatusAction::Permissions, StatusAction::Stop]);
        assert_eq!(chips[0].label, "SANDBOX OFF+AUTO");
        assert_eq!(chips[1].label, "Ctrl+C stop");
        assert!(chips[0].rect.x >= 17, "left status must keep >= 16 cols");
        assert!(chips[0].rect.right() < chips[1].rect.x);
        assert!(chips[1].rect.right() <= region.right());

        // Normal session-grant badge (non-ambient risk) still evicts before `[commands]`.
        let mut grants_state = TuiState::new(
            "/repo".into(),
            "gpt-5".to_owned(),
            Keymap::default(),
            TuiTheme::default(),
        );
        grants_state.configure_preferences(
            TuiPreferences::default(),
            TuiSettingsDefaults {
                sandbox: SandboxMode::Workspace,
                permission_mode: PermissionMode::Ask,
                ..TuiSettingsDefaults::default()
            },
        );
        grants_state.sync_active_permission_grants(ActivePermissionGrants::new(
            vec![
                SessionPermissionGrant::new(
                    SessionGrantId::from_u64(1),
                    SessionPermissionGrantKind::Network,
                ),
                SessionPermissionGrant::new(
                    SessionGrantId::from_u64(2),
                    SessionPermissionGrantKind::HostIntegration(HostIntegration::SshAgent),
                ),
                SessionPermissionGrant::new(
                    SessionGrantId::from_u64(3),
                    SessionPermissionGrantKind::Path {
                        path: PathBuf::from("/opt/docs"),
                        access: PathAccess::ReadOnly,
                    },
                ),
            ],
            Vec::new(),
        ));
        grants_state.set_run_state(AgentRunState::RunningModel);
        let grant_actions = status_actions(&grants_state);
        let grant_chips =
            layout_status_chips(&grants_state, region, &grant_actions, |action, compact| {
                match action {
                    StatusAction::Stop => "Ctrl+C stop".to_owned(),
                    other => status_action_label_with_compact(&grants_state, other, compact),
                }
            });
        let grant_shown: Vec<StatusAction> = grant_chips.iter().map(|c| c.action).collect();
        assert_eq!(grant_shown, [StatusAction::Commands, StatusAction::Stop]);
    }
}
