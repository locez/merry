//! Interactive `/skills` picker modal with live fuzzy search.
//!
//! Selecting a skill inserts `$<skill-name> ` into the composer without
//! expanding `SKILL.md` into the prompt, preserving Merry's stable prefix and
//! lazy disk-read skill contract.

use super::{
    click_target::{chip_hit, chip_line},
    fuzzy,
    input::{TextInput, TextInputViewport},
    layout::WidthClass,
    modal_frame::{
        fuzzy_highlight_spans,
        master_detail::{
            SELECTION_ACCENT, SELECTION_INACTIVE, back_bar_hit, render_back_bar, split_back_bar,
        },
        modal_rects, modal_selection_style, modal_surface_style, pad_spans_to_width,
        render_divider, render_modal_frame, render_scrollbar, render_search_bar,
    },
    state::TuiState,
    text_wrap::{semantic_style, truncate_columns},
    theme::SemanticColor,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::events::SkillMetadata;
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Position, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Wrap},
};
use unicode_width::UnicodeWidthStr;

const MAX_SKILLS_OVERLAY_WIDTH: u16 = 84;
const PAGE_STEP: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SkillPickerItem {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) skill_md_path: String,
}

impl From<&SkillMetadata> for SkillPickerItem {
    fn from(skill: &SkillMetadata) -> Self {
        Self {
            name: skill.name().to_owned(),
            description: skill.description().to_owned(),
            skill_md_path: skill.skill_md_path().to_string_lossy().replace('\\', "/"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MatchedSkill<'a> {
    pub(crate) item: &'a SkillPickerItem,
    pub(crate) name_positions: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SkillsOverlayAction {
    Consumed,
    Close,
    Select(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SkillsOverlay {
    query: TextInput,
    skills: Vec<SkillPickerItem>,
    selected: usize,
    scroll_offset: usize,
    compact: bool,
    detail_open: bool,
}

impl SkillsOverlay {
    pub(crate) fn new(skills: Vec<SkillMetadata>) -> Self {
        let mut items = skills.iter().map(SkillPickerItem::from).collect::<Vec<_>>();
        items.sort_by(|left, right| left.name.cmp(&right.name));
        Self {
            query: TextInput::default(),
            skills: items,
            selected: 0,
            scroll_offset: 0,
            compact: false,
            detail_open: false,
        }
    }

    pub(crate) fn set_compact(&mut self, compact: bool) {
        self.compact = compact;
        if !compact {
            self.detail_open = false;
        }
    }

    pub(crate) const fn is_detail_open(&self) -> bool {
        self.detail_open
    }

    pub(crate) fn open_detail(&mut self) {
        if !self.visible_skills().is_empty() {
            self.detail_open = true;
        }
    }

    pub(crate) fn close_detail(&mut self) {
        self.detail_open = false;
    }

    pub(crate) fn query(&self) -> &str {
        self.query.text()
    }

    pub(crate) fn query_viewport(&self, width: usize) -> TextInputViewport {
        self.query.viewport_single_line(width)
    }

    pub(crate) fn selected(&self) -> usize {
        self.selected
    }

    pub(crate) fn total_skills(&self) -> usize {
        self.skills.len()
    }

    pub(crate) fn scroll_offset(&self, visible_len: usize, viewport_height: usize) -> usize {
        let height = viewport_height.max(1);
        let mut offset = self.scroll_offset;
        if self.selected < offset {
            offset = self.selected;
        } else if self.selected >= offset.saturating_add(height) {
            offset = self.selected.saturating_add(1).saturating_sub(height);
        }
        offset.min(visible_len.saturating_sub(height))
    }

    pub(crate) fn clear_query(&mut self) {
        if !self.query.text().is_empty() {
            self.query.clear();
            self.selected = 0;
            self.scroll_offset = 0;
        }
    }

    pub(crate) fn select(&mut self, index: usize) {
        let count = self.visible_skills().len();
        if count > 0 {
            self.selected = index.min(count - 1);
            self.scroll_offset = self.scroll_offset(count, 12);
        }
    }

    pub(crate) fn insert_paste(&mut self, text: &str) {
        let single_line = crate::text::single_line_paste_collapsed(text);
        self.query.insert_str(&single_line);
        self.selected = 0;
        self.scroll_offset = 0;
    }

    pub(crate) fn visible_skills(&self) -> Vec<MatchedSkill<'_>> {
        let raw_query = self.query.text().trim();
        let query = raw_query.strip_prefix('$').unwrap_or(raw_query);
        if query.is_empty() {
            return self
                .skills
                .iter()
                .map(|item| MatchedSkill {
                    item,
                    name_positions: Vec::new(),
                })
                .collect();
        }

        let mut scored = self
            .skills
            .iter()
            .filter_map(|item| {
                if let Some(name_match) = fuzzy::fuzzy_match(&item.name, query) {
                    return Some((
                        0_u8,
                        name_match.score,
                        MatchedSkill {
                            item,
                            name_positions: name_match.positions,
                        },
                    ));
                }
                let desc_match = fuzzy::fuzzy_match(&item.description, query)?;
                Some((
                    1_u8,
                    desc_match.score,
                    MatchedSkill {
                        item,
                        name_positions: Vec::new(),
                    },
                ))
            })
            .collect::<Vec<_>>();

        scored.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| right.1.cmp(&left.1))
                .then_with(|| left.2.item.name.cmp(&right.2.item.name))
        });

        scored.into_iter().map(|(_, _, matched)| matched).collect()
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> SkillsOverlayAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if self.compact && self.detail_open {
            return match key.code {
                KeyCode::Esc | KeyCode::Left => {
                    self.detail_open = false;
                    SkillsOverlayAction::Consumed
                }
                KeyCode::Enter => self
                    .visible_skills()
                    .get(self.selected)
                    .map_or(SkillsOverlayAction::Consumed, |matched| {
                        SkillsOverlayAction::Select(matched.item.name.clone())
                    }),
                _ => SkillsOverlayAction::Consumed,
            };
        }
        match key.code {
            KeyCode::Esc => {
                if !self.query.text().is_empty() {
                    self.clear_query();
                    SkillsOverlayAction::Consumed
                } else {
                    SkillsOverlayAction::Close
                }
            }
            KeyCode::Right | KeyCode::Enter if self.compact => {
                self.open_detail();
                SkillsOverlayAction::Consumed
            }
            KeyCode::Enter => self
                .visible_skills()
                .get(self.selected)
                .map_or(SkillsOverlayAction::Consumed, |matched| {
                    SkillsOverlayAction::Select(matched.item.name.clone())
                }),
            KeyCode::Down => {
                self.move_selection(1);
                SkillsOverlayAction::Consumed
            }
            KeyCode::Up => {
                self.move_selection(-1);
                SkillsOverlayAction::Consumed
            }
            KeyCode::Char('n') if ctrl => {
                self.move_selection(1);
                SkillsOverlayAction::Consumed
            }
            KeyCode::Char('p') if ctrl => {
                self.move_selection(-1);
                SkillsOverlayAction::Consumed
            }
            KeyCode::PageDown => {
                self.move_selection(PAGE_STEP as isize);
                SkillsOverlayAction::Consumed
            }
            KeyCode::PageUp => {
                self.move_selection(-(PAGE_STEP as isize));
                SkillsOverlayAction::Consumed
            }
            _ => {
                self.query.handle_key(key);
                self.selected = 0;
                self.scroll_offset = 0;
                SkillsOverlayAction::Consumed
            }
        }
    }

    fn move_selection(&mut self, delta: isize) {
        let count = self.visible_skills().len();
        if count == 0 {
            self.selected = 0;
            self.scroll_offset = 0;
            return;
        }
        self.selected = if delta < 0 {
            self.selected.saturating_sub(delta.unsigned_abs())
        } else {
            self.selected
                .saturating_add(delta as usize)
                .min(count.saturating_sub(1))
        };
        self.scroll_offset = self.scroll_offset(count, 12);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SkillsPointer {
    Close,
    Row(usize),
    Back,
    InsertSelected,
}

fn skills_modal_rects(
    area: Rect,
    visible_len: usize,
) -> (bool, crate::tui::modal_frame::ModalRects) {
    let is_compact = matches!(WidthClass::from_width(area.width), WidthClass::Compact);
    let height = if is_compact {
        area.height.saturating_sub(2).max(10)
    } else {
        (visible_len as u16 + 8).clamp(10, 22)
    };
    (
        is_compact,
        modal_rects(area, MAX_SKILLS_OVERLAY_WIDTH, height),
    )
}

fn skills_inner_rows(inner: Rect) -> std::rc::Rc<[Rect]> {
    let footer_height = u16::from(inner.height >= 6) * 2;
    let divider_height = u16::from(footer_height > 0);
    Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(divider_height),
            Constraint::Length(footer_height),
        ])
        .split(inner)
}

pub(crate) fn render_skills_overlay(
    frame: &mut Frame<'_>,
    state: &TuiState,
    picker: &SkillsOverlay,
) {
    let visible = picker.visible_skills();
    let (is_compact, modal) = skills_modal_rects(frame.area(), visible.len());
    render_modal_frame(
        frame,
        state,
        modal,
        "Skills",
        SemanticColor::BorderFocus,
        true,
    );
    let inner = modal.inner;
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let surface = modal_surface_style(state);

    if is_compact
        && picker.is_detail_open()
        && let Some(matched) = visible.get(picker.selected())
    {
        render_compact_skill_detail(frame, state, matched.item, inner);
        return;
    }

    let rows = skills_inner_rows(inner);
    let divider_height = rows[2].height;
    let footer_height = rows[3].height;

    let count_label = format!("{}/{}", visible.len(), picker.total_skills());
    let search_row = Rect::new(rows[0].x, rows[0].y, rows[0].width, 1);
    let query_budget = usize::from(search_row.width)
        .saturating_sub(4 + count_label.len() + 4)
        .max(1);
    let query_vp = picker.query_viewport(query_budget);
    render_search_bar(
        frame,
        state,
        search_row,
        picker.query(),
        "Search skills (inserts $skill-name)…",
        &query_vp.text,
        query_vp.cursor_column,
        Some(&count_label),
    );
    if rows[0].height >= 2 {
        render_divider(
            frame,
            state,
            Rect::new(rows[0].x, rows[0].y + 1, rows[0].width, 1),
        );
    }

    let visible_height = usize::from(rows[1].height).max(1);
    let has_scrollbar = visible.len() > visible_height;
    let content_width = rows[1].width.saturating_sub(u16::from(has_scrollbar));
    let list_width = usize::from(content_width);
    let scroll_offset = picker.scroll_offset(visible.len(), visible_height);

    let lines = if visible.is_empty() {
        vec![Line::from(Span::styled(
            "  No matching skills",
            semantic_style(state, SemanticColor::Muted).patch(surface),
        ))]
    } else {
        let name_col = visible
            .iter()
            .map(|matched| UnicodeWidthStr::width(matched.item.name.as_str()) + 1)
            .max()
            .unwrap_or(12)
            .min(list_width / 2);

        visible
            .iter()
            .enumerate()
            .skip(scroll_offset)
            .take(visible_height)
            .map(|(index, matched)| {
                let selected = index == picker.selected();
                let base_style = modal_selection_style(state, selected);
                let focus_style = semantic_style(state, SemanticColor::Focus)
                    .add_modifier(Modifier::BOLD)
                    .patch(base_style);
                let highlight_style = focus_style.add_modifier(Modifier::UNDERLINED);
                let desc_style = if selected {
                    base_style
                } else {
                    semantic_style(state, SemanticColor::Muted).patch(base_style)
                };

                let marker = if selected {
                    SELECTION_ACCENT
                } else {
                    SELECTION_INACTIVE
                };
                let token = format!("${}", matched.item.name);
                let token_shown = truncate_columns(
                    &token,
                    if is_compact {
                        list_width.saturating_sub(2)
                    } else {
                        name_col
                    },
                );
                let token_width = UnicodeWidthStr::width(token_shown.as_str());
                let pad_after_name = if is_compact {
                    0
                } else {
                    name_col.saturating_sub(token_width) + 2
                };
                let desc_budget = if is_compact {
                    0
                } else {
                    list_width.saturating_sub(2 + token_width + pad_after_name)
                };
                let desc_shown = if desc_budget > 0 {
                    truncate_columns(&matched.item.description, desc_budget)
                } else {
                    String::new()
                };

                let shifted_positions = matched
                    .name_positions
                    .iter()
                    .map(|pos| pos + 1)
                    .collect::<Vec<_>>();
                let mut spans = vec![Span::styled(
                    marker,
                    if selected { focus_style } else { base_style },
                )];
                spans.extend(fuzzy_highlight_spans(
                    &token_shown,
                    &shifted_positions,
                    base_style.add_modifier(Modifier::BOLD),
                    highlight_style,
                ));
                spans.push(Span::styled(" ".repeat(pad_after_name), desc_style));
                spans.push(Span::styled(desc_shown, desc_style));
                pad_spans_to_width(spans, content_width, base_style)
            })
            .collect::<Vec<_>>()
    };
    frame.render_widget(
        Paragraph::new(lines).style(surface),
        Rect::new(rows[1].x, rows[1].y, content_width, rows[1].height),
    );
    if has_scrollbar {
        render_scrollbar(
            frame,
            state,
            rows[1],
            visible.len(),
            visible_height,
            scroll_offset,
            true,
        );
    }

    if divider_height > 0 {
        render_divider(frame, state, rows[2]);
    }
    if footer_height > 0 {
        let path_line = visible
            .get(picker.selected())
            .map(|matched| {
                truncate_columns(
                    &format!("Source: {}", matched.item.skill_md_path),
                    usize::from(rows[3].width),
                )
            })
            .unwrap_or_default();
        let hint_line = truncate_columns(
            if is_compact {
                "Enter Detail · Esc Close"
            } else {
                "Enter Insert $skill   Ctrl+N/P Select   Esc Close"
            },
            usize::from(rows[3].width),
        );
        let footer = vec![
            Line::from(Span::styled(
                path_line,
                semantic_style(state, SemanticColor::Muted).patch(surface),
            )),
            Line::from(Span::styled(
                hint_line,
                semantic_style(state, SemanticColor::Muted)
                    .add_modifier(Modifier::DIM)
                    .patch(surface),
            )),
        ];
        frame.render_widget(Paragraph::new(footer).style(surface), rows[3]);
    }
}

pub(crate) fn skills_overlay_pointer(
    area: Rect,
    picker: &SkillsOverlay,
    position: Position,
) -> Option<SkillsPointer> {
    let visible = picker.visible_skills();
    let (is_compact, modal) = skills_modal_rects(area, visible.len());
    if modal.close_hit(position) || modal.backdrop_hit(position) {
        return Some(SkillsPointer::Close);
    }
    let inner = modal.inner;
    if inner.width == 0 || inner.height == 0 {
        return None;
    }
    if is_compact && picker.is_detail_open() && visible.get(picker.selected()).is_some() {
        let (back_bar, body) = split_back_bar(inner);
        if back_bar_hit(back_bar, position) {
            return Some(SkillsPointer::Back);
        }
        if body.height >= 2 {
            let action_row = body.bottom().saturating_sub(2);
            if position.y == action_row
                && chip_hit(
                    Position::new(body.x, action_row),
                    &["Insert $skill"],
                    position,
                )
                .is_some()
            {
                return Some(SkillsPointer::InsertSelected);
            }
        }
        return None;
    }
    let rows = skills_inner_rows(inner);
    if !rows[1].contains(position) || visible.is_empty() {
        return None;
    }
    let visible_height = usize::from(rows[1].height).max(1);
    let scroll_offset = picker.scroll_offset(visible.len(), visible_height);
    let index = scroll_offset + usize::from(position.y.saturating_sub(rows[1].y));
    (index < visible.len()).then_some(SkillsPointer::Row(index))
}

fn render_compact_skill_detail(
    frame: &mut Frame<'_>,
    state: &TuiState,
    item: &SkillPickerItem,
    inner: Rect,
) {
    let surface = modal_surface_style(state);
    let (back_bar, body) = split_back_bar(inner);
    render_back_bar(frame, state, &format!("${}", item.name), back_bar);
    if body.is_empty() {
        return;
    }
    let footer_h = u16::from(body.height >= 3) * 2;
    let content_h = body.height.saturating_sub(footer_h);
    if content_h > 0 {
        let heading = semantic_style(state, SemanticColor::Heading)
            .add_modifier(Modifier::BOLD)
            .patch(surface);
        let lines = vec![
            Line::from(Span::styled(format!("${}", item.name), heading)),
            Line::from(""),
            Line::from(Span::styled(
                item.description.clone(),
                semantic_style(state, SemanticColor::Assistant).patch(surface),
            )),
            Line::from(""),
            Line::from(Span::styled(
                format!("Source: {}", item.skill_md_path),
                semantic_style(state, SemanticColor::Muted).patch(surface),
            )),
        ];
        frame.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .style(surface),
            Rect::new(body.x, body.y, body.width, content_h),
        );
    }
    if footer_h > 0 {
        let hint = truncate_columns("Enter Insert · Esc Back", usize::from(body.width));
        let dim = semantic_style(state, SemanticColor::Muted)
            .add_modifier(Modifier::DIM)
            .patch(surface);
        frame.render_widget(
            Paragraph::new(vec![
                chip_line(state, &["Insert $skill"]),
                Line::from(Span::styled(hint, dim)),
            ])
            .style(surface),
            Rect::new(body.x, body.bottom().saturating_sub(2), body.width, 2),
        );
    }
}

/// Renders `text` as spans where character indices listed in `positions`
/// receive `highlight_style` and remaining characters receive `base_style`.
pub(crate) fn push_position_highlighted_spans(
    spans: &mut Vec<Span<'static>>,
    text: &str,
    positions: &[usize],
    base_style: Style,
    highlight_style: Style,
) {
    spans.extend(fuzzy_highlight_spans(
        text,
        positions,
        base_style,
        highlight_style,
    ));
}
