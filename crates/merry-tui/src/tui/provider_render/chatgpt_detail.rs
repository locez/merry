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

#[derive(Debug, Clone, Copy)]
struct ChatGptDetailLayout {
    label_col_width: usize,
    value_width: usize,
    has_header_gap: bool,
    model_row: usize,
    reasoning_row: usize,
    has_action_gap: bool,
    #[cfg(feature = "chatgpt-siwc")]
    auth_actions_row: usize,
    provider_actions_row: usize,
}

impl ChatGptDetailLayout {
    fn for_area(area: Rect) -> Self {
        let label_col_width = if area.width >= 48 { 16 } else { 14 };
        let value_width = usize::from(area.width)
            .saturating_sub(label_col_width + 3)
            .max(1);
        let has_header_gap = area.height >= 13;
        let first_row = if has_header_gap { 2 } else { 1 };
        let model_row = first_row + 4;
        let reasoning_row = first_row + 5;
        let has_action_gap = area.height >= 15;
        let first_actions_row = first_row + 6 + usize::from(has_action_gap);
        #[cfg(feature = "chatgpt-siwc")]
        let (auth_actions_row, provider_actions_row) = (first_actions_row, first_actions_row + 1);
        #[cfg(not(feature = "chatgpt-siwc"))]
        let provider_actions_row = first_actions_row;
        Self {
            label_col_width,
            value_width,
            has_header_gap,
            model_row,
            reasoning_row,
            has_action_gap,
            #[cfg(feature = "chatgpt-siwc")]
            auth_actions_row,
            provider_actions_row,
        }
    }
}

#[cfg(feature = "chatgpt-siwc")]
fn chatgpt_auth_action_chips(
    item: &ProviderListItem,
) -> Vec<(&'static str, ProviderWorkbenchPointer)> {
    let signed_in = item
        .chatgpt_account()
        .is_some_and(|account| account.auth_badge.is_signed_in_or_reauth());
    if signed_in {
        vec![
            ("Re-authenticate", ProviderWorkbenchPointer::ChatGptSignIn),
            ("Sign out", ProviderWorkbenchPointer::ChatGptSignOut),
        ]
    } else {
        vec![("Sign in", ProviderWorkbenchPointer::ChatGptSignIn)]
    }
}

fn chatgpt_provider_action_chips(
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

pub(super) struct ChatGptDetailPaneState {
    pub(super) selected_field: ChatGptDetailField,
    pub(super) focused: bool,
    pub(super) is_active: bool,
    pub(super) is_managed: bool,
}

pub(super) fn render_chatgpt_detail_pane(
    frame: &mut Frame<'_>,
    state: &TuiState,
    item: &ProviderListItem,
    pane: ChatGptDetailPaneState,
    area: Rect,
) {
    let ChatGptDetailPaneState {
        selected_field,
        focused,
        is_active,
        is_managed,
    } = pane;
    if area.is_empty() {
        return;
    }
    let surface = modal_surface_style(state);
    let layout = ChatGptDetailLayout::for_area(area);
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(usize::from(area.height));

    let badge = if is_managed && is_active {
        " [active · managed]"
    } else if is_managed {
        " [managed]"
    } else if is_active {
        " [active · config]"
    } else {
        " [config]"
    };
    lines.push(Line::from(vec![
        Span::styled(
            "ChatGPT account",
            semantic_style(state, SemanticColor::Heading)
                .add_modifier(Modifier::BOLD)
                .patch(surface),
        ),
        Span::styled(
            badge,
            semantic_style(
                state,
                if is_active {
                    SemanticColor::Success
                } else {
                    SemanticColor::Muted
                },
            )
            .patch(surface),
        ),
    ]));
    if layout.has_header_gap {
        lines.push(Line::styled("", surface));
    }

    let account = item.chatgpt_account();
    #[cfg(feature = "chatgpt-siwc")]
    let auth_badge = account.map_or(ChatGptAuthBadge::Unknown, |summary| summary.auth_badge);
    #[cfg(not(feature = "chatgpt-siwc"))]
    let auth_badge = account.map_or(ChatGptAuthBadge::FeatureDisabled, |summary| {
        summary.auth_badge
    });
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

    let row_metrics = InfoRowMetrics {
        label_col_width: layout.label_col_width,
        value_width: layout.value_width,
        area_width: area.width,
        surface,
    };
    let provider_label = format!("{} ({})", item.display_name(), item.alias());
    lines.push(info_row(
        state,
        "Provider name",
        &provider_label,
        SemanticColor::ToolKeyword,
        row_metrics,
    ));
    lines.push(info_row(
        state,
        "Auth status",
        auth_badge.label(),
        auth_color,
        row_metrics,
    ));
    lines.push(info_row(
        state,
        "Account",
        account.map_or("Not signed in", |summary| summary.account_label()),
        if account
            .and_then(|summary| summary.email.as_deref())
            .is_some()
        {
            SemanticColor::Assistant
        } else {
            SemanticColor::Muted
        },
        row_metrics,
    ));
    lines.push(info_row(
        state,
        "Client ID",
        account.map_or("—", |summary| summary.client_id_label()),
        SemanticColor::Muted,
        row_metrics,
    ));

    // Default model row with [Browse ▸] chip.
    let model_selected = focused && selected_field == ChatGptDetailField::Model;
    let model_base = if model_selected {
        modal_selection_style(state, true)
    } else {
        surface
    };
    let browse_label = " [Browse ▸]";
    let show_browse = layout.value_width >= UnicodeWidthStr::width(browse_label) + 4;
    let model_budget = if show_browse {
        layout
            .value_width
            .saturating_sub(UnicodeWidthStr::width(browse_label))
            .max(1)
    } else {
        layout.value_width
    };
    let resolved_model = item.default_model().or_else(|| item.model());
    let model_display = resolved_model.unwrap_or("(none — choose a model)");
    let model_color = if resolved_model.is_some() {
        SemanticColor::ToolKeyword
    } else {
        SemanticColor::Muted
    };
    let mut model_spans = row_prefix(
        state,
        "Default model",
        model_selected,
        layout.label_col_width,
        model_base,
    );
    model_spans.push(Span::styled(
        truncate_columns(model_display, model_budget),
        semantic_style(state, model_color).patch(model_base),
    ));
    if show_browse {
        model_spans.push(Span::styled(" ", model_base));
        model_spans.push(chip_span(state, "[Browse ▸]", SemanticColor::Focus, false));
    }
    lines.push(pad_spans_to_width(model_spans, area.width, model_base));

    // Thinking mode row.
    let reasoning_selected = focused && selected_field == ChatGptDetailField::ReasoningEffort;
    let reasoning_base = if reasoning_selected {
        modal_selection_style(state, true)
    } else {
        surface
    };
    let reasoning_value = item.reasoning_effort().unwrap_or("Default");
    let reasoning_color = if item.reasoning_effort().is_some() {
        SemanticColor::ToolKeyword
    } else {
        SemanticColor::Muted
    };
    let mut reasoning_spans = row_prefix(
        state,
        "Thinking mode",
        reasoning_selected,
        layout.label_col_width,
        reasoning_base,
    );
    reasoning_spans.push(Span::styled(
        truncate_columns(reasoning_value, layout.value_width),
        semantic_style(state, reasoning_color).patch(reasoning_base),
    ));
    lines.push(pad_spans_to_width(
        reasoning_spans,
        area.width,
        reasoning_base,
    ));

    if layout.has_action_gap {
        lines.push(Line::styled("", surface));
    }

    // Action chip rows (auth row + provider row so narrow terminals never clip chips).
    // Highlight whichever row `Enter` triggers so visual focus always matches keyboard action.
    let actions_selected = focused && selected_field == ChatGptDetailField::Actions;
    let enter_triggers_auth = item.chatgpt_actions_enter_triggers_sign_in();
    #[cfg(feature = "chatgpt-siwc")]
    {
        let auth_chips = chatgpt_auth_action_chips(item);
        lines.push(render_action_chips_row(
            state,
            &auth_chips,
            actions_selected && enter_triggers_auth,
            is_active,
            surface,
        ));
    }
    let provider_chips = chatgpt_provider_action_chips(is_active, is_managed);
    lines.push(render_action_chips_row(
        state,
        &provider_chips,
        actions_selected && !enter_triggers_auth,
        is_active,
        surface,
    ));

    frame.render_widget(Paragraph::new(lines).style(surface), area);
}

fn render_action_chips_row(
    state: &TuiState,
    chips: &[(&'static str, ProviderWorkbenchPointer)],
    row_selected: bool,
    is_active: bool,
    surface: Style,
) -> Line<'static> {
    let mut chip_spans = vec![Span::styled(
        if row_selected { "▌ " } else { "  " },
        semantic_style(state, SemanticColor::Focus)
            .add_modifier(Modifier::BOLD)
            .patch(surface),
    )];
    for (idx, (label, pointer)) in chips.iter().enumerate() {
        if idx > 0 {
            chip_spans.push(Span::styled("  ", surface));
        }
        let color = match pointer {
            #[cfg(feature = "chatgpt-siwc")]
            ProviderWorkbenchPointer::ChatGptSignIn => SemanticColor::Status,
            #[cfg(feature = "chatgpt-siwc")]
            ProviderWorkbenchPointer::ChatGptSignOut => SemanticColor::Warning,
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
        chip_spans.push(chip_span(
            state,
            &format!("[{label}]"),
            color,
            row_selected && idx == 0,
        ));
    }
    Line::from(chip_spans)
}

pub(super) fn chatgpt_detail_pointer(
    pane: Rect,
    item: &ProviderListItem,
    is_active: bool,
    is_managed: bool,
    position: Position,
) -> Option<ProviderWorkbenchPointer> {
    let layout = ChatGptDetailLayout::for_area(pane);
    let local_y = usize::from(position.y.saturating_sub(pane.y));
    if local_y == layout.model_row {
        return Some(ProviderWorkbenchPointer::ChatGptBrowseModels);
    }
    if local_y == layout.reasoning_row {
        return Some(ProviderWorkbenchPointer::ChatGptCycleReasoning);
    }
    #[cfg(feature = "chatgpt-siwc")]
    if local_y == layout.auth_actions_row {
        let chips = chatgpt_auth_action_chips(item);
        let labels: Vec<&str> = chips.iter().map(|(label, _)| *label).collect();
        if let Some(hit) = chip_hit(
            Position::new(pane.x.saturating_add(2), position.y),
            &labels,
            position,
        ) {
            return chips.get(hit).map(|(_, pointer)| *pointer);
        }
    }
    #[cfg(not(feature = "chatgpt-siwc"))]
    let _ = item;
    if local_y == layout.provider_actions_row {
        let chips = chatgpt_provider_action_chips(is_active, is_managed);
        let labels: Vec<&str> = chips.iter().map(|(label, _)| *label).collect();
        if let Some(hit) = chip_hit(
            Position::new(pane.x.saturating_add(2), position.y),
            &labels,
            position,
        ) {
            return chips.get(hit).map(|(_, pointer)| *pointer);
        }
    }
    None
}

#[cfg(feature = "chatgpt-siwc")]
#[derive(Debug, Clone, Copy)]
struct ChatGptLoginLayout {
    has_header_gap: bool,
    callback_row: usize,
    actions_row: usize,
    label_col_width: usize,
    value_width: usize,
}

#[cfg(feature = "chatgpt-siwc")]
impl ChatGptLoginLayout {
    fn for_area(area: Rect) -> Self {
        let has_header_gap = area.height >= 13;
        let first_row = if has_header_gap { 2 } else { 1 };
        let label_col_width = if area.width >= 48 { 14 } else { 12 };
        let value_width = usize::from(area.width)
            .saturating_sub(label_col_width + 3)
            .max(1);
        Self {
            has_header_gap,
            callback_row: first_row + 4,
            actions_row: first_row + 6,
            label_col_width,
            value_width,
        }
    }
}

#[cfg(feature = "chatgpt-siwc")]
fn chatgpt_login_action_chips(
    login: &ChatGptLoginView,
) -> Vec<(&'static str, ProviderWorkbenchPointer)> {
    let mut chips = Vec::new();
    if login.authorize_url().is_some() {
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
    let layout = ChatGptLoginLayout::for_area(area);
    let full_width = usize::from(area.width).saturating_sub(2).max(1);
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(usize::from(area.height));

    let heading = if login.alias() == "chatgpt" {
        "Sign in with ChatGPT".to_owned()
    } else {
        format!("Sign in with ChatGPT ({})", login.alias())
    };
    lines.push(Line::from(vec![
        Span::styled(
            heading,
            semantic_style(state, SemanticColor::Heading)
                .add_modifier(Modifier::BOLD)
                .patch(surface),
        ),
        Span::styled(
            " [waiting]",
            semantic_style(state, SemanticColor::Focus).patch(surface),
        ),
    ]));
    if layout.has_header_gap {
        lines.push(Line::styled("", surface));
    }

    // Row +0: Status phase
    lines.push(Line::from(vec![
        Span::styled("  ", surface),
        Span::styled(
            truncate_columns(login.phase_label(), full_width),
            semantic_style(state, SemanticColor::Assistant)
                .add_modifier(Modifier::BOLD)
                .patch(surface),
        ),
    ]));

    // Row +1: Spacer
    lines.push(Line::styled("", surface));

    // Row +2: Authorize URL preview
    let url_text = login
        .authorize_url()
        .map(|url| truncate_columns(url, layout.value_width))
        .unwrap_or_else(|| "Preparing authorization URL…".to_owned());
    lines.push(info_row(
        state,
        "Authorize URL",
        &url_text,
        if login.authorize_url().is_some() {
            SemanticColor::ToolKeyword
        } else {
            SemanticColor::Muted
        },
        InfoRowMetrics {
            label_col_width: layout.label_col_width,
            value_width: layout.value_width,
            area_width: area.width,
            surface,
        },
    ));

    // Row +3: SSH/headless or desktop paste guidance
    let guidance = if login.ssh_or_headless() {
        if let Some(port) = login.ssh_forward_port() {
            format!("SSH: ssh -L {port}:127.0.0.1:{port} <host>  or paste callback URL below:")
        } else {
            "Headless/SSH detected — copy URL (Y), then paste callback URL below:".to_owned()
        }
    } else {
        "Press Y to copy URL, or paste the callback URL below and press Enter:".to_owned()
    };
    lines.push(Line::from(vec![
        Span::styled("  ", surface),
        Span::styled(
            truncate_columns(&guidance, full_width),
            semantic_style(state, SemanticColor::TextSecondary).patch(surface),
        ),
    ]));

    // Row +4: Callback URL paste input
    let cb_focused = login.is_callback_focused();
    let cb_base = if cb_focused {
        modal_selection_style(state, true)
    } else {
        surface
    };
    let viewport = login.callback_viewport(layout.value_width);
    let display_text = if viewport.text.is_empty() && !cb_focused {
        "http://127.0.0.1:1455/auth/callback?code=…".to_owned()
    } else {
        viewport.text.clone()
    };
    let value_color = if viewport.text.is_empty() && !cb_focused {
        SemanticColor::Muted
    } else {
        SemanticColor::ToolKeyword
    };
    let mut cb_spans = row_prefix(
        state,
        "Callback URL",
        cb_focused,
        layout.label_col_width,
        cb_base,
    );
    cb_spans.push(Span::styled(
        display_text,
        semantic_style(state, value_color).patch(cb_base),
    ));
    lines.push(pad_spans_to_width(cb_spans, area.width, cb_base));

    // Row +5: Error line (if any)
    if let Some(error) = login.error() {
        lines.push(Line::from(vec![
            Span::styled("  ", surface),
            Span::styled(
                truncate_columns(error, full_width),
                semantic_style(state, SemanticColor::Error).patch(surface),
            ),
        ]));
    } else {
        lines.push(Line::styled("", surface));
    }

    // Row +6: Action chips
    let chips = chatgpt_login_action_chips(login);
    let mut chip_spans = vec![Span::styled("  ", surface)];
    for (idx, (label, pointer)) in chips.iter().enumerate() {
        if idx > 0 {
            chip_spans.push(Span::styled("  ", surface));
        }
        let color = match pointer {
            ProviderWorkbenchPointer::ChatGptCopyUrl => SemanticColor::Focus,
            ProviderWorkbenchPointer::ChatGptCancelLogin => SemanticColor::Warning,
            _ => SemanticColor::Focus,
        };
        chip_spans.push(chip_span(state, &format!("[{label}]"), color, false));
    }
    lines.push(Line::from(chip_spans));

    frame.render_widget(Paragraph::new(lines).style(surface), area);

    if cb_focused {
        let cursor_y = area
            .y
            .saturating_add(u16::try_from(layout.callback_row).unwrap_or(0))
            .min(area.bottom().saturating_sub(1));
        let cursor_x = area
            .x
            .saturating_add(u16::try_from(2 + layout.label_col_width).unwrap_or(16))
            .saturating_add(u16::try_from(viewport.cursor_column).unwrap_or(0))
            .min(area.right().saturating_sub(1));
        frame.set_cursor_position(Position::new(cursor_x, cursor_y));
    }
}

#[cfg(feature = "chatgpt-siwc")]
pub(super) fn chatgpt_login_pointer(
    pane: Rect,
    login: &ChatGptLoginView,
    position: Position,
) -> Option<ProviderWorkbenchPointer> {
    let layout = ChatGptLoginLayout::for_area(pane);
    let local_y = usize::from(position.y.saturating_sub(pane.y));
    if local_y == layout.callback_row {
        return Some(ProviderWorkbenchPointer::ChatGptCallbackInput);
    }
    if local_y == layout.actions_row {
        let chips = chatgpt_login_action_chips(login);
        let labels: Vec<&str> = chips.iter().map(|(label, _)| *label).collect();
        if let Some(hit) = chip_hit(
            Position::new(pane.x.saturating_add(2), position.y),
            &labels,
            position,
        ) {
            return chips.get(hit).map(|(_, pointer)| *pointer);
        }
    }
    None
}

#[derive(Clone, Copy)]
struct InfoRowMetrics {
    label_col_width: usize,
    value_width: usize,
    area_width: u16,
    surface: Style,
}

fn info_row(
    state: &TuiState,
    label: &str,
    value: &str,
    value_color: SemanticColor,
    metrics: InfoRowMetrics,
) -> Line<'static> {
    let mut spans = row_prefix(
        state,
        label,
        false,
        metrics.label_col_width,
        metrics.surface,
    );
    spans.push(Span::styled(
        truncate_columns(value, metrics.value_width),
        semantic_style(state, value_color).patch(metrics.surface),
    ));
    pad_spans_to_width(spans, metrics.area_width, metrics.surface)
}

fn row_prefix(
    state: &TuiState,
    label: &str,
    selected: bool,
    label_col_width: usize,
    base: Style,
) -> Vec<Span<'static>> {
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
    vec![
        Span::styled(marker, marker_style),
        Span::styled(
            format!("{:<width$}", label, width = label_col_width),
            label_style,
        ),
    ]
}

fn chip_span(
    state: &TuiState,
    text: &str,
    color: SemanticColor,
    highlighted: bool,
) -> Span<'static> {
    let chip_bg = state.theme().bg_color(SemanticColor::ChipBackground);
    let sel_bg = state.theme().bg_color(SemanticColor::SelectionBackground);
    let mut style = semantic_style(state, color).add_modifier(Modifier::BOLD);
    let bg = if highlighted {
        sel_bg.or(chip_bg)
    } else {
        chip_bg
    };
    if let Some(bg) = bg {
        style = style.bg(bg);
    }
    Span::styled(text.to_owned(), style)
}
