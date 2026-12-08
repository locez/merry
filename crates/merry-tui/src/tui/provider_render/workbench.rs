//! Master-detail workbench frame, provider list column, compact list, and footer.

#[cfg(feature = "chatgpt-siwc")]
use super::chatgpt_detail::render_chatgpt_login_pane;
use super::{
    action_hint_line,
    chatgpt_detail::{ChatGptDetailPaneState, render_chatgpt_detail_pane},
    protocol_display_label,
    workbench_detail::{render_action_detail_pane, render_form_detail_pane},
    workbench_layout,
};
use crate::tui::{
    click_target::truncate_columns,
    modal_frame::{
        modal_selection_style, modal_surface_style, pad_spans_to_width, render_divider,
        render_modal_frame, render_scrollbar, render_vertical_divider,
    },
    overlay_render::semantic_style,
    provider_overlay::{
        ProviderFormField, ProviderFormOverlay, ProviderListItem, ProviderListSelection,
        ProviderManagerOverlay, ProviderWorkbenchFocus,
    },
    state::TuiState,
    theme::SemanticColor,
};
use ratatui::{
    Frame,
    layout::Rect,
    style::Modifier,
    text::{Line, Span},
    widgets::Paragraph,
};
use unicode_width::UnicodeWidthStr;

pub(in crate::tui) fn render_provider_manager(
    frame: &mut Frame<'_>,
    state: &TuiState,
    manager: &ProviderManagerOverlay,
) {
    let layout = workbench_layout(frame.area());
    render_modal_frame(
        frame,
        state,
        layout.modal,
        "Providers",
        SemanticColor::BorderFocus,
        true,
    );
    if layout.modal.inner.is_empty() {
        return;
    }

    let is_active = manager.current_alias() == manager.selected_item().map(ProviderListItem::alias);
    let is_managed = manager.selected_is_managed();
    #[cfg(feature = "chatgpt-siwc")]
    let chatgpt_login_active = manager.is_chatgpt_login_active();
    #[cfg(not(feature = "chatgpt-siwc"))]
    let chatgpt_login_active = false;

    if layout.two_column {
        render_provider_list_column(frame, state, manager, layout.left_pane);
        render_vertical_divider(frame, state, layout.divider);
        render_right_detail_pane(
            frame,
            state,
            manager,
            is_active,
            is_managed,
            layout.right_pane,
        );
    } else if chatgpt_login_active || manager.focus() == ProviderWorkbenchFocus::Detail {
        render_right_detail_pane(
            frame,
            state,
            manager,
            is_active,
            is_managed,
            layout.right_pane,
        );
    } else {
        render_compact_manager_list(frame, state, manager, layout.left_pane);
    }

    render_divider(frame, state, layout.footer_divider);
    let notice = manager.notice().unwrap_or("");
    let actions = workbench_footer_actions(manager, is_managed);
    render_workbench_footer(frame, state, notice, actions, layout.footer);
}

fn render_right_detail_pane(
    frame: &mut Frame<'_>,
    state: &TuiState,
    manager: &ProviderManagerOverlay,
    is_active: bool,
    is_managed: bool,
    area: Rect,
) {
    #[cfg(feature = "chatgpt-siwc")]
    if let Some(login) = manager.chatgpt_login() {
        render_chatgpt_login_pane(frame, state, login, area);
        return;
    }
    if manager.selected_is_chatgpt_plan()
        && let Some(item) = manager.selected_item()
    {
        render_chatgpt_detail_pane(
            frame,
            state,
            item,
            ChatGptDetailPaneState {
                selected_field: manager.chatgpt_detail_field(),
                focused: manager.focus() == ProviderWorkbenchFocus::Detail,
                is_active,
                is_managed,
            },
            area,
        );
        return;
    }
    if let Some(form) = manager.detail_form() {
        render_form_detail_pane(
            frame,
            state,
            form,
            manager.focus() == ProviderWorkbenchFocus::Detail,
            !manager.is_adding(),
            is_active,
            is_managed,
            area,
        );
    } else {
        render_action_detail_pane(
            frame,
            state,
            manager.list_selection(),
            !manager.items().is_empty(),
            area,
        );
    }
}

fn workbench_footer_actions(
    manager: &ProviderManagerOverlay,
    is_managed: bool,
) -> &'static [(&'static str, &'static str)] {
    #[cfg(feature = "chatgpt-siwc")]
    if let Some(login) = manager.chatgpt_login() {
        return if login.is_callback_focused() {
            &[
                ("Enter", "Submit URL"),
                ("Ctrl+Y", "Copy URL"),
                ("Tab", "Unfocus"),
                ("Esc", "Cancel"),
            ]
        } else {
            &[
                ("Y", "Copy URL"),
                ("Tab", "Paste callback URL"),
                ("Esc", "Cancel"),
            ]
        };
    }
    if manager.focus() == ProviderWorkbenchFocus::Detail {
        if manager.selected_is_chatgpt_plan() {
            if manager.chatgpt_detail_field()
                == crate::tui::provider_overlay::ChatGptDetailField::ReasoningEffort
            {
                return &[
                    ("Left/Right", "Change"),
                    ("Backspace", "Clear"),
                    ("Esc", "List"),
                ];
            }
            #[cfg(feature = "chatgpt-siwc")]
            {
                return &[
                    ("M", "Models"),
                    ("S", "Sign in"),
                    ("O", "Sign out"),
                    ("T", "Test"),
                    ("Esc", "List"),
                ];
            }
            #[cfg(not(feature = "chatgpt-siwc"))]
            {
                return &[("M", "Models"), ("T", "Test"), ("Esc", "List")];
            }
        }
        return match manager
            .detail_form()
            .map(ProviderFormOverlay::selected_field)
        {
            Some(ProviderFormField::ApiKey) => &[
                ("Ctrl+Y", "Copy key"),
                ("Ctrl+T", "Test"),
                ("Ctrl+S", "Save"),
                ("Esc", "List"),
            ],
            Some(ProviderFormField::Model) => &[
                ("Enter", "Models"),
                ("Ctrl+T", "Test"),
                ("Ctrl+S", "Save"),
                ("Esc", "List"),
            ],
            Some(ProviderFormField::ReasoningEffort) => &[
                ("Ctrl+Space", "Presets"),
                ("Ctrl+S", "Save"),
                ("Esc", "List"),
            ],
            Some(ProviderFormField::ServiceTier) => &[
                ("Left/Right", "Change"),
                ("Backspace", "Clear"),
                ("Ctrl+S", "Save"),
                ("Esc", "List"),
            ],
            Some(ProviderFormField::Save) => {
                &[("Enter", "Save"), ("Ctrl+T", "Test"), ("Esc", "List")]
            }
            _ => &[
                ("Tab", "Next"),
                ("Ctrl+T", "Test"),
                ("Ctrl+S", "Save"),
                ("Esc", "List"),
            ],
        };
    }
    if manager.selected_item().is_some() {
        if manager.selected_is_chatgpt_plan() {
            #[cfg(feature = "chatgpt-siwc")]
            {
                return if is_managed {
                    &[
                        ("Enter", "Switch"),
                        ("M", "Models"),
                        ("S", "Sign in"),
                        ("O", "Sign out"),
                        ("T", "Test"),
                        ("D", "Delete"),
                        ("Esc", "Close"),
                    ]
                } else {
                    &[
                        ("Enter", "Switch"),
                        ("M", "Models"),
                        ("S", "Sign in"),
                        ("O", "Sign out"),
                        ("T", "Test"),
                        ("Esc", "Close"),
                    ]
                };
            }
            #[cfg(not(feature = "chatgpt-siwc"))]
            {
                return &[
                    ("Enter", "Switch"),
                    ("M", "Models"),
                    ("T", "Test"),
                    ("N", "Add"),
                    ("Esc", "Close"),
                ];
            }
        }
        if manager.show_chatgpt_signin_entry() {
            return if is_managed {
                &[
                    ("Enter", "Switch"),
                    ("M", "Models"),
                    ("E", "Edit"),
                    ("C", "ChatGPT"),
                    ("N", "Add"),
                    ("D", "Delete"),
                    ("Esc", "Close"),
                ]
            } else {
                &[
                    ("Enter", "Switch"),
                    ("M", "Models"),
                    ("T", "Test"),
                    ("C", "ChatGPT"),
                    ("N", "Add"),
                    ("Esc", "Close"),
                ]
            };
        }
        return if is_managed {
            &[
                ("Enter", "Switch"),
                ("M", "Models"),
                ("E", "Edit"),
                ("T", "Test"),
                ("N", "Add"),
                ("D", "Delete"),
                ("Esc", "Close"),
            ]
        } else {
            &[
                ("Enter", "Switch"),
                ("M", "Models"),
                ("T", "Test"),
                ("N", "Add"),
                ("Esc", "Close"),
            ]
        };
    }
    match manager.list_selection() {
        ProviderListSelection::AddProvider => {
            return if manager.show_chatgpt_signin_entry() {
                &[
                    ("Enter", "Add provider"),
                    ("C", "ChatGPT"),
                    ("Esc", "Close"),
                ]
            } else {
                &[("Enter", "Add provider"), ("Esc", "Close")]
            };
        }
        #[cfg(feature = "chatgpt-siwc")]
        ProviderListSelection::SignInChatGpt => {
            return &[
                ("Enter", "Sign in with ChatGPT"),
                ("N", "Add"),
                ("Esc", "Close"),
            ];
        }
        ProviderListSelection::Provider(_) => {}
    }
    if manager.show_chatgpt_signin_entry() {
        &[
            ("C", "Sign in with ChatGPT"),
            ("N", "Add"),
            ("Esc", "Close"),
        ]
    } else {
        &[("N", "Add"), ("Esc", "Close")]
    }
}

pub(super) fn left_column_action_rows(
    pane_height: u16,
    show_chatgpt_signin: bool,
) -> (usize, usize, Option<usize>) {
    if show_chatgpt_signin && pane_height >= 5 {
        let chatgpt_row = usize::from(pane_height.saturating_sub(1));
        let add_row = chatgpt_row.saturating_sub(1);
        let list_capacity = usize::from(pane_height.saturating_sub(5)).max(1);
        (list_capacity, add_row, Some(chatgpt_row))
    } else {
        let add_row = usize::from(pane_height.saturating_sub(1));
        let list_capacity = usize::from(pane_height.saturating_sub(4)).max(1);
        (list_capacity, add_row, None)
    }
}

fn render_provider_list_column(
    frame: &mut Frame<'_>,
    state: &TuiState,
    manager: &ProviderManagerOverlay,
    area: Rect,
) {
    if area.is_empty() {
        return;
    }
    let items = manager.items();
    let current_alias = manager.current_alias();
    let selection = manager.list_selection();
    let selected_index = (!manager.is_adding())
        .then_some(selection)
        .and_then(|sel| match sel {
            ProviderListSelection::Provider(idx) => Some(idx),
            _ => None,
        });
    let adding_selected = manager.is_adding() || selection == ProviderListSelection::AddProvider;
    let focused = manager.focus() == ProviderWorkbenchFocus::List;

    let surface = modal_surface_style(state);
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(usize::from(area.height));
    let header_slot = if focused {
        SemanticColor::Focus
    } else {
        SemanticColor::Muted
    };
    lines.push(Line::from(Span::styled(
        "  PROVIDERS",
        semantic_style(state, header_slot)
            .add_modifier(Modifier::BOLD)
            .patch(surface),
    )));
    lines.push(Line::styled("", surface));

    let show_chatgpt_signin = manager.show_chatgpt_signin_entry();
    let (list_capacity, add_row, chatgpt_row) =
        left_column_action_rows(area.height, show_chatgpt_signin);
    let offset = manager.scroll_offset(list_capacity);
    let has_scrollbar = items.len() > list_capacity;
    let width = usize::from(area.width.saturating_sub(u16::from(has_scrollbar)));

    for (index, item) in items.iter().enumerate().skip(offset).take(list_capacity) {
        let selected = selected_index == Some(index);
        let active = current_alias == Some(item.alias());
        let base = modal_selection_style(state, selected);
        let bar = if selected { "▌ " } else { "  " };
        let bar_style = if selected {
            semantic_style(state, SemanticColor::Focus).patch(base)
        } else {
            base
        };
        let dot = if active { "● " } else { "  " };
        let dot_style = if active {
            semantic_style(state, SemanticColor::Success)
                .add_modifier(Modifier::BOLD)
                .patch(base)
        } else {
            base
        };
        let suffix = item
            .model()
            .filter(|_| width >= 22)
            .map(|m| format!("  {m}"))
            .unwrap_or_default();
        let name_budget = if suffix.is_empty() {
            width.saturating_sub(4).max(1)
        } else {
            (width.saturating_sub(4) / 2).max(8)
        };
        let name = truncate_columns(item.display_name(), name_budget);
        let name_w = UnicodeWidthStr::width(name.as_str());
        let mut spans = vec![
            Span::styled(bar, bar_style),
            Span::styled(dot, dot_style),
            Span::styled(name, base.add_modifier(Modifier::BOLD)),
        ];
        if !suffix.is_empty() {
            let rem = width.saturating_sub(4 + name_w);
            if rem >= 4 {
                spans.push(Span::styled(
                    truncate_columns(&suffix, rem),
                    semantic_style(state, SemanticColor::Muted).patch(base),
                ));
            }
        }
        lines.push(pad_spans_to_width(spans, width as u16, base));
    }
    if items.is_empty() {
        lines.push(Line::from(Span::styled(
            "  No providers",
            semantic_style(state, SemanticColor::Muted).patch(surface),
        )));
    }

    while lines.len() + 2 <= add_row {
        lines.push(Line::styled("", surface));
    }
    if lines.len() < add_row {
        lines.push(Line::styled(
            "─".repeat(usize::from(area.width)),
            semantic_style(state, SemanticColor::Border).patch(surface),
        ));
    }
    let add_base = modal_selection_style(state, adding_selected);
    let add_label = truncate_columns("+ Add provider", usize::from(area.width).saturating_sub(2));
    lines.push(pad_spans_to_width(
        vec![
            Span::styled(
                if adding_selected { "▌ " } else { "  " },
                semantic_style(state, SemanticColor::Focus)
                    .add_modifier(Modifier::BOLD)
                    .patch(add_base),
            ),
            Span::styled(
                add_label,
                semantic_style(state, SemanticColor::ToolKeyword)
                    .add_modifier(Modifier::BOLD)
                    .patch(add_base),
            ),
        ],
        area.width,
        add_base,
    ));
    if chatgpt_row.is_some() {
        #[cfg(feature = "chatgpt-siwc")]
        let chatgpt_selected = manager.is_chatgpt_login_active()
            || (!manager.is_adding() && selection == ProviderListSelection::SignInChatGpt);
        #[cfg(not(feature = "chatgpt-siwc"))]
        let chatgpt_selected = false;
        let chatgpt_base = modal_selection_style(state, chatgpt_selected);
        let chatgpt_label = truncate_columns(
            "+ Sign in with ChatGPT",
            usize::from(area.width).saturating_sub(2),
        );
        lines.push(pad_spans_to_width(
            vec![
                Span::styled(
                    if chatgpt_selected { "▌ " } else { "  " },
                    semantic_style(state, SemanticColor::Focus)
                        .add_modifier(Modifier::BOLD)
                        .patch(chatgpt_base),
                ),
                Span::styled(
                    chatgpt_label,
                    semantic_style(state, SemanticColor::Status)
                        .add_modifier(Modifier::BOLD)
                        .patch(chatgpt_base),
                ),
            ],
            area.width,
            chatgpt_base,
        ));
    }

    frame.render_widget(Paragraph::new(lines).style(surface), area);
    if has_scrollbar {
        let bar_area = Rect::new(
            area.x,
            area.y.saturating_add(2),
            area.width,
            u16::try_from(list_capacity).unwrap_or(1),
        );
        render_scrollbar(
            frame,
            state,
            bar_area,
            items.len(),
            list_capacity,
            offset,
            true,
        );
    }
}

fn render_compact_manager_list(
    frame: &mut Frame<'_>,
    state: &TuiState,
    manager: &ProviderManagerOverlay,
    area: Rect,
) {
    if area.is_empty() {
        return;
    }
    let surface = modal_surface_style(state);
    let mut lines = vec![Line::from(vec![
        Span::styled("  ", surface),
        Span::styled(
            format!("{:<18}", "Provider"),
            semantic_style(state, SemanticColor::Focus)
                .add_modifier(Modifier::BOLD)
                .patch(surface),
        ),
        Span::styled(
            format!("{:<17}", "Protocol"),
            semantic_style(state, SemanticColor::Muted).patch(surface),
        ),
        Span::styled(
            "Model",
            semantic_style(state, SemanticColor::Muted).patch(surface),
        ),
    ])];
    let show_chatgpt_signin = manager.show_chatgpt_signin_entry();
    let action_footer_rows = 2 + usize::from(show_chatgpt_signin);
    let visible_height = usize::from(area.height)
        .saturating_sub(1 + action_footer_rows)
        .max(1);
    let offset = manager.scroll_offset(visible_height);
    let has_scrollbar = manager.items().len() > visible_height;
    let content_width = area.width.saturating_sub(u16::from(has_scrollbar));
    let selection = manager.list_selection();

    for (index, item) in manager
        .items()
        .iter()
        .enumerate()
        .skip(offset)
        .take(visible_height)
    {
        let selected = selection == ProviderListSelection::Provider(index);
        let base = modal_selection_style(state, selected);
        let active = manager.current_alias() == Some(item.alias());
        let kind = protocol_display_label(item.kind(), item.protocol());
        let model = match (active, item.model()) {
            (true, Some(model)) => format!("● {model}"),
            (true, None) => "● active".to_owned(),
            (false, Some(model)) => model.to_owned(),
            (false, None) => String::new(),
        };
        let spans = vec![
            Span::styled(
                if selected { "▌ " } else { "  " },
                if selected {
                    semantic_style(state, SemanticColor::Focus).patch(base)
                } else {
                    base
                },
            ),
            Span::styled(
                format!("{:<18}", truncate_columns(item.display_name(), 17)),
                base.add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("{kind:<17}"), base),
            Span::styled(
                model,
                semantic_style(state, SemanticColor::Success).patch(base),
            ),
        ];
        lines.push(pad_spans_to_width(spans, content_width, base));
    }
    if manager.items().is_empty() {
        lines.push(Line::from(Span::styled(
            "  No providers",
            semantic_style(state, SemanticColor::Muted).patch(surface),
        )));
    }
    if usize::from(area.height) >= 4 {
        lines.push(Line::styled(
            "─".repeat(usize::from(content_width)),
            semantic_style(state, SemanticColor::Border).patch(surface),
        ));
        let add_selected = selection == ProviderListSelection::AddProvider;
        let add_base = modal_selection_style(state, add_selected);
        lines.push(pad_spans_to_width(
            vec![
                Span::styled(
                    if add_selected { "▌ " } else { "  " },
                    semantic_style(state, SemanticColor::Focus)
                        .add_modifier(Modifier::BOLD)
                        .patch(add_base),
                ),
                Span::styled(
                    "+ Add provider",
                    semantic_style(state, SemanticColor::ToolKeyword)
                        .add_modifier(Modifier::BOLD)
                        .patch(add_base),
                ),
            ],
            content_width,
            add_base,
        ));
        if show_chatgpt_signin {
            #[cfg(feature = "chatgpt-siwc")]
            let chatgpt_selected = selection == ProviderListSelection::SignInChatGpt;
            #[cfg(not(feature = "chatgpt-siwc"))]
            let chatgpt_selected = false;
            let chatgpt_base = modal_selection_style(state, chatgpt_selected);
            lines.push(pad_spans_to_width(
                vec![
                    Span::styled(
                        if chatgpt_selected { "▌ " } else { "  " },
                        semantic_style(state, SemanticColor::Focus)
                            .add_modifier(Modifier::BOLD)
                            .patch(chatgpt_base),
                    ),
                    Span::styled(
                        "+ Sign in with ChatGPT",
                        semantic_style(state, SemanticColor::Status)
                            .add_modifier(Modifier::BOLD)
                            .patch(chatgpt_base),
                    ),
                ],
                content_width,
                chatgpt_base,
            ));
        }
    }
    frame.render_widget(
        Paragraph::new(lines).style(surface),
        Rect::new(area.x, area.y, content_width, area.height),
    );
    if has_scrollbar {
        let bar_area = Rect::new(
            area.x,
            area.y.saturating_add(1),
            area.width,
            area.height.saturating_sub(1),
        );
        render_scrollbar(
            frame,
            state,
            bar_area,
            manager.items().len(),
            visible_height,
            offset,
            true,
        );
    }
}

fn render_workbench_footer(
    frame: &mut Frame<'_>,
    state: &TuiState,
    notice: &str,
    actions: &[(&str, &str)],
    area: Rect,
) {
    if area.is_empty() {
        return;
    }
    let surface = modal_surface_style(state);
    let mut lines = Vec::new();
    if area.height >= 2 {
        let notice_slot = if notice.starts_with('✓') {
            SemanticColor::Success
        } else if notice.starts_with('✗') {
            SemanticColor::Error
        } else {
            SemanticColor::Muted
        };
        lines.push(Line::from(Span::styled(
            notice.to_owned(),
            semantic_style(state, notice_slot).patch(surface),
        )));
    }
    lines.push(action_hint_line(state, actions, surface));
    frame.render_widget(Paragraph::new(lines).style(surface), area);
}
