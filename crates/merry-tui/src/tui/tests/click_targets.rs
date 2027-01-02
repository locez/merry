use crate::{
    config::ConfiguredProviderKind,
    tui::{
        controller::{ControllerEffect, handle_mouse_input},
        keymap::Keymap,
        overlay::Overlay,
        provider_overlay::{
            ModelListItem, ModelPickerTarget, ProviderListItem, ProviderOverlayAction,
        },
        render::{prepare_viewport, render_to_buffer, render_to_text},
        state::{TimelineItem, TuiState},
        tests::rendered_buffer_text,
        text_interaction::MouseInput,
        theme::TuiTheme,
    },
};
use merry::events::AgentRunState;
use merry::providers::OpenAiProtocol;
use ratatui::{buffer::Buffer, layout::Position, layout::Size};

fn state() -> TuiState {
    TuiState::new(
        "/repo".into(),
        "click-model".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    )
}

fn draw(state: &mut TuiState, size: Size) -> Buffer {
    prepare_viewport(state, size);
    render_to_buffer(state, size.width, size.height)
}

fn point(buffer: &Buffer, text: &str) -> Position {
    let (column, row) = find_text_position(buffer, text)
        .unwrap_or_else(|| panic!("missing {text}:\n{}", rendered_buffer_text(buffer)));
    Position::new(column, row)
}

fn find_text_position(buffer: &Buffer, needle: &str) -> Option<(u16, u16)> {
    let area = buffer.area;
    for y in area.y..area.y + area.height {
        let mut row = String::new();
        for x in area.x..area.x + area.width {
            row.push_str(buffer[(x, y)].symbol());
        }
        if let Some(byte_index) = row.find(needle) {
            let x = row[..byte_index].chars().count();
            return Some((u16::try_from(x).ok()?, y));
        }
    }
    None
}

fn click(state: &mut TuiState, size: Size, position: Position) -> ControllerEffect {
    let effect = handle_mouse_input(MouseInput::Down(position), size, state);
    assert_eq!(
        handle_mouse_input(MouseInput::Up(position), size, state),
        ControllerEffect::None
    );
    effect
}

#[test]
fn status_commands_chip_opens_the_palette_and_a_row_click_opens_settings() {
    let mut state = state();
    let size = Size::new(80, 24);
    let buffer = draw(&mut state, size);

    assert_eq!(
        click(&mut state, size, point(&buffer, "[commands]")),
        ControllerEffect::None
    );
    assert!(matches!(state.overlay(), Some(Overlay::CommandPalette(_))));

    let buffer = draw(&mut state, size);
    assert_eq!(
        click(&mut state, size, point(&buffer, "Settings")),
        ControllerEffect::None
    );
    assert!(matches!(state.overlay(), Some(Overlay::Settings(_))));

    let buffer = draw(&mut state, size);
    assert_eq!(
        click(&mut state, size, point(&buffer, "Shortcuts")),
        ControllerEffect::None
    );
    assert!(matches!(
        state.overlay(),
        Some(Overlay::Settings(settings))
            if settings.category() == crate::tui::settings_overlay::SettingsCategory::Shortcuts
    ));
    let buffer = draw(&mut state, size);
    let rendered = crate::tui::tests::rendered_buffer_text(&buffer);
    assert!(rendered.contains("Command palette"));
}

#[test]
fn header_model_click_opens_the_model_picker_for_the_active_provider() {
    let mut state = state();
    let mut preferences = state.preferences().clone();
    preferences.provider = Some("opencode".to_owned());
    state.replace_preferences(preferences);
    let size = Size::new(100, 24);
    let buffer = draw(&mut state, size);

    assert_eq!(
        click(&mut state, size, point(&buffer, "click-model")),
        ControllerEffect::Provider(ProviderOverlayAction::OpenModelPicker {
            alias: "opencode".to_owned(),
            target: ModelPickerTarget::QuickSwitch,
        })
    );
}

#[test]
fn header_model_click_opens_providers_when_no_provider_is_selected() {
    let mut state = state();
    let size = Size::new(100, 24);
    let buffer = draw(&mut state, size);

    assert_eq!(
        click(&mut state, size, point(&buffer, "click-model")),
        ControllerEffect::Provider(ProviderOverlayAction::OpenProviderManager)
    );
}

#[test]
fn stop_and_follow_chips_use_the_same_actions_as_the_keyboard() {
    let mut state = state();
    state.push_timeline_item(TimelineItem::User {
        text: "previous question".to_owned(),
    });
    state.jump_to_previous_user_input();
    state.set_run_state(AgentRunState::RunningModel);
    let size = Size::new(100, 24);
    let buffer = draw(&mut state, size);

    assert_eq!(
        click(&mut state, size, point(&buffer, "[Esc stop]")),
        ControllerEffect::Interrupt
    );

    let buffer = draw(&mut state, size);
    assert_eq!(
        click(&mut state, size, point(&buffer, "[follow]")),
        ControllerEffect::None
    );
    assert!(!state.is_timeline_detached());

    // Scrolled-up detached review also exposes and responds to [follow].
    state.scroll_timeline_up_by(5);
    let buffer = draw(&mut state, size);
    assert_eq!(
        click(&mut state, size, point(&buffer, "[follow]")),
        ControllerEffect::None
    );
    assert!(!state.is_timeline_detached());
}

#[test]
fn completion_row_click_accepts_a_slash_command() {
    let mut state = state();
    state.insert_input_str("/he");
    let size = Size::new(80, 24);
    let buffer = draw(&mut state, size);

    assert_eq!(
        click(&mut state, size, point(&buffer, "/help")),
        ControllerEffect::None
    );
    let rendered = render_to_text(&state, size.width, size.height);
    assert!(rendered.contains("Command help"));
    assert!(state.input_text().is_empty());
}

#[test]
fn permission_options_note_fold_and_dialog_close_are_clickable() {
    use crate::permission_prompt::{
        PermissionOptionAction, PermissionReviewView, build_permission_options,
    };

    let mut state = state();
    state.open_permission_review_view(PermissionReviewView {
        approval_id: "approval-9".to_owned(),
        title: "Network access".to_owned(),
        sandbox_badge: Some("Sandbox: workspace (rw)".to_owned()),
        actor_label: None,
        command: "line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8".to_owned(),
        is_file_action: false,
        is_session_handoff: false,
        cwd: ".".to_owned(),
        capabilities: vec![crate::permission_prompt::PermissionCapabilityBadge::Network],
        triggers: Vec::new(),
        protected_target: false,
        allows_session_scope: true,
        allows_workspace_persistence: false,
        is_high_risk: false,
        agent_reason: None,
        fallback: None,
        options: build_permission_options(
            &[crate::permission_prompt::PermissionCapabilityBadge::Network],
            true,
            false,
        ),
        ai_reviewer_active: true,
        queue_total: 1,
        queue_previews: Vec::new(),
        plain_body: None,
    });
    let size = Size::new(86, 26);
    let buffer = draw(&mut state, size);

    // Clicking [Full] expands the dock to FullScreen so the full command is visible.
    assert_eq!(
        click(&mut state, size, point(&buffer, "[Full]")),
        ControllerEffect::None
    );
    let expanded = draw(&mut state, size);
    assert!(rendered_buffer_text(&expanded).contains("line8"));
    assert!(rendered_buffer_text(&expanded).contains("[Dock]"));

    // Clicking the Note input focuses it without submitting.
    assert_eq!(
        click(&mut state, size, point(&expanded, "Note (Tab/n):")),
        ControllerEffect::None
    );
    assert!(
        state
            .permission_dock()
            .is_some_and(|dock| dock.is_note_focused())
    );

    // Single-clicking option 2 only moves focus (no accidental single-click submit!)
    // and updates the Confirm button label.
    assert_eq!(
        click(&mut state, size, point(&expanded, "2. Allow for session")),
        ControllerEffect::None
    );
    assert_eq!(
        state.permission_dock().map(|dock| dock.selected_option()),
        Some(1)
    );
    let selected = draw(&mut state, size);
    assert!(rendered_buffer_text(&selected).contains("[ Confirm: Allow session ↵ ]"));

    // Clicking [ Confirm: Allow session ↵ ] submits AllowSession.
    assert_eq!(
        click(&mut state, size, point(&selected, "Confirm: Allow session")),
        ControllerEffect::ResolvePermission {
            approval_id: "approval-9".to_owned(),
            action: PermissionOptionAction::AllowSession,
            note: None,
        }
    );
    state.dismiss_permission_review();

    state.show_info_dialog("Notice", "Saved the provider".to_owned());
    let buffer = draw(&mut state, size);
    assert_eq!(
        click(&mut state, size, point(&buffer, "[Close]")),
        ControllerEffect::None
    );
    assert!(state.overlay().is_none());
}

#[test]
fn provider_and_model_and_reasoning_rows_activate_on_click() {
    let mut state = state();
    state.open_provider_manager(vec![
        ProviderListItem::new(
            "alpha",
            "Alpha Provider",
            ConfiguredProviderKind::OpenAiCompatible,
            Some(OpenAiProtocol::ChatCompletions),
            Some("alpha-model"),
        ),
        ProviderListItem::new(
            "beta",
            "Beta Provider",
            ConfiguredProviderKind::OpenAiCompatible,
            Some(OpenAiProtocol::Responses),
            Some("beta-model"),
        ),
    ]);
    let size = Size::new(100, 30);
    let buffer = draw(&mut state, size);
    // In the two-column Provider Workbench, clicking a provider in the left list
    // selects it into the right-hand inline editor; clicking [Set active] activates it.
    assert_eq!(
        click(&mut state, size, point(&buffer, "Beta Provider")),
        ControllerEffect::None
    );
    let updated = draw(&mut state, size);
    assert_eq!(
        click(&mut state, size, point(&updated, "[Set active]")),
        ControllerEffect::Provider(ProviderOverlayAction::SelectProvider("beta".to_owned()))
    );

    state.open_model_picker(
        "alias".to_owned(),
        "Alias".to_owned(),
        vec![
            ModelListItem::new("model-one", None),
            ModelListItem::new("model-two", None),
        ],
    );
    let buffer = draw(&mut state, size);
    assert_eq!(
        click(&mut state, size, point(&buffer, "model-two")),
        ControllerEffect::Provider(ProviderOverlayAction::SelectModel {
            alias: "alias".to_owned(),
            model: "model-two".to_owned(),
            target: ModelPickerTarget::ActiveProvider,
        })
    );

    assert!(state.open_reasoning_picker_with_initial(
        "alias".to_owned(),
        "picked-model".to_owned(),
        Some("high"),
        None,
        ModelPickerTarget::QuickReasoning,
    ));
    let buffer = draw(&mut state, size);
    let effect = click(&mut state, size, point(&buffer, "medium"));
    match effect {
        ControllerEffect::Provider(ProviderOverlayAction::SelectReasoning {
            alias,
            model,
            reasoning_effort,
            target,
        }) => {
            assert_eq!(alias, "alias");
            assert_eq!(model, "picked-model");
            assert_eq!(
                reasoning_effort.as_ref().map(|e| e.as_str()),
                Some("medium")
            );
            assert_eq!(target, ModelPickerTarget::QuickReasoning);
        }
        other => panic!("unexpected effect: {other:?}"),
    }
}

#[test]
fn streamlined_status_chips_show_only_active_controls_and_review_plan_when_awaiting() {
    use crate::tui::click_target::{StatusAction as A, status_actions};
    use merry::events::{PlanDocument, PlanDocumentStatus as S, PlanDocumentSummary, PlanId};

    let (mut st, sz) = (state(), Size::new(100, 24));
    assert_eq!(status_actions(&st), [A::Commands]);
    st.set_run_state(AgentRunState::RunningModel);
    assert_eq!(status_actions(&st), [A::Commands, A::Stop]);
    st.set_run_state(AgentRunState::WaitingForInput);

    let mk = |status| PlanDocument {
        summary: PlanDocumentSummary {
            id: PlanId::new("plan-1").unwrap(),
            title: "Refactor".into(),
            file_name: "001-refactor.md".into(),
            workspace_path: None,
            status,
            revision: 1,
            created_at_ms: 1,
            updated_at_ms: 2,
        },
        content: "# Refactor".into(),
    };
    st.plan_mut().upsert_plan(mk(S::Approved));
    assert_eq!(status_actions(&st), [A::Commands]);
    assert!(!render_to_text(&st, 100, 24).contains("1 plan"));

    st.plan_mut().upsert_plan(mk(S::AwaitingApproval));
    assert_eq!(status_actions(&st), [A::Commands, A::Plan]);
    let buf = draw(&mut st, sz);
    let want = ControllerEffect::Plan(crate::tui::plan_controller::PlanEffect::RefreshPlans);
    assert_eq!(click(&mut st, sz, point(&buf, "[Review Plan]")), want);
    assert!(matches!(st.overlay(), Some(Overlay::PlanView(_))));
    st.close_overlay();

    st.toggle_comment_mode();
    let cbuf = draw(&mut st, sz);
    assert_eq!(
        click(&mut st, sz, point(&cbuf, "[commenting]")),
        ControllerEffect::None
    );
    assert!(!st.is_commenting());
}

#[test]
fn streaming_footer_surfaces_esc_stop_shortcut_and_click_target_across_viewports() {
    let mut state = state();
    state.set_run_state(AgentRunState::RunningModel);
    state.push_timeline_item(TimelineItem::Assistant {
        text: "streaming partial reply".to_owned(),
    });

    for size in [Size::new(80, 24), Size::new(120, 36), Size::new(160, 40)] {
        let buffer = draw(&mut state, size);
        let status_row = rendered_buffer_text(&buffer)
            .lines()
            .last()
            .unwrap_or_default()
            .to_owned();
        assert!(
            status_row.contains("Responding…") && status_row.contains("[Esc stop]"),
            "expected streaming status and [Esc stop] at {}x{}, got: {status_row}",
            size.width,
            size.height
        );
        assert_eq!(
            click(&mut state, size, point(&buffer, "[Esc stop]")),
            ControllerEffect::Interrupt,
            "clicking [Esc stop] at {}x{} should interrupt",
            size.width,
            size.height
        );
    }

    // Custom interrupt binding updates the chip label and click target consistently.
    let mut custom = TuiState::new(
        "/repo".into(),
        "click-model".to_owned(),
        Keymap::from_config(&crate::config::TuiKeymapToml {
            interrupt: Some("ctrl+c".to_owned()),
            ..crate::config::TuiKeymapToml::default()
        })
        .unwrap(),
        TuiTheme::default(),
    );
    custom.set_run_state(AgentRunState::RunningModel);
    let size = Size::new(80, 24);
    let buffer = draw(&mut custom, size);
    assert_eq!(
        click(&mut custom, size, point(&buffer, "[Ctrl+C stop]")),
        ControllerEffect::Interrupt
    );
}
