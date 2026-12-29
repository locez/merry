//! Right-hand detail panes for the Provider Workbench (inline editor and empty state).

use super::{form_field_index, form_field_label};
use crate::{
    config::ConfiguredProviderKind,
    tui::{
        click_target::truncate_columns,
        modal_frame::{modal_selection_style, modal_surface_style, pad_spans_to_width},
        overlay_render::semantic_style,
        provider_overlay::{ProviderFormField, ProviderFormOverlay, ProviderListSelection},
        state::TuiState,
        theme::SemanticColor,
    },
};
use merry::providers::OpenAiProtocol;
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Wrap},
};
use unicode_width::UnicodeWidthStr;

#[allow(clippy::too_many_arguments)]
pub(super) fn render_form_detail_pane(
    frame: &mut Frame<'_>,
    state: &TuiState,
    form: &ProviderFormOverlay,
    focused: bool,
    show_workbench_chips: bool,
    is_active: bool,
    is_managed: bool,
    area: Rect,
) {
    if area.is_empty() {
        return;
    }
    let surface = modal_surface_style(state);
    let input_bg = surface;
    let label_col_width: usize = if area.width >= 48 { 16 } else { 14 };
    let radio_max_width = usize::from(area.width).saturating_sub(2 + label_col_width);
    let value_width = usize::from(area.width)
        .saturating_sub(label_col_width + 3)
        .max(1);

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(usize::from(area.height));

    let area_width = usize::from(area.width);
    let heading = if !form.is_editing() {
        "Add provider"
    } else if is_managed {
        "Edit provider"
    } else {
        "Provider config (read-only)"
    };
    let visible_heading = truncate_columns(heading, area_width);
    let mut heading_spans = vec![Span::styled(
        visible_heading.clone(),
        semantic_style(state, SemanticColor::Heading)
            .add_modifier(Modifier::BOLD)
            .patch(surface),
    )];
    let remaining = area_width.saturating_sub(UnicodeWidthStr::width(visible_heading.as_str()));
    let badge_status = if !form.is_editing() {
        "draft"
    } else if is_managed && is_active {
        "active · managed"
    } else if is_managed {
        "managed"
    } else if is_active {
        "active · config"
    } else {
        "config"
    };
    let badge_inner = if form.alias().is_empty() {
        badge_status.to_owned()
    } else {
        format!("{badge_status} · {}", form.alias())
    };
    if remaining >= 5 {
        let fitted = truncate_columns(&badge_inner, remaining.saturating_sub(3));
        heading_spans.push(Span::styled(
            format!(" [{fitted}]"),
            semantic_style(
                state,
                if is_active {
                    SemanticColor::Success
                } else {
                    SemanticColor::Muted
                },
            )
            .patch(surface),
        ));
    }
    lines.push(pad_spans_to_width(heading_spans, area.width, surface));

    let has_header_gap = area.height >= 13;
    if has_header_gap {
        lines.push(Line::styled("", surface));
    }

    let first_field_row = lines.len();

    for field in ProviderFormField::ALL {
        let selected = focused && form.selected_field() == field;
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

        if field == ProviderFormField::Save {
            if area.height >= 15 {
                lines.push(Line::styled("", surface));
            }
            lines.push(form_action_chips_line(
                state,
                selected,
                show_workbench_chips,
                is_active,
                is_managed,
                surface,
            ));
            continue;
        }

        let label = form_field_label(field, form);
        let label_text = format!("{:<width$}", label, width = label_col_width);
        let label_style = if selected {
            semantic_style(state, SemanticColor::Assistant)
                .add_modifier(Modifier::BOLD)
                .patch(base)
        } else {
            semantic_style(state, SemanticColor::TextSecondary).patch(base)
        };

        let mut spans = vec![
            Span::styled(marker, marker_style),
            Span::styled(label_text, label_style),
        ];

        match field {
            ProviderFormField::Kind => {
                let mut pills = vec![
                    (
                        "OpenAI",
                        form.kind() == ConfiguredProviderKind::OpenAiCompatible,
                    ),
                    (
                        "Anthropic",
                        form.kind() == ConfiguredProviderKind::Anthropic,
                    ),
                ];
                if cfg!(feature = "gemini") {
                    pills.push(("Gemini", form.kind() == ConfiguredProviderKind::Gemini));
                }
                spans.extend(radio_pills(state, &pills, radio_max_width, base));
            }
            ProviderFormField::Protocol => match form.protocol() {
                Some(protocol) => {
                    spans.extend(radio_pills(
                        state,
                        &[
                            ("Responses", protocol == OpenAiProtocol::Responses),
                            (
                                "Chat Completions",
                                protocol == OpenAiProtocol::ChatCompletions,
                            ),
                        ],
                        radio_max_width,
                        base,
                    ));
                }
                None => {
                    let label = if form.kind() == ConfiguredProviderKind::Gemini {
                        "GenerateContent"
                    } else {
                        "Messages"
                    };
                    spans.push(Span::styled(
                        label,
                        semantic_style(state, SemanticColor::ToolKeyword).patch(base),
                    ));
                }
            },
            ProviderFormField::ApiKey => {
                let copy_label = " [Copy]";
                let show_copy = form.has_copyable_api_key()
                    && value_width >= UnicodeWidthStr::width(copy_label) + 4;
                let key_budget = if show_copy {
                    value_width
                        .saturating_sub(UnicodeWidthStr::width(copy_label))
                        .max(1)
                } else {
                    value_width
                };
                let masked = form.masked_api_key();
                let visible_masked = truncate_columns(&masked, key_budget);
                let is_saved_placeholder =
                    form.field(ProviderFormField::ApiKey).is_empty() && form.is_editing();
                let val_style = if is_saved_placeholder {
                    semantic_style(state, SemanticColor::Muted).patch(if selected {
                        base
                    } else {
                        input_bg
                    })
                } else {
                    semantic_style(state, SemanticColor::ToolKeyword).patch(if selected {
                        base
                    } else {
                        input_bg
                    })
                };
                spans.push(Span::styled(visible_masked, val_style));
                if show_copy {
                    spans.push(Span::styled(" ", base));
                    let mut chip_style =
                        semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD);
                    if let Some(bg) = state.theme().bg_color(SemanticColor::ChipBackground) {
                        chip_style = chip_style.bg(bg);
                    }
                    spans.push(Span::styled("[Copy]", chip_style));
                }
            }
            ProviderFormField::ServiceTier => {
                let label = form.tier_label();
                let slot = if form.tier().is_none() {
                    SemanticColor::Muted
                } else {
                    SemanticColor::ToolKeyword
                };
                spans.push(Span::styled(label, semantic_style(state, slot).patch(base)));
            }
            ProviderFormField::Model => {
                let browse_label = " [Browse ▸]";
                let model_budget = value_width
                    .saturating_sub(UnicodeWidthStr::width(browse_label))
                    .max(1);
                let text = form
                    .field_viewport(field, model_budget)
                    .map(|vp| vp.text)
                    .unwrap_or_default();
                let field_style = semantic_style(state, SemanticColor::ToolKeyword)
                    .patch(if selected { base } else { input_bg });
                spans.push(Span::styled(text, field_style));
                if value_width >= UnicodeWidthStr::width(browse_label) + 4 {
                    spans.push(Span::styled(" ", base));
                    let mut chip_style =
                        semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD);
                    if let Some(bg) = state.theme().bg_color(SemanticColor::ChipBackground) {
                        chip_style = chip_style.bg(bg);
                    }
                    spans.push(Span::styled("[Browse ▸]", chip_style));
                }
            }
            _ => {
                let text = form
                    .field_viewport(field, value_width)
                    .map(|vp| vp.text)
                    .unwrap_or_default();
                let val_style = semantic_style(state, SemanticColor::ToolKeyword)
                    .patch(if selected { base } else { input_bg });
                spans.push(Span::styled(text, val_style));
            }
        }
        lines.push(pad_spans_to_width(spans, area.width, base));
    }

    frame.render_widget(Paragraph::new(lines).style(surface), area);

    if focused {
        let selected = form.selected_field();
        if matches!(
            selected,
            ProviderFormField::DisplayName
                | ProviderFormField::BaseUrl
                | ProviderFormField::Model
                | ProviderFormField::ReasoningEffort
        ) {
            let budget = if selected == ProviderFormField::Model {
                value_width.saturating_sub(11).max(1)
            } else {
                value_width
            };
            if let Some(viewport) = form.field_viewport(selected, budget) {
                let row_idx = first_field_row + form_field_index(selected);
                let cursor_y = area
                    .y
                    .saturating_add(u16::try_from(row_idx).unwrap_or(0))
                    .min(area.bottom().saturating_sub(1));
                let cursor_x = area
                    .x
                    .saturating_add(u16::try_from(2 + label_col_width).unwrap_or(18))
                    .saturating_add(u16::try_from(viewport.cursor_column).unwrap_or(0))
                    .min(area.right().saturating_sub(1));
                frame.set_cursor_position(Position::new(cursor_x, cursor_y));
            }
        }
    }
}

fn form_action_chips_line(
    state: &TuiState,
    save_selected: bool,
    show_workbench_chips: bool,
    is_active: bool,
    is_managed: bool,
    surface: Style,
) -> Line<'static> {
    let chip_bg = state.theme().bg_color(SemanticColor::ChipBackground);
    let sel_bg = state.theme().bg_color(SemanticColor::SelectionBackground);
    let mut spans = vec![Span::styled(
        if save_selected { "▌ " } else { "  " },
        semantic_style(state, SemanticColor::Focus)
            .add_modifier(Modifier::BOLD)
            .patch(surface),
    )];
    let mut pushed_any = false;
    let push_chip =
        |spans: &mut Vec<Span<'static>>, pushed: &mut bool, label: &'static str, style: Style| {
            if *pushed {
                spans.push(Span::styled("  ", surface));
            }
            *pushed = true;
            spans.push(Span::styled(label, style));
        };

    if is_managed {
        let save_bg = if save_selected {
            sel_bg.or(chip_bg)
        } else {
            chip_bg
        };
        let mut save_style =
            semantic_style(state, SemanticColor::Status).add_modifier(Modifier::BOLD);
        if let Some(bg) = save_bg {
            save_style = save_style.bg(bg);
        }
        push_chip(&mut spans, &mut pushed_any, "[Save provider]", save_style);
    }

    let mut test_style =
        semantic_style(state, SemanticColor::ToolKeyword).add_modifier(Modifier::BOLD);
    if let Some(bg) = chip_bg {
        test_style = test_style.bg(bg);
    }
    push_chip(&mut spans, &mut pushed_any, "[Test]", test_style);

    if show_workbench_chips {
        let mut active_style = semantic_style(
            state,
            if is_active {
                SemanticColor::Success
            } else {
                SemanticColor::Focus
            },
        )
        .add_modifier(Modifier::BOLD);
        if let Some(bg) = chip_bg {
            active_style = active_style.bg(bg);
        }
        push_chip(
            &mut spans,
            &mut pushed_any,
            if is_active {
                "[Active]"
            } else {
                "[Set active]"
            },
            active_style,
        );
        if is_managed {
            let mut del_style = semantic_style(
                state,
                if is_active {
                    SemanticColor::Muted
                } else {
                    SemanticColor::Error
                },
            )
            .add_modifier(Modifier::BOLD);
            if let Some(bg) = chip_bg {
                del_style = del_style.bg(bg);
            }
            push_chip(&mut spans, &mut pushed_any, "[Delete]", del_style);
        }
    }
    Line::from(spans)
}

pub(super) fn render_action_detail_pane(
    frame: &mut Frame<'_>,
    state: &TuiState,
    selection: ProviderListSelection,
    has_providers: bool,
    area: Rect,
) {
    if area.is_empty() {
        return;
    }
    let surface = modal_surface_style(state);
    let mut lines = Vec::new();
    match selection {
        #[cfg(feature = "chatgpt-siwc")]
        ProviderListSelection::SignInChatGpt => {
            lines.push(Line::from(Span::styled(
                "Sign in with ChatGPT",
                semantic_style(state, SemanticColor::Heading)
                    .add_modifier(Modifier::BOLD)
                    .patch(surface),
            )));
            lines.push(Line::styled("", surface));
            lines.push(Line::from(Span::styled(
                "Connect your ChatGPT Plus/Pro plan via OpenAI's official OAuth flow — no API key required.",
                semantic_style(state, SemanticColor::Assistant).patch(surface),
            )));
            lines.push(Line::styled("", surface));
            lines.push(Line::from(Span::styled(
                "Press Enter or C to sign in in your browser.",
                semantic_style(state, SemanticColor::TextSecondary).patch(surface),
            )));
        }
        ProviderListSelection::AddProvider if has_providers => {
            lines.push(Line::from(Span::styled(
                "Add provider",
                semantic_style(state, SemanticColor::Heading)
                    .add_modifier(Modifier::BOLD)
                    .patch(surface),
            )));
            lines.push(Line::styled("", surface));
            let add_description = if cfg!(feature = "gemini") {
                "Configure an OpenAI-compatible, Anthropic, or Gemini provider using an API key."
            } else {
                "Configure an OpenAI-compatible or Anthropic provider using an API key."
            };
            lines.push(Line::from(Span::styled(
                add_description,
                semantic_style(state, SemanticColor::Assistant).patch(surface),
            )));
            lines.push(Line::styled("", surface));
            lines.push(Line::from(Span::styled(
                "Press Enter or N to open the provider form.",
                semantic_style(state, SemanticColor::TextSecondary).patch(surface),
            )));
        }
        _ => {
            lines.push(Line::from(Span::styled(
                "No providers configured yet",
                semantic_style(state, SemanticColor::Heading)
                    .add_modifier(Modifier::BOLD)
                    .patch(surface),
            )));
            lines.push(Line::styled("", surface));
            #[cfg(feature = "chatgpt-siwc")]
            lines.push(Line::from(Span::styled(
                "Press C or click + Sign in with ChatGPT to use your ChatGPT plan.",
                semantic_style(state, SemanticColor::Assistant).patch(surface),
            )));
            lines.push(Line::from(Span::styled(
                "Press N or click + Add provider to configure an API-key model provider.",
                semantic_style(state, SemanticColor::TextSecondary).patch(surface),
            )));
        }
    }
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .style(surface),
        area,
    );
}

fn radio_pills(
    state: &TuiState,
    options: &[(&str, bool)],
    max_width: usize,
    base: Style,
) -> Vec<Span<'static>> {
    if options.is_empty() || max_width == 0 {
        return Vec::new();
    }
    let focus = semantic_style(state, SemanticColor::Focus)
        .add_modifier(Modifier::BOLD)
        .patch(base);
    let active_style = semantic_style(state, SemanticColor::ToolKeyword)
        .add_modifier(Modifier::BOLD)
        .patch(base);
    let muted = semantic_style(state, SemanticColor::Muted).patch(base);

    let tier = [("(●) ", "( ) ", "  "), ("● ", "○ ", " ")]
        .into_iter()
        .find(|&(on, off, sep)| {
            let width: usize = options
                .iter()
                .map(|(label, active)| (if *active { on } else { off }).width() + label.width())
                .sum::<usize>()
                + sep.width() * options.len().saturating_sub(1);
            width <= max_width
        });

    if let Some((on, off, sep)) = tier {
        let mut spans = Vec::with_capacity(options.len() * 3);
        for (index, (label, active)) in options.iter().enumerate() {
            if index > 0 {
                spans.push(Span::styled(sep, base));
            }
            if *active {
                spans.push(Span::styled(on, focus));
                spans.push(Span::styled((*label).to_owned(), active_style));
            } else {
                spans.push(Span::styled(format!("{off}{label}"), muted));
            }
        }
        return spans;
    }

    let Some((active_idx, (active_label, _))) = options
        .iter()
        .enumerate()
        .find(|(_, (_, active))| *active)
        .or_else(|| options.first().map(|option| (0, option)))
    else {
        return Vec::new();
    };
    let arrows_width = "◂ ".width() + active_label.width() + " ▸".width();
    if arrows_width > max_width {
        let truncated = truncate_columns(&format!("◂ {active_label} ▸"), max_width);
        return vec![Span::styled(truncated, active_style)];
    }
    let mut spans = vec![
        Span::styled("◂ ", focus),
        Span::styled((*active_label).to_owned(), active_style),
        Span::styled(" ▸", focus),
    ];
    let count = format!(" ({}/{})", active_idx + 1, options.len());
    if arrows_width + count.width() <= max_width {
        spans.push(Span::styled(count, muted));
    }
    spans
}
