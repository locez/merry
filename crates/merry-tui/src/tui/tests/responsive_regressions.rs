//! Targeted regression tests for PR-2 review findings (Blockers #1–#2, Should Fixes #3–#7).

use super::{
    find_text_position, rendered_buffer_text,
    responsive_spine::{base_state, draw, key, seed_finished_command, seed_tasks_and_todos},
    source,
};
use crate::tui::{
    command_details::{CapturedOutput, apply_output},
    controller::{
        ControllerEffect, handle_key_event, handle_mouse_input, handle_mouse_scroll_down,
        handle_mouse_scroll_up, handle_paste_event,
    },
    overlay::Overlay,
    preferences::TuiPreferences,
    projector::TuiProjector,
    provider_overlay::{ProviderFormField, ProviderListItem, ProviderWorkbenchFocus},
    provider_render::{ProviderWorkbenchPointer, provider_manager_pointer},
    render::{
        cockpit_rects, prepare_viewport, render_to_buffer, render_to_buffer_and_cursor,
        timeline_task_dock_rect,
    },
    skills_overlay::{SkillsOverlay, SkillsPointer, skills_overlay_pointer},
    state::TimelineItem,
    subagent_view::subagent_view_timeline_rect,
    task_dock::TaskDockFilter,
    text_interaction::MouseInput,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::{
    events::{RuntimeEvent, SkillMetadata, SubagentId, SubagentTaskId},
    process::{BackgroundProcessId, BackgroundProcessState, BackgroundProcessSummary},
    providers::OpenAiProtocol,
};
use ratatui::layout::{Position, Rect, Size};
use std::path::PathBuf;

fn sample_provider(alias: &str, managed: bool) -> ProviderListItem {
    let label = format!("Provider {alias}");
    ProviderListItem::new(
        alias,
        &label,
        crate::config::ConfiguredProviderKind::OpenAiCompatible,
        Some(OpenAiProtocol::Responses),
        Some("model-1"),
    )
    .with_managed(managed)
}

#[test]
fn provider_workbench_compact_readonly_guard_action_rows_and_medium_breakpoint() {
    let compact = Size::new(48, 38);
    let cramped = Size::new(48, 19);

    // 1. Read-only provider pushed into Compact Detail cannot be edited or Ctrl+S submitted.
    let mut state = base_state();
    prepare_viewport(&mut state, compact);
    state.open_provider_manager(vec![sample_provider("env-ro", false)]);
    let _ = draw(&mut state, compact);
    key(&mut state, KeyCode::Enter);
    assert!(matches!(
        state.overlay(),
        Some(Overlay::ProviderManager(m)) if m.focus() == ProviderWorkbenchFocus::Detail
    ));
    let before_form = match state.overlay() {
        Some(Overlay::ProviderManager(m)) => m.detail_form().map(|f| format!("{f:?}")),
        _ => None,
    };
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::None
    );
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
            &mut state
        ),
        ControllerEffect::None
    );
    let after_form = match state.overlay() {
        Some(Overlay::ProviderManager(m)) => m.detail_form().map(|f| format!("{f:?}")),
        _ => None,
    };
    assert_eq!(
        before_form, after_form,
        "read-only provider form must not mutate"
    );
    key(&mut state, KeyCode::Esc);
    assert!(matches!(
        state.overlay(),
        Some(Overlay::ProviderManager(m)) if m.focus() == ProviderWorkbenchFocus::List
    ));

    // 2. Overflowed Compact list (48x19, 10 items): + Add provider is clickable and row hits align.
    let mut state = base_state();
    prepare_viewport(&mut state, cramped);
    state.open_provider_manager(
        (0..10)
            .map(|i| sample_provider(&format!("p{i}"), true))
            .collect(),
    );
    for _ in 0..7 {
        key(&mut state, KeyCode::Down);
    }
    let buf = draw(&mut state, cramped);
    let (add_x, add_y) = find_text_position(&buf, "+ Add provider").expect("+ Add provider row");
    handle_mouse_input(
        MouseInput::Down(Position::new(add_x + 1, add_y)),
        cramped,
        &mut state,
    );
    assert!(
        matches!(state.overlay(), Some(Overlay::ProviderManager(m)) if m.is_adding()),
        "clicking + Add provider in Compact list must start inline add"
    );

    // 3. 64..=75 cols (70x32, Medium width where two_column == false) stays synced to compact push nav.
    let mid_narrow = Size::new(70, 32);
    let mut state = base_state();
    prepare_viewport(&mut state, mid_narrow);
    state.open_provider_manager(vec![sample_provider("env-ro", false)]);
    let _ = draw(&mut state, mid_narrow);
    assert_eq!(key(&mut state, KeyCode::Enter), ControllerEffect::None);
    assert!(
        matches!(
            state.overlay(),
            Some(Overlay::ProviderManager(m)) if m.focus() == ProviderWorkbenchFocus::Detail
        ),
        "70-col single-column ProviderWorkbench must push into Detail on Enter"
    );
}

#[test]
fn top_link_hover_tooltip_never_overwrites_header_row_on_ultrawide_spine() {
    let size = Size::new(156, 42);
    let mut state = base_state();
    state.push_timeline_item(TimelineItem::Assistant {
        text: "Top [HeaderSafe](https://example.com/very-long-url-that-wraps-near-top-of-viewport/path/segment) link.".to_owned(),
    });
    let base_buf = draw(&mut state, size);
    let header_before: String = (0..size.width).map(|x| base_buf[(x, 0)].symbol()).collect();
    let (link_x, link_y) = find_text_position(&base_buf, "HeaderSafe").expect("top link");
    assert!(
        link_y <= 5,
        "link should sit near top of timeline (y={link_y})"
    );

    handle_mouse_input(
        MouseInput::Move(Position::new(link_x, link_y)),
        size,
        &mut state,
    );
    let hovered_buf = render_to_buffer(&state, size.width, size.height);
    let header_after: String = (0..size.width)
        .map(|x| hovered_buf[(x, 0)].symbol())
        .collect();
    assert_eq!(
        header_before, header_after,
        "hover tooltip near top of timeline must never overwrite row 0 Header"
    );
    assert!(
        rendered_buffer_text(&hovered_buf).contains("example.com/very-long-url"),
        "hover tooltip should still render within timeline bounds"
    );
}

#[test]
fn cramped_dock_wheel_and_filtered_merged_strip_behave_safely() {
    let compact = Size::new(48, 38);
    let cramped = Size::new(48, 19);
    let mut state = base_state();
    seed_tasks_and_todos(&mut state);
    state.sync_background_processes(
        (0..7)
            .map(|i| {
                BackgroundProcessSummary::new(
                    BackgroundProcessId::new(format!("bg-{i}")).unwrap(),
                    format!("cargo run --bin worker-{i}"),
                    None,
                    BackgroundProcessState::Running { pid: 100 + i },
                )
                .with_display_name(Some(if i == 0 {
                    "watcher".to_owned()
                } else {
                    format!("worker-{i}")
                }))
            })
            .collect(),
    );
    state.push_timeline_item(TimelineItem::Assistant {
        text: (0..40)
            .map(|i| format!("row-{i:02}"))
            .collect::<Vec<_>>()
            .join("\n"),
    });
    // Set an active filter that hides all background processes in wide mode.
    state.task_dock_mut().set_filter(TaskDockFilter::Subagents);
    state.task_dock_mut().set_expanded(true);

    // 1. In Compact merged strip, Tasks tab shows unfiltered tasks, scrolls past the 5-row cap
    //    even while wide TaskDockFilter::Subagents yields 0 items, and [×] collapses the drawer.
    let buf = draw(&mut state, compact);
    let text = rendered_buffer_text(&buf);
    assert!(
        text.contains("watcher"),
        "merged Tasks drawer must show all tasks even when wide filter hides them:\n{text}"
    );
    let (row_x, row_y) = find_text_position(&buf, "watcher").expect("merged task row");
    handle_mouse_scroll_down(Position::new(row_x, row_y), compact, &mut state);
    assert!(
        state.task_dock().scroll() > 0,
        "wheel down on merged Tasks drawer must use unfiltered total count"
    );
    let (x_col, x_row) = find_text_position(&buf, "[×]").expect("merged drawer close chip");
    handle_mouse_input(
        MouseInput::Down(Position::new(x_col + 1, x_row)),
        compact,
        &mut state,
    );
    let compact_profile = cockpit_rects(compact, &state).profile;
    assert!(
        !state.task_dock().is_expanded() && !state.todo_dock().is_expanded_for(compact_profile)
    );

    // 2. In Cramped (48x19), forced 1-row dock ignores clicks and passes mouse wheel to timeline.
    state.task_dock_mut().set_expanded(true);
    let _ = draw(&mut state, cramped);
    let rects = cockpit_rects(cramped, &state);
    assert!(!state.todo_dock().is_expanded_for(rects.profile));
    let dock_rect = timeline_task_dock_rect(&state, rects.timeline, rects.profile);
    assert_eq!(dock_rect.height, 1);
    let before_scroll = state.timeline_scroll_offset();
    handle_mouse_scroll_up(
        Position::new(dock_rect.x + 2, dock_rect.y),
        cramped,
        &mut state,
    );
    assert!(
        state.timeline_scroll_offset() > before_scroll,
        "wheel over Cramped 1-row dock must scroll timeline instead of swallowing wheel"
    );
    state.task_dock_mut().set_expanded(false);
    handle_mouse_input(
        MouseInput::Down(Position::new(dock_rect.x + 2, dock_rect.y)),
        cramped,
        &mut state,
    );
    assert!(
        !state.task_dock().is_expanded(),
        "clicking Cramped 1-row dock must not silently expand hidden drawer"
    );
}

#[test]
fn command_details_compact_list_wheel_subagent_sync_and_skills_tiny_height() {
    // 1. CommandDetails compact list accepts wheel navigation without width-0 layout corruption.
    let compact = Size::new(48, 38);
    let mut state = base_state();
    let c1 = seed_finished_command(&mut state, "cd1", "echo one", "out-1");
    let c2 = seed_finished_command(&mut state, "cd2", "echo two", "out-2");
    prepare_viewport(&mut state, compact);
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::ALT),
            &mut state
        ),
        ControllerEffect::LoadCommandOutput(c2.clone())
    );
    apply_output(&mut state, &c2, Ok(CapturedOutput::Text("out-2".into())));
    let _ = draw(&mut state, compact);
    key(&mut state, KeyCode::Esc); // push to compact history list
    let list_buf = draw(&mut state, compact);
    let (item_x, item_y) = find_text_position(&list_buf, "echo one").expect("compact history row");
    assert_eq!(
        handle_mouse_scroll_up(Position::new(item_x, item_y), compact, &mut state),
        ControllerEffect::LoadCommandOutput(c1.clone())
    );
    assert_eq!(
        handle_mouse_scroll_down(Position::new(item_x, item_y), compact, &mut state),
        ControllerEffect::LoadCommandOutput(c2)
    );

    // 2. SubagentInspect on UltraWide: never double-centered, syncs child viewport, 1-4 row composer.
    let wide = Size::new(156, 42);
    let mut state = base_state();
    let mut projector = TuiProjector::default();
    projector.apply(
        RuntimeEvent::SubagentStarted {
            agent_id: SubagentId::new("sub-1").unwrap(),
            task_id: SubagentTaskId::new("task-1").unwrap(),
            source: source(),
        },
        &mut state,
    );
    let card_buf = draw(&mut state, wide);
    let (card_x, card_y) = find_text_position(&card_buf, "Subagent sub-1").expect("subagent card");
    handle_mouse_input(
        MouseInput::Down(Position::new(card_x, card_y)),
        wide,
        &mut state,
    );
    assert!(matches!(state.overlay(), Some(Overlay::SubagentInspect(_))));
    prepare_viewport(&mut state, wide);
    let base_tl = subagent_view_timeline_rect(&state, Rect::new(0, 0, wide.width, wide.height));
    assert!(
        base_tl.width > 120,
        "SubagentInspect must not double-center: {base_tl:?}"
    );
    let synced_size = match state.overlay() {
        Some(Overlay::SubagentInspect(v)) => v.child_state().viewport_size(),
        _ => panic!("expected SubagentInspect"),
    };
    assert_eq!(
        synced_size, wide,
        "SubagentInspect child state must sync viewport size"
    );
    if let Some(Overlay::SubagentInspect(v)) = state.overlay_mut() {
        v.child_state_mut().insert_input_str("a\nb\nc\nd\ne");
    }
    let grown_tl = subagent_view_timeline_rect(&state, Rect::new(0, 0, wide.width, wide.height));
    assert_eq!(
        base_tl.height - grown_tl.height,
        3,
        "Subagent composer auto-grows 1..=4 lines"
    );

    // 3. SkillsOverlay compact detail at body.height == 2 does not hit hidden [Insert $skill].
    let skill = SkillMetadata::new(
        "tiny-skill",
        "Check tiny height",
        PathBuf::from("skills/tiny-skill/SKILL.md"),
        PathBuf::from("/skills"),
    )
    .unwrap();
    let mut picker = SkillsOverlay::new(vec![skill]);
    picker.set_compact(true);
    picker.open_detail();
    // Area 48x6 -> modal inner.height = 4 -> back_bar = 2, body.height = 2 (< 3, footer hidden).
    let tiny = Rect::new(0, 0, 48, 6);
    for y in tiny.y..tiny.bottom() {
        assert_ne!(
            skills_overlay_pointer(tiny, &picker, Position::new(4, y)),
            Some(SkillsPointer::InsertSelected),
            "hidden [Insert $skill] must not register clicks when body.height == 2 (y={y})"
        );
    }
}

fn modal_row_inside_borders(buf: &ratatui::buffer::Buffer, size: Size, label: &str) -> String {
    let (left_x, right_x) = (0..size.height)
        .find_map(|y| {
            let left = (0..size.width).find(|&x| buf[(x, y)].symbol() == "╭")?;
            let right = (left + 1..size.width)
                .rev()
                .find(|&x| buf[(x, y)].symbol() == "╮")?;
            Some((left, right))
        })
        .expect("provider workbench rounded modal border");
    let modal_width = right_x - left_x + 1;
    let (_, y) = find_text_position(buf, label).unwrap_or_else(|| {
        panic!(
            "missing {label:?} at {size:?}:\n{}",
            rendered_buffer_text(buf)
        )
    });
    assert_eq!(
        buf[(left_x, y)].symbol(),
        "│",
        "left modal border intact on {label} row at {size:?}"
    );
    assert_eq!(
        buf[(right_x, y)].symbol(),
        "│",
        "right modal border intact on {label} row at {size:?}"
    );
    if modal_width >= 32 {
        assert_eq!(
            buf[(right_x - 1, y)].symbol(),
            " ",
            "content must not bleed into right inner padding on {label} row at {size:?}"
        );
    }
    (left_x + 1..right_x)
        .map(|x| buf[(x, y)].symbol())
        .collect()
}

fn render_add_provider_radio_rows(size: Size) -> (String, String) {
    let mut state = base_state();
    prepare_viewport(&mut state, size);
    state.open_provider_manager_adding(vec![sample_provider("alpha", true)]);
    let buf = draw(&mut state, size);
    (
        modal_row_inside_borders(&buf, size, "API type"),
        modal_row_inside_borders(&buf, size, "API protocol"),
    )
}

#[test]
fn provider_workbench_radio_pills_fit_modal_across_standard_compact_and_narrow_widths() {
    let wide_kinds = if cfg!(feature = "gemini") {
        "(●) OpenAI  ( ) Anthropic  ( ) Gemini"
    } else {
        "(●) OpenAI  ( ) Anthropic"
    };
    let wide_protocols = "(●) Responses  ( ) Chat Completions";

    // Standard two-column widths (104x28 and 96x26) render full wide pills cleanly inside borders.
    for size in [Size::new(104, 28), Size::new(96, 26), Size::new(72, 24)] {
        let (kind_row, proto_row) = render_add_provider_radio_rows(size);
        assert!(
            kind_row.contains(wide_kinds),
            "wide kind pills must render unclipped at {size:?}: {kind_row:?}"
        );
        assert!(
            !kind_row.contains("OpenAI-compatible"),
            "radio row must use concise OpenAI label at {size:?}: {kind_row:?}"
        );
        assert!(
            proto_row.contains(wide_protocols),
            "wide protocol pills must render unclipped at {size:?}: {proto_row:?}"
        );
    }

    // Compact tier widths (88x24 two-column, 54x24 single-column) switch to compact ● / ○ pills.
    for size in [Size::new(88, 24), Size::new(54, 24)] {
        let (kind_row, proto_row) = render_add_provider_radio_rows(size);
        let expected_kinds = if cfg!(feature = "gemini") {
            "● OpenAI ○ Anthropic ○ Gemini"
        } else {
            wide_kinds
        };
        assert!(
            kind_row.contains(expected_kinds),
            "expected {expected_kinds:?} at {size:?}: {kind_row:?}"
        );
        assert!(
            proto_row.contains("● Responses ○ Chat Completions"),
            "protocol pills must use compact tier at {size:?}: {proto_row:?}"
        );
    }

    // Ultra-narrow width (44x24) uses ◂ active ▸ (idx/len) fallback without overflowing borders.
    let (kind_44, proto_44) = render_add_provider_radio_rows(Size::new(44, 24));
    let expected_44_kind = if cfg!(feature = "gemini") {
        "◂ OpenAI ▸ (1/3)"
    } else {
        "● OpenAI ○ Anthropic"
    };
    assert!(
        kind_44.contains(expected_44_kind),
        "expected {expected_44_kind:?} at 44x24: {kind_44:?}"
    );
    assert!(
        proto_44.contains("◂ Responses ▸ (1/2)"),
        "protocol row must use ultra-narrow fallback at 44x24: {proto_44:?}"
    );

    // Extreme narrow width (32x24) drops the counter / truncates cleanly without breaching borders.
    let (kind_32, proto_32) = render_add_provider_radio_rows(Size::new(32, 24));
    assert!(
        kind_32.contains("◂ OpenAI ▸"),
        "kind row must drop counter when needed at 32x24: {kind_32:?}"
    );
    assert!(
        proto_32.contains("◂ Respons…"),
        "protocol row must truncate cleanly at 32x24: {proto_32:?}"
    );

    // Add-provider action description reflects enabled provider kinds.
    let mut state = base_state();
    let standard = Size::new(104, 28);
    prepare_viewport(&mut state, standard);
    state.open_provider_manager(vec![sample_provider("alpha", true)]);
    key(&mut state, KeyCode::Down);
    let desc_buf = draw(&mut state, standard);
    let (detail_x, heading_y) =
        find_text_position(&desc_buf, "Add provider").expect("Add provider heading");
    let right_x = (detail_x..standard.width)
        .rev()
        .find(|&x| desc_buf[(x, heading_y)].symbol() == "│")
        .expect("right modal border");
    let detail_text = (heading_y..standard.height)
        .map(|y| {
            (detail_x..right_x)
                .map(|x| desc_buf[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let expected_desc = if cfg!(feature = "gemini") {
        "Configure an OpenAI-compatible, Anthropic, or Gemini provider using an API key."
    } else {
        "Configure an OpenAI-compatible or Anthropic provider using an API key."
    };
    assert!(
        detail_text.contains(expected_desc),
        "Add-provider description mismatch: {detail_text}"
    );
}

#[test]
fn provider_workbench_hides_alias_row_shows_heading_badge_and_aligns_hits() {
    let standard = Size::new(104, 28);

    // 1. Add modal omits Config alias, updates heading badge live, fits narrow widths, and Tab skips directly to API type.
    for size in [
        Size::new(32, 24),
        Size::new(44, 24),
        Size::new(54, 24),
        Size::new(88, 24),
        standard,
    ] {
        let mut state = base_state();
        prepare_viewport(&mut state, size);
        state.open_provider_manager_adding(vec![sample_provider("alpha", true)]);
        let buf = draw(&mut state, size);
        let text = rendered_buffer_text(&buf);
        assert!(
            !text.contains("Config alias"),
            "Add form must omit Config alias at {size:?}:\n{text}"
        );
        let heading_row = modal_row_inside_borders(&buf, size, "Add provider");
        if size == standard {
            assert!(
                heading_row.contains("Add provider [draft · openai]"),
                "expected draft alias badge: {heading_row:?}"
            );
            handle_paste_event("OpenCode Gateway", &mut state);
            let updated_buf = draw(&mut state, size);
            let updated_heading = modal_row_inside_borders(&updated_buf, size, "Add provider");
            assert!(
                updated_heading.contains("Add provider [draft · opencode-gateway]"),
                "expected updated draft alias badge: {updated_heading:?}"
            );
            key(&mut state, KeyCode::Tab);
            assert!(matches!(
                state.overlay(),
                Some(Overlay::ProviderManager(m))
                    if m.detail_form().map(|f| f.selected_field()) == Some(ProviderFormField::Kind)
            ));
        }
    }

    // 2. Edit modal shows active/managed/config badges with alias and truncates long aliases cleanly across widths.
    let long_alias = "very-long-managed-provider-alias-for-narrow-check";
    let cases = [
        (
            "alpha",
            true,
            Some("alpha"),
            "Edit provider",
            "Edit provider [active · managed · alpha]",
        ),
        (
            "beta",
            true,
            Some("alpha"),
            "Edit provider",
            "Edit provider [managed · beta]",
        ),
        (
            "env-ro",
            false,
            Some("env-ro"),
            "Provider config (read-only)",
            "Provider config (read-only) [active · config · env-ro]",
        ),
        (
            "env-ro",
            false,
            Some("alpha"),
            "Provider config (read-only)",
            "Provider config (read-only) [config · env-ro]",
        ),
    ];
    for (alias, managed, active, heading, expected_badge) in cases {
        let mut state = base_state();
        if let Some(active_alias) = active {
            let mut prefs = TuiPreferences::default();
            prefs.provider = Some(active_alias.to_owned());
            state.replace_preferences(prefs);
        }
        prepare_viewport(&mut state, standard);
        state.open_provider_manager(vec![sample_provider(alias, managed)]);
        let buf = draw(&mut state, standard);
        let text = rendered_buffer_text(&buf);
        assert!(!text.contains("Config alias"), "{text}");
        let row = modal_row_inside_borders(&buf, standard, heading);
        assert!(row.contains(expected_badge), "got {row:?}");
    }
    for size in [Size::new(32, 24), Size::new(44, 24), standard] {
        let mut state = base_state();
        prepare_viewport(&mut state, size);
        state.open_provider_manager(vec![sample_provider(long_alias, true)]);
        if size != standard {
            let _ = draw(&mut state, size);
            key(&mut state, KeyCode::Enter);
        }
        let buf = draw(&mut state, size);
        let row = modal_row_inside_borders(&buf, size, "Edit provider");
        assert!(row.contains("Edit provider [managed ·"), "got {row:?}");
        assert!(
            row.contains(']'),
            "truncated badge keeps closing bracket: {row:?}"
        );
    }

    // 3. Pointer hit-testing and cursor positioning align on every field and action chip in the 9-field form.
    let mut state = base_state();
    prepare_viewport(&mut state, standard);
    state.open_provider_manager(vec![sample_provider("beta", true)]);
    let buf = draw(&mut state, standard);
    let area = Rect::new(0, 0, standard.width, standard.height);
    let manager = match state.overlay() {
        Some(Overlay::ProviderManager(m)) => m,
        other => panic!("expected ProviderManager, got {other:?}"),
    };
    let field_checks = [
        ("Provider name", ProviderFormField::DisplayName, true),
        ("API type", ProviderFormField::Kind, false),
        ("API protocol", ProviderFormField::Protocol, false),
        ("Base URL", ProviderFormField::BaseUrl, true),
        ("API key", ProviderFormField::ApiKey, false),
        ("Initial model", ProviderFormField::Model, true),
        ("Thinking mode", ProviderFormField::ReasoningEffort, true),
        ("Service tier", ProviderFormField::ServiceTier, false),
    ];
    for (label, expected_field, has_cursor) in field_checks {
        let (x, y) = find_text_position(&buf, label).expect(label);
        assert_eq!(
            provider_manager_pointer(area, manager, Position::new(x, y)),
            Some(ProviderWorkbenchPointer::Field(expected_field)),
            "clicking {label:?} must target {expected_field:?}"
        );
        if has_cursor {
            let mut cursor_state = state.clone();
            handle_mouse_input(
                MouseInput::Down(Position::new(x, y)),
                standard,
                &mut cursor_state,
            );
            let (_, cursor) =
                render_to_buffer_and_cursor(&cursor_state, standard.width, standard.height);
            assert_eq!(cursor.y, y, "cursor y must match {label:?} row");
        }
    }
    let chip_checks = [
        ("[Copy]", ProviderWorkbenchPointer::CopyApiKey),
        ("[Browse ▸]", ProviderWorkbenchPointer::BrowseModels),
        (
            "[Save provider]",
            ProviderWorkbenchPointer::Field(ProviderFormField::Save),
        ),
        ("[Test]", ProviderWorkbenchPointer::TestConnection),
        ("[Set active]", ProviderWorkbenchPointer::SetActive),
        ("[Delete]", ProviderWorkbenchPointer::DeleteSelected),
    ];
    for (chip, expected_pointer) in chip_checks {
        let (x, y) = find_text_position(&buf, chip).expect(chip);
        assert_eq!(
            provider_manager_pointer(area, manager, Position::new(x + 1, y)),
            Some(expected_pointer),
            "clicking {chip:?} must target {expected_pointer:?}"
        );
    }
}
