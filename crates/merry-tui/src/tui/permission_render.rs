//! Elastic bottom Approval Dock renderer, shared lightweight geometry, and pointer hit-testing.

mod content;

use super::{
    layout::{HeightClass, ViewportProfile, WidthClass},
    modal_frame::{modal_selection_style, modal_surface_style},
    overlay_render::{code_surface_style, semantic_style},
    permission_dock::{PermissionDockMode, PermissionDockState},
    state::TuiState,
    text_wrap::truncate_columns,
    theme::SemanticColor,
};
use crate::permission_prompt::{
    PermissionFallbackNotice, PermissionOptionAction, PermissionReviewView,
};
use content::{
    build_command_lines, build_cramped_meta_line, build_meta_lines, build_queue_pills_spans,
    count_command_lines, count_meta_lines,
};
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
};
use unicode_width::UnicodeWidthStr;

const HIDE_BTN: &str = "[↓ Hide]";
const CRAMPED_SCROLL_RESERVE: u16 = 7;

/// Clickable regions inside the dedicated permission approval dock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PermissionDockPointer {
    Expand,
    Option(usize),
    NoteInput,
    Confirm,
    ToggleFullScreen,
    Minimize,
    ScrollCommandUp,
    ScrollCommandDown,
}

struct DockGeometry {
    is_cramped: bool,
    full_btn: Rect,
    hide_btn: Rect,
    pills_row: Option<Rect>,
    meta: Option<Rect>,
    cmd_box: Rect,
    cmd_text: Rect,
    cmd_scroll: Option<(Rect, Rect)>,
    options: Rect,
    divider: Option<Rect>,
    note: Rect,
    confirm: Rect,
    confirm_label: String,
    cmd_total_lines: usize,
    cmd_max_scroll: usize,
}

fn layout_inputs(
    dock: &PermissionDockState,
    width: u16,
    profile: ViewportProfile,
) -> (bool, bool, bool, u16, u16, u16, u16, usize, usize) {
    let view = dock.view();
    let full = dock.mode() == PermissionDockMode::FullScreen;
    let cramped = !full && matches!(profile.height, HeightClass::Cramped);
    let compact = matches!(profile.width, WidthClass::Compact);
    let h_pad = u16::from(width >= 60);
    let inner_w = width.saturating_sub(2 + h_pad * 2).max(1);
    let w = usize::from(inner_w);
    let opt_rows = u16::try_from(view.options.len()).unwrap_or(4).max(1);
    let pills = u16::from(!cramped && view.queue_previews.len() > 1 && width < 84);
    let meta_n = count_meta_lines(view, w, cramped);
    let cmd_n = count_command_lines(
        view,
        if cramped {
            w
        } else {
            w.saturating_sub(2).max(1)
        },
    );
    (
        full, cramped, compact, h_pad, inner_w, opt_rows, pills, meta_n, cmd_n,
    )
}

/// Computes the desired vertical height for the elastic bottom approval dock in `Docked` mode.
pub(crate) fn desired_permission_dock_height(
    dock: &PermissionDockState,
    profile: ViewportProfile,
    total_height: u16,
) -> u16 {
    let (_, cramped, compact, _, _, opt_rows, pills, meta_n, cmd_n) =
        layout_inputs(dock, profile.spine.width, profile);
    if cramped {
        // Strict Cramped budget (<= 10 rows on 48x19): top 1 + meta <=1 + borderless cmd <=2
        // + options <=4 + divider 0 + merged note/confirm 1 + bottom 1 <= 10 rows.
        let desired =
            3 + u16::from(meta_n > 0) + u16::try_from(cmd_n.clamp(1, 2)).unwrap_or(2) + opt_rows;
        return desired
            .min(10u16.min(total_height.saturating_sub(5).max(4)))
            .max(1);
    }
    let fixed = 3 + pills + opt_rows + if compact { 2 } else { 1 };
    let max_dock = ((u32::from(total_height) * 60).div_ceil(100) as u16)
        .min(total_height.saturating_sub(6))
        .max(fixed.saturating_add(3).min(total_height.saturating_sub(2)));
    let desired = fixed
        .saturating_add(u16::try_from(meta_n).unwrap_or(u16::MAX))
        .saturating_add(u16::try_from(cmd_n.max(1) + 2).unwrap_or(u16::MAX));
    desired.min(max_dock).max(1)
}

pub(crate) fn render_permission_dock(
    frame: &mut Frame<'_>,
    state: &TuiState,
    dock: &PermissionDockState,
    area: Rect,
) {
    if area.is_empty() {
        return;
    }
    if dock.mode() == PermissionDockMode::MinimizedPeek {
        render_minimized_peek(frame, state, dock, area);
        return;
    }
    let profile = ViewportProfile::for_area(frame.area());
    let geo = dock_geometry(dock, area, profile);
    let view = dock.view();
    let slot = risk_slot(is_elevated_risk(view));
    let bg = modal_surface_style(state);

    frame.render_widget(Clear, area);
    frame.render_widget(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Thick)
            .border_style(bold_style(state, slot, Style::default()))
            .style(bg),
        area,
    );
    render_top_bar(frame, state, dock, area, &geo, slot, bg);
    if let Some(r) = geo.pills_row {
        let spans = build_queue_pills_spans(state, &view.queue_previews, usize::from(r.width));
        frame.render_widget(Paragraph::new(Line::from(spans)).style(bg), r);
    }
    if let Some(r) = geo.meta {
        let lines = if geo.is_cramped {
            build_cramped_meta_line(state, view, usize::from(r.width))
                .into_iter()
                .collect()
        } else {
            build_meta_lines(state, view, usize::from(r.width))
        };
        frame.render_widget(Paragraph::new(lines).style(bg), r);
    }
    dock.set_command_max_scroll(geo.cmd_max_scroll);
    let cmd_lines = build_command_lines(state, view, usize::from(geo.cmd_text.width));
    render_command_section(frame, state, dock, &geo, cmd_lines, bg);
    render_options(frame, state, dock, geo.options, bg);
    if let Some(r) = geo.divider {
        render_span(
            frame,
            r,
            "─".repeat(usize::from(r.width)),
            semantic_style(state, SemanticColor::Border).patch(bg),
        );
    }
    render_note_and_confirm(frame, state, dock, &geo, bg);
}

pub(crate) fn permission_dock_pointer(
    profile: ViewportProfile,
    area: Rect,
    dock: &PermissionDockState,
    pos: Position,
) -> Option<PermissionDockPointer> {
    if !area.contains(pos) {
        return None;
    }
    if dock.mode() == PermissionDockMode::MinimizedPeek {
        return Some(PermissionDockPointer::Expand);
    }
    let geo = dock_geometry(dock, area, profile);
    let hits = [
        (geo.full_btn, PermissionDockPointer::ToggleFullScreen),
        (geo.hide_btn, PermissionDockPointer::Minimize),
    ];
    if let Some((_, ptr)) = hits.into_iter().find(|(r, _)| r.contains(pos)) {
        return Some(ptr);
    }
    if let Some((up, down)) = geo.cmd_scroll {
        if up.contains(pos) {
            return Some(PermissionDockPointer::ScrollCommandUp);
        }
        if down.contains(pos) {
            return Some(PermissionDockPointer::ScrollCommandDown);
        }
    }
    if geo.options.contains(pos) {
        let row = usize::from(pos.y.saturating_sub(geo.options.y));
        if row < dock.view().options.len() {
            return Some(PermissionDockPointer::Option(row));
        }
    }
    if geo.confirm.contains(pos) {
        return Some(PermissionDockPointer::Confirm);
    }
    geo.note
        .contains(pos)
        .then_some(PermissionDockPointer::NoteInput)
}

fn queue_count_suffix(total: usize) -> String {
    if total > 1 {
        format!(" (1/{total})")
    } else {
        String::new()
    }
}

fn render_minimized_peek(
    frame: &mut Frame<'_>,
    state: &TuiState,
    dock: &PermissionDockState,
    area: Rect,
) {
    let view = dock.view();
    let bg = chip_bg(state, modal_surface_style(state));
    let badge = state.primary_brand_badge().trim();
    let count = queue_count_suffix(view.queue_total);
    let full = format!("{badge} ▲ Permission pending{count} · Click or Enter to review");
    let w = usize::from(area.width);
    let text = if UnicodeWidthStr::width(full.as_str()) <= w.saturating_sub(2) {
        full
    } else {
        format!("{badge} ▲ Permission{count} · Enter to review")
    };
    let style = bold_style(state, risk_slot(is_elevated_risk(view)), bg);
    render_span(
        frame,
        area,
        format!(" {}", truncate_columns(&text, w.saturating_sub(1).max(1))),
        style,
    );
}

fn dock_geometry(dock: &PermissionDockState, area: Rect, profile: ViewportProfile) -> DockGeometry {
    let (full, cramped, compact, h_pad, inner_w, opt_rows, pills_rows, meta_n, mut cmd_n) =
        layout_inputs(dock, area.width, profile);
    let inner_x = area.x + 1 + h_pad;
    let inner_h = area.height.saturating_sub(2);
    let inner_bottom = area.bottom().saturating_sub(1);

    let hide_w = u16::try_from(UnicodeWidthStr::width(HIDE_BTN)).unwrap_or(8);
    let hide_x = area.right().saturating_sub(2 + hide_w).max(area.x);
    let full_x = hide_x.saturating_sub(7).max(area.x);
    let hide_btn = Rect::new(
        hide_x,
        area.y,
        hide_w.min(area.right().saturating_sub(hide_x)),
        1,
    );
    let full_btn = Rect::new(full_x, area.y, 6u16.min(hide_x.saturating_sub(full_x)), 1);

    let stacked = !cramped && compact && inner_h >= opt_rows + 2;
    let nc_rows: u16 = if stacked { 2 } else { 1 };
    let div_rows = u16::from(!cramped && inner_h >= opt_rows + nc_rows + 4);
    let upper = inner_h.saturating_sub(opt_rows + div_rows + nc_rows + pills_rows);

    let (meta_h, cmd_box_h) = if cramped {
        let mh = u16::from(meta_n > 0).min(upper.saturating_sub(1));
        (mh, upper.saturating_sub(mh).min(2))
    } else {
        let min_cmd = 3u16.min(upper);
        let mh = u16::try_from(meta_n)
            .unwrap_or(u16::MAX)
            .min(upper.saturating_sub(min_cmd));
        let cb = upper.saturating_sub(mh);
        let want = u16::try_from(cmd_n.max(1) + 2).unwrap_or(u16::MAX);
        (mh, if full { cb } else { want.min(cb).max(min_cmd) })
    };

    let mut y = area.y + 1;
    let mut take = |h: u16| -> Option<Rect> {
        let c = h.min(inner_bottom.saturating_sub(y));
        (c > 0).then(|| {
            let r = Rect::new(inner_x, y, inner_w, c);
            y += c;
            r
        })
    };
    let pills_row = take(pills_rows);
    let mut meta = take(meta_h);
    let cmd_box = take(cmd_box_h).unwrap_or_else(|| Rect::new(inner_x, y, inner_w, 0));
    let mut cmd_text = if cramped || cmd_box.height < 3 {
        cmd_box
    } else {
        Rect::new(
            cmd_box.x + 1,
            cmd_box.y + 1,
            cmd_box.width.saturating_sub(2).max(1),
            cmd_box.height - 2,
        )
    };

    let vis = usize::from(cmd_text.height);
    let mut max_scroll = if vis == 0 {
        0
    } else {
        cmd_n.saturating_sub(vis)
    };
    let cmd_scroll = (max_scroll > 0 && inner_w >= 14).then(|| {
        let btn_y = if cramped {
            if let Some(m) = meta.as_mut() {
                m.width = m.width.saturating_sub(CRAMPED_SCROLL_RESERVE).max(1);
                m.y
            } else {
                cmd_text.width = cmd_text.width.saturating_sub(CRAMPED_SCROLL_RESERVE).max(1);
                cmd_n = count_command_lines(dock.view(), usize::from(cmd_text.width));
                max_scroll = cmd_n.saturating_sub(vis);
                cmd_box.y
            }
        } else {
            cmd_box.y
        };
        let right = if cramped {
            inner_x + inner_w
        } else {
            cmd_box.right().saturating_sub(2)
        };
        let dx = right.saturating_sub(3);
        let ux = dx.saturating_sub(if cramped { 3 } else { 4 });
        (Rect::new(ux, btn_y, 3, 1), Rect::new(dx, btn_y, 3, 1))
    });

    let options = Rect::new(
        inner_x,
        y,
        inner_w,
        opt_rows.min(inner_bottom.saturating_sub(y + nc_rows)),
    );
    y += options.height;
    let divider = (div_rows > 0 && y + nc_rows < inner_bottom).then(|| {
        let r = Rect::new(inner_x, y, inner_w, 1);
        y += 1;
        r
    });

    let confirm_label = confirm_button_label(dock, inner_w, stacked);
    let (note, confirm) = if y >= inner_bottom {
        (Rect::default(), Rect::default())
    } else if stacked && y + 1 < inner_bottom {
        (
            Rect::new(inner_x, y, inner_w, 1),
            Rect::new(inner_x, y + 1, inner_w, 1),
        )
    } else {
        let bw = u16::try_from(UnicodeWidthStr::width(confirm_label.as_str()))
            .unwrap_or(14)
            .min(inner_w);
        let cx = inner_x + inner_w.saturating_sub(bw);
        (
            Rect::new(inner_x, y, cx.saturating_sub(inner_x).saturating_sub(1), 1),
            Rect::new(cx, y, bw, 1),
        )
    };

    DockGeometry {
        is_cramped: cramped,
        full_btn,
        hide_btn,
        pills_row,
        meta,
        cmd_box,
        cmd_text,
        cmd_scroll,
        options,
        divider,
        note,
        confirm,
        confirm_label,
        cmd_total_lines: cmd_n,
        cmd_max_scroll: max_scroll,
    }
}

fn render_top_bar(
    frame: &mut Frame<'_>,
    state: &TuiState,
    dock: &PermissionDockState,
    area: Rect,
    geo: &DockGeometry,
    slot: SemanticColor,
    bg: Style,
) {
    let view = dock.view();
    let badge = state.primary_brand_badge().trim();
    let count = queue_count_suffix(view.queue_total);
    let left_x = area.x + 2;
    let left_max = usize::from(geo.full_btn.x.saturating_sub(left_x).saturating_sub(1));

    let prefix_w = 4 + UnicodeWidthStr::width(badge);
    let pills = (!geo.is_cramped && geo.pills_row.is_none() && view.queue_previews.len() > 1)
        .then(|| left_max.saturating_sub(prefix_w + 18))
        .filter(|&b| b >= 12)
        .map(|b| build_queue_pills_spans(state, &view.queue_previews, b))
        .filter(|s| !s.is_empty());
    let pills_w: usize = pills.as_ref().map_or(0, |s| {
        s.iter()
            .map(|sp| UnicodeWidthStr::width(sp.content.as_ref()))
            .sum::<usize>()
            + 3
    });
    let title = truncate_columns(
        &format!("{}{count}", view.title),
        left_max.saturating_sub(prefix_w + pills_w + 1),
    );
    let mut spans = vec![
        Span::styled(" ", bg),
        Span::styled(badge, bold_style(state, SemanticColor::Status, bg)),
        Span::styled(" ▲ ", bold_style(state, slot, bg)),
        Span::styled(title, bold_style(state, slot, bg)),
    ];
    if let Some(p) = pills {
        spans.push(Span::styled(" ━ ", semantic_style(state, slot).patch(bg)));
        spans.extend(p);
    }
    spans.push(Span::styled(" ", bg));
    if left_max > 0 {
        frame.render_widget(
            Paragraph::new(Line::from(spans)),
            Rect::new(left_x, area.y, left_max as u16, 1),
        );
    }
    let btn_style = bold_style(state, SemanticColor::Focus, chip_bg(state, bg));
    let full = if dock.mode() == PermissionDockMode::FullScreen {
        "[Dock]"
    } else {
        "[Full]"
    };
    render_span(frame, geo.full_btn, full, btn_style);
    render_span(frame, geo.hide_btn, HIDE_BTN, btn_style);
}

fn render_command_section(
    frame: &mut Frame<'_>,
    state: &TuiState,
    dock: &PermissionDockState,
    geo: &DockGeometry,
    cmd_lines: Vec<Line<'static>>,
    bg: Style,
) {
    if geo.cmd_box.is_empty() {
        return;
    }
    let view = dock.view();
    let scroll = dock.command_scroll().min(geo.cmd_max_scroll);
    let cmd_bg = code_surface_style(state);

    if geo.is_cramped || geo.cmd_box.height < 3 {
        frame.render_widget(Block::default().style(cmd_bg), geo.cmd_box);
    } else {
        let heading = if view.is_file_action {
            "TARGET"
        } else {
            "COMMAND"
        };
        let total = geo.cmd_total_lines.max(1);
        let vis = usize::from(geo.cmd_text.height).max(1);
        let range = if geo.cmd_max_scroll > 0 {
            format!(" ({}-{}/{total})", scroll + 1, (scroll + vis).min(total))
        } else {
            String::new()
        };
        let cwd = if !view.is_file_action && view.plain_body.is_none() {
            format!(" · cwd {}", view.cwd)
        } else {
            String::new()
        };
        let budget = usize::from(geo.cmd_box.width).saturating_sub(if geo.cmd_max_scroll > 0 {
            14
        } else {
            4
        });
        let title = truncate_columns(&format!(" {heading}{range}{cwd} "), budget);
        frame.render_widget(
            Block::default()
                .title(Line::from(Span::styled(
                    title,
                    bold_style(state, SemanticColor::Muted, bg),
                )))
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(semantic_style(state, SemanticColor::Border))
                .style(cmd_bg),
            geo.cmd_box,
        );
    }
    if !geo.cmd_text.is_empty() {
        frame.render_widget(
            Paragraph::new(cmd_lines)
                .style(cmd_bg)
                .scroll((u16::try_from(scroll).unwrap_or(u16::MAX), 0)),
            geo.cmd_text,
        );
    }
    if let Some((up, down)) = geo.cmd_scroll {
        let style = bold_style(state, SemanticColor::Focus, bg);
        render_span(frame, up, "[▲]", style);
        render_span(frame, down, "[▼]", style);
    }
}

fn render_options(
    frame: &mut Frame<'_>,
    state: &TuiState,
    dock: &PermissionDockState,
    rect: Rect,
    bg: Style,
) {
    if rect.is_empty() {
        return;
    }
    let (sel, width, nf) = (
        dock.selected_option(),
        usize::from(rect.width),
        dock.is_note_focused(),
    );
    let lines: Vec<Line<'static>> = dock
        .view()
        .options
        .iter()
        .enumerate()
        .map(|(i, opt)| {
            let is_sel = i == sel;
            let base = if is_sel && !nf {
                modal_selection_style(state, true)
            } else {
                bg
            };
            let accent = if opt.action == PermissionOptionAction::Deny {
                SemanticColor::Error
            } else {
                SemanticColor::Success
            };
            let l_style = if is_sel {
                bold_style(state, accent, base)
            } else {
                base.patch(semantic_style(state, SemanticColor::Assistant))
            };
            let label = truncate_columns(
                &format!(
                    "{}{}. {}",
                    if is_sel { "▌ " } else { "  " },
                    i + 1,
                    opt.label
                ),
                width,
            );
            let lw = UnicodeWidthStr::width(label.as_str());
            let mut spans = vec![Span::styled(label, l_style)];
            if width >= 48 && width > lw + 4 && !opt.scope_hint.is_empty() {
                let hint = truncate_columns(&opt.scope_hint, width.saturating_sub(lw + 2));
                let pad = width.saturating_sub(lw + UnicodeWidthStr::width(hint.as_str()));
                spans.push(Span::styled(" ".repeat(pad.max(2)), base));
                spans.push(Span::styled(
                    hint,
                    base.patch(semantic_style(state, SemanticColor::Muted)),
                ));
            } else if width > lw {
                spans.push(Span::styled(" ".repeat(width - lw), base));
            }
            Line::from(spans)
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), rect);
}

fn render_note_and_confirm(
    frame: &mut Frame<'_>,
    state: &TuiState,
    dock: &PermissionDockState,
    geo: &DockGeometry,
    bg: Style,
) {
    let focused = dock.is_note_focused();
    let prefix = if geo.note.width >= 34 {
        "Note (Tab/n): "
    } else {
        "Note: "
    };
    let pw = UnicodeWidthStr::width(prefix);
    let iw = usize::from(geo.note.width).saturating_sub(pw).max(1);
    let (val_span, cursor_col) = if focused || !dock.note_text().is_empty() {
        let (visible, col) = dock.note_viewport(iw);
        (
            Span::styled(
                visible,
                semantic_style(state, SemanticColor::Assistant).patch(bg),
            ),
            Some(col),
        )
    } else {
        let ph = truncate_columns(dock.view().note_placeholder(dock.selected_action()), iw);
        (
            Span::styled(
                ph,
                semantic_style(state, SemanticColor::Muted)
                    .add_modifier(Modifier::DIM)
                    .patch(bg),
            ),
            None,
        )
    };
    if !geo.note.is_empty() {
        let slot = if focused {
            SemanticColor::Focus
        } else {
            SemanticColor::Muted
        };
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(prefix, bold_style(state, slot, bg)),
                val_span,
            ]))
            .style(bg),
            geo.note,
        );
    }
    if !geo.confirm.is_empty() {
        let slot = if dock.is_submitting() {
            SemanticColor::Muted
        } else if dock.selected_action() == PermissionOptionAction::Deny {
            SemanticColor::Error
        } else {
            SemanticColor::Success
        };
        let (cw, lw) = (
            usize::from(geo.confirm.width),
            UnicodeWidthStr::width(geo.confirm_label.as_str()),
        );
        let label = if cw > lw {
            let l = (cw - lw) / 2;
            format!(
                "{}{}{}",
                " ".repeat(l),
                geo.confirm_label,
                " ".repeat(cw - lw - l)
            )
        } else {
            truncate_columns(&geo.confirm_label, cw)
        };
        render_span(
            frame,
            geo.confirm,
            label,
            bold_style(state, slot, chip_bg(state, bg)),
        );
    }
    if focused
        && state.overlay().is_none()
        && !geo.note.is_empty()
        && let Some(col) = cursor_col
    {
        let cx = (geo.note.x + u16::try_from(pw + col).unwrap_or(0))
            .min(geo.note.right().saturating_sub(1));
        frame.set_cursor_position(Position::new(cx, geo.note.y));
    }
}

fn confirm_button_label(dock: &PermissionDockState, inner_w: u16, stacked: bool) -> String {
    if dock.is_submitting() {
        return "[ Submitting… ]".to_owned();
    }
    let short = match dock.selected_action() {
        PermissionOptionAction::AllowOnce => "Allow once",
        PermissionOptionAction::AllowSession => "Allow session",
        PermissionOptionAction::AllowWorkspace => "Allow workspace",
        PermissionOptionAction::Deny => "Deny",
    };
    let full = format!("[ Confirm: {short} ↵ ]");
    if stacked || usize::from(inner_w) >= UnicodeWidthStr::width(full.as_str()) + 18 {
        full
    } else {
        "[ Confirm ↵ ]".to_owned()
    }
}

fn render_span(frame: &mut Frame<'_>, rect: Rect, text: impl Into<String>, style: Style) {
    if !rect.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(text.into(), style))).style(style),
            rect,
        );
    }
}

fn bold_style(state: &TuiState, slot: SemanticColor, base: Style) -> Style {
    base.patch(semantic_style(state, slot))
        .add_modifier(Modifier::BOLD)
}

fn chip_bg(state: &TuiState, fallback: Style) -> Style {
    state
        .theme()
        .bg_color(SemanticColor::ChipBackground)
        .map_or(fallback, |bg| Style::default().bg(bg))
}

const fn is_elevated_risk(view: &PermissionReviewView) -> bool {
    view.is_critical()
        || view.is_high_risk
        || matches!(
            view.fallback,
            Some(PermissionFallbackNotice::ModelDenied { .. })
        )
}

const fn risk_slot(high_risk: bool) -> SemanticColor {
    if high_risk {
        SemanticColor::Risk
    } else {
        SemanticColor::BorderFocus
    }
}
