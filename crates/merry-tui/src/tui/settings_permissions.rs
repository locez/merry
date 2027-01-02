//! Interactive Permissions workbench model, renderer, pointer hit-tester, and
//! restrained status-bar badge formatter.
//!
//! Renders the 7 policy controls followed by three live interactive sections:
//! - **Active Session Grants** (with per-grant revocation and Clear All)
//! - **Session Review Notes** (AI reviewer guidance recorded in this session)
//! - **Saved Workspace Permissions** (`workspace-permissions.json` rules)

use super::{
    click_target::truncate_columns,
    modal_frame::{modal_selection_style, modal_surface_style},
    overlay_render::semantic_style,
    settings_overlay::{SettingItem, SettingsCategory, SettingsFocus, SettingsOverlay},
    settings_render::{SettingsPointer, settings_detail_header_line},
    state::TuiState,
    theme::SemanticColor,
};
use crate::{
    coding::{PermissionMode, SandboxMode},
    workspace_permissions::WorkspacePathAccess,
};
use merry::permissions::{
    ActivePermissionGrants, CapabilityPolicy, HostIntegration, PathAccess, ReviewGuidanceDecision,
    ReviewGuidanceId, SessionGrantId, SessionPermissionGrantKind,
};
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::Modifier,
    text::{Line, Span},
    widgets::Paragraph,
};
use std::path::PathBuf;
use unicode_width::UnicodeWidthStr;

/// One saved rule from `workspace-permissions.json` rendered in Settings → Permissions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SavedWorkspacePermissionItem {
    Network(CapabilityPolicy),
    ExtraPath {
        path: PathBuf,
        access: WorkspacePathAccess,
    },
    AllowedDomain(String),
    ReviewNote(String),
}

/// One selectable, revocable/deletable row below the static policy controls in
/// `Settings → Permissions`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PermissionManagedItem {
    TrustWorkspaceReadWrite,
    ActiveSessionGrant {
        id: SessionGrantId,
        badge: String,
        detail: String,
    },
    ClearAllSessionGrants {
        count: usize,
    },
    SessionReviewNote {
        id: ReviewGuidanceId,
        decision: ReviewGuidanceDecision,
        note: String,
        tool_summary: String,
    },
    SavedWorkspace(SavedWorkspacePermissionItem),
}

impl PermissionManagedItem {
    /// Concise footer action label shown on the right-aligned action chip.
    pub(crate) const fn action_label(&self) -> &'static str {
        match self {
            Self::TrustWorkspaceReadWrite => "Trust rw",
            Self::ActiveSessionGrant { .. } | Self::SessionReviewNote { .. } => "Revoke",
            Self::ClearAllSessionGrants { .. } => "Clear all",
            Self::SavedWorkspace(_) => "Delete",
        }
    }

    /// Right-aligned inline row chip label (clickable to revoke/delete).
    pub(crate) const fn inline_chip(&self) -> &'static str {
        match self {
            Self::TrustWorkspaceReadWrite => "[Trust rw]",
            Self::ActiveSessionGrant { .. } | Self::SessionReviewNote { .. } => "[× Revoke]",
            Self::ClearAllSessionGrants { .. } => "[Clear all]",
            Self::SavedWorkspace(_) => "[× Delete]",
        }
    }

    /// Full untruncated description shown in the Settings footer when selected.
    pub(crate) fn footer_description(&self) -> String {
        match self {
            Self::TrustWorkspaceReadWrite => {
                "Workspace sandbox is read-only. Press Enter to trust this workspace and enable read-write access."
                    .to_owned()
            }
            Self::ActiveSessionGrant { badge, detail, .. } => {
                format!("Active session grant ({badge}): {detail} — Backspace/Delete to revoke.")
            }
            Self::ClearAllSessionGrants { count } => {
                format!("Clear all {count} active session grants immediately (Enter or Delete).")
            }
            Self::SessionReviewNote {
                decision,
                note,
                tool_summary,
                ..
            } => {
                let tag = match decision {
                    ReviewGuidanceDecision::Allow => "allow",
                    ReviewGuidanceDecision::Deny => "deny",
                };
                format!("Session review note [{tag}] ({tool_summary}): {note}")
            }
            Self::SavedWorkspace(saved) => match saved {
                SavedWorkspacePermissionItem::Network(policy) => format!(
                    "Saved workspace network override: {} (workspace-permissions.json) — Delete to remove.",
                    policy.as_str()
                ),
                SavedWorkspacePermissionItem::ExtraPath { path, access } => format!(
                    "Saved workspace path ({}): {} — Delete to remove.",
                    access.as_str(),
                    path.display()
                ),
                SavedWorkspacePermissionItem::AllowedDomain(domain) => {
                    format!("Saved workspace domain: {domain} — Delete to remove.")
                }
                SavedWorkspacePermissionItem::ReviewNote(note) => {
                    format!("Saved workspace review note: {note}")
                }
            },
        }
    }
}

/// One visual row inside the `Settings → Permissions` pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PermissionsPaneRow {
    Spacer,
    SectionHeader {
        title: String,
    },
    EmptyHint(&'static str),
    Setting {
        selectable_index: usize,
        item: SettingItem,
    },
    Managed {
        selectable_index: usize,
        managed_index: usize,
        item: PermissionManagedItem,
    },
}

impl PermissionsPaneRow {
    const fn selectable_index(&self) -> Option<usize> {
        match self {
            Self::Setting {
                selectable_index, ..
            }
            | Self::Managed {
                selectable_index, ..
            } => Some(*selectable_index),
            Self::Spacer | Self::SectionHeader { .. } | Self::EmptyHint(_) => None,
        }
    }
}

/// Builds the ordered list of selectable managed entries for `Settings → Permissions`.
pub(crate) fn managed_permission_items(state: &TuiState) -> Vec<PermissionManagedItem> {
    let active = state.active_permission_grants();
    let saved = state.saved_workspace_permissions();
    let mut items = Vec::new();

    if state.is_workspace_read_only_sandbox() {
        items.push(PermissionManagedItem::TrustWorkspaceReadWrite);
    }

    for grant in active.grants() {
        let (badge, detail) = format_session_grant(grant.kind());
        items.push(PermissionManagedItem::ActiveSessionGrant {
            id: grant.id(),
            badge,
            detail,
        });
    }
    if active.grants().len() >= 2 {
        items.push(PermissionManagedItem::ClearAllSessionGrants {
            count: active.grants().len(),
        });
    }

    for entry in active.review_guidance() {
        items.push(PermissionManagedItem::SessionReviewNote {
            id: entry.id(),
            decision: entry.decision(),
            note: entry.user_note().to_owned(),
            tool_summary: entry.command().to_owned(),
        });
    }

    if let Some(network) = saved.network {
        items.push(PermissionManagedItem::SavedWorkspace(
            SavedWorkspacePermissionItem::Network(network),
        ));
    }
    for extra in &saved.extra_paths {
        items.push(PermissionManagedItem::SavedWorkspace(
            SavedWorkspacePermissionItem::ExtraPath {
                path: extra.path.clone(),
                access: extra.access,
            },
        ));
    }
    for domain in &saved.allowed_domains {
        items.push(PermissionManagedItem::SavedWorkspace(
            SavedWorkspacePermissionItem::AllowedDomain(domain.clone()),
        ));
    }
    for note in &saved.review_notes {
        items.push(PermissionManagedItem::SavedWorkspace(
            SavedWorkspacePermissionItem::ReviewNote(note.clone()),
        ));
    }

    items
}

/// Builds all visual rows (policy settings + three interactive sections) for
/// `Settings → Permissions`. Shared between renderer and pointer hit-tester.
pub(crate) fn build_permissions_rows(state: &TuiState) -> Vec<PermissionsPaneRow> {
    let static_items = SettingsCategory::Permissions.items();
    let active = state.active_permission_grants();
    let saved = state.saved_workspace_permissions();
    let mut rows = Vec::new();

    for (index, &item) in static_items.iter().enumerate() {
        rows.push(PermissionsPaneRow::Setting {
            selectable_index: index,
            item,
        });
    }

    let mut next_selectable = static_items.len();
    let mut next_managed = 0usize;

    if state.is_workspace_read_only_sandbox() {
        rows.push(PermissionsPaneRow::Spacer);
        rows.push(PermissionsPaneRow::SectionHeader {
            title: "WORKSPACE TRUST".to_owned(),
        });
        rows.push(PermissionsPaneRow::Managed {
            selectable_index: next_selectable,
            managed_index: next_managed,
            item: PermissionManagedItem::TrustWorkspaceReadWrite,
        });
        next_selectable += 1;
        next_managed += 1;
    }

    // 1. Active Session Grants
    let grants = active.grants();
    rows.push(PermissionsPaneRow::Spacer);
    rows.push(PermissionsPaneRow::SectionHeader {
        title: format!("ACTIVE SESSION GRANTS ({})", grants.len()),
    });
    if grants.is_empty() {
        rows.push(PermissionsPaneRow::EmptyHint("None active in this session"));
    } else {
        for grant in grants {
            let (badge, detail) = format_session_grant(grant.kind());
            rows.push(PermissionsPaneRow::Managed {
                selectable_index: next_selectable,
                managed_index: next_managed,
                item: PermissionManagedItem::ActiveSessionGrant {
                    id: grant.id(),
                    badge,
                    detail,
                },
            });
            next_selectable += 1;
            next_managed += 1;
        }
        if grants.len() >= 2 {
            rows.push(PermissionsPaneRow::Managed {
                selectable_index: next_selectable,
                managed_index: next_managed,
                item: PermissionManagedItem::ClearAllSessionGrants {
                    count: grants.len(),
                },
            });
            next_selectable += 1;
            next_managed += 1;
        }
    }

    // 2. Session Review Notes
    let guidance = active.review_guidance();
    rows.push(PermissionsPaneRow::Spacer);
    rows.push(PermissionsPaneRow::SectionHeader {
        title: format!("SESSION REVIEW NOTES ({})", guidance.len()),
    });
    if guidance.is_empty() {
        rows.push(PermissionsPaneRow::EmptyHint("No session review notes"));
    } else {
        for entry in guidance {
            rows.push(PermissionsPaneRow::Managed {
                selectable_index: next_selectable,
                managed_index: next_managed,
                item: PermissionManagedItem::SessionReviewNote {
                    id: entry.id(),
                    decision: entry.decision(),
                    note: entry.user_note().to_owned(),
                    tool_summary: entry.command().to_owned(),
                },
            });
            next_selectable += 1;
            next_managed += 1;
        }
    }

    // 3. Saved Workspace Permissions
    let saved_count = usize::from(saved.network.is_some())
        + saved.extra_paths.len()
        + saved.allowed_domains.len()
        + saved.review_notes.len();
    rows.push(PermissionsPaneRow::Spacer);
    rows.push(PermissionsPaneRow::SectionHeader {
        title: format!("SAVED WORKSPACE PERMISSIONS ({saved_count})"),
    });
    if saved_count == 0 {
        rows.push(PermissionsPaneRow::EmptyHint(
            "No saved permissions for this workspace",
        ));
    } else {
        if let Some(network) = saved.network {
            rows.push(PermissionsPaneRow::Managed {
                selectable_index: next_selectable,
                managed_index: next_managed,
                item: PermissionManagedItem::SavedWorkspace(SavedWorkspacePermissionItem::Network(
                    network,
                )),
            });
            next_selectable += 1;
            next_managed += 1;
        }
        for extra in &saved.extra_paths {
            rows.push(PermissionsPaneRow::Managed {
                selectable_index: next_selectable,
                managed_index: next_managed,
                item: PermissionManagedItem::SavedWorkspace(
                    SavedWorkspacePermissionItem::ExtraPath {
                        path: extra.path.clone(),
                        access: extra.access,
                    },
                ),
            });
            next_selectable += 1;
            next_managed += 1;
        }
        for domain in &saved.allowed_domains {
            rows.push(PermissionsPaneRow::Managed {
                selectable_index: next_selectable,
                managed_index: next_managed,
                item: PermissionManagedItem::SavedWorkspace(
                    SavedWorkspacePermissionItem::AllowedDomain(domain.clone()),
                ),
            });
            next_selectable += 1;
            next_managed += 1;
        }
        for note in &saved.review_notes {
            rows.push(PermissionsPaneRow::Managed {
                selectable_index: next_selectable,
                managed_index: next_managed,
                item: PermissionManagedItem::SavedWorkspace(
                    SavedWorkspacePermissionItem::ReviewNote(note.clone()),
                ),
            });
            next_selectable += 1;
            next_managed += 1;
        }
    }

    rows
}

fn format_session_grant(kind: &SessionPermissionGrantKind) -> (String, String) {
    match kind {
        SessionPermissionGrantKind::Network => {
            ("Network".to_owned(), "IP / loopback & outbound".to_owned())
        }
        SessionPermissionGrantKind::NetworkDomain(domain) => ("Domain".to_owned(), domain.clone()),
        SessionPermissionGrantKind::HostIntegration(integration) => {
            ("Host".to_owned(), integration.as_str().to_owned())
        }
        SessionPermissionGrantKind::Path { path, access } => {
            let mode = match access {
                PathAccess::ReadOnly => "ro",
                PathAccess::ReadWrite => "rw",
                PathAccess::Deny => "deny",
            };
            (format!("Path ({mode})"), path.display().to_string())
        }
    }
}

/// Visual severity of the permissions status-bar badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PermissionBadgeSeverity {
    /// Restrained warning for active per-session grants under normal posture.
    SessionGrants,
    /// High-contrast ambient risk warning when `sandbox = off` and/or
    /// `permission_mode = always-approve` is active.
    AmbientRisk,
}

/// Resolved permissions/ambient-risk status-bar badge with optional compact
/// fallback for narrow viewports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PermissionStatusBadge {
    pub(crate) label: String,
    pub(crate) compact_label: Option<String>,
    pub(crate) severity: PermissionBadgeSeverity,
}

/// Builds the status-bar badge for elevated ambient risk posture (`sandbox = off`
/// and/or `permission_mode = always-approve`) or active per-session grants.
///
/// Returns `None` under safe posture with no active session grants so the status
/// bar stays clean during normal sandboxed work.
pub(crate) fn permission_status_badge(
    sandbox: SandboxMode,
    permission_mode: PermissionMode,
    grants: &ActivePermissionGrants,
) -> Option<PermissionStatusBadge> {
    let sandbox_off = sandbox == SandboxMode::Off;
    let always_approve = permission_mode == PermissionMode::AlwaysApprove;
    let grant_count = grants.grants().len();

    match (sandbox_off, always_approve) {
        (true, true) => {
            let label = if grant_count > 0 {
                format!("SANDBOX OFF · AUTO-APPROVE +{grant_count}")
            } else {
                "SANDBOX OFF · AUTO-APPROVE".to_owned()
            };
            Some(PermissionStatusBadge {
                label,
                compact_label: Some("SANDBOX OFF+AUTO".to_owned()),
                severity: PermissionBadgeSeverity::AmbientRisk,
            })
        }
        (true, false) => {
            let label = if grant_count > 0 {
                format!("SANDBOX OFF +{grant_count}")
            } else {
                "SANDBOX OFF".to_owned()
            };
            Some(PermissionStatusBadge {
                label,
                compact_label: (grant_count > 0).then(|| "SANDBOX OFF".to_owned()),
                severity: PermissionBadgeSeverity::AmbientRisk,
            })
        }
        (false, true) => {
            let label = if grant_count > 0 {
                format!("AUTO-APPROVE +{grant_count}")
            } else {
                "AUTO-APPROVE".to_owned()
            };
            Some(PermissionStatusBadge {
                label,
                compact_label: (grant_count > 0).then(|| "AUTO-APPROVE".to_owned()),
                severity: PermissionBadgeSeverity::AmbientRisk,
            })
        }
        (false, false) => {
            elevated_session_grant_badge_label(grants).map(|label| PermissionStatusBadge {
                label,
                compact_label: None,
                severity: PermissionBadgeSeverity::SessionGrants,
            })
        }
    }
}

/// Formats a restrained status-bar badge label when the active session holds
/// elevated runtime grants (network, domains, host integrations, or external paths).
fn elevated_session_grant_badge_label(grants: &ActivePermissionGrants) -> Option<String> {
    let active = grants.grants();
    if active.is_empty() {
        return None;
    }
    let mut tags: Vec<&'static str> = Vec::new();
    let mut path_count = 0usize;
    let mut domain_count = 0usize;
    for grant in active {
        match grant.kind() {
            SessionPermissionGrantKind::Network => {
                if !tags.contains(&"net") {
                    tags.push("net");
                }
            }
            SessionPermissionGrantKind::NetworkDomain(_) => {
                domain_count += 1;
            }
            SessionPermissionGrantKind::HostIntegration(HostIntegration::SshAgent) => {
                if !tags.contains(&"ssh") {
                    tags.push("ssh");
                }
            }
            SessionPermissionGrantKind::HostIntegration(HostIntegration::GpgAgent) => {
                if !tags.contains(&"gpg") {
                    tags.push("gpg");
                }
            }
            SessionPermissionGrantKind::HostIntegration(HostIntegration::SessionBus) => {
                if !tags.contains(&"dbus") {
                    tags.push("dbus");
                }
            }
            SessionPermissionGrantKind::Path { .. } => {
                path_count += 1;
            }
        }
    }
    let extra_count = path_count + domain_count;
    if !tags.is_empty() {
        let joined = tags.join(",");
        if extra_count > 0 {
            Some(format!("perms: {joined} +{extra_count}"))
        } else {
            Some(format!("perms: {joined}"))
        }
    } else if path_count > 0 && domain_count > 0 {
        let p_unit = if path_count == 1 { "path" } else { "paths" };
        let d_unit = if domain_count == 1 {
            "domain"
        } else {
            "domains"
        };
        Some(format!(
            "perms: {path_count} {p_unit}, {domain_count} {d_unit}"
        ))
    } else if domain_count == 1 {
        Some("perms: 1 domain".to_owned())
    } else if domain_count > 1 {
        Some(format!("perms: {domain_count} domains"))
    } else if path_count == 1 {
        Some("perms: 1 path".to_owned())
    } else {
        Some(format!("perms: {path_count} paths"))
    }
}

fn scroll_offset_for_rows(
    rows: &[PermissionsPaneRow],
    selected_selectable: usize,
    visible_slots: usize,
) -> usize {
    let selected_row = rows
        .iter()
        .position(|row| row.selectable_index() == Some(selected_selectable))
        .unwrap_or(0);
    let max_scroll = rows.len().saturating_sub(visible_slots);
    // Keep the section header right above the selected row visible when scrolling down.
    let desired_start = selected_row.saturating_sub(visible_slots.saturating_sub(2));
    desired_start.min(max_scroll)
}

pub(crate) fn render_permissions_items_pane(
    frame: &mut Frame<'_>,
    state: &TuiState,
    settings: &SettingsOverlay,
    area: Rect,
    two_column: bool,
) {
    if area.is_empty() {
        return;
    }
    let surface = modal_surface_style(state);
    let rows = build_permissions_rows(state);
    let focused = settings.focus() == SettingsFocus::Items;
    let total_selectable =
        SettingsCategory::Permissions.items().len() + state.managed_permission_item_count();
    let selected_selectable = settings
        .selected_index()
        .min(total_selectable.saturating_sub(1));

    let has_header = two_column && area.height >= 6;
    let header_lines = if has_header { 2usize } else { 0usize };
    let visible_slots = usize::from(area.height).saturating_sub(header_lines).max(1);
    let scroll_offset = scroll_offset_for_rows(&rows, selected_selectable, visible_slots);
    let width = usize::from(area.width);
    let label_width = if area.width >= 46 { 24usize } else { 18usize };
    let value_budget = width.saturating_sub(label_width + 4).max(1);

    let mut lines = Vec::with_capacity(usize::from(area.height));
    if has_header {
        lines.push(settings_detail_header_line(
            state,
            SettingsCategory::Permissions.label(),
            "Global paths, env & rules in config.toml",
            width,
            surface,
        ));
        lines.push(Line::styled("", surface));
    }

    for row in rows.iter().skip(scroll_offset).take(visible_slots) {
        match row {
            PermissionsPaneRow::Spacer => {
                lines.push(Line::styled("", surface));
            }
            PermissionsPaneRow::SectionHeader { title } => {
                lines.push(Line::from(Span::styled(
                    truncate_columns(&format!("  {title}"), width),
                    semantic_style(state, SemanticColor::Focus)
                        .add_modifier(Modifier::BOLD)
                        .patch(surface),
                )));
            }
            PermissionsPaneRow::EmptyHint(hint) => {
                lines.push(Line::from(Span::styled(
                    truncate_columns(&format!("    {hint}"), width),
                    semantic_style(state, SemanticColor::Muted)
                        .add_modifier(Modifier::DIM)
                        .patch(surface),
                )));
            }
            PermissionsPaneRow::Setting {
                selectable_index,
                item,
            } => {
                let selected = focused && *selectable_index == selected_selectable;
                let base = if selected {
                    modal_selection_style(state, true)
                } else {
                    surface
                };
                let marker = if selected { "▌ " } else { "  " };
                let marker_style = if selected {
                    semantic_style(state, SemanticColor::Focus)
                        .add_modifier(Modifier::BOLD)
                        .patch(base)
                } else {
                    base
                };
                let label_style = if selected {
                    semantic_style(state, SemanticColor::Assistant)
                        .add_modifier(Modifier::BOLD)
                        .patch(base)
                } else {
                    semantic_style(state, SemanticColor::TextSecondary).patch(base)
                };
                let label = format!(
                    "{:<width$}",
                    truncate_columns(item.label(), label_width.saturating_sub(1).max(1)),
                    width = label_width
                );
                let value_raw = state.setting_value(*item);
                let value_slot = if state.is_setting_overridden(*item) {
                    SemanticColor::ToolKeyword
                } else {
                    SemanticColor::Muted
                };
                let value_text = truncate_columns(&value_raw, value_budget);
                lines.push(Line::from(vec![
                    Span::styled(marker, marker_style),
                    Span::styled(label, label_style),
                    Span::styled(value_text, semantic_style(state, value_slot).patch(base)),
                ]));
            }
            PermissionsPaneRow::Managed {
                selectable_index,
                item,
                ..
            } => {
                let selected = focused && *selectable_index == selected_selectable;
                lines.push(render_managed_row(state, item, selected, width, surface));
            }
        }
    }

    frame.render_widget(Paragraph::new(lines).style(surface), area);
}

fn render_managed_row(
    state: &TuiState,
    item: &PermissionManagedItem,
    selected: bool,
    width: usize,
    surface: ratatui::style::Style,
) -> Line<'static> {
    let base = if selected {
        modal_selection_style(state, true)
    } else {
        surface
    };
    let marker = if selected { "▌ " } else { "  " };
    let marker_style = if selected {
        semantic_style(state, SemanticColor::Focus)
            .add_modifier(Modifier::BOLD)
            .patch(base)
    } else {
        base
    };
    let chip = item.inline_chip();
    let chip_width = UnicodeWidthStr::width(chip);
    let show_chip = width > chip_width + 10;
    let text_budget = if show_chip {
        width.saturating_sub(2 + chip_width + 2).max(1)
    } else {
        width.saturating_sub(2).max(1)
    };

    let (tag, detail, tag_color) = match item {
        PermissionManagedItem::TrustWorkspaceReadWrite => (
            "Workspace (ro): ".to_owned(),
            "Trust workspace (rw) to enable writes".to_owned(),
            SemanticColor::Success,
        ),
        PermissionManagedItem::ActiveSessionGrant { badge, detail, .. } => {
            (format!("{badge}: "), detail.clone(), SemanticColor::Warning)
        }
        PermissionManagedItem::ClearAllSessionGrants { count } => (
            "Action: ".to_owned(),
            format!("Clear all {count} active session grants"),
            SemanticColor::Error,
        ),
        PermissionManagedItem::SessionReviewNote { decision, note, .. } => {
            let (tag, color) = match decision {
                ReviewGuidanceDecision::Allow => ("[allow] ", SemanticColor::Success),
                ReviewGuidanceDecision::Deny => ("[deny] ", SemanticColor::Error),
            };
            (tag.to_owned(), note.clone(), color)
        }
        PermissionManagedItem::SavedWorkspace(saved) => match saved {
            SavedWorkspacePermissionItem::Network(policy) => (
                "Network: ".to_owned(),
                policy.as_str().to_owned(),
                SemanticColor::ToolKeyword,
            ),
            SavedWorkspacePermissionItem::ExtraPath { path, access } => (
                format!("Path ({}): ", access.as_str()),
                path.display().to_string(),
                SemanticColor::ToolKeyword,
            ),
            SavedWorkspacePermissionItem::AllowedDomain(domain) => (
                "Domain: ".to_owned(),
                domain.clone(),
                SemanticColor::ToolKeyword,
            ),
            SavedWorkspacePermissionItem::ReviewNote(note) => {
                ("Note: ".to_owned(), note.clone(), SemanticColor::Assistant)
            }
        },
    };

    let tag_width = UnicodeWidthStr::width(tag.as_str());
    let detail_budget = text_budget.saturating_sub(tag_width).max(1);
    let detail_text = truncate_columns(&detail, detail_budget);
    let tag_text = if tag_width > text_budget {
        truncate_columns(&tag, text_budget)
    } else {
        tag
    };

    let tag_style = semantic_style(state, tag_color)
        .add_modifier(Modifier::BOLD)
        .patch(base);
    let detail_style = if selected {
        semantic_style(state, SemanticColor::Assistant)
            .add_modifier(Modifier::BOLD)
            .patch(base)
    } else {
        semantic_style(state, SemanticColor::TextSecondary).patch(base)
    };

    let mut spans = vec![
        Span::styled(marker, marker_style),
        Span::styled(tag_text.clone(), tag_style),
        Span::styled(detail_text.clone(), detail_style),
    ];

    let used = 2
        + UnicodeWidthStr::width(tag_text.as_str())
        + UnicodeWidthStr::width(detail_text.as_str());
    if show_chip {
        let pad = width.saturating_sub(used + chip_width);
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), base));
        }
        let chip_color = if selected {
            SemanticColor::Error
        } else {
            SemanticColor::Muted
        };
        let mut chip_style = semantic_style(state, chip_color).patch(base);
        if selected {
            chip_style = chip_style.add_modifier(Modifier::BOLD);
        }
        spans.push(Span::styled(chip, chip_style));
    } else if width > used {
        spans.push(Span::styled(" ".repeat(width.saturating_sub(used)), base));
    }

    Line::from(spans)
}

pub(crate) fn permissions_items_pane_pointer(
    state: &TuiState,
    settings: &SettingsOverlay,
    area: Rect,
    two_column: bool,
    position: Position,
) -> Option<SettingsPointer> {
    if !area.contains(position) {
        return None;
    }
    let rows = build_permissions_rows(state);
    let has_header = two_column && area.height >= 6;
    let header_lines = if has_header { 2usize } else { 0usize };
    let local_y = usize::from(position.y.saturating_sub(area.y));
    if local_y < header_lines {
        return None;
    }
    let total_selectable =
        SettingsCategory::Permissions.items().len() + state.managed_permission_item_count();
    let selected_selectable = settings
        .selected_index()
        .min(total_selectable.saturating_sub(1));
    let visible_slots = usize::from(area.height).saturating_sub(header_lines).max(1);
    let scroll_offset = scroll_offset_for_rows(&rows, selected_selectable, visible_slots);
    let row_index = scroll_offset + (local_y - header_lines);
    let row = rows.get(row_index)?;
    match row {
        PermissionsPaneRow::Setting { item, .. } => Some(SettingsPointer::Item(*item)),
        PermissionsPaneRow::Managed {
            managed_index,
            item,
            ..
        } => {
            let chip_width = u16::try_from(UnicodeWidthStr::width(item.inline_chip())).unwrap_or(0);
            let show_chip = usize::from(area.width) > usize::from(chip_width) + 10;
            let revoke = show_chip && position.x >= area.right().saturating_sub(chip_width);
            Some(SettingsPointer::PermissionEntry {
                index: *managed_index,
                revoke,
            })
        }
        PermissionsPaneRow::Spacer
        | PermissionsPaneRow::SectionHeader { .. }
        | PermissionsPaneRow::EmptyHint(_) => None,
    }
}
