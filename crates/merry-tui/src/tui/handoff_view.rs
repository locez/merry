//! Scenario B `/handoff [focus]` modal preview overlay.
//!
//! Displays the distilled `.merry/handoffs/<ts>-<slug>.md` file path, title,
//! scrollable Markdown preview, launch-mode selector (`Orchestrate` default vs
//! `Direct`), and keyboard/mouse confirm or cancel actions.

use super::{
    click_target::truncate_columns,
    controller::ControllerEffect,
    handoff_launch::{HandoffLaunchMode, HandoffLaunchSpec},
    modal_frame::{
        ChipSpec, LaidOutChip, ModalRects, chip_pointer_at, fresh_markdown_preview_child_state,
        fullscreen_modal_rects, layout_chip_rows, modal_surface_style, render_chip_rows,
        render_divider, render_modal_frame,
    },
    overlay::Overlay,
    overlay_render::semantic_style,
    render::{
        TimelineMouseDown, prepare_timeline_viewport, render_timeline_pane, timeline_mouse_down,
    },
    state::TuiState,
    text_interaction::TextSelection,
    theme::SemanticColor,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::HandoffDistillOutcome;
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Position, Rect, Size},
    text::{Line, Span},
    widgets::Paragraph,
};

const COMPACT_WIDTH: u16 = 78;

/// Action produced by [`HandoffPreviewOverlay::handle_key`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HandoffPreviewAction {
    Consumed,
    Cancel,
    Confirm(HandoffLaunchSpec),
}

/// Clickable pointer target inside [`HandoffPreviewOverlay`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HandoffPreviewPointer {
    Close,
    SelectMode(HandoffLaunchMode),
    Confirm,
    Cancel,
    TimelineCopy(String),
    TimelineCopyTooLarge,
    TimelineSelect(TextSelection),
}

/// Modal preview shown after `/handoff [focus]` finishes distilling the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HandoffPreviewOverlay {
    outcome: HandoffDistillOutcome,
    launch_mode: HandoffLaunchMode,
    child_state: Box<TuiState>,
}

impl HandoffPreviewOverlay {
    pub(crate) fn new(outcome: HandoffDistillOutcome, parent: &TuiState) -> Self {
        let child_state = fresh_markdown_preview_child_state(parent, &outcome.content);
        Self {
            outcome,
            launch_mode: HandoffLaunchMode::Orchestrate,
            child_state: Box::new(child_state),
        }
    }

    pub(crate) fn outcome(&self) -> &HandoffDistillOutcome {
        &self.outcome
    }

    pub(crate) const fn launch_mode(&self) -> HandoffLaunchMode {
        self.launch_mode
    }

    pub(crate) fn set_launch_mode(&mut self, mode: HandoffLaunchMode) {
        self.launch_mode = mode;
    }

    pub(crate) fn child_state(&self) -> &TuiState {
        &self.child_state
    }

    pub(crate) fn child_state_mut(&mut self) -> &mut TuiState {
        &mut self.child_state
    }

    pub(crate) fn scroll_up(&mut self, lines: usize) {
        self.child_state.scroll_timeline_up_by(lines.max(1));
    }

    pub(crate) fn scroll_down(&mut self, lines: usize) {
        self.child_state.scroll_timeline_down_by(lines.max(1));
    }

    pub(crate) fn to_launch_spec(&self) -> HandoffLaunchSpec {
        HandoffLaunchSpec {
            source_session_id: self.outcome.source_session_id.clone(),
            source_file: self.outcome.relative_path.clone(),
            source_is_workspace_file: true,
            title: self.outcome.title.clone(),
            content: self.outcome.content.clone(),
            user_note: None,
            launch_mode: self.launch_mode,
        }
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> HandoffPreviewAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let super_key = key.modifiers.contains(KeyModifiers::SUPER);
        let unmodified = !ctrl && !alt && !super_key;

        match key.code {
            KeyCode::Esc => HandoffPreviewAction::Cancel,
            KeyCode::Char('c' | 'C') if ctrl && !alt && !super_key => HandoffPreviewAction::Cancel,
            KeyCode::Left | KeyCode::Right | KeyCode::Tab if unmodified && !shift => {
                self.launch_mode = self.launch_mode.toggle();
                HandoffPreviewAction::Consumed
            }
            KeyCode::BackTab if unmodified => {
                self.launch_mode = self.launch_mode.toggle();
                HandoffPreviewAction::Consumed
            }
            KeyCode::Up | KeyCode::Char('k') if unmodified && !shift => {
                self.scroll_up(2);
                HandoffPreviewAction::Consumed
            }
            KeyCode::Down | KeyCode::Char('j') if unmodified && !shift => {
                self.scroll_down(2);
                HandoffPreviewAction::Consumed
            }
            KeyCode::PageUp => {
                self.scroll_up(10);
                HandoffPreviewAction::Consumed
            }
            KeyCode::PageDown => {
                self.scroll_down(10);
                HandoffPreviewAction::Consumed
            }
            KeyCode::Enter if unmodified && !shift => {
                HandoffPreviewAction::Confirm(self.to_launch_spec())
            }
            _ => HandoffPreviewAction::Consumed,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct HandoffPreviewLayout {
    modal: ModalRects,
    meta: Rect,
    meta_divider: Rect,
    body: Rect,
    footer_divider: Rect,
    footer: Rect,
}

fn preview_layout(area: Rect, view: &HandoffPreviewOverlay) -> HandoffPreviewLayout {
    let modal = fullscreen_modal_rects(area);
    let inner = modal.inner;
    if inner.is_empty() {
        return HandoffPreviewLayout {
            modal,
            meta: Rect::default(),
            meta_divider: Rect::default(),
            body: Rect::default(),
            footer_divider: Rect::default(),
            footer: Rect::default(),
        };
    }

    let max_footer_rows = inner.height.saturating_sub(4).clamp(1, 3);
    let footer_rows = u16::try_from(layout_footer_rows(view, inner.width).len())
        .unwrap_or(max_footer_rows)
        .clamp(1, max_footer_rows);
    let has_meta = inner.height >= footer_rows.saturating_add(5);
    let has_dividers = inner.height >= footer_rows.saturating_add(6);

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(u16::from(has_meta)),
            Constraint::Length(u16::from(has_meta && has_dividers)),
            Constraint::Min(1),
            Constraint::Length(u16::from(has_dividers)),
            Constraint::Length(footer_rows),
        ])
        .split(inner);

    HandoffPreviewLayout {
        modal,
        meta: rows[0],
        meta_divider: rows[1],
        body: rows[2],
        footer_divider: rows[3],
        footer: rows[4],
    }
}

fn layout_footer_rows(
    view: &HandoffPreviewOverlay,
    avail_width: u16,
) -> Vec<Vec<LaidOutChip<HandoffPreviewPointer>>> {
    let compact = avail_width < COMPACT_WIDTH;
    let mode = view.launch_mode();
    let chips = vec![
        ChipSpec {
            label: HandoffLaunchMode::Orchestrate.label().to_owned(),
            color: SemanticColor::Focus,
            selected: mode == HandoffLaunchMode::Orchestrate,
            payload: HandoffPreviewPointer::SelectMode(HandoffLaunchMode::Orchestrate),
        },
        ChipSpec {
            label: HandoffLaunchMode::Direct.label().to_owned(),
            color: SemanticColor::Focus,
            selected: mode == HandoffLaunchMode::Direct,
            payload: HandoffPreviewPointer::SelectMode(HandoffLaunchMode::Direct),
        },
        ChipSpec {
            label: if compact {
                "Launch"
            } else {
                "Launch Handoff (Enter)"
            }
            .to_owned(),
            color: SemanticColor::Success,
            selected: false,
            payload: HandoffPreviewPointer::Confirm,
        },
        ChipSpec {
            label: if compact { "Cancel" } else { "Cancel (Esc)" }.to_owned(),
            color: SemanticColor::Muted,
            selected: false,
            payload: HandoffPreviewPointer::Cancel,
        },
    ];
    layout_chip_rows(chips, avail_width, if compact { 1 } else { 2 })
}

pub(crate) fn prepare_viewport(state: &mut TuiState, area: Rect) {
    let body = match state.overlay() {
        Some(Overlay::HandoffPreview(view)) => preview_layout(area, view).body,
        _ => return,
    };
    if let Some(Overlay::HandoffPreview(view)) = state.overlay_mut() {
        view.child_state_mut().sync_viewport_size(area.as_size());
        if !body.is_empty() && view.child_state().text_selection().is_none() {
            prepare_timeline_viewport(view.child_state_mut(), body);
        }
    }
}

pub(crate) fn handle_mouse_scroll(
    state: &mut TuiState,
    area: Rect,
    up: bool,
    lines: usize,
) -> ControllerEffect {
    prepare_viewport(state, area);
    if let Some(Overlay::HandoffPreview(view)) = state.overlay_mut() {
        if up {
            view.scroll_up(lines);
        } else {
            view.scroll_down(lines);
        }
    }
    ControllerEffect::None
}

pub(crate) fn render_handoff_preview(
    frame: &mut Frame<'_>,
    state: &TuiState,
    view: &HandoffPreviewOverlay,
) {
    let layout = preview_layout(frame.area(), view);
    let title = format!("Handoff · {}", view.outcome().title);
    render_modal_frame(
        frame,
        state,
        layout.modal,
        &title,
        SemanticColor::BorderFocus,
        true,
    );
    if layout.modal.inner.is_empty() {
        return;
    }

    let surface = modal_surface_style(state);
    if !layout.meta.is_empty() {
        let meta_text = format!(
            "{}  (editable on disk; re-read on launch)",
            view.outcome().relative_path
        );
        let fitted = truncate_columns(&meta_text, usize::from(layout.meta.width));
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                fitted,
                semantic_style(state, SemanticColor::Muted).patch(surface),
            )))
            .style(surface),
            layout.meta,
        );
    }
    render_divider(frame, state, layout.meta_divider);
    if !layout.body.is_empty() {
        render_timeline_pane(frame, view.child_state(), layout.body, false);
    }
    render_divider(frame, state, layout.footer_divider);
    let footer_rows = layout_footer_rows(view, layout.footer.width);
    render_chip_rows(
        frame,
        state,
        &footer_rows,
        layout.footer,
        Some("←→/Tab Mode · ↑↓ Scroll · Enter Launch · Esc Cancel"),
    );
}

pub(crate) fn handoff_preview_timeline_rect(state: &TuiState, area: Rect) -> Rect {
    match state.overlay() {
        Some(Overlay::HandoffPreview(view)) => preview_layout(area, view).body,
        _ => Rect::default(),
    }
}

pub(crate) fn handoff_preview_pointer(
    state: &TuiState,
    area: Rect,
    position: Position,
) -> Option<HandoffPreviewPointer> {
    let Some(Overlay::HandoffPreview(view)) = state.overlay() else {
        return None;
    };
    let layout = preview_layout(area, view);
    if layout.modal.close_hit(position) {
        return Some(HandoffPreviewPointer::Close);
    }
    if layout.body.contains(position) {
        return match timeline_mouse_down(
            view.child_state(),
            layout.body,
            Size::new(area.width, area.height),
            position,
        ) {
            TimelineMouseDown::Copy(text) => Some(HandoffPreviewPointer::TimelineCopy(text)),
            TimelineMouseDown::CopyTooLarge => Some(HandoffPreviewPointer::TimelineCopyTooLarge),
            TimelineMouseDown::Select(selection) => {
                Some(HandoffPreviewPointer::TimelineSelect(selection))
            }
            _ => None,
        };
    }
    let rows = layout_footer_rows(view, layout.footer.width);
    chip_pointer_at(&rows, layout.footer, position)
}

#[cfg(test)]
#[path = "handoff_view_tests.rs"]
mod tests;
