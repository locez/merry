//! Centered first-open dialog for the workspace sandbox.
//!
//! The rows say what they do: read-write, read-only, whether that choice is
//! saved, and exit. The highlight starts on read-only, and "Don't ask again"
//! starts at no.

use crate::cli_error::{CliError, unexpected};
use crate::workspace_trust::{PromptedChoice, prompt_unavailable};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap},
};
use std::path::Path;
use unicode_width::UnicodeWidthStr;

use super::{
    modal_frame::{modal_selection_style_for_theme, render_modal_container},
    terminal::{TerminalEvent, TerminalSession},
    theme::{SemanticColor, TuiTheme},
};

const ROWS: usize = 4;
const MAX_WIDTH: u16 = 70;
const VIEWPORT_MARGIN_X: u16 = 4;
const VIEWPORT_MARGIN_Y: u16 = 2;
const BORDER_CELLS: u16 = 1;
const WIDE_H_PAD: u16 = BORDER_CELLS + 2;
const COMPACT_H_PAD: u16 = BORDER_CELLS + 1;
const FULL_V_PAD: u16 = BORDER_CELLS + 1;
const SECTION_GAP_ROWS: u16 = 2;
const COMPACT_GAP_ROWS: u16 = 1;

#[derive(Debug, Clone, Copy)]
struct TrustDialogLayout {
    region: Rect,
    header: Rect,
    choices: Rect,
    divider: Rect,
    footer: Rect,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrustDialog {
    path: String,
    scope: String,
    selected: usize,
    remember: bool,
    theme: TuiTheme,
}

impl TrustDialog {
    #[cfg(test)]
    pub(crate) fn new(root: &Path) -> Self {
        Self::with_theme(root, TuiTheme::default())
    }

    pub(crate) fn with_theme(root: &Path, theme: TuiTheme) -> Self {
        let git = root.join(".git");
        let scope = if git.is_dir() || git.is_file() {
            "Git repository root. This choice covers the whole repository."
        } else {
            "This directory is not inside a Git repository."
        };
        Self {
            path: root.display().to_string(),
            scope: scope.to_owned(),
            selected: 1,
            remember: false,
            theme,
        }
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> Option<PromptedChoice> {
        if key.kind != KeyEventKind::Press {
            return None;
        }
        match key.code {
            KeyCode::Up => {
                self.selected = self.selected.checked_sub(1).unwrap_or(ROWS - 1);
                None
            }
            KeyCode::Down => {
                self.selected = (self.selected + 1) % ROWS;
                None
            }
            KeyCode::Char(' ') if self.selected == 2 => {
                self.remember = !self.remember;
                None
            }
            KeyCode::Enter if self.selected == 2 => {
                self.remember = !self.remember;
                None
            }
            KeyCode::Enter => Some(self.confirm()),
            KeyCode::Esc => Some(PromptedChoice::Exit),
            _ => None,
        }
    }

    pub(crate) fn render(&self, frame: &mut Frame<'_>) {
        let backdrop = self.theme.bg_style(SemanticColor::Background);
        let surface = self.theme.bg_style(SemanticColor::Surface);
        let focus = self
            .theme
            .color(SemanticColor::BorderFocus)
            .or_else(|| self.theme.color(SemanticColor::Focus))
            .unwrap_or(Color::LightMagenta);
        let text = self
            .theme
            .color(SemanticColor::Assistant)
            .unwrap_or(Color::White);
        let warning = self
            .theme
            .color(SemanticColor::Warning)
            .unwrap_or(Color::LightYellow);
        let muted = self
            .theme
            .color(SemanticColor::Muted)
            .unwrap_or(Color::DarkGray);

        let area = frame.area();
        frame.render_widget(Clear, area);
        frame.render_widget(Block::default().style(backdrop), area);

        let layout = self.layout(area);
        let block = Block::default()
            .title(format!(
                "{}Trust this directory? ",
                crate::tui::glyphs::BRAND_RIBBON_BADGE
            ))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(focus).add_modifier(Modifier::BOLD));
        render_modal_container(frame, &self.theme, layout.region, block);

        let header_lines = self.header_lines(text, warning, muted, surface);
        frame.render_widget(
            Paragraph::new(header_lines)
                .style(Style::default().fg(text).patch(surface))
                .wrap(Wrap { trim: false }),
            layout.header,
        );
        let width = usize::from(layout.choices.width);
        let remember = if self.remember { "yes" } else { "no" };
        let choices = [
            ("Read-write", "can edit files here"),
            ("Read-only", "cannot edit files"),
            ("Don't ask again", remember),
            ("Exit", ""),
        ];
        let lines = choices
            .into_iter()
            .enumerate()
            .map(|(index, (label, note))| {
                option_line(label, note, index == self.selected, width, &self.theme)
            })
            .collect::<Vec<_>>();
        frame.render_widget(Paragraph::new(lines).style(surface), layout.choices);
        if !layout.divider.is_empty() {
            let border = self
                .theme
                .color(SemanticColor::Border)
                .unwrap_or(Color::DarkGray);
            let rule = "─".repeat(usize::from(layout.divider.width));
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    rule,
                    Style::default().fg(border).patch(surface),
                ))),
                layout.divider,
            );
        }
        frame.render_widget(
            Paragraph::new(footer_hint_line(
                usize::from(layout.footer.width),
                Style::default().fg(muted).patch(surface),
            )),
            layout.footer,
        );
    }

    fn header_lines(
        &self,
        text: Color,
        warning: Color,
        muted: Color,
        surface: Style,
    ) -> Vec<Line<'_>> {
        vec![
            Line::from(Span::styled(
                self.path.as_str(),
                Style::default().fg(text).patch(surface),
            )),
            Line::styled("", surface),
            Line::from(Span::styled(
                "Only continue if you trust the files in this directory.",
                Style::default().fg(warning).patch(surface),
            )),
            Line::from(Span::styled(
                self.scope.as_str(),
                Style::default().fg(muted).patch(surface),
            )),
        ]
    }

    fn layout(&self, area: Rect) -> TrustDialogLayout {
        let width = area
            .width
            .saturating_sub(VIEWPORT_MARGIN_X)
            .clamp(1, MAX_WIDTH);
        let h_pad = if width >= 66 {
            WIDE_H_PAD
        } else if width >= 32 {
            COMPACT_H_PAD
        } else {
            BORDER_CELLS
        };
        let content_width = width.saturating_sub(h_pad.saturating_mul(2)).max(1);
        let header_lines =
            self.header_lines(Color::Reset, Color::Reset, Color::Reset, Style::default());
        let header_rows = u16::try_from(
            Paragraph::new(header_lines)
                .wrap(Wrap { trim: false })
                .line_count(content_width),
        )
        .unwrap_or(u16::MAX)
        .max(1);

        let choice_rows = u16::try_from(ROWS).unwrap_or(4);
        let base_height = BORDER_CELLS
            .saturating_mul(2)
            .saturating_add(header_rows)
            .saturating_add(choice_rows)
            .saturating_add(1);
        let available_height = area.height.saturating_sub(VIEWPORT_MARGIN_Y).max(1);
        let extra = available_height.saturating_sub(base_height);

        let v_pad_extra = FULL_V_PAD.saturating_sub(BORDER_CELLS).saturating_mul(2);
        let full_extra = v_pad_extra
            .saturating_add(SECTION_GAP_ROWS)
            .saturating_add(COMPACT_GAP_ROWS)
            .saturating_add(1);
        let padded_compact_extra = v_pad_extra
            .saturating_add(COMPACT_GAP_ROWS)
            .saturating_add(COMPACT_GAP_ROWS)
            .saturating_add(1);
        let border_only_extra = COMPACT_GAP_ROWS
            .saturating_add(COMPACT_GAP_ROWS)
            .saturating_add(1);
        let no_footer_gap_extra = COMPACT_GAP_ROWS.saturating_add(1);

        let (v_pad, section_gap, footer_gap, divider_height) = if extra >= full_extra {
            (FULL_V_PAD, SECTION_GAP_ROWS, COMPACT_GAP_ROWS, 1)
        } else if extra >= padded_compact_extra {
            (FULL_V_PAD, COMPACT_GAP_ROWS, COMPACT_GAP_ROWS, 1)
        } else if extra >= border_only_extra {
            (BORDER_CELLS, COMPACT_GAP_ROWS, COMPACT_GAP_ROWS, 1)
        } else if extra >= no_footer_gap_extra {
            (BORDER_CELLS, COMPACT_GAP_ROWS, 0, 1)
        } else if extra >= 1 {
            (BORDER_CELLS, 0, 0, 1)
        } else {
            (BORDER_CELLS, 0, 0, 0)
        };

        let desired_height = v_pad
            .saturating_mul(2)
            .saturating_add(header_rows)
            .saturating_add(section_gap)
            .saturating_add(choice_rows)
            .saturating_add(footer_gap)
            .saturating_add(divider_height)
            .saturating_add(1);
        let height = available_height.min(desired_height);
        let region = Rect::new(
            area.x + area.width.saturating_sub(width) / 2,
            area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        );
        let inner = inset(region, h_pad, v_pad);

        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(1),
                Constraint::Length(section_gap),
                Constraint::Length(choice_rows),
                Constraint::Length(footer_gap),
                Constraint::Length(divider_height),
                Constraint::Length(1),
            ])
            .split(inner);

        TrustDialogLayout {
            region,
            header: rows[0],
            choices: rows[2],
            divider: rows[4],
            footer: rows[5],
        }
    }

    fn confirm(&self) -> PromptedChoice {
        match self.selected {
            0 => PromptedChoice::Open {
                writable: true,
                remember: self.remember,
            },
            1 => PromptedChoice::Open {
                writable: false,
                remember: self.remember,
            },
            _ => PromptedChoice::Exit,
        }
    }

    fn handle_click(
        &mut self,
        area: Rect,
        pos: ratatui::layout::Position,
    ) -> Option<PromptedChoice> {
        let layout = self.layout(area);
        if !layout.choices.contains(pos) {
            return None;
        }
        let idx = usize::from(pos.y.saturating_sub(layout.choices.y));
        if idx >= ROWS {
            return None;
        }
        self.selected = idx;
        if idx == 2 {
            self.remember = !self.remember;
            None
        } else {
            Some(self.confirm())
        }
    }
}

pub(crate) async fn ask(
    terminal: &mut TerminalSession,
    root: &Path,
    theme: &TuiTheme,
) -> Result<PromptedChoice, CliError> {
    let mut dialog = TrustDialog::with_theme(root, theme.clone());
    loop {
        terminal
            .draw(|frame| dialog.render(frame))
            .map_err(unexpected)?;
        let Some(event) = terminal.next_event().await.map_err(unexpected)? else {
            return Ok(PromptedChoice::Exit);
        };
        match event {
            TerminalEvent::Key(key) => {
                if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    return Ok(PromptedChoice::Exit);
                }
                if let Some(choice) = dialog.handle_key(key) {
                    return Ok(choice);
                }
            }
            TerminalEvent::Mouse(crate::tui::text_interaction::MouseInput::Down(pos)) => {
                let size = terminal.size().map_err(unexpected)?;
                let area = Rect::new(0, 0, size.width, size.height);
                if let Some(choice) = dialog.handle_click(area, pos) {
                    return Ok(choice);
                }
            }
            _ => {}
        }
    }
}

/// Draws the dialog on its own screen, then restores the terminal.
pub async fn prompt_owned(root: &Path) -> Result<PromptedChoice, CliError> {
    let mut terminal = TerminalSession::enter().map_err(|_| prompt_unavailable(root))?;
    let theme = TuiTheme::default();
    ask(&mut terminal, root, &theme).await
}

fn option_line(
    label: &str,
    note: &str,
    selected: bool,
    width: usize,
    theme: &TuiTheme,
) -> Line<'static> {
    // Matches `settings_render` column rhythm (24 cols wide / 18 cols compact at width >= 46).
    let (label_slot, gutter_cols): (usize, usize) = if width >= 46 { (20, 4) } else { (16, 2) };
    let base = modal_selection_style_for_theme(theme, selected);
    let mark = if selected { "▌ " } else { "  " };
    let label_pad = label_slot.saturating_sub(UnicodeWidthStr::width(label));
    let label_col = format!("{label}{}", " ".repeat(label_pad));
    let note_col = if note.is_empty() {
        String::new()
    } else {
        format!("{}{note}", " ".repeat(gutter_cols))
    };
    let used = UnicodeWidthStr::width(mark)
        + UnicodeWidthStr::width(label_col.as_str())
        + UnicodeWidthStr::width(note_col.as_str());
    let tail = " ".repeat(width.saturating_sub(used));

    let mark_style = if selected {
        base.add_modifier(Modifier::BOLD)
    } else {
        base
    };
    let label_style = if selected {
        base.add_modifier(Modifier::BOLD)
    } else {
        let secondary = theme
            .color(SemanticColor::TextSecondary)
            .unwrap_or(Color::Gray);
        Style::default().fg(secondary).patch(base)
    };
    let note_style = if selected {
        if theme.bg_color(SemanticColor::SelectionBackground).is_some()
            && let Some(secondary) = theme.color(SemanticColor::TextSecondary)
        {
            base.fg(secondary)
        } else {
            base
        }
    } else {
        let muted = theme.color(SemanticColor::Muted).unwrap_or(Color::DarkGray);
        Style::default().fg(muted).patch(base)
    };

    Line::from(vec![
        Span::styled(mark, mark_style),
        Span::styled(label_col, label_style),
        Span::styled(note_col, note_style),
        Span::styled(tail, base),
    ])
}

fn footer_hint_line(width: usize, style: Style) -> Line<'static> {
    const LEFT: &str = "↑ ↓ move";
    const MID: &str = "Enter confirm";
    const RIGHT: &str = "Space toggles don't ask again";
    let text_width =
        UnicodeWidthStr::width(LEFT) + UnicodeWidthStr::width(MID) + UnicodeWidthStr::width(RIGHT);
    let text = if width >= text_width + 2 {
        let total_gap = width - text_width;
        let left_gap = total_gap / 2;
        let right_gap = total_gap - left_gap;
        format!(
            "{LEFT}{}{MID}{}{RIGHT}",
            " ".repeat(left_gap),
            " ".repeat(right_gap),
        )
    } else {
        format!("{LEFT} {MID} {RIGHT}")
    };
    Line::from(Span::styled(text, style))
}

fn inset(region: Rect, horizontal: u16, vertical: u16) -> Rect {
    Rect::new(
        region.x.saturating_add(horizontal),
        region.y.saturating_add(vertical),
        region.width.saturating_sub(horizontal.saturating_mul(2)),
        region.height.saturating_sub(vertical.saturating_mul(2)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme::ThemePreset;
    use ratatui::{Terminal, backend::TestBackend};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn render_at(
        dialog: &TrustDialog,
        width: u16,
        height: u16,
    ) -> (String, ratatui::buffer::Buffer) {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal.draw(|frame| dialog.render(frame)).expect("render");
        let buffer = terminal.backend().buffer().clone();
        let mut text = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                text.push_str(buffer[(x, y)].symbol());
            }
            text.push('\n');
        }
        (text, buffer)
    }

    fn render(dialog: &TrustDialog) -> (String, ratatui::buffer::Buffer) {
        render_at(dialog, 80, 24)
    }

    fn rect_words(buffer: &ratatui::buffer::Buffer, rect: Rect) -> String {
        let mut out = String::new();
        for y in rect.y..rect.bottom() {
            for x in rect.x..rect.right() {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push(' ');
        }
        out.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn dialog_lists_the_four_choices_and_starts_on_read_only() {
        let dialog = TrustDialog::new(Path::new("/work/repo"));
        let (text, buffer) = render(&dialog);
        assert!(text.contains("Trust this directory?"), "{text}");
        assert!(
            text.contains("Only continue if you trust the files in this directory."),
            "{text}"
        );
        assert!(text.contains("/work/repo"), "{text}");
        assert!(text.contains("▌ Read-only"), "{text}");
        assert!(text.contains("can edit files here"), "{text}");
        assert!(text.contains("cannot edit files"), "{text}");
        assert!(!text.contains("AGENTS.md"), "{text}");
        assert!(text.contains("Read-write"), "{text}");
        assert!(text.contains("Exit"), "{text}");
        assert!(!text.contains("▌ Read-write"), "{text}");
        assert!(!text.contains("keeps the sandbox"), "{text}");
        let again = text
            .lines()
            .find(|line| line.contains("Don't ask again"))
            .expect("remember row");
        assert!(again.contains("no"), "{again}");
        assert!(!again.contains("yes"), "{again}");
        let marker = (0..buffer.area.height)
            .flat_map(|y| (0..buffer.area.width).map(move |x| (x, y)))
            .find(|(x, y)| buffer[(*x, *y)].symbol() == "▌")
            .expect("selected marker");
        let theme = TuiTheme::default();
        let expected_selected_bg = theme.bg_color(SemanticColor::SelectionBackground);
        let expected_selected_fg = theme.color(SemanticColor::Assistant);

        let marker_style = buffer[marker].style();
        assert_eq!(marker_style.bg, expected_selected_bg);
        assert_eq!(marker_style.fg, expected_selected_fg);
        assert!(marker_style.add_modifier.contains(Modifier::BOLD));

        let label_style = buffer[(marker.0 + 2, marker.1)].style();
        assert_eq!(label_style.bg, expected_selected_bg);
        assert_eq!(label_style.fg, expected_selected_fg);
        assert!(label_style.add_modifier.contains(Modifier::BOLD));

        let note_cell = &buffer[(marker.0 + 26, marker.1)];
        assert_eq!(note_cell.symbol(), "c");
        let note_style = note_cell.style();
        assert_eq!(note_style.bg, expected_selected_bg);
        assert_eq!(note_style.fg, theme.color(SemanticColor::TextSecondary));
        assert!(!note_style.add_modifier.contains(Modifier::BOLD));

        let unselected_label_style = buffer[(marker.0 + 2, marker.1 - 1)].style();
        assert_eq!(
            unselected_label_style.bg,
            theme.bg_color(SemanticColor::Surface)
        );
        assert_eq!(
            unselected_label_style.fg,
            theme.color(SemanticColor::TextSecondary)
        );
        assert!(!unselected_label_style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn transparent_theme_keeps_selection_bar_and_clear_unselected_rows() {
        let theme = TuiTheme::default().with_transparent_background(true);
        let dialog = TrustDialog::with_theme(Path::new("/work/repo"), theme.clone());
        let (_text, buffer) = render(&dialog);
        let marker = (0..buffer.area.height)
            .flat_map(|y| (0..buffer.area.width).map(move |x| (x, y)))
            .find(|(x, y)| buffer[(*x, *y)].symbol() == "▌")
            .expect("selected marker");

        assert_eq!(
            buffer[marker].style().bg,
            theme.bg_color(SemanticColor::SelectionBackground)
        );
        assert_eq!(
            buffer[marker].style().fg,
            theme.color(SemanticColor::Assistant)
        );
        assert_eq!(
            buffer[(marker.0 + 2, marker.1 - 1)].style().bg,
            Some(Color::Reset)
        );
    }

    #[test]
    fn terminal_preset_keeps_readable_selected_note_fallback() {
        let theme = TuiTheme::from_preset(ThemePreset::Terminal);
        assert_eq!(theme.bg_color(SemanticColor::SelectionBackground), None);
        let expected_fg = theme.color(SemanticColor::Assistant);
        assert_eq!(expected_fg, Some(Color::Reset));
        let dialog = TrustDialog::with_theme(Path::new("/work/repo"), theme.clone());
        let (_text, buffer) = render(&dialog);
        let marker = (0..buffer.area.height)
            .flat_map(|y| (0..buffer.area.width).map(move |x| (x, y)))
            .find(|(x, y)| buffer[(*x, *y)].symbol() == "▌")
            .expect("selected marker");

        let marker_style = buffer[marker].style();
        assert_eq!(marker_style.fg, expected_fg);
        assert_eq!(marker_style.bg, Some(Color::Magenta));
        assert!(marker_style.add_modifier.contains(Modifier::BOLD));

        let note_cell = &buffer[(marker.0 + 26, marker.1)];
        assert_eq!(note_cell.symbol(), "c");
        let note_style = note_cell.style();
        assert_eq!(note_style.fg, expected_fg);
        assert_ne!(note_style.fg, theme.color(SemanticColor::TextSecondary));
        assert_eq!(note_style.bg, Some(Color::Magenta));
        assert!(!note_style.add_modifier.contains(Modifier::BOLD));

        assert_eq!(
            buffer[(marker.0 + 2, marker.1 - 1)].style().bg,
            Some(Color::Reset)
        );
    }

    #[test]
    fn dialog_preserves_vertical_breathing_room_and_click_alignment() {
        let mut dialog = TrustDialog::new(Path::new("/work/repo"));
        let area = Rect::new(0, 0, 80, 24);
        let layout = dialog.layout(area);
        let (text, buffer) = render(&dialog);

        assert_eq!(layout.header.y, layout.region.y + FULL_V_PAD);
        assert_eq!(layout.footer.bottom() + FULL_V_PAD, layout.region.bottom());
        assert_eq!(layout.choices.y - layout.header.bottom(), SECTION_GAP_ROWS);
        assert_eq!(layout.divider.y, layout.choices.bottom() + COMPACT_GAP_ROWS);
        assert_eq!(layout.footer.y, layout.divider.bottom());
        assert!(text.contains("────────"), "{text}");
        assert_eq!(buffer[(layout.footer.x, layout.footer.y)].symbol(), "↑");
        assert_eq!(
            buffer[(layout.footer.right() - 1, layout.footer.y)].symbol(),
            "n"
        );

        assert_eq!(
            dialog.handle_click(
                area,
                ratatui::layout::Position::new(layout.footer.x, layout.footer.y)
            ),
            None
        );
        assert_eq!(
            dialog.handle_click(
                area,
                ratatui::layout::Position::new(layout.choices.x + 2, layout.choices.y)
            ),
            Some(PromptedChoice::Open {
                writable: true,
                remember: false,
            })
        );
    }

    #[test]
    fn footer_hints_fit_without_clipping_on_60_and_61_column_terminals() {
        let dialog = TrustDialog::new(Path::new("/work/repo"));
        for (width, expected_footer_width) in [(60, 52), (61, 53)] {
            let area = Rect::new(0, 0, width, 24);
            let layout = dialog.layout(area);
            assert_eq!(layout.footer.width, expected_footer_width);
            let (_text, buffer) = render_at(&dialog, width, 24);
            assert_eq!(buffer[(layout.footer.x, layout.footer.y)].symbol(), "↑");
            assert_eq!(
                buffer[(layout.footer.right() - 1, layout.footer.y)].symbol(),
                "n"
            );
            assert_eq!(
                rect_words(&buffer, layout.footer),
                "↑ ↓ move Enter confirm Space toggles don't ask again"
            );
        }
    }

    #[test]
    fn enter_on_read_only_does_not_remember_until_the_toggle_is_on() {
        let mut dialog = TrustDialog::new(Path::new("/work/repo"));
        assert_eq!(
            dialog.handle_key(key(KeyCode::Enter)),
            Some(PromptedChoice::Open {
                writable: false,
                remember: false,
            })
        );

        let mut dialog = TrustDialog::new(Path::new("/work/repo"));
        assert_eq!(dialog.handle_key(key(KeyCode::Down)), None);
        assert_eq!(dialog.handle_key(key(KeyCode::Enter)), None);
        assert_eq!(dialog.handle_key(key(KeyCode::Up)), None);
        assert_eq!(
            dialog.handle_key(key(KeyCode::Enter)),
            Some(PromptedChoice::Open {
                writable: false,
                remember: true,
            })
        );
    }

    #[test]
    fn read_write_exit_and_escape_are_explicit() {
        let mut dialog = TrustDialog::new(Path::new("/work/repo"));
        assert_eq!(dialog.handle_key(key(KeyCode::Up)), None);
        assert_eq!(
            dialog.handle_key(key(KeyCode::Enter)),
            Some(PromptedChoice::Open {
                writable: true,
                remember: false,
            })
        );

        let mut dialog = TrustDialog::new(Path::new("/work/repo"));
        assert_eq!(dialog.handle_key(key(KeyCode::Up)), None);
        assert_eq!(dialog.handle_key(key(KeyCode::Up)), None);
        assert_eq!(
            dialog.handle_key(key(KeyCode::Enter)),
            Some(PromptedChoice::Exit)
        );
        assert_eq!(
            TrustDialog::new(Path::new("/work/repo")).handle_key(key(KeyCode::Esc)),
            Some(PromptedChoice::Exit)
        );
    }

    #[test]
    fn narrow_viewports_and_wrapped_paths_preserve_full_warning_and_git_scope() {
        let git_scope = "Git repository root. This choice covers the whole repository.";
        let warning = "Only continue if you trust the files in this directory.";

        let mut git_dialog = TrustDialog::new(Path::new("/work/repo"));
        git_dialog.scope = git_scope.to_owned();

        for (width, height) in [(70, 24), (64, 24), (60, 24), (48, 38), (48, 19)] {
            let area = Rect::new(0, 0, width, height);
            let layout = git_dialog.layout(area);
            let (_text, buffer) = render_at(&git_dialog, width, height);
            let header = rect_words(&buffer, layout.header);
            assert!(
                header.contains("/work/repo"),
                "path clipped at {width}x{height}: {header}"
            );
            assert!(
                header.contains(warning),
                "warning clipped at {width}x{height}: {header}"
            );
            assert!(
                header.contains(git_scope),
                "git scope clipped at {width}x{height}: {header}"
            );
            assert_eq!(
                git_dialog.handle_click(
                    area,
                    ratatui::layout::Position::new(layout.choices.x + 2, layout.choices.y),
                ),
                Some(PromptedChoice::Open {
                    writable: true,
                    remember: false,
                })
            );
        }

        // Multi-word path whose word-wrapped height exceeds `div_ceil(content_width)`
        // and a >3-line path both keep the warning and scope intact on 80x24.
        for path in [
            "/Users/alice/Documents/Client Work Alpha/VeryLongProjectSubdirectoryName/AnotherLongSegment",
            &format!("/work/{}", "segment/".repeat(28)),
        ] {
            let mut dialog = TrustDialog::new(Path::new(path));
            dialog.scope = git_scope.to_owned();
            let area = Rect::new(0, 0, 80, 24);
            let layout = dialog.layout(area);
            let (_text, buffer) = render_at(&dialog, 80, 24);
            let header = rect_words(&buffer, layout.header);
            assert!(
                header.contains(warning),
                "warning clipped for {path:?}: {header}"
            );
            assert!(
                header.contains(git_scope),
                "scope clipped for {path:?}: {header}"
            );
        }
    }

    #[test]
    fn vertical_spacing_degrades_monotonically_as_viewport_shrinks() {
        let dialog = TrustDialog::new(Path::new("/work/repo"));
        let mut prev: Option<(u16, u16, u16, u16, u16)> = None;

        for height in (12..=20).rev() {
            let layout = dialog.layout(Rect::new(0, 0, 80, height));
            let v_pad = layout.header.y - layout.region.y;
            let section_gap = layout.choices.y - layout.header.bottom();
            let footer_gap = if layout.divider.is_empty() {
                layout.footer.y - layout.choices.bottom()
            } else {
                layout.divider.y - layout.choices.bottom()
            };
            let current = (
                layout.region.height,
                v_pad,
                section_gap,
                footer_gap,
                layout.divider.height,
            );
            if let Some(previous) = prev {
                assert!(
                    current.0 <= previous.0
                        && current.1 <= previous.1
                        && current.2 <= previous.2
                        && current.3 <= previous.3
                        && current.4 <= previous.4,
                    "non-monotonic layout transition at height {height}: prev={previous:?}, current={current:?}"
                );
            }
            assert!(
                section_gap >= footer_gap,
                "section gap fell below footer gap at height {height}: {current:?}"
            );
            prev = Some(current);
        }
    }
}
