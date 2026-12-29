use crate::{
    config::ConfiguredProviderKind,
    tui::{
        controller::{
            ControllerEffect, handle_key_event, handle_mouse_scroll_up, handle_paste_event,
        },
        keymap::Keymap,
        overlay::{Overlay, PaletteCommand},
        provider_overlay::{ProviderListItem, ProviderOverlayAction},
        render::{render_to_buffer, render_to_buffer_and_cursor, render_to_text},
        state::{TimelineItem, TuiState},
        tests::{find_cell_style, find_text_position, rendered_buffer_text},
        theme::TuiTheme,
    },
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Position, Size};

#[test]
fn controller_alt_x_opens_searchable_command_palette_and_settings() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );

    handle_key_event(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
        &mut state,
    );

    let palette = render_to_text(&state, 100, 30);
    assert!(palette.contains("Commands"));
    assert!(palette.contains("Settings"));
    assert!(palette.contains("Switch model"));
    assert!(palette.contains("Manage providers"));
    assert!(palette.contains("Keyboard shortcuts"));
    #[cfg(feature = "web")]
    assert!(palette.contains("Open trajectory in browser"));
    #[cfg(not(feature = "web"))]
    assert!(!palette.contains("Open trajectory in browser"));

    for character in "settings".chars() {
        handle_key_event(
            KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
            &mut state,
        );
    }
    handle_key_event(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut state,
    );

    let settings = render_to_text(&state, 100, 30);
    assert!(settings.contains("Settings"));
    assert!(settings.contains("Code theme"));
    assert!(settings.contains("Models"));
}

#[test]
fn command_palette_renders_categories_as_single_group_headers() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    handle_key_event(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
        &mut state,
    );

    let palette = render_to_text(&state, 100, 30);

    assert_eq!(palette.matches("Navigation").count(), 1);

    // Scroll into the Runtime & Session sections when all features (e.g. `web`)
    // expand the top groups past the palette's 24-row viewport cap.
    for _ in 0..17 {
        handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &mut state);
    }
    let scrolled = render_to_text(&state, 100, 30);
    assert_eq!(scrolled.matches("Runtime").count(), 1);
    assert_eq!(scrolled.matches("Session").count(), 1);
}

#[test]
fn command_palette_search_has_no_redundant_brand_and_commands_are_indented() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    handle_key_event(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
        &mut state,
    );

    let buffer = render_to_buffer(&state, 100, 30);
    let (search_x, search_y) =
        find_text_position(&buffer, "Search commands").expect("search placeholder");
    let (group_x, _) = find_text_position(&buffer, "Navigation").expect("group heading");
    let (command_x, _) = find_text_position(&buffer, "Previous user input").expect("group command");

    assert_eq!(buffer[(search_x.saturating_sub(2), search_y)].symbol(), "❯");
    assert!(command_x > group_x);
}

#[test]
fn provider_manager_escape_returns_to_command_palette() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.open_command_palette();
    state.open_provider_manager(vec![ProviderListItem::new(
        "opencode",
        "OpenCode",
        ConfiguredProviderKind::OpenAiCompatible,
        Some(merry::providers::OpenAiProtocol::ChatCompletions),
        Some("model-a"),
    )]);

    let effect = handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut state);

    assert_eq!(effect, ControllerEffect::None);
    assert!(matches!(
        state.overlay(),
        Some(crate::tui::overlay::Overlay::CommandPalette(_))
    ));
}

#[test]
fn command_palette_uses_a_magenta_selection_surface() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    handle_key_event(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
        &mut state,
    );

    let buffer = render_to_buffer(&state, 100, 30);
    let selected = find_cell_style(&buffer, "Settings").expect("selected command should render");

    assert_eq!(
        selected.bg,
        TuiTheme::default().bg_color(crate::tui::theme::SemanticColor::SelectionBackground)
    );
    assert_eq!(
        selected.fg,
        TuiTheme::default().color(crate::tui::theme::SemanticColor::Assistant)
    );
}

#[test]
fn command_palette_displays_configured_shortcuts_instead_of_stale_defaults() {
    let keymap = Keymap::from_config(&crate::config::TuiKeymapToml {
        review_previous_user_input: Some("ctrl+n".to_owned()),
        #[cfg(feature = "web")]
        open_session_in_browser: Some("ctrl+k".to_owned()),
        ..crate::config::TuiKeymapToml::default()
    })
    .expect("configured keymap should validate");
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        keymap,
        TuiTheme::default(),
    );
    handle_key_event(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
        &mut state,
    );

    let palette = render_to_text(&state, 100, 30);
    let previous_input = palette
        .lines()
        .find(|line| line.contains("Previous user input"))
        .expect("previous user input command should render");

    assert!(previous_input.contains("Ctrl+N"));
    assert!(!previous_input.contains("Alt+U"));
    assert!(!previous_input.contains("Option+U"));

    #[cfg(feature = "web")]
    {
        let trajectory = palette
            .lines()
            .find(|line| line.contains("Open trajectory in browser"))
            .expect("trajectory command should render");

        assert!(trajectory.contains("Ctrl+K"));
        assert!(!trajectory.contains("Ctrl+G"));
    }
}

#[cfg(feature = "web")]
#[test]
fn command_palette_exposes_open_trajectory_action() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    handle_key_event(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
        &mut state,
    );
    for character in "open trajectory".chars() {
        handle_key_event(
            KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
            &mut state,
        );
    }

    let effect = handle_key_event(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut state,
    );

    assert_eq!(effect, ControllerEffect::OpenSessionInBrowser);
    assert!(state.overlay().is_none());
}

#[cfg(not(feature = "web"))]
#[test]
fn command_palette_omits_open_trajectory_when_web_is_disabled() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    handle_key_event(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
        &mut state,
    );
    for character in "open trajectory".chars() {
        handle_key_event(
            KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
            &mut state,
        );
    }

    let palette = render_to_text(&state, 100, 30);
    assert!(!palette.contains("Open trajectory in browser"));
}

#[test]
fn command_palette_and_cursor_fit_a_narrow_terminal() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    handle_key_event(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
        &mut state,
    );
    handle_key_event(
        KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
        &mut state,
    );

    let (buffer, cursor) = render_to_buffer_and_cursor(&state, 32, 12);
    let text = rendered_buffer_text(&buffer);

    assert!(text.contains("Commands"));
    assert!(text.contains("Settings"));
    assert!(cursor.x < 32);
    assert!(cursor.y < 12);
}

#[test]
fn command_palette_keeps_the_selected_command_visible_in_a_short_terminal() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    handle_key_event(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
        &mut state,
    );
    let mut selected_quit = false;
    for _ in 0..32 {
        selected_quit = matches!(
            state.overlay(),
            Some(Overlay::CommandPalette(palette))
                if palette
                    .visible_entries()
                    .get(palette.selected())
                    .is_some_and(|item| {
                        item.entry.action
                            == crate::tui::overlay::PaletteAction::Command(PaletteCommand::Quit)
                    })
        );
        if selected_quit {
            break;
        }
        handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &mut state);
    }
    assert!(
        selected_quit,
        "Quit should remain reachable in the command palette"
    );

    let palette = render_to_text(&state, 40, 12);

    assert!(palette.contains("Quit Merry"));
}

#[test]
fn paste_is_routed_to_the_command_palette_instead_of_chat_input() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    handle_key_event(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
        &mut state,
    );

    handle_paste_event("settings", &mut state);

    let palette = render_to_text(&state, 100, 30);
    assert!(palette.contains("settings"));
    assert!(palette.contains("Settings"));
    assert_eq!(state.input_text(), "");
}

#[test]
fn command_palette_blocks_mouse_scroll_from_mutating_the_hidden_timeline() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.push_timeline_item(TimelineItem::Assistant {
        text: (0..30)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n"),
    });
    handle_key_event(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
        &mut state,
    );

    handle_mouse_scroll_up(Position::new(1, 1), Size::new(80, 24), &mut state);

    assert_eq!(state.timeline_scroll_offset(), 0);
}

#[test]
fn command_palette_switch_model_opens_quick_model_picker_and_escape_closes() {
    use crate::tui::{
        preferences::{TuiPreferences, TuiSettingsDefaults},
        provider_overlay::ModelListItem,
        provider_selection::ModelPickerTarget,
    };

    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.configure_preferences(
        TuiPreferences::default(),
        TuiSettingsDefaults {
            provider_aliases: vec!["compat".to_owned()],
            provider: Some("compat".to_owned()),
            ..TuiSettingsDefaults::default()
        },
    );
    handle_key_event(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
        &mut state,
    );
    for character in "switch model".chars() {
        handle_key_event(
            KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
            &mut state,
        );
    }
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut state,
        ),
        ControllerEffect::Provider(ProviderOverlayAction::OpenModelPicker {
            alias: "compat".to_owned(),
            target: ModelPickerTarget::QuickSwitch,
        })
    );
    state.open_targeted_model_picker(
        "compat".to_owned(),
        "Compat".to_owned(),
        vec![ModelListItem::new("gpt-5", None)],
        ModelPickerTarget::QuickSwitch,
    );
    handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut state);
    assert!(state.overlay().is_none());
}

#[test]
fn alt_x_universal_search_jumps_directly_to_providers_reasoning_settings_and_skills() {
    use crate::tui::{
        preferences::{TuiPreferences, TuiSettingsDefaults},
        provider_selection::ModelPickerTarget,
        settings_overlay::SettingItem,
    };

    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.configure_preferences(
        TuiPreferences::default(),
        TuiSettingsDefaults {
            provider_aliases: vec!["openai".to_owned(), "anthropic".to_owned()],
            provider: Some("openai".to_owned()),
            ..TuiSettingsDefaults::default()
        },
    );
    state.set_completion_skills(vec![
        merry::events::SkillMetadata::new(
            "rust-audit",
            "Audit Rust crate safety",
            std::path::PathBuf::from("skills/rust-audit/SKILL.md"),
            std::path::PathBuf::from("/repo/skills"),
        )
        .expect("valid skill"),
    ]);

    // 1. Search a provider directly and switch in one Enter.
    handle_key_event(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
        &mut state,
    );
    handle_paste_event("anthropic", &mut state);
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::Provider(ProviderOverlayAction::SelectProvider(
            "anthropic".to_owned()
        ))
    );
    assert!(state.overlay().is_none());

    // 2. Search a thinking mode preset directly and apply in one Enter.
    handle_key_event(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
        &mut state,
    );
    handle_paste_event("xhigh", &mut state);
    match handle_key_event(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut state,
    ) {
        ControllerEffect::Provider(ProviderOverlayAction::SelectReasoning {
            alias,
            reasoning_effort,
            target,
            ..
        }) => {
            assert_eq!(alias, "openai");
            assert_eq!(reasoning_effort.as_ref().map(|e| e.as_str()), Some("xhigh"));
            assert_eq!(target, ModelPickerTarget::QuickReasoning);
        }
        other => panic!("expected SelectReasoning, got {other:?}"),
    }

    // 3. Search a nested Settings item and jump straight into Settings on that item.
    handle_key_event(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
        &mut state,
    );
    handle_paste_event("mouse scroll", &mut state);
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::None
    );
    assert!(matches!(
        state.overlay(),
        Some(Overlay::Settings(settings))
            if settings.selected_item() == Some(SettingItem::MouseScrollLines)
    ));

    // 4. Search a skill directly and insert it into the composer.
    state.close_overlay();
    handle_key_event(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
        &mut state,
    );
    handle_paste_event("rust-audit", &mut state);
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::None
    );
    assert!(state.overlay().is_none());
    assert_eq!(state.input_text(), "$rust-audit ");
}

#[test]
fn permission_review_preserves_and_restores_interrupted_overlay() {
    use crate::tui::settings_overlay::SettingItem;

    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.open_settings_item(SettingItem::MouseScrollLines);
    assert!(matches!(state.overlay(), Some(Overlay::Settings(_))));

    // An incoming permission prompt lives in its dedicated dock slot without clobbering Settings.
    state.open_permission_review("approval-1".to_owned(), "action: cargo test".to_owned());
    assert!(state.permission_dock().is_some());
    assert!(matches!(state.overlay(), Some(Overlay::Settings(_))));

    // Closing the modal overlay never clears the dedicated permission dock.
    state.close_overlay();
    assert!(state.overlay().is_none());
    assert!(state.permission_dock().is_some());

    // Re-opening Settings still preserves the pending permission dock, and dismissing
    // the permission dock leaves Settings intact.
    state.open_settings_item(SettingItem::MouseScrollLines);
    state.dismiss_permission_review();
    assert!(state.permission_dock().is_none());
    assert!(matches!(
        state.overlay(),
        Some(Overlay::Settings(settings))
            if settings.selected_item() == Some(SettingItem::MouseScrollLines)
    ));
}

#[test]
fn tier_slash_command_and_settings_support_chatgpt_plan_and_enforce_provider_boundaries() {
    use crate::config::{ConfiguredProviderKind as K, provider_tier_spec};
    use crate::tui::preferences::{TuiPreferences, TuiSettingsDefaults};
    use crate::tui::settings_overlay::SettingItem as Item;
    use merry::providers::OpenAiProtocol as P;

    let mut s = TuiState::new(
        "/r".into(),
        "m".into(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let cases = [
        (
            "chatgpt",
            K::ChatGptPlan,
            None,
            "Service tier",
            &["fast", "auto", "flex", "scale"][..],
        ),
        (
            "responses",
            K::OpenAiCompatible,
            Some(P::Responses),
            "Service tier",
            &["standard"][..],
        ),
        (
            "chat",
            K::OpenAiCompatible,
            Some(P::ChatCompletions),
            "Service tier",
            &["ultrafast"][..],
        ),
        (
            "claude",
            K::Anthropic,
            None,
            "Fast mode",
            &["on", "ultrafast", "priority"][..],
        ),
    ];
    let mut defs = TuiSettingsDefaults {
        provider_aliases: ["chatgpt", "responses", "chat", "claude", "custom"]
            .map(str::to_owned)
            .to_vec(),
        provider: Some("chatgpt".into()),
        model: Some("gpt-5.4".into()),
        ..Default::default()
    };
    for &(a, k, p, _, _) in &cases {
        defs.providers.insert(
            a.into(),
            merry_app::preferences::ProviderDefaults {
                kind: Some(k),
                protocol: p,
                tier_spec: Some(provider_tier_spec(k, p)),
                ..Default::default()
            },
        );
    }
    s.configure_preferences(TuiPreferences::default(), defs);
    let run = |s: &mut TuiState, cmd: &str| {
        handle_paste_event(cmd, s);
        handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), s)
    };
    let ok = |s: &mut TuiState, cmd: &str, a: &str, t: Option<&str>, pn: &str| {
        let e = run(s, cmd);
        let m = matches!(e, ControllerEffect::ApplyProviderTier { ref alias, ref tier, spec }
            if alias == a && tier.as_deref() == t && spec.param_name == pn);
        assert!(m, "{cmd} -> {e:?}");
    };
    assert_eq!(run(&mut s, "/tier"), ControllerEffect::None);
    assert!(
        matches!(s.overlay(), Some(Overlay::Settings(o)) if o.selected_item() == Some(Item::ServiceTier))
    );
    s.close_overlay();
    let tl = s.timeline().len();
    ok(
        &mut s,
        "/tier ultrafast",
        "chatgpt",
        Some("ultrafast"),
        "service_tier",
    );
    assert_eq!(
        s.preferences()
            .tier_for_provider("chatgpt", K::ChatGptPlan, None),
        None
    );
    assert_eq!(s.timeline().len(), tl);

    let set_provider = |s: &mut TuiState, a: &str| {
        let mut p = s.preferences().clone();
        p.provider = Some(a.into());
        s.replace_preferences(p);
    };
    for (a, kind, proto, label, invalid) in cases {
        let spec = provider_tier_spec(kind, proto);
        set_provider(&mut s, a);
        assert_eq!(s.setting_label(Item::ServiceTier), label);
        let mut exp = vec!["Inherit"];
        exp.extend(spec.options);
        let cs = s.settings_choices_for(Item::ServiceTier).unwrap();
        assert_eq!(cs.into_iter().map(|c| c.label).collect::<Vec<_>>(), exp);
        for &v in spec.options {
            ok(&mut s, &format!("/tier {v}"), a, Some(v), spec.param_name);
        }
        for b in invalid {
            assert_eq!(run(&mut s, &format!("/tier {b}")), ControllerEffect::None);
        }
        for kw in ["inherit", "unset", "off", "none"] {
            ok(&mut s, &format!("/tier {kw}"), a, None, spec.param_name);
        }
        let mut p = s.preferences().clone();
        p.set_tier_for_provider(a, kind, proto, Some(spec.options[0]))
            .unwrap();
        s.replace_preferences(p);
        assert!(
            s.command_status_body()
                .contains(&format!("{label}: {}", spec.options[0]))
        );
    }
    set_provider(&mut s, "custom");
    assert_eq!(s.setting_value(Item::ServiceTier), "N/A");
    assert!(s.settings_choices_for(Item::ServiceTier).is_none());
    assert_eq!(run(&mut s, "/tier fast"), ControllerEffect::None);
}

#[test]
fn modal_frame_fits_rounded_border_and_respects_transparency() {
    use crate::tui::theme::SemanticColor;
    use ratatui::style::Color;

    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.push_timeline_item(TimelineItem::Assistant {
        text: "UNDERLYING_CANVAS_SENTINEL".to_owned(),
    });
    state.open_command_palette();

    let opaque = render_to_buffer(&state, 100, 30);
    let corners = ["╭", "╮", "╰", "╯"].map(|g| find_text_position(&opaque, g).expect(g));
    let canvas_bg = state.theme().bg_color(SemanticColor::Background).unwrap();
    let surface_bg = state.theme().bg_color(SemanticColor::Surface).unwrap();
    for pos in corners {
        assert_eq!(opaque[pos].bg, canvas_bg);
    }
    let interior = (corners[0].0 + 1, corners[0].1 + 1);
    assert_eq!(opaque[interior].bg, surface_bg);

    let mut prefs = state.preferences().clone();
    prefs.transparent_background = Some(true);
    state.replace_preferences(prefs);
    let transparent = render_to_buffer(&state, 100, 30);
    for pos in corners.into_iter().chain([interior]) {
        assert_eq!(transparent[pos].bg, Color::Reset);
    }
    assert!(!rendered_buffer_text(&transparent).contains("UNDERLYING_CANVAS_SENTINEL"));
}
