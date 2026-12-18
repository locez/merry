//! Pointer hit-testing for the two-column Provider Workbench overlay.

#[cfg(feature = "chatgpt-siwc")]
use super::chatgpt_detail::chatgpt_login_pointer;
use super::{
    ProviderWorkbenchPointer,
    chatgpt_detail::chatgpt_detail_pointer,
    workbench::{compact_list_geometry, left_column_action_rows},
    workbench_layout,
};
use crate::tui::{
    click_target::chip_hit,
    modal_frame::master_detail::{back_bar_hit, split_back_bar},
    provider_overlay::{
        ProviderFormField, ProviderFormOverlay, ProviderListItem, ProviderManagerOverlay,
        ProviderWorkbenchFocus,
    },
};
use ratatui::layout::{Position, Rect};
use unicode_width::UnicodeWidthStr;

pub(crate) fn provider_manager_pointer(
    area: Rect,
    manager: &ProviderManagerOverlay,
    position: Position,
) -> Option<ProviderWorkbenchPointer> {
    let layout = workbench_layout(area);
    if layout.modal.close_hit(position) || layout.modal.backdrop_hit(position) {
        return Some(ProviderWorkbenchPointer::Close);
    }
    let is_active = manager.current_alias() == manager.selected_item().map(ProviderListItem::alias);
    let is_managed = manager.selected_is_managed();
    #[cfg(feature = "chatgpt-siwc")]
    let chatgpt_login_active = manager.is_chatgpt_login_active();
    #[cfg(not(feature = "chatgpt-siwc"))]
    let chatgpt_login_active = false;

    if layout.two_column {
        if layout.left_pane.contains(position) {
            if chatgpt_login_active {
                return None;
            }
            return left_column_pointer(layout.left_pane, manager, position);
        }
        if layout.right_pane.contains(position) {
            return right_pane_pointer(layout.right_pane, manager, is_active, is_managed, position);
        }
        return None;
    }

    if chatgpt_login_active || manager.focus() == ProviderWorkbenchFocus::Detail {
        let (back_bar, detail_body) = split_back_bar(layout.right_pane);
        if back_bar_hit(back_bar, position) {
            return Some(ProviderWorkbenchPointer::BackToList);
        }
        if detail_body.contains(position) {
            return right_pane_pointer(detail_body, manager, is_active, is_managed, position);
        }
        return None;
    }
    if !layout.left_pane.contains(position) {
        return None;
    }
    let geom = compact_list_geometry(layout.left_pane, manager);
    if geom.add_row == Some(position.y) {
        return Some(ProviderWorkbenchPointer::AddProvider);
    }
    #[cfg(feature = "chatgpt-siwc")]
    if geom.chatgpt_row == Some(position.y) {
        return Some(ProviderWorkbenchPointer::SignInChatGpt);
    }
    let local = usize::from(position.y.saturating_sub(layout.left_pane.y));
    if local == 0 || local > geom.shown {
        return None;
    }
    Some(ProviderWorkbenchPointer::OpenCompactProvider(
        geom.offset + local - 1,
    ))
}

fn right_pane_pointer(
    pane: Rect,
    manager: &ProviderManagerOverlay,
    is_active: bool,
    is_managed: bool,
    position: Position,
) -> Option<ProviderWorkbenchPointer> {
    #[cfg(feature = "chatgpt-siwc")]
    if let Some(login) = manager.chatgpt_login() {
        return chatgpt_login_pointer(pane, login, position);
    }
    if manager.selected_is_chatgpt_plan()
        && let Some(item) = manager.selected_item()
    {
        return chatgpt_detail_pointer(pane, item, is_active, is_managed, position);
    }
    manager.detail_form().and_then(|form| {
        form_detail_pointer(
            pane,
            form,
            !manager.is_adding(),
            is_active,
            is_managed,
            position,
        )
    })
}

fn left_column_pointer(
    pane: Rect,
    manager: &ProviderManagerOverlay,
    position: Position,
) -> Option<ProviderWorkbenchPointer> {
    let local_y = usize::from(position.y.saturating_sub(pane.y));
    let (list_capacity, add_row, chatgpt_row) =
        left_column_action_rows(pane.height, manager.show_chatgpt_signin_entry());
    #[cfg(feature = "chatgpt-siwc")]
    if chatgpt_row == Some(local_y) {
        return Some(ProviderWorkbenchPointer::SignInChatGpt);
    }
    #[cfg(not(feature = "chatgpt-siwc"))]
    let _ = chatgpt_row;
    if local_y == add_row {
        return Some(ProviderWorkbenchPointer::AddProvider);
    }
    let offset = manager.scroll_offset(list_capacity);
    let shown = manager
        .items()
        .len()
        .saturating_sub(offset)
        .min(list_capacity);
    if local_y >= 2 && local_y < 2 + shown {
        return Some(ProviderWorkbenchPointer::SelectProvider(
            offset + local_y - 2,
        ));
    }
    None
}

fn form_detail_pointer(
    pane: Rect,
    form: &ProviderFormOverlay,
    show_workbench_chips: bool,
    is_active: bool,
    is_managed: bool,
    position: Position,
) -> Option<ProviderWorkbenchPointer> {
    let local_y = usize::from(position.y.saturating_sub(pane.y));
    let has_header_gap = pane.height >= 13;
    let first_field_row = if has_header_gap { 2 } else { 1 };
    let label_col_width: usize = if pane.width >= 48 { 16 } else { 14 };
    let value_width = usize::from(pane.width)
        .saturating_sub(label_col_width + 3)
        .max(1);

    let non_save_count = ProviderFormField::ALL.len() - 1;
    if local_y >= first_field_row && local_y < first_field_row + non_save_count {
        let field = ProviderFormField::ALL[local_y - first_field_row];
        if field == ProviderFormField::ApiKey && form.has_copyable_api_key() {
            let copy_label = " [Copy]";
            if value_width >= UnicodeWidthStr::width(copy_label) + 4 {
                let key_budget = value_width
                    .saturating_sub(UnicodeWidthStr::width(copy_label))
                    .max(1);
                let masked = form.masked_api_key();
                let visible_masked =
                    crate::tui::click_target::truncate_columns(&masked, key_budget);
                let text_width = UnicodeWidthStr::width(visible_masked.as_str());
                let copy_x = pane.x.saturating_add(
                    u16::try_from(2 + label_col_width + text_width + 1).unwrap_or(0),
                );
                if position.x >= copy_x && position.x < copy_x.saturating_add(6) {
                    return Some(ProviderWorkbenchPointer::CopyApiKey);
                }
            }
        }
        if field == ProviderFormField::Model {
            let browse_label = " [Browse ▸]";
            if value_width >= UnicodeWidthStr::width(browse_label) + 4 {
                let model_budget = value_width
                    .saturating_sub(UnicodeWidthStr::width(browse_label))
                    .max(1);
                let text_width = form
                    .field_viewport(field, model_budget)
                    .map(|vp| UnicodeWidthStr::width(vp.text.as_str()))
                    .unwrap_or(0);
                let browse_x = pane.x.saturating_add(
                    u16::try_from(2 + label_col_width + text_width + 1).unwrap_or(0),
                );
                if position.x >= browse_x && position.x < browse_x.saturating_add(10) {
                    return Some(ProviderWorkbenchPointer::BrowseModels);
                }
            }
        }
        return Some(ProviderWorkbenchPointer::Field(field));
    }

    let save_row = first_field_row + non_save_count + usize::from(pane.height >= 15);
    if local_y == save_row {
        let mut chip_actions: Vec<(&str, ProviderWorkbenchPointer)> = Vec::new();
        if is_managed {
            chip_actions.push((
                "Save provider",
                ProviderWorkbenchPointer::Field(ProviderFormField::Save),
            ));
        }
        chip_actions.push(("Test", ProviderWorkbenchPointer::TestConnection));
        if show_workbench_chips {
            chip_actions.push((
                if is_active { "Active" } else { "Set active" },
                ProviderWorkbenchPointer::SetActive,
            ));
            if is_managed {
                chip_actions.push(("Delete", ProviderWorkbenchPointer::DeleteSelected));
            }
        }
        let labels: Vec<&str> = chip_actions.iter().map(|(label, _)| *label).collect();
        if let Some(hit) = chip_hit(
            Position::new(pane.x.saturating_add(2), position.y),
            &labels,
            position,
        ) {
            return chip_actions.get(hit).map(|(_, action)| *action);
        }
    }
    None
}
