//! Dedicated ChatGPT plan account detail pane and non-blocking SIWC sign-in waiting pane.

use super::ProviderWorkbenchPointer;
#[cfg(feature = "chatgpt-siwc")]
use crate::tui::provider_overlay::ChatGptLoginView;
use crate::tui::{
    click_target::{chip_hit, truncate_columns},
    modal_frame::{modal_selection_style, modal_surface_style, pad_spans_to_width},
    overlay_render::semantic_style,
    provider_overlay::{ChatGptAuthBadge, ChatGptDetailField, ProviderListItem},
    state::TuiState,
    theme::SemanticColor,
};
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};
use unicode_width::UnicodeWidthStr;

pub(super) struct ChatGptDetailPaneState {
    pub(super) selected_field: ChatGptDetailField,
    pub(super) focused: bool,
    pub(super) is_active: bool,
    pub(super) is_managed: bool,
}

struct ChatGptDetailLayout {
    label_width: usize,
    value_width: usize,
    header_gap: bool,
    model_row: usize,
    reasoning_row: usize,
    service_tier_row: usize,
    action_gap: bool,
    auth_actions_row: usize,
    provider_actions_row: usize,
}

fn detail_rows(area: Rect) -> ChatGptDetailLayout {
    let label_width = if area.width >= 48 { 16 } else { 14 };
    let value_width = usize::from(area.width)
        .saturating_sub(label_width + 3)
        .max(1);
    let header_gap = area.height >= 14;
    let first = if header_gap { 2 } else { 1 };
    let action_gap = area.height >= 16;
    let auth_actions_row = first + 7 + usize::from(action_gap);
    let provider_actions_row = if cfg!(feature = "chatgpt-siwc") {
        auth_actions_row + 1
    } else {
        auth_actions_row
    };
    ChatGptDetailLayout {
        label_width,
        value_width,
        header_gap,
        model_row: first + 4,
        reasoning_row: first + 5,
        service_tier_row: first + 6,
        action_gap,
        auth_actions_row,
        provider_actions_row,
    }
}

#[cfg(feature = "chatgpt-siwc")]
fn auth_chips(item: &ProviderListItem) -> Vec<(&'static str, ProviderWorkbenchPointer)> {
    if item
        .chatgpt_account()
        .is_some_and(|a| a.auth_badge.is_signed_in_or_reauth())
    {
        vec![
            ("Re-authenticate", ProviderWorkbenchPointer::ChatGptSignIn),
            ("Sign out", ProviderWorkbenchPointer::ChatGptSignOut),
        ]
    } else {
        vec![("Sign in", ProviderWorkbenchPointer::ChatGptSignIn)]
    }
}

fn provider_chips(
    is_active: bool,
    is_managed: bool,
) -> Vec<(&'static str, ProviderWorkbenchPointer)> {
    let mut chips = vec![
        ("Test", ProviderWorkbenchPointer::TestConnection),
        (
            if is_active { "Active" } else { "Set active" },
            ProviderWorkbenchPointer::SetActive,
        ),
    ];
    if is_managed {
        chips.push(("Delete", ProviderWorkbenchPointer::DeleteSelected));
    }
    chips
}

pub(super) fn render_chatgpt_detail_pane(
    frame: &mut Frame<'_>,
    state: &TuiState,
    item: &ProviderListItem,
    pane: ChatGptDetailPaneState,
    area: Rect,
) {
    if area.is_empty() {
        return;
    }
    let surface = modal_surface_style(state);
    let ChatGptDetailLayout {
        label_width: label_w,
        value_width: val_w,
        header_gap,
        action_gap,
        ..
    } = detail_rows(area);
    let mut lines = Vec::with_capacity(usize::from(area.height));

    let badge = match (pane.is_managed, pane.is_active) {
        (true, true) => " [active · managed]",
        (true, false) => " [managed]",
        (false, true) => " [active · config]",
        (false, false) => " [config]",
    };
    lines.push(heading_line(
        state,
        "ChatGPT account",
        badge,
        if pane.is_active {
            SemanticColor::Success
        } else {
            SemanticColor::Muted
        },
        surface,
    ));
    if header_gap {
        lines.push(Line::styled("", surface));
    }

    let account = item.chatgpt_account();
    #[cfg(feature = "chatgpt-siwc")]
    let auth_badge = account.map_or(ChatGptAuthBadge::Unknown, |a| a.auth_badge);
    #[cfg(not(feature = "chatgpt-siwc"))]
    let auth_badge = account.map_or(ChatGptAuthBadge::FeatureDisabled, |a| a.auth_badge);
    let auth_color = match auth_badge {
        #[cfg(feature = "chatgpt-siwc")]
        ChatGptAuthBadge::SignedIn => SemanticColor::Success,
        #[cfg(feature = "chatgpt-siwc")]
        ChatGptAuthBadge::ReauthRequired => SemanticColor::Warning,
        #[cfg(not(feature = "chatgpt-siwc"))]
        ChatGptAuthBadge::FeatureDisabled => SemanticColor::Warning,
        #[cfg(feature = "chatgpt-siwc")]
        ChatGptAuthBadge::SignedOut | ChatGptAuthBadge::Unknown => SemanticColor::Muted,
    };

    let info = |label, val: &str, col| {
        kv_row(
            state, label, val, col, false, label_w, val_w, area.width, surface,
        )
    };
    lines.push(info(
        "Provider name",
        &format!("{} ({})", item.display_name(), item.alias()),
        SemanticColor::ToolKeyword,
    ));
    lines.push(info("Auth status", auth_badge.label(), auth_color));
    let has_email = account.and_then(|a| a.email.as_deref()).is_some();
    lines.push(info(
        "Account",
        account.map_or("Not signed in", |a| a.account_label()),
        if has_email {
            SemanticColor::Assistant
        } else {
            SemanticColor::Muted
        },
    ));
    lines.push(info(
        "Client ID",
        account.map_or("—", |a| a.client_id_label()),
        SemanticColor::Muted,
    ));

    // Default model + [Browse ▸]
    let model_sel = pane.focused && pane.selected_field == ChatGptDetailField::Model;
    let model_base = if model_sel {
        modal_selection_style(state, true)
    } else {
        surface
    };
    let browse = " [Browse ▸]";
    let show_browse = val_w >= UnicodeWidthStr::width(browse) + 4;
    let budget = if show_browse {
        val_w.saturating_sub(UnicodeWidthStr::width(browse)).max(1)
    } else {
        val_w
    };
    let model = item.default_model().or_else(|| item.model());
    let mut m_spans = row_prefix(state, "Default model", model_sel, label_w, model_base);
    m_spans.push(Span::styled(
        truncate_columns(model.unwrap_or("(none — choose a model)"), budget),
        semantic_style(
            state,
            if model.is_some() {
                SemanticColor::ToolKeyword
            } else {
                SemanticColor::Muted
            },
        )
        .patch(model_base),
    ));
    if show_browse {
        m_spans.push(Span::styled(" ", model_base));
        m_spans.push(chip_span(state, "[Browse ▸]", SemanticColor::Focus, false));
    }
    lines.push(pad_spans_to_width(m_spans, area.width, model_base));

    for (label, value, field) in [
        (
            "Thinking mode",
            item.reasoning_effort(),
            ChatGptDetailField::ReasoningEffort,
        ),
        ("Service tier", item.tier(), ChatGptDetailField::ServiceTier),
    ] {
        let color = if value.is_some() {
            SemanticColor::ToolKeyword
        } else {
            SemanticColor::Muted
        };
        lines.push(kv_row(
            state,
            label,
            value.unwrap_or("Default"),
            color,
            pane.focused && pane.selected_field == field,
            label_w,
            val_w,
            area.width,
            surface,
        ));
    }

    if action_gap {
        lines.push(Line::styled("", surface));
    }

    let act_sel = pane.focused && pane.selected_field == ChatGptDetailField::Actions;
    let enter_auth = item.chatgpt_actions_enter_triggers_sign_in();
    #[cfg(feature = "chatgpt-siwc")]
    lines.push(render_chips_row(
        state,
        &auth_chips(item),
        act_sel && enter_auth,
        pane.is_active,
        surface,
    ));
    lines.push(render_chips_row(
        state,
        &provider_chips(pane.is_active, pane.is_managed),
        act_sel && !enter_auth,
        pane.is_active,
        surface,
    ));

    frame.render_widget(Paragraph::new(lines).style(surface), area);
}

pub(super) fn chatgpt_detail_pointer(
    pane: Rect,
    item: &ProviderListItem,
    is_active: bool,
    is_managed: bool,
    position: Position,
) -> Option<ProviderWorkbenchPointer> {
    let layout = detail_rows(pane);
    let y = usize::from(position.y.saturating_sub(pane.y));
    if y == layout.model_row {
        return Some(ProviderWorkbenchPointer::ChatGptBrowseModels);
    }
    if y == layout.reasoning_row {
        return Some(ProviderWorkbenchPointer::ChatGptCycleReasoning);
    }
    if y == layout.service_tier_row {
        return Some(ProviderWorkbenchPointer::ChatGptCycleServiceTier);
    }
    #[cfg(feature = "chatgpt-siwc")]
    if y == layout.auth_actions_row {
        return hit_chips(pane.x.saturating_add(2), position, &auth_chips(item));
    }
    #[cfg(not(feature = "chatgpt-siwc"))]
    let _ = (item, layout.auth_actions_row);
    if y == layout.provider_actions_row {
        return hit_chips(
            pane.x.saturating_add(2),
            position,
            &provider_chips(is_active, is_managed),
        );
    }
    None
}

#[cfg(feature = "chatgpt-siwc")]
fn login_rows(area: Rect) -> (bool, usize, usize, usize, usize) {
    let header_gap = area.height >= 13;
    let first = if header_gap { 2 } else { 1 };
    let label_w = if area.width >= 48 { 14 } else { 12 };
    let val_w = usize::from(area.width).saturating_sub(label_w + 3).max(1);
    (header_gap, first + 4, first + 6, label_w, val_w)
}

#[cfg(feature = "chatgpt-siwc")]
fn login_chips(login: &ChatGptLoginView) -> Vec<(&'static str, ProviderWorkbenchPointer)> {
    let mut chips = Vec::new();
    if login.authorize_url.is_some() {
        chips.push(("Copy URL", ProviderWorkbenchPointer::ChatGptCopyUrl));
    }
    chips.push(("Cancel", ProviderWorkbenchPointer::ChatGptCancelLogin));
    chips
}

#[cfg(feature = "chatgpt-siwc")]
pub(super) fn render_chatgpt_login_pane(
    frame: &mut Frame<'_>,
    state: &TuiState,
    login: &ChatGptLoginView,
    area: Rect,
) {
    if area.is_empty() {
        return;
    }
    let surface = modal_surface_style(state);
    let (header_gap, cb_row, _, label_w, val_w) = login_rows(area);
    let full_w = usize::from(area.width).saturating_sub(2).max(1);
    let mut lines = Vec::with_capacity(usize::from(area.height));

    let heading = if login.alias == "chatgpt" {
        "Sign in with ChatGPT".to_owned()
    } else {
        format!("Sign in with ChatGPT ({})", login.alias)
    };
    lines.push(heading_line(
        state,
        &heading,
        " [waiting]",
        SemanticColor::Focus,
        surface,
    ));
    if header_gap {
        lines.push(Line::styled("", surface));
    }
    lines.push(Line::from(vec![
        Span::styled("  ", surface),
        Span::styled(
            truncate_columns(&login.phase_label, full_w),
            semantic_style(state, SemanticColor::Assistant)
                .add_modifier(Modifier::BOLD)
                .patch(surface),
        ),
    ]));
    lines.push(Line::styled("", surface));

    let url_text = login.authorize_url.as_deref().map_or_else(
        || "Preparing authorization URL…".to_owned(),
        |u| truncate_columns(u, val_w),
    );
    lines.push(kv_row(
        state,
        "Authorize URL",
        &url_text,
        if login.authorize_url.is_some() {
            SemanticColor::ToolKeyword
        } else {
            SemanticColor::Muted
        },
        false,
        label_w,
        val_w,
        area.width,
        surface,
    ));

    let guidance = if login.ssh_or_headless {
        login.ssh_forward_port().map_or_else(
            || "Headless/SSH detected — copy URL (Y), then paste callback URL below:".to_owned(),
            |p| format!("SSH: ssh -L {p}:127.0.0.1:{p} <host>  or paste callback URL below:"),
        )
    } else {
        "Press Y to copy URL, or paste the callback URL below and press Enter:".to_owned()
    };
    lines.push(Line::from(vec![
        Span::styled("  ", surface),
        Span::styled(
            truncate_columns(&guidance, full_w),
            semantic_style(state, SemanticColor::TextSecondary).patch(surface),
        ),
    ]));

    let vp = login.callback_viewport(val_w);
    let (disp, col) = if vp.text.is_empty() && !login.callback_focused {
        (
            "http://127.0.0.1:1455/auth/callback?code=…",
            SemanticColor::Muted,
        )
    } else {
        (vp.text.as_str(), SemanticColor::ToolKeyword)
    };
    lines.push(kv_row(
        state,
        "Callback URL",
        disp,
        col,
        login.callback_focused,
        label_w,
        val_w,
        area.width,
        surface,
    ));

    lines.push(match login.error.as_deref() {
        Some(err) => Line::from(vec![
            Span::styled("  ", surface),
            Span::styled(
                truncate_columns(err, full_w),
                semantic_style(state, SemanticColor::Error).patch(surface),
            ),
        ]),
        None => Line::styled("", surface),
    });
    lines.push(render_chips_row(
        state,
        &login_chips(login),
        false,
        false,
        surface,
    ));

    frame.render_widget(Paragraph::new(lines).style(surface), area);
    if login.callback_focused {
        let cy = area
            .y
            .saturating_add(u16::try_from(cb_row).unwrap_or(0))
            .min(area.bottom().saturating_sub(1));
        let cx = area
            .x
            .saturating_add(u16::try_from(2 + label_w + vp.cursor_column).unwrap_or(16))
            .min(area.right().saturating_sub(1));
        frame.set_cursor_position(Position::new(cx, cy));
    }
}

#[cfg(feature = "chatgpt-siwc")]
pub(super) fn chatgpt_login_pointer(
    pane: Rect,
    login: &ChatGptLoginView,
    position: Position,
) -> Option<ProviderWorkbenchPointer> {
    let (_, cb_row, act_row, _, _) = login_rows(pane);
    let y = usize::from(position.y.saturating_sub(pane.y));
    if y == cb_row {
        Some(ProviderWorkbenchPointer::ChatGptCallbackInput)
    } else if y == act_row {
        hit_chips(pane.x.saturating_add(2), position, &login_chips(login))
    } else {
        None
    }
}

fn heading_line(
    state: &TuiState,
    title: &str,
    badge: &str,
    badge_col: SemanticColor,
    surface: Style,
) -> Line<'static> {
    Line::from(vec![
        Span::styled(
            title.to_owned(),
            semantic_style(state, SemanticColor::Heading)
                .add_modifier(Modifier::BOLD)
                .patch(surface),
        ),
        Span::styled(
            badge.to_owned(),
            semantic_style(state, badge_col).patch(surface),
        ),
    ])
}

#[allow(clippy::too_many_arguments)]
fn kv_row(
    state: &TuiState,
    label: &str,
    val: &str,
    col: SemanticColor,
    sel: bool,
    label_w: usize,
    val_w: usize,
    area_w: u16,
    surface: Style,
) -> Line<'static> {
    let base = if sel {
        modal_selection_style(state, true)
    } else {
        surface
    };
    let mut spans = row_prefix(state, label, sel, label_w, base);
    spans.push(Span::styled(
        truncate_columns(val, val_w),
        semantic_style(state, col).patch(base),
    ));
    pad_spans_to_width(spans, area_w, base)
}

fn row_prefix(
    state: &TuiState,
    label: &str,
    sel: bool,
    label_w: usize,
    base: Style,
) -> Vec<Span<'static>> {
    let marker = if sel { "▌ " } else { "  " };
    let m_style = if sel {
        semantic_style(state, SemanticColor::Focus)
            .add_modifier(Modifier::BOLD)
            .patch(base)
    } else {
        base
    };
    let l_style = if sel {
        semantic_style(state, SemanticColor::Assistant)
            .add_modifier(Modifier::BOLD)
            .patch(base)
    } else {
        semantic_style(state, SemanticColor::TextSecondary).patch(base)
    };
    vec![
        Span::styled(marker, m_style),
        Span::styled(format!("{label:<label_w$}"), l_style),
    ]
}

fn render_chips_row(
    state: &TuiState,
    chips: &[(&'static str, ProviderWorkbenchPointer)],
    selected: bool,
    is_active: bool,
    surface: Style,
) -> Line<'static> {
    let mut spans = vec![Span::styled(
        if selected { "▌ " } else { "  " },
        semantic_style(state, SemanticColor::Focus)
            .add_modifier(Modifier::BOLD)
            .patch(surface),
    )];
    for (idx, (label, ptr)) in chips.iter().enumerate() {
        if idx > 0 {
            spans.push(Span::styled("  ", surface));
        }
        let col = match ptr {
            #[cfg(feature = "chatgpt-siwc")]
            ProviderWorkbenchPointer::ChatGptSignIn => SemanticColor::Status,
            #[cfg(feature = "chatgpt-siwc")]
            ProviderWorkbenchPointer::ChatGptSignOut
            | ProviderWorkbenchPointer::ChatGptCancelLogin => SemanticColor::Warning,
            ProviderWorkbenchPointer::TestConnection => SemanticColor::ToolKeyword,
            ProviderWorkbenchPointer::SetActive => {
                if is_active {
                    SemanticColor::Success
                } else {
                    SemanticColor::Focus
                }
            }
            ProviderWorkbenchPointer::DeleteSelected => {
                if is_active {
                    SemanticColor::Muted
                } else {
                    SemanticColor::Error
                }
            }
            _ => SemanticColor::Focus,
        };
        spans.push(chip_span(
            state,
            &format!("[{label}]"),
            col,
            selected && idx == 0,
        ));
    }
    Line::from(spans)
}

fn hit_chips(
    start_x: u16,
    pos: Position,
    chips: &[(&'static str, ProviderWorkbenchPointer)],
) -> Option<ProviderWorkbenchPointer> {
    let labels: Vec<&str> = chips.iter().map(|(l, _)| *l).collect();
    chip_hit(Position::new(start_x, pos.y), &labels, pos)
        .and_then(|i| chips.get(i).map(|(_, p)| *p))
}

fn chip_span(state: &TuiState, text: &str, col: SemanticColor, highlighted: bool) -> Span<'static> {
    let bg = if highlighted {
        state
            .theme()
            .bg_color(SemanticColor::SelectionBackground)
            .or_else(|| state.theme().bg_color(SemanticColor::ChipBackground))
    } else {
        state.theme().bg_color(SemanticColor::ChipBackground)
    };
    let mut style = semantic_style(state, col).add_modifier(Modifier::BOLD);
    if let Some(bg) = bg {
        style = style.bg(bg);
    }
    Span::styled(text.to_owned(), style)
}
