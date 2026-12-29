//! Empty-session startup banner with theme-adaptive Braille bow mark.

use crate::tui::{
    click_target::truncate_columns,
    state::TuiState,
    status::format_workspace_path,
    text_wrap::semantic_style,
    theme::{SemanticColor, TuiTheme, blend_color},
};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};
use unicode_width::UnicodeWidthStr;

const BOW_WIDTH: usize = 18;
const BOW_GAP: &str = "    ";
const BOW_LINES: [&str; 7] = [
    "⠀⠀⢀⣀⣀⡀⠀⠀⠀⠀⠀⠀⢀⣀⣀⡀⠀⠀",
    "⠀⡜⠁⠀⠀⠈⠑⡄⣀⣀⢠⠊⠁⠀⠀⠈⢣⠀",
    "⠀⢇⠀⠊⠉⠉⠲⢸⠀⠀⡇⠖⠉⠉⠑⠀⡸⠀",
    "⠀⠈⠒⠤⠤⢤⡶⢋⠖⠲⡙⢶⡤⠤⠤⠒⠁⠀",
    "⠀⠀⠀⠀⡰⠋⠀⡌⠀⠀⢡⠀⠙⢆⠀⠀⠀⠀",
    "⠀⠀⣠⡪⡀⠀⡸⠀⠀⠀⠀⢇⠀⢀⢕⣄⠀⠀",
    "⠀⠜⠁⠀⠈⠢⠁⠀⠀⠀⠀⠈⠔⠁⠀⠈⠣⠀",
];

pub(super) fn render_welcome_banner(frame: &mut Frame<'_>, state: &TuiState, area: Rect) {
    if area.is_empty() {
        return;
    }
    let divider = Line::from(Span::styled(
        "─".repeat(usize::from(area.width)),
        semantic_style(state, SemanticColor::Border),
    ));
    let mut lines = if area.width >= 48 && area.height >= 9 {
        let mut out = full_banner_lines(state, area.width);
        out.push(Line::default());
        out.push(divider);
        out
    } else {
        let mut out: Vec<Line<'static>> = build_info_lines(state, usize::from(area.width))
            .into_iter()
            .map(Line::from)
            .collect();
        let height = usize::from(area.height);
        if area.height > 4 && out.len() < height {
            if out.len() + 2 <= height {
                out.push(Line::default());
            }
            out.push(divider);
        }
        out
    };
    lines.extend(crate::tui::tips::render::welcome_tip_lines(
        state,
        area.width,
        area.height,
        lines.len(),
    ));
    frame.render_widget(Paragraph::new(lines), area);
}

fn full_banner_lines(state: &TuiState, width: u16) -> Vec<Line<'static>> {
    let info = build_info_lines(
        state,
        usize::from(width).saturating_sub(BOW_WIDTH + BOW_GAP.len()),
    );
    let theme = state.theme();
    let stops = gradient_stops(theme);
    let is_light_rgb = |c| matches!(c, Some(Color::Rgb(r, g, b)) if u16::from(r) * 3 + u16::from(g) * 6 + u16::from(b) >= 1280);
    let light_bg = match theme.color(SemanticColor::Background) {
        Some(c @ Color::Rgb(..)) => is_light_rgb(Some(c)),
        _ => matches!(
            theme.color(SemanticColor::Assistant),
            Some(c @ Color::Rgb(..)) if !is_light_rgb(Some(c))
        ),
    };
    let knot = if light_bg {
        let target = theme
            .bg_color(SemanticColor::Background)
            .unwrap_or(Color::Rgb(255, 255, 255));
        Some((target, 0.35))
    } else {
        theme.color(SemanticColor::Assistant).map(|c| (c, 0.45))
    };
    BOW_LINES
        .iter()
        .enumerate()
        .map(|(row, art_row)| {
            let mut spans: Vec<Span<'static>> = art_row
                .chars()
                .enumerate()
                .map(|(col, ch)| {
                    if ch == '\u{2800}' {
                        return Span::raw("\u{2800}");
                    }
                    let fg = bow_cell_color(col, row, stops, knot);
                    Span::styled(ch.to_string(), Style::default().fg(fg))
                })
                .collect();
            if let Some(info_spans) = row.checked_sub(2).and_then(|i| info.get(i)) {
                spans.push(Span::raw(BOW_GAP));
                spans.extend(info_spans.iter().cloned());
            }
            Line::from(spans)
        })
        .collect()
}

fn build_info_lines(state: &TuiState, max_width: usize) -> Vec<Vec<Span<'static>>> {
    let model = match state.reasoning_effort_label().filter(|s| !s.is_empty()) {
        Some(effort) => format!("{} ({effort})", state.model_label()),
        None => state.model_label().to_owned(),
    };
    let workspace = format_workspace_path(state.workspace_root(), state.home_dir(), max_width);
    let title = truncate_columns(concat!("Merry v", env!("CARGO_PKG_VERSION")), max_width);
    let title_style = semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD);
    let secondary = semantic_style(state, SemanticColor::TextSecondary);
    let muted = semantic_style(state, SemanticColor::Muted);
    let mut rows = vec![
        vec![Span::styled(title, title_style)],
        vec![Span::styled(truncate_columns(&model, max_width), secondary)],
        vec![Span::styled(workspace, muted)],
    ];
    if let Some(version) = state.available_update() {
        let badge = format!("↑ {version}");
        let warn = semantic_style(state, SemanticColor::Warning);
        let notice = if let Some(suffix) = [" available · merry update", " · merry update"]
            .into_iter()
            .find(|suffix| badge.width() + suffix.width() <= max_width)
        {
            vec![Span::styled(badge, warn), Span::styled(suffix, muted)]
        } else {
            vec![Span::styled(truncate_columns(&badge, max_width), warn)]
        };
        rows.push(notice);
    }
    rows
}

fn gradient_stops(theme: &TuiTheme) -> [Color; 3] {
    let heading = theme.color(SemanticColor::Heading).unwrap_or(Color::Reset);
    let focus = theme.color(SemanticColor::Focus).unwrap_or(heading);
    let link = theme.color(SemanticColor::Link).unwrap_or(focus);
    let keyword = theme.color(SemanticColor::ToolKeyword).unwrap_or(link);
    if heading == focus {
        [heading, link, keyword]
    } else if focus == link {
        [heading, focus, keyword]
    } else {
        [heading, focus, link]
    }
}

fn bow_cell_color(col: usize, row: usize, stops: [Color; 3], knot: Option<(Color, f32)>) -> Color {
    let (cols, rows) = ((BOW_WIDTH - 1) as f32, (BOW_LINES.len() - 1) as f32);
    let diag = (col as f32 / cols) * 0.40 + (row as f32 / rows) * 0.60;
    let (from, to, t) = if diag <= 0.52 {
        (stops[0], stops[1], diag / 0.52)
    } else {
        (stops[1], stops[2], (diag - 0.52) / 0.48)
    };
    let base = match (from, to) {
        (Color::Rgb(..), Color::Rgb(..)) => blend_color(from, to, t),
        _ if t >= 0.5 => to,
        _ => from,
    };
    let dx = (col as f32 - cols / 2.0).abs() / (BOW_WIDTH as f32 / 2.0);
    let dy = (row as f32 - rows * 0.36).abs() / (rows * 0.36);
    if dx < 0.19
        && dy < 0.45
        && let (Color::Rgb(..), Some((target @ Color::Rgb(..), weight))) = (base, knot)
    {
        return blend_color(base, target, weight);
    }
    base
}
