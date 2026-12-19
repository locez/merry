use ratatui::layout::{Constraint, Direction, Layout, Rect};

/// Responsive horizontal viewport tier for Merry's cockpit and overlays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WidthClass {
    /// `< 64` columns: iPhone portrait, narrow splits.
    Compact,
    /// `64..=109` columns: iPhone landscape, iPad portrait, 80–100 col desktop.
    Medium,
    /// `110..=143` columns: iPad Pro landscape, wide desktop.
    Expanded,
    /// `>= 144` columns: ultrawide monitors.
    UltraWide,
}

impl WidthClass {
    pub(crate) const fn from_width(width: u16) -> Self {
        match width {
            0..=63 => Self::Compact,
            64..=109 => Self::Medium,
            110..=143 => Self::Expanded,
            _ => Self::UltraWide,
        }
    }
}

/// Responsive vertical viewport tier for Merry's cockpit and overlays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeightClass {
    /// `< 22` rows: mobile soft keyboard open, short bottom split.
    Cramped,
    /// `22..=36` rows: standard desktop terminal, iPad landscape.
    Regular,
    /// `>= 37` rows: portrait phone (keyboard closed), tall desktop.
    Tall,
}

impl HeightClass {
    pub(crate) const fn from_height(height: u16) -> Self {
        match height {
            0..=21 => Self::Cramped,
            22..=36 => Self::Regular,
            _ => Self::Tall,
        }
    }
}

/// 2D responsive viewport classification paired with the main cockpit reading spine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ViewportProfile {
    pub(crate) width: WidthClass,
    pub(crate) height: HeightClass,
    /// Full-width main cockpit span aligned edge-to-edge with header and status bar.
    pub(crate) spine: Rect,
}

impl ViewportProfile {
    pub(crate) const fn for_area(area: Rect) -> Self {
        Self {
            width: WidthClass::from_width(area.width),
            height: HeightClass::from_height(area.height),
            spine: area,
        }
    }

    /// True when the viewport is narrow (`Compact`) or vertically constrained (`Cramped`),
    /// where `TaskDock` and `TodoDock` merge into a single compact activity strip.
    pub(crate) const fn uses_compact_activity_strip(self) -> bool {
        matches!(self.width, WidthClass::Compact) || matches!(self.height, HeightClass::Cramped)
    }

    /// Maximum editable composer input rows (excluding top/bottom hairlines) for this viewport.
    pub(crate) const fn max_composer_visible_rows(self) -> usize {
        if matches!(self.height, HeightClass::Cramped) {
            return 1;
        }
        match self.width {
            WidthClass::Compact => 4,
            WidthClass::Medium => 5,
            WidthClass::Expanded | WidthClass::UltraWide => 6,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BottomPaneHeights {
    pub(crate) queue: u16,
    pub(crate) completion: u16,
    pub(crate) plan_banner: u16,
    pub(crate) permission_dock: u16,
    pub(crate) input: u16,
    pub(crate) status: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TimelineRects {
    pub(crate) profile: ViewportProfile,
    pub(crate) header: Rect,
    pub(crate) timeline: Rect,
    pub(crate) queue: Option<Rect>,
    pub(crate) completion: Rect,
    pub(crate) plan_banner: Option<Rect>,
    pub(crate) permission_dock: Option<Rect>,
    pub(crate) input: Rect,
    pub(crate) status: Rect,
}

#[cfg(test)]
pub(crate) fn timeline_layout(area: Rect, bottom: BottomPaneHeights) -> TimelineRects {
    cockpit_layout(area, ViewportProfile::for_area(area), bottom)
}

pub(crate) fn cockpit_layout(
    area: Rect,
    profile: ViewportProfile,
    bottom: BottomPaneHeights,
) -> TimelineRects {
    let min_timeline = if bottom.permission_dock >= area.height.saturating_sub(1 + bottom.status)
        && bottom.permission_dock > 0
    {
        0
    } else {
        1
    };
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(min_timeline),
            Constraint::Length(bottom.queue),
            Constraint::Length(bottom.completion),
            Constraint::Length(bottom.plan_banner),
            Constraint::Length(bottom.permission_dock),
            Constraint::Length(bottom.input),
            Constraint::Length(bottom.status),
        ])
        .split(area);

    TimelineRects {
        profile,
        header: rows[0],
        timeline: rows[1],
        queue: (bottom.queue > 0).then_some(rows[2]),
        completion: rows[3],
        plan_banner: (bottom.plan_banner > 0).then_some(rows[4]),
        permission_dock: (bottom.permission_dock > 0).then_some(rows[5]),
        input: rows[6],
        status: rows[7],
    }
}
