use super::*;
use crate::tui::{
    controller::handle_mouse_input,
    keymap::Keymap,
    projector::TuiProjector,
    render::{
        cockpit_rects, prepare_viewport, render_to_buffer, render_to_text, timeline_task_dock_rect,
        timeline_todo_dock_rect,
    },
    state::SubagentUpdate,
    subagent_view::SubagentPhase,
    text_interaction::MouseInput,
    theme::{ThemePreset, TuiTheme},
};
use TodoStatus::*;
use merry::{
    events::{AgentRunState, RuntimeEvent, RuntimeEventSource, SessionId},
    process::{BackgroundProcessId, BackgroundProcessState, BackgroundProcessSummary},
};
use ratatui::{layout::Size, style::Color};

fn todo_state(preset: ThemePreset) -> TuiState {
    TuiState::new(
        "/repo".into(),
        "test/model".into(),
        Keymap::default(),
        TuiTheme::from_preset(preset),
    )
}

fn make_todos(statuses: &[TodoStatus]) -> Vec<TodoItem> {
    statuses
        .iter()
        .enumerate()
        .map(|(i, &status)| TodoItem {
            id: format!("t{}", i + 1),
            content: format!("Task item {:02}", i + 1),
            status,
        })
        .collect()
}

fn seed_bg(state: &mut TuiState) {
    state.sync_background_processes(vec![BackgroundProcessSummary::new(
        BackgroundProcessId::new("bg-1").unwrap(),
        "cargo test",
        None,
        BackgroundProcessState::Running { pid: 42 },
    )]);
}

fn profile(w: u16, h: u16) -> ViewportProfile {
    ViewportProfile::for_area(Rect::new(0, 0, w, h))
}

fn find_col_span(buf: &ratatui::buffer::Buffer, y: u16, needle: &str) -> Option<(u16, u16)> {
    let mut row = String::new();
    let mut starts = Vec::new();
    for x in buf.area.x..buf.area.right() {
        starts.push((row.len(), x));
        row.push_str(buf[(x, y)].symbol());
    }
    let byte_start = row.find(needle)?;
    let byte_end = byte_start + needle.len();
    let x0 = starts.iter().find(|&&(b, _)| b == byte_start)?.1;
    let x1 = starts.iter().rfind(|&&(b, _)| b < byte_end)?.1;
    Some((x0, x1))
}

#[test]
fn auto_expand_collapse_and_cross_viewport_resize_round_trip() {
    let (desk, compact, cramped) = (profile(100, 24), profile(48, 38), profile(48, 19));
    let mut s = todo_state(ThemePreset::Sakura);
    s.todo_dock_mut()
        .set_items(make_todos(&[Completed, InProgress, Pending]));
    assert!(s.todo_dock().is_expanded_for(desk));
    assert!(!s.todo_dock().is_expanded_for(compact));
    assert!(!s.todo_dock().is_expanded_for(cramped));
    let r = cockpit_rects(Size::new(100, 24), &s);
    assert_eq!(timeline_todo_dock_rect(&s, r.timeline, desk).height, 5);

    // Cramped never expands on toggle.
    s.todo_dock_mut().toggle_expanded_for(cramped);
    assert!(!s.todo_dock().is_expanded_for(cramped));

    // Medium collapse -> reopen returns to default (None), so resizing to Compact stays collapsed.
    s.todo_dock_mut().toggle_expanded_for(desk);
    assert!(!s.todo_dock().is_expanded_for(desk));
    s.todo_dock_mut().toggle_expanded_for(desk);
    assert!(s.todo_dock().is_expanded_for(desk));
    prepare_viewport(&mut s, Size::new(48, 38));
    assert!(!s.todo_dock().is_expanded_for(compact));

    // Compact opening Tasks / collapsing must NOT poison Medium auto-expand.
    s.todo_dock_mut().set_expanded_for(compact, false);
    prepare_viewport(&mut s, Size::new(100, 24));
    assert!(s.todo_dock().is_expanded_for(desk));

    // Desktop manual collapse survives Medium -> Compact ([Tasks]/[×]) -> Medium.
    s.todo_dock_mut().toggle_expanded_for(desk);
    prepare_viewport(&mut s, Size::new(48, 38));
    s.todo_dock_mut().set_expanded_for(compact, false);
    prepare_viewport(&mut s, Size::new(100, 24));
    assert!(!s.todo_dock().is_expanded_for(desk));

    // Opening Todos on Compact clears Some(true) when resizing Compact -> Medium -> Compact.
    prepare_viewport(&mut s, Size::new(48, 38));
    s.todo_dock_mut().set_expanded_for(compact, true);
    assert!(s.todo_dock().is_expanded_for(compact));
    prepare_viewport(&mut s, Size::new(100, 24));
    prepare_viewport(&mut s, Size::new(48, 38));
    assert!(!s.todo_dock().is_expanded_for(compact));

    // All Completed resets override; manual reopen survives duplicate terminal update.
    let done = make_todos(&[Completed, Completed, Completed]);
    s.todo_dock_mut().set_items(done.clone());
    assert!(!s.todo_dock().is_expanded_for(desk));
    assert!(render_to_text(&s, 100, 24).contains("✓ All 3 todos done"));
    s.todo_dock_mut().toggle_expanded_for(desk);
    assert!(s.todo_dock().is_expanded_for(desk));
    s.todo_dock_mut().set_items(done);
    assert!(s.todo_dock().is_expanded_for(desk));
}

#[test]
fn manual_collapse_survives_todo_updates_until_all_done() {
    let desk = profile(100, 24);
    let mut s = todo_state(ThemePreset::Sakura);
    let mut proj = TuiProjector::default();
    let src = RuntimeEventSource::new(SessionId::new("todo-manual").unwrap(), 1);
    let mut push = |state: &mut TuiState, st: &[TodoStatus]| {
        proj.apply(
            RuntimeEvent::TodoListUpdated {
                items: make_todos(st),
                source: src.clone(),
            },
            state,
        );
    };

    push(&mut s, &[InProgress, Pending]);
    assert!(s.todo_dock().is_expanded_for(desk));
    s.todo_dock_mut().toggle_expanded_for(desk);
    push(&mut s, &[Completed, InProgress]);
    assert!(!s.todo_dock().is_expanded_for(desk));
    push(&mut s, &[Completed, Cancelled]);
    assert!(!s.todo_dock().is_expanded_for(desk));
    push(&mut s, &[InProgress]);
    assert!(s.todo_dock().is_expanded_for(desk));
}

#[test]
fn in_progress_auto_scrolls_on_change_preserves_manual_scroll_and_re_expands_to_active() {
    let desk = profile(100, 24);
    let mut dock = TodoDockState::default();
    let batch = |len: usize, active: usize| {
        let st: Vec<_> = (0..len)
            .map(|i| match i.cmp(&active) {
                std::cmp::Ordering::Less => Completed,
                std::cmp::Ordering::Equal => InProgress,
                std::cmp::Ordering::Greater => Pending,
            })
            .collect();
        make_todos(&st)
    };
    for (active, expected) in [(2, 0), (5, 1), (6, 2), (1, 1), (0, 0), (6, 2)] {
        dock.set_items(batch(7, active));
        assert_eq!(dock.scroll(), expected, "active index {active}");
    }

    // Manual scroll up is preserved on identical snapshot or unrelated append.
    dock.scroll_by(-2, MAX_TODO_VISIBLE_ROWS);
    assert_eq!(dock.scroll(), 0);
    dock.set_items(batch(7, 6));
    assert_eq!(dock.scroll(), 0);
    dock.set_items(batch(8, 6));
    assert_eq!(dock.scroll(), 0);

    // Moving InProgress to index 7 scrolls it into view; collapse + reopen returns to it.
    dock.set_items(batch(8, 7));
    assert_eq!(dock.scroll(), 3);
    dock.set_expanded_for(desk, false);
    assert_eq!(dock.scroll(), 0);
    dock.set_expanded_for(desk, true);
    assert_eq!(dock.scroll(), 3);
}

#[test]
fn active_run_and_subagents_animate_motion_while_idle_uses_static_glyph_and_full_bg() {
    let mut s = todo_state(ThemePreset::Sakura);
    let items = make_todos(&[Completed, InProgress, Pending, Cancelled]);
    s.todo_dock_mut().set_items(items.clone());
    let (t0, t1) = (MotionClock::from_millis(65), MotionClock::from_millis(325));
    let row = |st: &TuiState, idx, clk| todo_item_line(st, &items[idx], 80, clk);

    let (idle, _) = row(&s, 1, t0);
    assert_eq!(idle, row(&s, 1, t1).0);
    assert!(idle.to_string().contains("▌ ◈ Task item 02"));
    assert!(
        collapsed_todo_line(&s, 1, 4, 80, t0)
            .to_string()
            .contains("━━──── [Todos 1/4 ▸]")
    );
    assert!(
        expanded_todo_header_line(&s, 1, 4, 0, 4, 80)
            .to_string()
            .contains("▾ Todos  ━━──── 1/4")
    );

    // Full-width SurfaceSubtle header/collapsed & SelectionBackground active row in buffer.
    let r = cockpit_rects(Size::new(100, 24), &s);
    let exp = timeline_todo_dock_rect(&s, r.timeline, r.profile);
    let buf = render_to_buffer(&s, 100, 24);
    let subtle = s.theme().bg_color(SemanticColor::SurfaceSubtle);
    let sel_bg = s.theme().bg_color(SemanticColor::SelectionBackground);
    for x in exp.x..exp.right() {
        assert_eq!(Some(buf[(x, exp.y)].bg), subtle);
        assert_eq!(Some(buf[(x, exp.y + 2)].bg), sel_bg);
    }
    s.todo_dock_mut().toggle_expanded_for(r.profile);
    let col = timeline_todo_dock_rect(&s, r.timeline, r.profile);
    let col_buf = render_to_buffer(&s, 100, 24);
    for x in col.x..col.right() {
        assert_eq!(Some(col_buf[(x, col.y)].bg), subtle);
    }

    // PaperLight uses SurfaceSubtle for crisp active-row contrast.
    let light = todo_state(ThemePreset::PaperLight);
    assert_eq!(
        row(&light, 1, t0).1.bg,
        light.theme().bg_color(SemanticColor::SurfaceSubtle)
    );

    // Active subagent with Idle main run animates; animations_enabled=false falls back to `◈`.
    s.upsert_subagent(SubagentUpdate::new(
        "a1",
        "task-1",
        SubagentPhase::Running,
        "running",
    ));
    let (sub0, sub1) = (row(&s, 1, t0).0, row(&s, 1, t1).0);
    assert_ne!(sub0, sub1);
    assert!(sub0.to_string().contains("▌ ⠙ Task item 02"));
    assert!(sub1.to_string().contains("▌ ⠴ Task item 02"));
    assert!(
        row(&s.clone().with_animations(false), 1, t0)
            .0
            .to_string()
            .contains("▌ ◈ ")
    );

    // Active run animates collapsed line too; Completed / Pending / Cancelled glyphs distinct.
    s.set_run_state(AgentRunState::RunningModel);
    assert_ne!(
        collapsed_todo_line(&s, 1, 4, 80, t0),
        collapsed_todo_line(&s, 1, 4, 80, t1)
    );
    assert!(row(&s, 0, t0).0.to_string().contains("  ✓ "));
    assert!(row(&s, 2, t0).0.to_string().contains("  ○ "));
    assert!(row(&s, 3, t0).0.to_string().contains("  ⊘ "));
}

#[test]
fn narrow_widths_preserve_badge_and_collapse_chip_without_overflow() {
    let mut s = todo_state(ThemePreset::Sakura);
    let clk = MotionClock::from_millis(65);
    s.todo_dock_mut()
        .set_items(make_todos(&[Completed, InProgress, Pending, Pending]));
    for width in [24u16, 28, 39] {
        let line = collapsed_todo_line(&s, 1, 4, width, clk);
        assert!(
            line.to_string().contains("[Todos 1/4 ▸]"),
            "w={width}: {line}"
        );
        assert!(line.width() <= usize::from(width), "w={width}: {line}");
    }
    // All-done and pending-only summaries also preserve the badge on narrow widths.
    s.todo_dock_mut().set_items(make_todos(
        &[Completed; 10]
            .into_iter()
            .chain([Pending, Pending])
            .collect::<Vec<_>>(),
    ));
    for width in [28u16, 39] {
        let line = collapsed_todo_line(&s, 10, 12, width, clk);
        assert!(
            line.to_string().contains("[Todos 10/12 ▸]"),
            "w={width}: {line}"
        );
        assert!(line.width() <= usize::from(width), "w={width}: {line}");
    }
    let done_line = collapsed_todo_line(&s, 12, 12, 28, clk);
    assert!(
        done_line.to_string().contains("[Todos 12/12 ▸]"),
        "{done_line}"
    );
    assert!(done_line.width() <= 28, "{done_line}");

    // Paginated header degrades range prefix before dropping [Collapse].
    for width in [24u16, 28, 31] {
        let hdr = expanded_todo_header_line(&s, 2, 7, 0, 5, width);
        assert!(hdr.to_string().contains("[Collapse]"), "w={width}: {hdr}");
        assert!(hdr.width() <= usize::from(width), "w={width}: {hdr}");
    }
}

#[test]
fn terminal_preset_emits_zero_rgb_across_todo_dock_modes() {
    let mut s = todo_state(ThemePreset::Terminal);
    s.set_run_state(AgentRunState::RunningModel);
    s.todo_dock_mut()
        .set_items(make_todos(&[Completed, InProgress, Pending, Cancelled]));
    let check_no_rgb = |st: &TuiState, w, h, rect: Rect| {
        let buf = render_to_buffer(st, w, h);
        for y in rect.y..rect.bottom() {
            for x in rect.x..rect.right() {
                let c = &buf[(x, y)];
                assert!(!matches!(c.fg, Color::Rgb(..)) && !matches!(c.bg, Color::Rgb(..)));
            }
        }
    };

    let r = cockpit_rects(Size::new(100, 24), &s);
    let exp = timeline_todo_dock_rect(&s, r.timeline, r.profile);
    assert!(exp.height > 1);
    check_no_rgb(&s, 100, 24, exp);

    s.todo_dock_mut().toggle_expanded_for(r.profile);
    let col = timeline_todo_dock_rect(&s, r.timeline, r.profile);
    assert_eq!(col.height, 1);
    check_no_rgb(&s, 100, 24, col);

    seed_bg(&mut s);
    let compact = Size::new(48, 38);
    prepare_viewport(&mut s, compact);
    let cr = cockpit_rects(compact, &s);
    let merged_col = timeline_task_dock_rect(&s, cr.timeline, cr.profile);
    assert_eq!(merged_col.height, 1);
    check_no_rgb(&s, 48, 38, merged_col);

    s.todo_dock_mut().set_expanded_for(cr.profile, true);
    let merged_exp = timeline_todo_dock_rect(&s, cr.timeline, cr.profile);
    assert!(merged_exp.height > 1);
    check_no_rgb(&s, 48, 38, merged_exp);
}

#[test]
fn merged_capsule_spinner_aligns_rendered_chips_and_click_hitboxes() {
    let mut s = todo_state(ThemePreset::Sakura);
    s.set_run_state(AgentRunState::RunningModel);
    seed_bg(&mut s);
    s.todo_dock_mut()
        .set_items(make_todos(&[Completed, InProgress]));

    let compact = Size::new(48, 38);
    prepare_viewport(&mut s, compact);
    let r = cockpit_rects(compact, &s);
    let bar = timeline_task_dock_rect(&s, r.timeline, r.profile);
    assert_eq!(bar.height, 1);
    let buf = render_to_buffer(&s, compact.width, compact.height);

    // Locate the actual rendered `[<spinner> Todos 1/2]` chip directly in the buffer.
    let (tail_x, end_x) = find_col_span(&buf, bar.y, " Todos 1/2]").expect("Todos chip");
    let open_x = tail_x.checked_sub(2).expect("opening bracket");
    assert_eq!(buf[(open_x, bar.y)].symbol(), "[");
    assert!("⠋⠙⠹⠸⠼⠴⠦⠧".contains(buf[(tail_x - 1, bar.y)].symbol()));

    // Clicking exact right edge of rendered Todos chip opens the Todos drawer.
    handle_mouse_input(
        MouseInput::Down(Position::new(end_x, bar.y)),
        compact,
        &mut s,
    );
    assert!(s.todo_dock().is_expanded_for(r.profile));
    let open_buf = render_to_buffer(&s, compact.width, compact.height);
    let (open_tail_x, open_end_x) =
        find_col_span(&open_buf, bar.y, " Todos 1/2]").expect("open Todos chip");
    assert_eq!(open_buf[(open_tail_x - 4, bar.y)].symbol(), "[");
    assert_eq!(open_buf[(open_tail_x - 3, bar.y)].symbol(), "▌");
    assert!("⠋⠙⠹⠸⠼⠴⠦⠧".contains(open_buf[(open_tail_x - 1, bar.y)].symbol()));

    // Clicking exact right edge of rendered `[Tasks 1]` switches tabs; re-clicking Todos collapses.
    let (_, tasks_end_x) = find_col_span(&open_buf, bar.y, "[Tasks 1]").expect("Tasks chip");
    handle_mouse_input(
        MouseInput::Down(Position::new(tasks_end_x, bar.y)),
        compact,
        &mut s,
    );
    assert!(s.task_dock().is_expanded() && !s.todo_dock().is_expanded_for(r.profile));

    // Re-open Todos via left edge of rendered chip, then collapse via right edge.
    let tasks_buf = render_to_buffer(&s, compact.width, compact.height);
    let (t2_x, _) = find_col_span(&tasks_buf, bar.y, " Todos 1/2]").expect("inactive Todos chip");
    handle_mouse_input(
        MouseInput::Down(Position::new(t2_x - 2, bar.y)),
        compact,
        &mut s,
    );
    assert!(s.todo_dock().is_expanded_for(r.profile));
    handle_mouse_input(
        MouseInput::Down(Position::new(open_end_x, bar.y)),
        compact,
        &mut s,
    );
    assert!(!s.todo_dock().is_expanded_for(r.profile) && !s.task_dock().is_expanded());
}
