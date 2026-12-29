use crate::{
    config::HeaderItemKind,
    tui::{
        controller::{ControllerEffect, handle_key_event, handle_paste_event},
        keymap::Keymap,
        overlay::{Overlay, SettingItem},
        preferences::{CodeTheme, TuiPreferences, TuiSettingsDefaults},
        provider_overlay::ProviderOverlayAction,
        render::{render_to_buffer_and_cursor, render_to_text},
        state::TuiState,
        tests::find_text_position,
        theme::{SemanticColor, ThemePreset, TuiTheme},
    },
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Color;
use std::collections::BTreeMap;

fn open_settings_via_palette(state: &mut TuiState) {
    handle_key_event(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT), state);
    for character in "settings".chars() {
        handle_key_event(
            KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
            state,
        );
    }
    handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), state);
}

fn select_setting(state: &mut TuiState, item: SettingItem) {
    if let Some(Overlay::Settings(settings)) = state.overlay_mut() {
        settings.select_item(item);
    }
}

#[test]
fn settings_cycles_code_theme_without_leaking_keys_to_chat_input() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    open_settings_via_palette(&mut state);
    handle_key_event(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut state,
    );

    let effect = handle_key_event(
        KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
        &mut state,
    );

    let settings = render_to_text(&state, 100, 30);
    assert!(settings.contains("CATEGORIES"));
    assert!(settings.contains("Catppuccin Mocha"));
    assert_eq!(state.input_text(), "");
    assert!(matches!(
        effect,
        ControllerEffect::PersistPreferences(preferences)
            if preferences.code_theme == CodeTheme::CatppuccinMocha
    ));
}

#[test]
fn settings_reasoning_change_applies_to_the_current_runtime() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.configure_preferences(
        TuiPreferences::default(),
        TuiSettingsDefaults {
            provider: Some("compat".to_owned()),
            ..TuiSettingsDefaults::default()
        },
    );
    open_settings_via_palette(&mut state);
    select_setting(&mut state, SettingItem::ReasoningEffort);

    let effect = handle_key_event(
        KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
        &mut state,
    );

    assert!(matches!(
        effect,
        ControllerEffect::ApplyRuntimePreferences(preferences)
            if preferences
                .reasoning_effort_for_model("compat", "gpt-test")
                .map(|effort| effort.as_str())
                == Some("minimal")
    ));
    assert_eq!(state.settings_notice(), Some("Applied"));

    for expected in ["low", "medium", "high", "xhigh", "max", "ultra"] {
        let effect = handle_key_event(
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            &mut state,
        );
        assert!(matches!(
            effect,
            ControllerEffect::ApplyRuntimePreferences(preferences)
                if preferences
                    .reasoning_effort_for_model("compat", "gpt-test")
                    .map(|effort| effort.as_str())
                    == Some(expected)
        ));
    }
}

#[test]
fn settings_reasoning_picker_accepts_custom_provider_value_and_filters_presets() {
    use crate::tui::provider_selection::{ModelPickerTarget, ReasoningBindingTarget};

    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.configure_preferences(
        TuiPreferences::default(),
        TuiSettingsDefaults {
            provider: Some("compat".to_owned()),
            model: Some("gpt-5".to_owned()),
            ..TuiSettingsDefaults::default()
        },
    );
    state.open_settings();
    select_setting(&mut state, SettingItem::ReasoningEffort);

    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut state,
        ),
        ControllerEffect::None
    );
    assert!(matches!(state.overlay(), Some(Overlay::ReasoningPicker(_))));
    handle_paste_event("model-specific", &mut state);

    let effect = handle_key_event(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut state,
    );

    assert_eq!(
        effect,
        ControllerEffect::Provider(ProviderOverlayAction::SelectReasoning {
            alias: "compat".to_owned(),
            model: "gpt-5".to_owned(),
            reasoning_effort: Some(
                merry::providers::ReasoningEffort::new("model-specific")
                    .expect("custom effort should validate")
            ),
            target: ModelPickerTarget::SettingsReasoning(ReasoningBindingTarget::ActiveProvider),
        })
    );
    assert!(state.restore_settings_after_picker());
    state.apply_reasoning_binding(
        &ReasoningBindingTarget::ActiveProvider,
        "compat",
        "gpt-5",
        Some(
            merry::providers::ReasoningEffort::new("model-specific")
                .expect("custom effort should validate"),
        ),
    );
    assert_eq!(
        state
            .preferences()
            .reasoning_effort_for_model("compat", "gpt-5")
            .map(|effort| effort.as_str()),
        Some("model-specific")
    );
    assert_eq!(state.settings_notice(), Some("Applied"));
}

#[test]
fn settings_reasoning_display_and_picker_follow_the_selected_provider() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut preferences = TuiPreferences::default();
    preferences.provider = Some("alt".to_owned());
    let defaults = TuiSettingsDefaults {
        provider_aliases: vec!["compat".to_owned(), "alt".to_owned()],
        provider: Some("compat".to_owned()),
        providers: BTreeMap::from([(
            "alt".to_owned(),
            merry_app::preferences::ProviderDefaults {
                reasoning_effort: Some(
                    merry::providers::ReasoningEffort::new("max ultra")
                        .expect("custom effort should validate"),
                ),
                ..Default::default()
            },
        )]),
        ..TuiSettingsDefaults::default()
    };
    state.configure_preferences(preferences, defaults);

    assert_eq!(
        state.setting_value(SettingItem::ReasoningEffort),
        "Inherit (max ultra) ▸"
    );
    state.open_settings();
    select_setting(&mut state, SettingItem::ReasoningEffort);
    handle_key_event(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut state,
    );
    match state.overlay() {
        Some(Overlay::ReasoningPicker(picker)) => assert_eq!(picker.query(), "max ultra"),
        other => panic!("expected ReasoningPicker overlay, got {other:?}"),
    }
    // First Esc clears the pre-filled custom effort filter; second Esc returns to Settings.
    handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut state);
    assert!(matches!(state.overlay(), Some(Overlay::ReasoningPicker(_))));
    handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut state);
    assert!(matches!(state.overlay(), Some(Overlay::Settings(_))));
}

#[test]
fn settings_context_window_editor_applies_to_the_current_runtime() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.configure_preferences(
        TuiPreferences::default(),
        TuiSettingsDefaults {
            provider: Some("compat".to_owned()),
            model: Some("gpt-test".to_owned()),
            ..TuiSettingsDefaults::default()
        },
    );
    state.open_settings();
    select_setting(&mut state, SettingItem::ContextWindow);

    handle_key_event(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut state,
    );
    handle_paste_event("128k", &mut state);
    let effect = handle_key_event(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut state,
    );

    assert!(matches!(
        effect,
        ControllerEffect::ApplyRuntimePreferences(preferences)
            if preferences
                .context_window_for_model("compat", "gpt-test")
                .map(std::num::NonZeroU64::get)
                == Some(128_000)
    ));
    assert!(render_to_text(&state, 100, 30).contains("128k"));
    assert_eq!(state.settings_notice(), Some("Applied"));
}

#[test]
fn settings_context_window_editor_rejects_zero() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.configure_preferences(
        TuiPreferences::default(),
        TuiSettingsDefaults {
            provider: Some("compat".to_owned()),
            model: Some("gpt-test".to_owned()),
            ..TuiSettingsDefaults::default()
        },
    );
    state.open_settings();
    select_setting(&mut state, SettingItem::ContextWindow);
    handle_key_event(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut state,
    );
    handle_paste_event("0", &mut state);

    let effect = handle_key_event(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut state,
    );

    assert_eq!(effect, ControllerEffect::None);
    assert_eq!(
        state
            .preferences()
            .context_window_for_model("compat", "gpt-test"),
        None
    );
    assert!(
        state
            .settings_notice()
            .is_some_and(|notice| notice.contains("positive token count"))
    );
}

#[test]
fn settings_context_window_displays_active_card_and_isolates_models() {
    use merry::providers::{ModelCard, ModelCost, ModelModalities, TokenCostMicros};
    use merry_app::model_cards::{ModelCardWindowSource, ResolvedModelCard};
    use std::num::NonZeroU64;

    let mut state = TuiState::new(
        "/repo".into(),
        "claude-opus-4-6".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut prefs = TuiPreferences::default();
    prefs
        .set_context_window_for_model("compat", "other-model", NonZeroU64::new(64_000))
        .expect("set other");
    state.configure_preferences(
        prefs,
        TuiSettingsDefaults {
            provider: Some("compat".to_owned()),
            model: Some("claude-opus-4-6".to_owned()),
            ..TuiSettingsDefaults::default()
        },
    );
    let card = ModelCard {
        display_name: Some("Claude Opus 4.6".to_owned()),
        context_window: NonZeroU64::new(1_000_000),
        max_output_tokens: NonZeroU64::new(128_000),
        input_modalities: Some(ModelModalities {
            text: true,
            image: true,
            ..ModelModalities::default()
        }),
        supports_tool_call: Some(true),
        cost: Some(ModelCost {
            input: TokenCostMicros::from_usd_per_million(5.0),
            output: TokenCostMicros::from_usd_per_million(25.0),
            ..ModelCost::default()
        }),
        ..ModelCard::default()
    };
    state.set_active_model_card(Some(ResolvedModelCard {
        card: card.clone(),
        window_source: Some(ModelCardWindowSource::Registry),
    }));

    // Unset on active model inherits the card window instead of bleeding from other-model.
    assert_eq!(
        state.setting_value(SettingItem::ContextWindow),
        "Inherit (1m catalog)"
    );

    // Model picker renders the selected item's card summary cleanly in the footer.
    let picker = crate::tui::provider_overlay::ModelPickerOverlay::new(
        "compat".to_owned(),
        "Compat".to_owned(),
        vec![
            crate::tui::provider_overlay::ModelListItem::new("claude-opus-4-6", Some("anthropic"))
                .with_card(Some(card)),
        ],
        false,
    );
    state.open_model_picker_overlay(picker);
    let rendered = render_to_text(&state, 90, 26);
    assert!(rendered.contains("1M ctx"));
    assert!(rendered.contains("vision"));
    assert!(rendered.contains("tools"));

    // Non-thinking card suppresses inherited provider reasoning default and blocks Left/Right cycling.
    let mut non_thinking_state = TuiState::new(
        "/repo".into(),
        "gpt-4o-mini".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut defaults = TuiSettingsDefaults {
        provider_aliases: vec!["openai".to_owned()],
        provider: Some("openai".to_owned()),
        model: Some("gpt-4o-mini".to_owned()),
        ..TuiSettingsDefaults::default()
    };
    defaults.providers.insert(
        "openai".to_owned(),
        merry_app::preferences::ProviderDefaults {
            reasoning_effort: Some(merry::providers::ReasoningEffort::new("high").unwrap()),
            ..Default::default()
        },
    );
    non_thinking_state.configure_preferences(TuiPreferences::default(), defaults);
    non_thinking_state.set_active_model_card(Some(ResolvedModelCard {
        card: ModelCard {
            reasoning: Some(merry::providers::ReasoningCapability {
                supported: false,
                supported_efforts: Vec::new(),
                default_effort: None,
            }),
            ..ModelCard::default()
        },
        window_source: None,
    }));
    assert_eq!(
        non_thinking_state.setting_value(SettingItem::ReasoningEffort),
        "Off (unsupported) ▸"
    );
    open_settings_via_palette(&mut non_thinking_state);
    select_setting(&mut non_thinking_state, SettingItem::ReasoningEffort);
    let effect = handle_key_event(
        KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
        &mut non_thinking_state,
    );
    assert!(matches!(effect, ControllerEffect::None));
    assert_eq!(
        non_thinking_state
            .preferences()
            .reasoning_label_for_model("openai", "gpt-4o-mini"),
        None
    );

    // Role reasoning picker opened with capability = None stays unresolved until enriched once.
    non_thinking_state.open_reasoning_picker_with_initial(
        "openai".to_owned(),
        "o3-mini".to_owned(),
        Some("high"),
        None,
        crate::tui::provider_selection::ModelPickerTarget::ActiveProvider,
    );
    assert_eq!(
        non_thinking_state.open_reasoning_picker_target(false),
        Some(("openai".to_owned(), "o3-mini".to_owned()))
    );
    non_thinking_state.set_open_reasoning_picker_capability(None);
    assert_eq!(non_thinking_state.open_reasoning_picker_target(false), None);
    assert_eq!(
        non_thinking_state.open_reasoning_picker_target(true),
        Some(("openai".to_owned(), "o3-mini".to_owned()))
    );
}

#[test]
fn settings_compaction_change_applies_to_the_current_runtime() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    open_settings_via_palette(&mut state);
    select_setting(&mut state, SettingItem::AutoCompaction);

    let effect = handle_key_event(
        KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
        &mut state,
    );

    assert!(matches!(
        effect,
        ControllerEffect::ApplyRuntimePreferences(preferences)
            if preferences.auto_compaction_enabled == Some(true)
    ));
    assert_eq!(state.settings_notice(), Some("Applied"));
    assert!(!render_to_text(&state, 100, 30).contains("next session"));
}

#[test]
fn settings_wait_on_quota_exhausted_toggles_live_and_renders_in_models_category() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    open_settings_via_palette(&mut state);
    select_setting(&mut state, SettingItem::WaitOnQuotaExhausted);

    let before = render_to_text(&state, 110, 32);
    assert!(before.contains("Wait on quota limit"), "{before}");
    assert!(before.contains("Inherit (Off)"), "{before}");

    let effect = handle_key_event(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut state,
    );
    assert!(matches!(
        effect,
        ControllerEffect::ApplyRuntimePreferences(preferences)
            if preferences.wait_on_quota_exhausted == Some(true)
    ));
    assert_eq!(state.settings_notice(), Some("Applied"));
    let after = render_to_text(&state, 110, 32);
    assert!(after.contains("Wait on quota limit"), "{after}");
    assert!(after.contains("On"), "{after}");
    assert!(!after.contains("next session"), "{after}");
}

#[test]
fn settings_active_model_opens_searchable_editable_picker_and_context_window_owns_cursor() {
    use crate::tui::{provider_overlay::ModelListItem, provider_selection::ModelPickerTarget};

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
            model: Some("gpt-5".to_owned()),
            ..TuiSettingsDefaults::default()
        },
    );
    open_settings_via_palette(&mut state);
    select_setting(&mut state, SettingItem::ActiveModel);
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut state,
        ),
        ControllerEffect::Provider(ProviderOverlayAction::OpenModelPicker {
            alias: "compat".to_owned(),
            target: ModelPickerTarget::SettingsActiveModel,
        })
    );

    // Searchable dropdown with API models + custom typed model even when partial match exists.
    state.open_targeted_model_picker(
        "compat".to_owned(),
        "Compat".to_owned(),
        vec![
            ModelListItem::new("gpt-5", None),
            ModelListItem::new("gpt-5-mini", None),
        ],
        ModelPickerTarget::SettingsActiveModel,
    );
    for character in "gpt-5".chars() {
        handle_key_event(
            KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
            &mut state,
        );
    }
    let (buffer, cursor) = render_to_buffer_and_cursor(&state, 100, 30);
    let (_, search_row) =
        find_text_position(&buffer, "gpt-5").expect("model picker search input should render");
    assert_eq!(cursor.y, search_row);

    // Typing a custom suffix still lets the user select "Use custom: gpt-5-custom".
    for character in "-custom".chars() {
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
        ControllerEffect::Provider(ProviderOverlayAction::SelectModel {
            alias: "compat".to_owned(),
            model: "gpt-5-custom".to_owned(),
            target: ModelPickerTarget::SettingsActiveModel,
        })
    );
    // First Esc clears the filter query; second Esc returns cleanly to Settings.
    handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut state);
    assert!(matches!(state.overlay(), Some(Overlay::ModelPicker(_))));
    handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut state);
    assert!(matches!(state.overlay(), Some(Overlay::Settings(_))));

    // Inline editor (Context window) also owns the visible cursor.
    select_setting(&mut state, SettingItem::ContextWindow);
    handle_key_event(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut state,
    );
    for character in "128k".chars() {
        handle_key_event(
            KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
            &mut state,
        );
    }
    let (buffer, cursor) = render_to_buffer_and_cursor(&state, 100, 30);
    let (_, editor_row) =
        find_text_position(&buffer, "128k").expect("context window editor should render");
    assert_eq!(cursor.y, editor_row);
    assert!(cursor.x > 30);
}

#[test]
fn settings_keep_the_selected_row_visible_in_a_short_terminal() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    open_settings_via_palette(&mut state);
    select_setting(&mut state, SettingItem::HeaderItem(HeaderItemKind::Tokens));

    let settings = render_to_text(&state, 50, 12);

    assert!(settings.contains("Header: tokens"));
}

#[test]
fn ui_theme_and_transparent_bg_update_active_theme_live_and_reset() {
    let custom_configured = TuiTheme::from_config_opaque(&crate::config::TuiThemeToml {
        header_bg: Some("#123456".to_owned()),
        ..crate::config::TuiThemeToml::default()
    })
    .expect("configured theme should parse");
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        custom_configured.clone(),
    );
    state.open_settings();
    handle_key_event(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut state,
    );
    handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &mut state);
    assert_eq!(state.selected_setting(), Some(SettingItem::UiTheme));

    // Cycling right from Sakura (default) moves to Terminal.
    let effect = handle_key_event(
        KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
        &mut state,
    );
    assert!(matches!(
        effect,
        ControllerEffect::PersistPreferences(preferences)
            if preferences.theme_preset == Some(ThemePreset::Terminal)
    ));
    assert_eq!(state.theme(), &TuiTheme::from_preset(ThemePreset::Terminal));
    assert_eq!(state.theme().bg_color(SemanticColor::Background), None);
    let theme_labels: Vec<String> = state
        .settings_choices_for(SettingItem::UiTheme)
        .expect("UI theme should expose choice submenu")
        .into_iter()
        .map(|choice| choice.label)
        .collect();
    assert!(theme_labels.iter().any(|label| label == "Terminal"));
    assert!(theme_labels.iter().any(|label| label == "Everforest"));
    assert!(theme_labels.iter().any(|label| label == "Starlight Ink"));

    // Resetting restores the inherited configured Sakura + custom header_bg theme.
    let reset_effect = handle_key_event(
        KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
        &mut state,
    );
    assert!(matches!(
        reset_effect,
        ControllerEffect::PersistPreferences(preferences)
            if preferences.theme_preset.is_none()
    ));
    assert_eq!(state.theme(), &custom_configured);
    assert_eq!(
        state.setting_value(SettingItem::UiTheme),
        "Inherit (Sakura)"
    );

    // Toggling Transparent bg clears Background, StatusBackground, and modal Surface live on Sakura.
    handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &mut state);
    assert_eq!(
        state.selected_setting(),
        Some(SettingItem::TransparentBackground)
    );
    assert_eq!(
        state.theme().bg_color(SemanticColor::Background),
        Some(Color::Rgb(35, 38, 39))
    );
    let transparent_effect = handle_key_event(
        KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
        &mut state,
    );
    assert!(matches!(
        transparent_effect,
        ControllerEffect::PersistPreferences(preferences)
            if preferences.transparent_background == Some(true)
    ));
    assert_eq!(state.theme().bg_color(SemanticColor::Background), None);
    assert_eq!(
        state.theme().bg_color(SemanticColor::StatusBackground),
        None
    );
    assert_eq!(state.theme().bg_color(SemanticColor::Surface), None);
    assert_eq!(
        state.theme().bg_color(SemanticColor::HeaderBackground),
        Some(Color::Rgb(0x12, 0x34, 0x56))
    );
    for slot in [
        SemanticColor::SurfaceSubtle,
        SemanticColor::UserBackground,
        SemanticColor::CodeBackground,
    ] {
        assert!(state.theme().bg_color(slot).is_some(), "{slot:?}");
    }
    assert!(state.theme().is_transparent());

    // Toggling right again sets explicit Off, restoring Sakura's opaque background, modal surface, and custom header_bg.
    let opaque_effect = handle_key_event(
        KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
        &mut state,
    );
    assert!(matches!(
        opaque_effect,
        ControllerEffect::PersistPreferences(preferences)
            if preferences.transparent_background == Some(false)
    ));
    assert_eq!(
        state.theme().bg_color(SemanticColor::Background),
        Some(Color::Rgb(35, 38, 39))
    );
    assert!(state.theme().bg_color(SemanticColor::Surface).is_some());
    assert_eq!(
        state.theme().bg_color(SemanticColor::HeaderBackground),
        Some(Color::Rgb(0x12, 0x34, 0x56))
    );
    assert!(!state.theme().is_transparent());
}
