//! Responsive 3-breakpoint layout geometry for the Session Picker
//! (Desktop Wide, iPad Stacked, and iPhone Compact).

use crate::tui::session_picker::{
    model::{SessionOriginFilter, SessionPickerPointer},
    state::{PickerMode, SessionPickerOverlay},
};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use unicode_width::UnicodeWidthStr;

const MAX_PICKER_WIDTH: u16 = 148;
const MAX_PICKER_HEIGHT: u16 = 44;
const WIDE_MIN_WIDTH: u16 = 92;
const STACKED_MIN_WIDTH: u16 = 64;
const STACKED_MIN_HEIGHT: u16 = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LayoutMode {
    /// Desktop wide (`area.width >= 92`): side-by-side Master-Detail.
    Wide,
    /// iPad / split-screen (`64 <= area.width < 92 && area.height >= 24`): Top List + Bottom Detail.
    Stacked,
    /// iPhone / narrow (`area.width < 64` or short medium): full-bleed List ↔ Detail toggle.
    Compact,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FooterChipTone {
    Primary,
    Normal,
    Destructive,
}

#[derive(Debug, Clone)]
pub(super) struct FooterChipSpec {
    pub(super) label: &'static str,
    pub(super) pointer: SessionPickerPointer,
    pub(super) tone: FooterChipTone,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct RenameButtonRects {
    pub(super) save: Rect,
    pub(super) reset: Rect,
    pub(super) cancel: Rect,
    pub(super) compact: bool,
}

#[derive(Debug, Clone)]
pub(super) struct PickerLayout {
    pub(super) mode: LayoutMode,
    pub(super) compact_detail: bool,
    pub(super) region: Rect,
    pub(super) inner: Rect,
    pub(super) close_button: Option<Rect>,
    pub(super) back_button: Option<Rect>,
    pub(super) top_bar: Rect,
    pub(super) top_divider: Rect,
    pub(super) list_pane: Rect,
    pub(super) mid_divider: Rect,
    pub(super) detail_pane: Rect,
    pub(super) footer_divider: Rect,
    pub(super) footer: Rect,
    pub(super) clear_search_button: Option<Rect>,
    pub(super) scope_chip: Option<Rect>,
    pub(super) origin_chip: Option<Rect>,
    pub(super) detail_chip: Option<Rect>,
    pub(super) rename_buttons: Option<RenameButtonRects>,
    pub(super) footer_chips: Vec<(FooterChipSpec, Rect)>,
    pub(super) footer_feedback_inline: bool,
}

pub(super) fn format_count_label(picker: &SessionPickerOverlay) -> String {
    let visible = picker.visible_sessions().len();
    let total = picker.scoped_total_count();
    if visible == total {
        total.to_string()
    } else {
        format!("{visible}/{total}")
    }
}

pub(super) fn compute_layout(area: Rect, picker: &SessionPickerOverlay) -> PickerLayout {
    let mode = select_layout_mode(area);
    let compact_detail = mode == LayoutMode::Compact
        && picker.is_compact_detail_open()
        && picker.selected_entry().is_some();
    let (region, h_pad) = compute_region(area, mode);
    let v_pad: u16 = 1;
    let inner = Rect::new(
        region.x.saturating_add(h_pad),
        region.y.saturating_add(v_pad),
        region.width.saturating_sub(h_pad.saturating_mul(2)),
        region.height.saturating_sub(v_pad.saturating_mul(2)),
    );
    let close_button = (region.width >= 16 && region.height >= 3)
        .then(|| Rect::new(region.right().saturating_sub(5), region.y, 3, 1));
    let back_button = (compact_detail && region.width >= 16 && region.height >= 3)
        .then(|| Rect::new(region.x.saturating_add(1), region.y, 8, 1));

    if inner.width == 0 || inner.height == 0 {
        return PickerLayout {
            mode,
            compact_detail,
            region,
            inner,
            close_button,
            back_button,
            top_bar: Rect::default(),
            top_divider: Rect::default(),
            list_pane: Rect::default(),
            mid_divider: Rect::default(),
            detail_pane: Rect::default(),
            footer_divider: Rect::default(),
            footer: Rect::default(),
            clear_search_button: None,
            scope_chip: None,
            origin_chip: None,
            detail_chip: None,
            rename_buttons: None,
            footer_chips: Vec::new(),
            footer_feedback_inline: false,
        };
    }

    let is_rename = matches!(picker.mode(), PickerMode::Rename { .. });
    let top_height: u16 = if is_rename {
        3
    } else if compact_detail {
        0
    } else if mode == LayoutMode::Compact {
        2
    } else {
        1
    };
    let has_top_divider = top_height > 0 && inner.height >= top_height + 4;
    let has_footer_divider = inner.height >= top_height + 4;
    let footer_h: u16 = 1;

    let [top_bar, top_divider, body, footer_divider, footer] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(top_height),
            Constraint::Length(u16::from(has_top_divider)),
            Constraint::Min(1),
            Constraint::Length(u16::from(has_footer_divider)),
            Constraint::Length(footer_h),
        ])
        .areas(inner);

    let (list_pane, mid_divider, detail_pane) = match mode {
        LayoutMode::Wide => {
            let max_left = u32::from(body.width.saturating_sub(34)).clamp(34, 58);
            let left_width = ((u32::from(body.width) * 44) / 100).clamp(34, max_left) as u16;
            let [left, gap, right] = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Length(left_width),
                    Constraint::Length(3),
                    Constraint::Min(1),
                ])
                .areas(body);
            let divider = Rect::new(gap.x + 1, gap.y, 1, gap.height);
            (left, divider, right)
        }
        LayoutMode::Stacked => {
            let list_h = ((u32::from(body.height) * 56) / 100)
                .max(6)
                .min(u32::from(body.height.saturating_sub(7)).max(4))
                as u16;
            let [top, div, bottom] = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(list_h),
                    Constraint::Length(1),
                    Constraint::Min(1),
                ])
                .areas(body);
            (top, div, bottom)
        }
        LayoutMode::Compact => {
            if compact_detail {
                (Rect::default(), Rect::default(), body)
            } else {
                (body, Rect::default(), Rect::default())
            }
        }
    };

    let rename_buttons = if is_rename {
        compute_rename_buttons(top_bar)
    } else {
        None
    };
    let (clear_search_button, scope_chip, origin_chip, detail_chip) = if is_rename || compact_detail
    {
        (None, None, None, None)
    } else {
        compute_top_controls(top_bar, mode, picker)
    };
    let (footer_chips, footer_feedback_inline) =
        compute_footer_layout(footer, mode, compact_detail, picker);

    PickerLayout {
        mode,
        compact_detail,
        region,
        inner,
        close_button,
        back_button,
        top_bar,
        top_divider,
        list_pane,
        mid_divider,
        detail_pane,
        footer_divider,
        footer,
        clear_search_button,
        scope_chip,
        origin_chip,
        detail_chip,
        rename_buttons,
        footer_chips,
        footer_feedback_inline,
    }
}

fn select_layout_mode(area: Rect) -> LayoutMode {
    if area.width >= WIDE_MIN_WIDTH {
        LayoutMode::Wide
    } else if area.width >= STACKED_MIN_WIDTH && area.height >= STACKED_MIN_HEIGHT {
        LayoutMode::Stacked
    } else {
        LayoutMode::Compact
    }
}

fn compute_region(area: Rect, mode: LayoutMode) -> (Rect, u16) {
    match mode {
        LayoutMode::Compact => (area, 1),
        LayoutMode::Stacked => {
            let width = area.width.saturating_sub(2).clamp(1, MAX_PICKER_WIDTH);
            let height = area.height.saturating_sub(2).clamp(1, MAX_PICKER_HEIGHT);
            let region = Rect::new(
                area.x + area.width.saturating_sub(width) / 2,
                area.y + area.height.saturating_sub(height) / 2,
                width,
                height,
            );
            (region, 2)
        }
        LayoutMode::Wide => {
            let max_avail_w = area.width.saturating_sub(4).max(1);
            let scaled_w = ((u32::from(area.width) * 90) / 100) as u16;
            let width = scaled_w
                .max(max_avail_w.min(96))
                .min(max_avail_w)
                .clamp(1, MAX_PICKER_WIDTH);
            let max_avail_h = area.height.saturating_sub(2).max(1);
            let scaled_h = ((u32::from(area.height) * 88) / 100) as u16;
            let height = scaled_h
                .max(max_avail_h.min(30))
                .min(max_avail_h)
                .clamp(1, MAX_PICKER_HEIGHT);
            let region = Rect::new(
                area.x + area.width.saturating_sub(width) / 2,
                area.y + area.height.saturating_sub(height) / 2,
                width,
                height,
            );
            (region, 3)
        }
    }
}

fn show_origin_chip(picker: &SessionPickerOverlay) -> bool {
    picker.has_headless_sessions() || picker.origin() != SessionOriginFilter::All
}

fn compute_rename_buttons(top_bar: Rect) -> Option<RenameButtonRects> {
    if top_bar.height < 3 || top_bar.width < 23 {
        return None;
    }
    let y = top_bar.y.saturating_add(2);
    let compact = top_bar.width < 30;
    let save_w = UnicodeWidthStr::width("[Save]") as u16;
    let reset_label = if compact { "[Reset]" } else { "[Reset auto]" };
    let reset_w = UnicodeWidthStr::width(reset_label) as u16;
    let cancel_w = UnicodeWidthStr::width("[Cancel]") as u16;
    let gap = if top_bar.width >= save_w + reset_w + cancel_w + 4 {
        2
    } else {
        1
    };
    let save = Rect::new(top_bar.x, y, save_w.min(top_bar.width), 1);
    let reset_x = save.right().saturating_add(gap);
    let reset = Rect::new(
        reset_x,
        y,
        reset_w.min(top_bar.right().saturating_sub(reset_x)),
        1,
    );
    let cancel_x = reset.right().saturating_add(gap);
    let cancel = Rect::new(
        cancel_x,
        y,
        cancel_w.min(top_bar.right().saturating_sub(cancel_x)),
        1,
    );
    Some(RenameButtonRects {
        save,
        reset,
        cancel,
        compact,
    })
}

fn compute_top_controls(
    top_bar: Rect,
    mode: LayoutMode,
    picker: &SessionPickerOverlay,
) -> (Option<Rect>, Option<Rect>, Option<Rect>, Option<Rect>) {
    if top_bar.is_empty() {
        return (None, None, None, None);
    }
    let count_text = format_count_label(picker);
    let count_w = UnicodeWidthStr::width(count_text.as_str()) as u16;
    let has_origin = show_origin_chip(picker);
    let scope_label = format!("[{}]", picker.scope().label());
    let origin_label = format!("[{}]", picker.origin().label());
    let scope_w = UnicodeWidthStr::width(scope_label.as_str()) as u16;
    let origin_w = UnicodeWidthStr::width(origin_label.as_str()) as u16;

    if mode == LayoutMode::Compact && top_bar.height >= 2 {
        let clear_btn = (!picker.query().is_empty() && top_bar.width > count_w + 8)
            .then(|| Rect::new(top_bar.right().saturating_sub(count_w + 3), top_bar.y, 1, 1));
        let y1 = top_bar.y.saturating_add(1);
        let scope_rect = (scope_w <= top_bar.width).then(|| Rect::new(top_bar.x, y1, scope_w, 1));
        let origin_rect = if has_origin {
            let ox = top_bar.x.saturating_add(scope_w + 1);
            (ox.saturating_add(origin_w) <= top_bar.right()).then(|| Rect::new(ox, y1, origin_w, 1))
        } else {
            None
        };
        let detail_w = UnicodeWidthStr::width("[Detail ›]") as u16;
        let left_end = origin_rect
            .or(scope_rect)
            .map_or(top_bar.x, |rect| rect.right());
        let detail_rect = (picker.selected_entry().is_some()
            && left_end.saturating_add(1 + detail_w) <= top_bar.right())
        .then(|| Rect::new(top_bar.right().saturating_sub(detail_w), y1, detail_w, 1));
        return (clear_btn, scope_rect, origin_rect, detail_rect);
    }

    let origin_span = if has_origin { 1 + origin_w } else { 0 };
    let total_right = scope_w + origin_span + 2 + count_w;
    if total_right + 10 > top_bar.width {
        let clear_btn = (!picker.query().is_empty() && top_bar.width > count_w + 8)
            .then(|| Rect::new(top_bar.right().saturating_sub(count_w + 3), top_bar.y, 1, 1));
        return (clear_btn, None, None, None);
    }
    let start_x = top_bar.right().saturating_sub(total_right);
    let scope_rect = Rect::new(start_x, top_bar.y, scope_w, 1);
    let origin_rect = has_origin.then(|| Rect::new(start_x + scope_w + 1, top_bar.y, origin_w, 1));
    let clear_btn = (!picker.query().is_empty() && start_x > top_bar.x + 6)
        .then(|| Rect::new(start_x.saturating_sub(3), top_bar.y, 1, 1));
    (clear_btn, Some(scope_rect), origin_rect, None)
}

fn footer_action_specs(mode: LayoutMode, compact_detail: bool) -> Vec<FooterChipSpec> {
    match (mode, compact_detail) {
        (LayoutMode::Wide, _) => vec![
            FooterChipSpec {
                label: " ↵ Resume ",
                pointer: SessionPickerPointer::FooterResume,
                tone: FooterChipTone::Primary,
            },
            FooterChipSpec {
                label: "Alt+N New",
                pointer: SessionPickerPointer::FooterNew,
                tone: FooterChipTone::Normal,
            },
            FooterChipSpec {
                label: "F2 Rename",
                pointer: SessionPickerPointer::FooterRename,
                tone: FooterChipTone::Normal,
            },
            FooterChipSpec {
                label: "Ctrl+Y Copy ID",
                pointer: SessionPickerPointer::FooterCopyId,
                tone: FooterChipTone::Normal,
            },
            FooterChipSpec {
                label: "Del Delete",
                pointer: SessionPickerPointer::FooterDelete,
                tone: FooterChipTone::Destructive,
            },
        ],
        (LayoutMode::Stacked, _) => vec![
            FooterChipSpec {
                label: " Resume ",
                pointer: SessionPickerPointer::FooterResume,
                tone: FooterChipTone::Primary,
            },
            FooterChipSpec {
                label: "New",
                pointer: SessionPickerPointer::FooterNew,
                tone: FooterChipTone::Normal,
            },
            FooterChipSpec {
                label: "Rename",
                pointer: SessionPickerPointer::FooterRename,
                tone: FooterChipTone::Normal,
            },
            FooterChipSpec {
                label: "Copy ID",
                pointer: SessionPickerPointer::FooterCopyId,
                tone: FooterChipTone::Normal,
            },
            FooterChipSpec {
                label: "Delete",
                pointer: SessionPickerPointer::FooterDelete,
                tone: FooterChipTone::Destructive,
            },
        ],
        (LayoutMode::Compact, false) => vec![
            FooterChipSpec {
                label: " Resume ",
                pointer: SessionPickerPointer::FooterResume,
                tone: FooterChipTone::Primary,
            },
            FooterChipSpec {
                label: "New",
                pointer: SessionPickerPointer::FooterNew,
                tone: FooterChipTone::Normal,
            },
            FooterChipSpec {
                label: "Rename",
                pointer: SessionPickerPointer::FooterRename,
                tone: FooterChipTone::Normal,
            },
            FooterChipSpec {
                label: "Delete",
                pointer: SessionPickerPointer::FooterDelete,
                tone: FooterChipTone::Destructive,
            },
        ],
        (LayoutMode::Compact, true) => vec![
            FooterChipSpec {
                label: " Resume ",
                pointer: SessionPickerPointer::FooterResume,
                tone: FooterChipTone::Primary,
            },
            FooterChipSpec {
                label: "Rename",
                pointer: SessionPickerPointer::FooterRename,
                tone: FooterChipTone::Normal,
            },
            FooterChipSpec {
                label: "Copy ID",
                pointer: SessionPickerPointer::FooterCopyId,
                tone: FooterChipTone::Normal,
            },
            FooterChipSpec {
                label: "Delete",
                pointer: SessionPickerPointer::FooterDelete,
                tone: FooterChipTone::Destructive,
            },
        ],
    }
}

fn compute_footer_layout(
    footer: Rect,
    mode: LayoutMode,
    compact_detail: bool,
    picker: &SessionPickerOverlay,
) -> (Vec<(FooterChipSpec, Rect)>, bool) {
    if footer.is_empty() {
        return (Vec::new(), false);
    }
    let gap: u16 = if mode == LayoutMode::Compact { 2 } else { 3 };
    let specs = footer_action_specs(mode, compact_detail);
    let mut x = footer.x;
    let mut chips = Vec::with_capacity(specs.len());
    for spec in specs {
        let width = UnicodeWidthStr::width(spec.label) as u16;
        if x.saturating_add(width) > footer.right() {
            break;
        }
        chips.push((spec, Rect::new(x, footer.y, width, 1)));
        x = x.saturating_add(width + gap);
    }
    if let Some(feedback) = picker.feedback() {
        let chips_right = chips.last().map_or(footer.x, |(_, rect)| rect.right());
        let remaining = footer.right().saturating_sub(chips_right);
        let fb_w = UnicodeWidthStr::width(feedback.message.as_str()) as u16;
        if remaining >= fb_w.min(18) + 2 {
            return (chips, true);
        }
        return (Vec::new(), false);
    }
    (chips, false)
}
