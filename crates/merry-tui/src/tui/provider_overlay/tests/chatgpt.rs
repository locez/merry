use crate::config::ConfiguredProviderKind;
use crate::tui::{
    controller::{ControllerEffect, handle_key_event},
    keymap::Keymap,
    provider_overlay::{ChatGptAccountSummary, ProviderListItem, ProviderOverlayAction},
    render::render_to_text,
    state::TuiState,
    theme::TuiTheme,
};
#[cfg(feature = "chatgpt-siwc")]
use crate::tui::{
    controller::{derive_tui_program_status, handle_mouse_input, handle_paste_event},
    overlay::Overlay,
    projector::TuiProjector,
    provider_overlay::{
        ChatGptAuthBadge, ChatGptDetailField, ModelPickerTarget, ProviderListSelection,
        ProviderWorkbenchFocus,
    },
    render::{render_to_buffer, render_to_buffer_and_cursor},
    state::TimelineItem,
    tests::{find_text_position, rendered_buffer_text},
    text_interaction::MouseInput,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
#[cfg(feature = "chatgpt-siwc")]
use merry::events::{ErrorInfo, RuntimeEvent, RuntimeEventSource, SessionId};
#[cfg(feature = "chatgpt-siwc")]
use ratatui::layout::{Position, Size};

fn test_state() -> TuiState {
    TuiState::new(
        "/repo".into(),
        "gpt-5.4".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    )
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

#[cfg(feature = "chatgpt-siwc")]
fn chatgpt_item(badge: ChatGptAuthBadge, model: Option<&str>) -> ProviderListItem {
    ProviderListItem::new(
        "chatgpt",
        "ChatGPT",
        ConfiguredProviderKind::ChatGptPlan,
        None,
        model,
    )
    .with_details(None, Some("medium".to_owned()))
    .with_chatgpt_account(Some(ChatGptAccountSummary {
        auth_badge: badge,
        email: (badge == ChatGptAuthBadge::SignedIn).then(|| "alice@example.com".to_owned()),
        subject_prefix: Some("auth0|abc123…".to_owned()),
        client_id_prefix: Some("app_1234567890…".to_owned()),
    }))
}

#[cfg(feature = "chatgpt-siwc")]
#[test]
fn empty_workbench_exposes_chatgpt_signin_via_keyboard_and_mouse() {
    let mut state = test_state();
    state.open_provider_manager(Vec::new());
    let size = Size::new(100, 26);
    let buffer = render_to_buffer(&state, size.width, size.height);
    let text = rendered_buffer_text(&buffer);
    assert!(
        text.contains("+ Sign in with ChatGPT") && text.contains("+ Add provider"),
        "{text}"
    );

    let expected = ControllerEffect::Provider(ProviderOverlayAction::StartChatGptLogin {
        alias: "chatgpt".to_owned(),
        reauth: false,
    });
    assert_eq!(
        handle_key_event(key(KeyCode::Char('c')), &mut state),
        expected
    );

    let (x, y) = (0..size.height)
        .rev()
        .find_map(|y| {
            let row: String = (0..size.width).map(|x| buffer[(x, y)].symbol()).collect();
            row.find("+ Sign in with ChatGPT")
                .map(|i| (row[..i].chars().count() as u16, y))
        })
        .expect("sign-in row");
    assert_eq!(
        handle_mouse_input(MouseInput::Down(Position::new(x, y)), size, &mut state),
        expected
    );

    assert_eq!(
        handle_key_event(key(KeyCode::Char('n')), &mut state),
        ControllerEffect::None
    );
    assert_eq!(
        handle_key_event(key(KeyCode::Esc), &mut state),
        ControllerEffect::None
    );
    assert!(
        matches!(state.overlay(), Some(Overlay::ProviderManager(m)) if m.focus() == ProviderWorkbenchFocus::List)
    );
}

#[cfg(feature = "chatgpt-siwc")]
#[test]
fn chatgpt_detail_pane_hides_api_key_fields_and_routes_actions() {
    let mut state = test_state();
    state.open_provider_manager(vec![chatgpt_item(ChatGptAuthBadge::SignedIn, None)]);
    let size = Size::new(104, 26);
    let buffer = render_to_buffer(&state, size.width, size.height);
    let text = rendered_buffer_text(&buffer);

    for must_have in [
        "ChatGPT account",
        "Signed in",
        "alice@example.com",
        "Default model",
        "[Browse ▸]",
        "Thinking mode",
        "Service tier",
        "[Re-authenticate]",
        "[Sign out]",
        "[Test]",
        "[Set active]",
        "[Delete]",
    ] {
        assert!(text.contains(must_have), "missing {must_have}:\n{text}");
    }
    for must_hide in [
        "API key",
        "Base URL",
        "API protocol",
        "+ Sign in with ChatGPT",
    ] {
        assert!(!text.contains(must_hide), "unexpected {must_hide}:\n{text}");
    }

    for (chip, expected) in [
        (
            "[Test]",
            ControllerEffect::Provider(ProviderOverlayAction::TestSavedProvider(
                "chatgpt".to_owned(),
            )),
        ),
        (
            "[Browse ▸]",
            ControllerEffect::Provider(ProviderOverlayAction::OpenModelPicker {
                alias: "chatgpt".to_owned(),
                target: ModelPickerTarget::ActiveProvider,
            }),
        ),
        (
            "[Re-authenticate]",
            ControllerEffect::Provider(ProviderOverlayAction::StartChatGptLogin {
                alias: "chatgpt".to_owned(),
                reauth: true,
            }),
        ),
        (
            "[Sign out]",
            ControllerEffect::Provider(ProviderOverlayAction::SignOutChatGpt("chatgpt".to_owned())),
        ),
    ] {
        let (x, y) = find_text_position(&buffer, chip).unwrap_or_else(|| panic!("missing {chip}"));
        assert_eq!(
            handle_mouse_input(MouseInput::Down(Position::new(x, y)), size, &mut state),
            expected
        );
    }

    assert_eq!(
        handle_key_event(key(KeyCode::Down), &mut state),
        ControllerEffect::None
    );
    use crate::config::ChatGptPlanSettingPatch as Patch;
    use merry::providers::OpenAiServiceTier;
    assert!(
        matches!(handle_key_event(key(KeyCode::Right), &mut state), ControllerEffect::Provider(ProviderOverlayAction::UpdateChatGptSetting { ref alias, change: Patch::ReasoningEffort(Some(_)) }) if alias == "chatgpt")
    );
    assert!(
        matches!(handle_key_event(key(KeyCode::Backspace), &mut state), ControllerEffect::Provider(ProviderOverlayAction::UpdateChatGptSetting { ref alias, change: Patch::ReasoningEffort(None) }) if alias == "chatgpt")
    );
    assert_eq!(
        handle_key_event(key(KeyCode::Down), &mut state),
        ControllerEffect::None
    );
    assert!(
        matches!(handle_key_event(key(KeyCode::Right), &mut state), ControllerEffect::Provider(ProviderOverlayAction::UpdateChatGptSetting { ref alias, change: Patch::ServiceTier(Some(OpenAiServiceTier::Ultrafast)) }) if alias == "chatgpt")
    );
    assert!(
        matches!(handle_key_event(key(KeyCode::Backspace), &mut state), ControllerEffect::Provider(ProviderOverlayAction::UpdateChatGptSetting { ref alias, change: Patch::ServiceTier(None) }) if alias == "chatgpt")
    );
}

#[cfg(feature = "chatgpt-siwc")]
#[test]
fn chatgpt_login_waiting_view_supports_copy_url_ssh_paste_and_esc_cancel() {
    let mut state = test_state();
    state.open_provider_manager(Vec::new());
    let m = state.provider_manager_mut().unwrap();
    m.begin_chatgpt_login("chatgpt".to_owned(), false);
    m.update_chatgpt_login_started(
        "https://auth.openai.com/oauth/authorize?client_id=test".to_owned(),
        "http://127.0.0.1:1455/auth/callback".to_owned(),
    );

    let text = render_to_text(&state, 100, 26);
    assert!(
        text.contains("Waiting for ChatGPT sign-in")
            && text.contains("[Copy URL]")
            && text.contains("[Cancel]"),
        "{text}"
    );
    assert_eq!(
        handle_key_event(key(KeyCode::Char('y')), &mut state),
        ControllerEffect::Provider(ProviderOverlayAction::CopyChatGptAuthorizeUrl(
            "https://auth.openai.com/oauth/authorize?client_id=test".to_owned()
        ))
    );
    assert_eq!(
        handle_key_event(key(KeyCode::Esc), &mut state),
        ControllerEffect::Provider(ProviderOverlayAction::CancelChatGptLogin)
    );

    let m = state.provider_manager_mut().unwrap();
    m.begin_chatgpt_login("chatgpt".to_owned(), true);
    m.update_chatgpt_login_started(
        "https://auth.openai.com/oauth/authorize?client_id=ssh".to_owned(),
        "http://127.0.0.1:1455/auth/callback".to_owned(),
    );
    for (w, h) in [(100, 26), (54, 20)] {
        let (_, cursor) = render_to_buffer_and_cursor(&state, w, h);
        assert!(cursor.x < w && cursor.y < h);
    }
    assert!(render_to_text(&state, 104, 26).contains("ssh -L 1455:127.0.0.1:1455 <host>"));
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            &mut state
        ),
        ControllerEffect::Provider(ProviderOverlayAction::CopyChatGptAuthorizeUrl(
            "https://auth.openai.com/oauth/authorize?client_id=ssh".to_owned()
        ))
    );

    handle_paste_event(
        "http://127.0.0.1:1455/auth/callback?code=c123&state=s456\n",
        &mut state,
    );
    assert_eq!(
        handle_key_event(key(KeyCode::Enter), &mut state),
        ControllerEffect::Provider(ProviderOverlayAction::SubmitChatGptCallbackUrl(
            "http://127.0.0.1:1455/auth/callback?code=c123&state=s456".to_owned()
        ))
    );
}

#[cfg(feature = "chatgpt-siwc")]
#[test]
fn auth_blocked_on_managed_chatgpt_appends_recovery_hint_and_clears_on_ack() {
    let mut projector = TuiProjector::default();
    let mut state = test_state();
    state.set_current_provider_is_managed_chatgpt(true);
    projector.apply(
        RuntimeEvent::RunFailed {
            diagnostic: ErrorInfo::new("model_authentication", "ChatGPT session expired").unwrap(),
            source: RuntimeEventSource::new(SessionId::new("sess-1").unwrap(), 1),
        },
        &mut state,
    );
    assert_eq!(
        derive_tui_program_status(&state),
        crate::program_status::ProgramStatusReport::blocked(
            crate::program_status::ProgramStatusKind::Auth,
            "ChatGPT session expired",
        )
    );
    let body = state
        .timeline()
        .iter()
        .find_map(|i| match i {
            TimelineItem::Diagnostic { body, .. } => Some(body.as_str()),
            _ => None,
        })
        .unwrap();
    assert!(
        body.contains("Run /providers (or merry auth login chatgpt) to sign in again"),
        "{body}"
    );

    state.acknowledge_turn_outcome();
    assert_eq!(
        derive_tui_program_status(&state),
        crate::program_status::ProgramStatusReport::idle()
    );

    let mut host = test_state();
    host.set_current_provider_is_managed_chatgpt(false);
    projector.apply(
        RuntimeEvent::RunFailed {
            diagnostic: ErrorInfo::new("model_authentication", "Invalid API key").unwrap(),
            source: RuntimeEventSource::new(SessionId::new("sess-2").unwrap(), 1),
        },
        &mut host,
    );
    let host_body = host
        .timeline()
        .iter()
        .find_map(|i| match i {
            TimelineItem::Diagnostic { body, .. } => Some(body.as_str()),
            _ => None,
        })
        .unwrap();
    assert!(
        !host_body.contains("merry auth login chatgpt"),
        "{host_body}"
    );
}

#[cfg(not(feature = "chatgpt-siwc"))]
#[test]
fn feature_off_hides_chatgpt_login_ui_and_renders_fail_closed_detail() {
    let mut state = test_state();
    state.open_provider_manager(Vec::new());
    assert!(!render_to_text(&state, 100, 26).contains("+ Sign in with ChatGPT"));
    assert_eq!(
        handle_key_event(key(KeyCode::Char('c')), &mut state),
        ControllerEffect::None
    );

    let item = ProviderListItem::new(
        "chatgpt",
        "ChatGPT",
        ConfiguredProviderKind::ChatGptPlan,
        None,
        Some("gpt-5.4"),
    )
    .with_chatgpt_account(Some(ChatGptAccountSummary::feature_disabled()));
    state.open_provider_manager(vec![item]);
    let text = render_to_text(&state, 104, 26);
    assert!(
        text.contains("Unavailable (feature off)")
            && !text.contains("[Sign in]")
            && !text.contains("API key"),
        "{text}"
    );
    assert_eq!(
        handle_key_event(key(KeyCode::Char('t')), &mut state),
        ControllerEffect::Provider(ProviderOverlayAction::TestSavedProvider(
            "chatgpt".to_owned()
        ))
    );
}

#[cfg(feature = "chatgpt-siwc")]
#[test]
fn actions_highlight_matches_enter_and_navigation_steps_into_action_rows() {
    let mut state = test_state();
    state.open_provider_manager(vec![chatgpt_item(
        ChatGptAuthBadge::SignedIn,
        Some("gpt-5.4"),
    )]);
    state
        .provider_manager_mut()
        .unwrap()
        .focus_chatgpt_detail_field(ChatGptDetailField::Actions);
    let text = render_to_text(&state, 104, 26);
    assert!(
        text.lines()
            .any(|l| l.contains("▌") && l.contains("[Set active]")),
        "{text}"
    );
    assert_eq!(
        handle_key_event(key(KeyCode::Enter), &mut state),
        ControllerEffect::Provider(ProviderOverlayAction::SelectProvider("chatgpt".to_owned()))
    );

    for (badge, chip, reauth) in [
        (ChatGptAuthBadge::SignedOut, "[Sign in]", false),
        (ChatGptAuthBadge::ReauthRequired, "[Re-authenticate]", true),
    ] {
        let mut s = test_state();
        s.open_provider_manager(vec![chatgpt_item(badge, Some("gpt-5.4"))]);
        s.provider_manager_mut()
            .unwrap()
            .focus_chatgpt_detail_field(ChatGptDetailField::Actions);
        let t = render_to_text(&s, 104, 26);
        assert!(
            t.lines().any(|l| l.contains("▌") && l.contains(chip)),
            "{t}"
        );
        assert_eq!(
            handle_key_event(key(KeyCode::Enter), &mut s),
            ControllerEffect::Provider(ProviderOverlayAction::StartChatGptLogin {
                alias: "chatgpt".to_owned(),
                reauth
            })
        );
    }

    // Read-only omits Delete; navigation steps past providers into + Add / + Sign in with ChatGPT.
    let mut ro = test_state();
    ro.open_provider_manager(vec![
        chatgpt_item(ChatGptAuthBadge::SignedIn, Some("gpt-5.4")).with_managed(false),
    ]);
    let ro_text = render_to_text(&ro, 104, 26);
    assert!(
        !ro_text.contains("[Delete]") && !ro_text.contains("D Delete"),
        "{ro_text}"
    );

    let mut nav = test_state();
    nav.open_provider_manager(vec![ProviderListItem::new(
        "alpha",
        "Alpha",
        ConfiguredProviderKind::OpenAiCompatible,
        None,
        Some("gpt-4.1"),
    )]);
    for expected in [
        ProviderListSelection::AddProvider,
        ProviderListSelection::SignInChatGpt,
    ] {
        assert_eq!(
            handle_key_event(key(KeyCode::Down), &mut nav),
            ControllerEffect::None
        );
        assert!(
            matches!(nav.overlay(), Some(Overlay::ProviderManager(m)) if m.list_selection() == expected)
        );
    }
    let rendered = render_to_text(&nav, 100, 26);
    assert!(
        rendered
            .lines()
            .any(|l| l.contains("▌") && l.contains("+ Sign in with ChatGPT"))
            && !rendered.contains("No providers configured yet")
    );
    assert_eq!(
        handle_key_event(key(KeyCode::Enter), &mut nav),
        ControllerEffect::Provider(ProviderOverlayAction::StartChatGptLogin {
            alias: "chatgpt".to_owned(),
            reauth: false
        })
    );
}

#[test]
fn sole_configured_provider_is_active_and_protected_from_delete() {
    use crate::config::{MerryConfig, XdgPaths};
    use crate::tui::preferences::{TuiPreferences, TuiSettingsDefaults};
    use std::path::PathBuf;

    let paths = XdgPaths::from_parts(PathBuf::from("/home/alice"), None, None);
    let config = MerryConfig::load_with_managed_from_text(
        None,
        Some("version = 1\n\n[providers.chatgpt]\ntype = \"chatgpt-plan\"\ndefault_model = \"gpt-5.4\"\n"),
        &paths,
    ).unwrap().unwrap();
    let mut state = test_state();
    state.configure_preferences(
        TuiPreferences::default(),
        TuiSettingsDefaults::from_config(Some(&config)).unwrap(),
    );
    assert_eq!(state.current_provider_alias(), Some("chatgpt"));
    state.open_provider_manager(vec![ProviderListItem::new(
        "chatgpt",
        "ChatGPT",
        ConfiguredProviderKind::ChatGptPlan,
        None,
        Some("gpt-5.4"),
    )]);
    assert_eq!(
        handle_key_event(key(KeyCode::Char('d')), &mut state),
        ControllerEffect::None
    );
}
