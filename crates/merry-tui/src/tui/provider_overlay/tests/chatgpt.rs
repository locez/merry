use crate::config::ConfiguredProviderKind;
use crate::tui::{
    controller::{ControllerEffect, handle_key_event},
    keymap::Keymap,
    provider_overlay::{ChatGptAccountSummary, ProviderListItem},
    render::render_to_text,
    state::TuiState,
    theme::TuiTheme,
};
#[cfg(feature = "chatgpt-siwc")]
use crate::tui::{
    controller::{derive_tui_program_status, handle_mouse_input, handle_paste_event},
    overlay::Overlay,
    projector::TuiProjector,
    provider_overlay::{ChatGptAuthBadge, ProviderWorkbenchFocus},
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

#[cfg(feature = "chatgpt-siwc")]
fn signed_in_chatgpt_item() -> ProviderListItem {
    ProviderListItem::new(
        "chatgpt",
        "ChatGPT",
        ConfiguredProviderKind::ChatGptPlan,
        None,
        None,
    )
    .with_details(None, Some("medium".to_owned()))
    .with_chatgpt_account(Some(ChatGptAccountSummary {
        auth_badge: ChatGptAuthBadge::SignedIn,
        email: Some("alice@example.com".to_owned()),
        subject_prefix: Some("auth0|abc123…".to_owned()),
        client_id_prefix: Some("app_1234567890…".to_owned()),
    }))
}

#[cfg(feature = "chatgpt-siwc")]
#[test]
fn empty_workbench_exposes_chatgpt_signin_via_keyboard_and_mouse() {
    let mut state = test_state();
    state.open_provider_manager(Vec::new());

    let Some(Overlay::ProviderManager(manager)) = state.overlay() else {
        panic!("provider manager overlay should be open");
    };
    assert_eq!(manager.focus(), ProviderWorkbenchFocus::List);
    assert!(manager.show_chatgpt_signin_entry());

    let size = Size::new(100, 26);
    let buffer = render_to_buffer(&state, size.width, size.height);
    let text = rendered_buffer_text(&buffer);
    assert!(text.contains("+ Sign in with ChatGPT"), "{text}");
    assert!(text.contains("+ Add provider"), "{text}");
    assert!(
        text.contains("Press C or click + Sign in with ChatGPT"),
        "{text}"
    );

    // Keyboard shortcut `C` launches ChatGPT sign-in without being eaten by an API-key input.
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::StartChatGptLogin {
            alias: "chatgpt".to_owned(),
            reauth: false,
        }
    );

    // Mouse click on the left-column `+ Sign in with ChatGPT` action row hits the same action.
    let (x, y) = (0..size.height)
        .rev()
        .find_map(|y| {
            let mut row = String::new();
            for x in 0..size.width {
                row.push_str(buffer[(x, y)].symbol());
            }
            row.find("+ Sign in with ChatGPT")
                .map(|byte_idx| (row[..byte_idx].chars().count() as u16, y))
        })
        .expect("left-column sign-in row rendered");
    assert_eq!(
        handle_mouse_input(MouseInput::Down(Position::new(x, y)), size, &mut state),
        ControllerEffect::StartChatGptLogin {
            alias: "chatgpt".to_owned(),
            reauth: false,
        }
    );

    // Entering `+ Add provider` and pressing Esc returns to the empty workbench list.
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::None
    );
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut state),
        ControllerEffect::None
    );
    let Some(Overlay::ProviderManager(manager)) = state.overlay() else {
        panic!("empty workbench should remain open after Esc from inline add form");
    };
    assert_eq!(manager.focus(), ProviderWorkbenchFocus::List);
}

#[cfg(feature = "chatgpt-siwc")]
#[test]
fn chatgpt_detail_pane_hides_api_key_fields_and_routes_actions() {
    let mut state = test_state();
    state.open_provider_manager(vec![signed_in_chatgpt_item()]);

    let size = Size::new(104, 26);
    let buffer = render_to_buffer(&state, size.width, size.height);
    let text = rendered_buffer_text(&buffer);

    assert!(text.contains("ChatGPT account"), "{text}");
    assert!(text.contains("Signed in"), "{text}");
    assert!(text.contains("alice@example.com"), "{text}");
    assert!(text.contains("app_1234567890"), "{text}");
    assert!(text.contains("Default model"), "{text}");
    assert!(text.contains("[Browse ▸]"), "{text}");
    assert!(text.contains("Thinking mode"), "{text}");
    assert!(text.contains("medium"), "{text}");
    assert!(text.contains("[Re-authenticate]"), "{text}");
    assert!(text.contains("[Sign out]"), "{text}");
    assert!(text.contains("[Test]"), "{text}");
    assert!(text.contains("[Set active]"), "{text}");
    assert!(text.contains("[Delete]"), "{text}");

    // Must NOT render API-key provider fields or duplicate the left-column sign-in row.
    assert!(!text.contains("API key"), "{text}");
    assert!(!text.contains("Base URL"), "{text}");
    assert!(!text.contains("API protocol"), "{text}");
    assert!(!text.contains("Service tier"), "{text}");
    assert!(!text.contains("+ Sign in with ChatGPT"), "{text}");

    // Test button uses `TestSavedProvider` (discover_and_cache), NOT `ProviderDiscoveryDraft`.
    let (x, y) = find_text_position(&buffer, "[Test]").expect("test chip rendered");
    assert_eq!(
        handle_mouse_input(MouseInput::Down(Position::new(x, y)), size, &mut state),
        ControllerEffect::TestSavedProvider("chatgpt".to_owned())
    );

    // `[Browse ▸]` opens the model picker even when `default_model` is None.
    let (x, y) = find_text_position(&buffer, "[Browse ▸]").expect("browse chip rendered");
    assert_eq!(
        handle_mouse_input(MouseInput::Down(Position::new(x, y)), size, &mut state),
        ControllerEffect::OpenModelPicker("chatgpt".to_owned())
    );

    // `[Re-authenticate]` triggers reauth=true; `[Sign out]` triggers sign-out.
    let (x, y) =
        find_text_position(&buffer, "[Re-authenticate]").expect("re-authenticate chip rendered");
    assert_eq!(
        handle_mouse_input(MouseInput::Down(Position::new(x, y)), size, &mut state),
        ControllerEffect::StartChatGptLogin {
            alias: "chatgpt".to_owned(),
            reauth: true,
        }
    );
    let (x, y) = find_text_position(&buffer, "[Sign out]").expect("sign out chip rendered");
    assert_eq!(
        handle_mouse_input(MouseInput::Down(Position::new(x, y)), size, &mut state),
        ControllerEffect::SignOutChatGpt("chatgpt".to_owned())
    );

    // Keyboard detail navigation cycles Thinking mode cleanly.
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &mut state),
        ControllerEffect::None
    );
    let reasoning_effect = handle_key_event(
        KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
        &mut state,
    );
    assert!(
        matches!(
            reasoning_effect,
            ControllerEffect::UpdateChatGptReasoning { ref alias, .. } if alias == "chatgpt"
        ),
        "expected UpdateChatGptReasoning, got {reasoning_effect:?}"
    );
}

#[cfg(feature = "chatgpt-siwc")]
#[test]
fn chatgpt_login_waiting_view_supports_copy_url_ssh_paste_and_esc_cancel() {
    let mut state = test_state();
    state.open_provider_manager(Vec::new());
    state.begin_chatgpt_login("chatgpt".to_owned(), false);
    state.update_chatgpt_login_started(
        "https://auth.openai.com/oauth/authorize?client_id=test".to_owned(),
        "http://127.0.0.1:1455/auth/callback".to_owned(),
    );

    let size = Size::new(100, 26);
    let text = render_to_text(&state, size.width, size.height);
    assert!(
        text.contains("Waiting for ChatGPT sign-in in your browser…"),
        "{text}"
    );
    assert!(text.contains("[Copy URL]"), "{text}");
    assert!(text.contains("[Cancel]"), "{text}");

    // `Y` copies full authorize URL.
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::CopyChatGptAuthorizeUrl(
            "https://auth.openai.com/oauth/authorize?client_id=test".to_owned()
        )
    );

    // `Esc` immediately cancels sign-in.
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut state),
        ControllerEffect::CancelChatGptLogin
    );

    // SSH / headless defaults focus to callback URL paste input and submits on Enter.
    state.begin_chatgpt_login("chatgpt".to_owned(), true);
    state.update_chatgpt_login_started(
        "https://auth.openai.com/oauth/authorize?client_id=ssh".to_owned(),
        "http://127.0.0.1:1455/auth/callback".to_owned(),
    );
    for (w, h) in [(100, 26), (54, 20)] {
        let (buffer, cursor) = render_to_buffer_and_cursor(&state, w, h);
        let rendered = rendered_buffer_text(&buffer);
        assert!(
            rendered.contains("Waiting for ChatGPT sign-in"),
            "{rendered}"
        );
        assert!(cursor.x < w && cursor.y < h);
    }
    let ssh_text = render_to_text(&state, 104, 26);
    assert!(
        ssh_text.contains("ssh -L 1455:127.0.0.1:1455 <host>"),
        "{ssh_text}"
    );

    // Ctrl+Y still copies authorize URL while callback input is focused.
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            &mut state
        ),
        ControllerEffect::CopyChatGptAuthorizeUrl(
            "https://auth.openai.com/oauth/authorize?client_id=ssh".to_owned()
        )
    );

    // Bracketed paste routes directly to the callback URL input and Enter submits it.
    handle_paste_event(
        "http://127.0.0.1:1455/auth/callback?code=c123&state=s456\n",
        &mut state,
    );
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::SubmitChatGptCallbackUrl(
            "http://127.0.0.1:1455/auth/callback?code=c123&state=s456".to_owned()
        )
    );
}

#[cfg(feature = "chatgpt-siwc")]
#[test]
fn auth_blocked_on_managed_chatgpt_appends_recovery_hint_and_clears_on_ack() {
    let mut state = test_state();
    state.set_current_provider_is_managed_chatgpt(true);
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::RunFailed {
            diagnostic: ErrorInfo::new("model_authentication", "ChatGPT session expired")
                .expect("valid error info"),
            source: RuntimeEventSource::new(SessionId::new("sess-1").expect("valid session"), 1),
        },
        &mut state,
    );

    let status = derive_tui_program_status(&state);
    assert_eq!(
        status,
        crate::program_status::ProgramStatusReport::blocked(
            crate::program_status::ProgramStatusKind::Auth,
            "ChatGPT session expired",
        )
    );
    let diagnostic_body = state
        .timeline()
        .iter()
        .find_map(|item| match item {
            TimelineItem::Diagnostic { body, .. } => Some(body.as_str()),
            _ => None,
        })
        .expect("diagnostic item pushed");
    assert!(
        diagnostic_body.contains("Run /providers (or merry auth login chatgpt) to sign in again"),
        "{diagnostic_body}"
    );

    // Re-authentication clears AuthBlocked back to idle.
    state.acknowledge_turn_outcome();
    assert_eq!(
        derive_tui_program_status(&state),
        crate::program_status::ProgramStatusReport::idle()
    );

    // Non-ChatGPT / host-managed provider must NOT append the desktop recovery hint.
    let mut host_state = test_state();
    host_state.set_current_provider_is_managed_chatgpt(false);
    projector.apply(
        RuntimeEvent::RunFailed {
            diagnostic: ErrorInfo::new("model_authentication", "Invalid API key")
                .expect("valid error info"),
            source: RuntimeEventSource::new(SessionId::new("sess-2").expect("valid session"), 1),
        },
        &mut host_state,
    );
    let host_body = host_state
        .timeline()
        .iter()
        .find_map(|item| match item {
            TimelineItem::Diagnostic { body, .. } => Some(body.as_str()),
            _ => None,
        })
        .expect("host diagnostic item pushed");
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
    let empty_text = render_to_text(&state, 100, 26);
    assert!(
        !empty_text.contains("+ Sign in with ChatGPT"),
        "{empty_text}"
    );
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
            &mut state
        ),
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

    let detail_text = render_to_text(&state, 104, 26);
    assert!(detail_text.contains("ChatGPT account"), "{detail_text}");
    assert!(
        detail_text.contains("Unavailable (feature off)"),
        "{detail_text}"
    );
    assert!(!detail_text.contains("[Sign in]"), "{detail_text}");
    assert!(!detail_text.contains("[Sign out]"), "{detail_text}");
    assert!(!detail_text.contains("API key"), "{detail_text}");
    assert!(!detail_text.contains("Service tier"), "{detail_text}");

    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::TestSavedProvider("chatgpt".to_owned())
    );
}

#[cfg(feature = "chatgpt-siwc")]
#[test]
fn actions_highlight_matches_enter_and_footer_reflects_reasoning_and_readonly_state() {
    use crate::tui::provider_overlay::ChatGptDetailField;

    let size = Size::new(104, 26);

    // 1. SignedIn with default model: Actions row highlights `[Set active]` and Enter selects provider.
    let mut state = test_state();
    let signed_in = ProviderListItem::new(
        "chatgpt",
        "ChatGPT",
        ConfiguredProviderKind::ChatGptPlan,
        None,
        Some("gpt-5.4"),
    )
    .with_chatgpt_account(Some(ChatGptAccountSummary {
        auth_badge: ChatGptAuthBadge::SignedIn,
        email: Some("alice@example.com".to_owned()),
        subject_prefix: None,
        client_id_prefix: None,
    }));
    state.open_provider_manager(vec![signed_in]);
    state.focus_chatgpt_detail_field(ChatGptDetailField::Actions);
    let text = render_to_text(&state, size.width, size.height);
    assert!(
        text.lines()
            .any(|line| line.contains("▌") && line.contains("[Set active]")),
        "expected highlight on [Set active] row:\n{text}"
    );
    assert!(
        !text
            .lines()
            .any(|line| line.contains("▌") && line.contains("[Re-authenticate]")),
        "auth row must not be highlighted when signed in:\n{text}"
    );
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::SelectProvider {
            alias: "chatgpt".to_owned(),
        }
    );

    // 2. SignedOut / ReauthRequired: Actions row highlights auth chip and Enter starts login/reauth.
    for (badge, expected_chip, expected_reauth) in [
        (ChatGptAuthBadge::SignedOut, "[Sign in]", false),
        (ChatGptAuthBadge::ReauthRequired, "[Re-authenticate]", true),
    ] {
        let mut state = test_state();
        let item = ProviderListItem::new(
            "chatgpt",
            "ChatGPT",
            ConfiguredProviderKind::ChatGptPlan,
            None,
            Some("gpt-5.4"),
        )
        .with_chatgpt_account(Some(ChatGptAccountSummary {
            auth_badge: badge,
            email: None,
            subject_prefix: None,
            client_id_prefix: None,
        }));
        state.open_provider_manager(vec![item]);
        state.focus_chatgpt_detail_field(ChatGptDetailField::Actions);
        let text = render_to_text(&state, size.width, size.height);
        assert!(
            text.lines()
                .any(|line| line.contains("▌") && line.contains(expected_chip)),
            "expected highlight on {expected_chip} row:\n{text}"
        );
        assert_eq!(
            handle_key_event(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                &mut state
            ),
            ControllerEffect::StartChatGptLogin {
                alias: "chatgpt".to_owned(),
                reauth: expected_reauth,
            }
        );
    }

    // 3. Focusing ReasoningEffort keeps continuous Right editing and shows Left/Right & Backspace footer hints.
    let mut state = test_state();
    state.open_provider_manager(vec![signed_in_chatgpt_item()]);
    state.select_provider_manager_alias("chatgpt");
    state.focus_chatgpt_detail_field(ChatGptDetailField::ReasoningEffort);
    let text = render_to_text(&state, size.width, size.height);
    assert!(text.contains("Left/Right"), "{text}");
    assert!(text.contains("Backspace"), "{text}");

    // 4. Read-only ChatGPT provider omits `D Delete` from list footer hints.
    let mut ro_state = test_state();
    ro_state.open_provider_manager(vec![signed_in_chatgpt_item().with_managed(false)]);
    let ro_text = render_to_text(&ro_state, size.width, size.height);
    assert!(!ro_text.contains("D Delete"), "{ro_text}");
    assert!(!ro_text.contains("[Delete]"), "{ro_text}");
}

#[test]
fn sole_configured_provider_is_marked_active_in_state_and_protected_from_delete() {
    use crate::config::{MerryConfig, XdgPaths};
    use crate::tui::preferences::{TuiPreferences, TuiSettingsDefaults};
    use std::path::PathBuf;

    let paths = XdgPaths::from_parts(PathBuf::from("/home/alice"), None, None);
    let config = MerryConfig::load_with_managed_from_text(
        None,
        Some(
            r#"
version = 1

[providers.chatgpt]
type = "chatgpt-plan"
default_model = "gpt-5.4"
"#,
        ),
        &paths,
    )
    .expect("config should parse")
    .expect("config should exist");
    let defaults = TuiSettingsDefaults::from_config(Some(&config)).expect("defaults");

    let mut state = test_state();
    state.configure_preferences(TuiPreferences::default(), defaults);
    assert_eq!(state.current_provider_alias(), Some("chatgpt"));

    let item = ProviderListItem::new(
        "chatgpt",
        "ChatGPT",
        ConfiguredProviderKind::ChatGptPlan,
        None,
        Some("gpt-5.4"),
    );
    state.open_provider_manager(vec![item]);
    // Pressing D on the sole active provider must NOT initiate delete.
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::None
    );
}

#[cfg(feature = "chatgpt-siwc")]
#[tokio::test]
async fn siwc_flow_cancel_and_wait_reclaims_task_and_allows_immediate_retry() {
    use crate::config::XdgPaths;
    use crate::provider_management::ProviderManagementService;
    use crate::tui::controller_provider::chatgpt_siwc::ChatGptSiwcFlow;

    let temp = tempfile::tempdir().expect("tempdir");
    let paths = XdgPaths::from_parts(
        temp.path().join("home"),
        Some(temp.path().join("config")),
        Some(temp.path().join("state")),
    )
    .with_data_home(temp.path().join("data"));
    let management = ProviderManagementService::new(paths).expect("management");
    let mut flow = ChatGptSiwcFlow::new();

    // Start a login, cancel_and_wait immediately, then start another login cleanly.
    flow.start_login(&management, "chatgpt".to_owned(), false)
        .await
        .expect("first start");
    let gen1 = flow.generation();
    flow.cancel_and_wait().await;
    assert!(flow.generation() > gen1);

    flow.start_login(&management, "chatgpt".to_owned(), false)
        .await
        .expect("immediate retry start after cancel_and_wait");
    flow.shutdown().await;
    management.shutdown().await;
}

#[cfg(feature = "chatgpt-siwc")]
#[test]
fn list_navigation_steps_past_last_provider_into_add_and_chatgpt_signin() {
    use crate::tui::provider_overlay::ProviderListSelection;

    let mut state = test_state();
    state.open_provider_manager(vec![
        ProviderListItem::new(
            "alpha",
            "Alpha",
            ConfiguredProviderKind::OpenAiCompatible,
            None,
            Some("gpt-4.1"),
        ),
        ProviderListItem::new(
            "beta",
            "Beta",
            ConfiguredProviderKind::OpenAiCompatible,
            None,
            Some("gpt-4.1"),
        ),
    ]);

    // Step Down: alpha (0) -> beta (1) -> + Add provider (2) -> + Sign in with ChatGPT (3)
    for expected in [
        ProviderListSelection::Provider(1),
        ProviderListSelection::AddProvider,
        ProviderListSelection::SignInChatGpt,
        ProviderListSelection::SignInChatGpt,
    ] {
        assert_eq!(
            handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &mut state),
            ControllerEffect::None
        );
        let Some(Overlay::ProviderManager(manager)) = state.overlay() else {
            panic!("provider manager should stay open");
        };
        assert_eq!(manager.list_selection(), expected);
    }

    // Highlight renders on `+ Sign in with ChatGPT` with matching right-pane guidance (never "No providers configured yet").
    let rendered = render_to_text(&state, 100, 26);
    assert!(
        rendered
            .lines()
            .any(|line| line.contains("▌") && line.contains("+ Sign in with ChatGPT")),
        "expected highlight on + Sign in with ChatGPT:\n{rendered}"
    );
    assert!(rendered.contains("Sign in with ChatGPT"), "{rendered}");
    assert!(
        !rendered.contains("No providers configured yet"),
        "{rendered}"
    );
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::StartChatGptLogin {
            alias: "chatgpt".to_owned(),
            reauth: false,
        }
    );

    // Step Up back to `+ Add provider`: right pane shows Add provider copy, never "No providers configured yet".
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &mut state),
        ControllerEffect::None
    );
    let add_rendered = render_to_text(&state, 100, 26);
    assert!(add_rendered.contains("Add provider"), "{add_rendered}");
    assert!(
        !add_rendered.contains("No providers configured yet"),
        "{add_rendered}"
    );
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::None
    );
    let Some(Overlay::ProviderManager(manager)) = state.overlay() else {
        panic!("provider manager should stay open");
    };
    assert!(manager.is_adding());
}
