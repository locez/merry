//! Settings Enter semantics: on/off settings toggle in place, multi-value settings open an
//! option list that previews live, saves on Enter, and restores on Esc or close.

use crate::tui::{
    controller::{
        ControllerEffect, handle_key_event, handle_mouse_input, handle_mouse_scroll_down,
    },
    keymap::Keymap,
    overlay::{Overlay, SettingItem},
    preferences::{RoleModelOverride, TuiPreferences, TuiSettingsDefaults},
    render::{prepare_viewport, render_to_buffer, render_to_text},
    settings_overlay::SettingsFocus,
    state::TuiState,
    tests::find_text_position,
    text_interaction::MouseInput,
    theme::{ThemePreset, TuiTheme},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Position, Size};

const WIDE: Size = Size::new(104, 28);

fn settings_state(item: SettingItem) -> TuiState {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    prepare_viewport(&mut state, WIDE);
    state.open_settings_item(item);
    state
}

fn press(state: &mut TuiState, code: KeyCode) -> ControllerEffect {
    handle_key_event(KeyEvent::new(code, KeyModifiers::NONE), state)
}

fn menu_open(state: &TuiState) -> bool {
    matches!(state.overlay(), Some(Overlay::Settings(s)) if s.choice_menu().is_some())
}

fn click_text(state: &mut TuiState, text: &str) -> ControllerEffect {
    let buffer = render_to_buffer(state, WIDE.width, WIDE.height);
    let (x, y) = find_text_position(&buffer, text).unwrap_or_else(|| panic!("{text} renders"));
    let pos = Position::new(x, y);
    let effect = handle_mouse_input(MouseInput::Down(pos), WIDE, state);
    let _ = handle_mouse_input(MouseInput::Up(pos), WIDE, state);
    effect
}

#[test]
fn enter_and_space_toggle_on_off_settings_from_their_effective_value() {
    let mut state = settings_state(SettingItem::Animations);
    let inherited = state.animations_enabled();
    assert!(render_to_text(&state, WIDE.width, WIDE.height).contains("Enter Toggle"));

    let effect = press(&mut state, KeyCode::Enter);
    assert!(matches!(
        effect,
        ControllerEffect::PersistPreferences(ref prefs) if prefs.animations == Some(!inherited)
    ));
    assert_eq!(state.animations_enabled(), !inherited);
    assert!(!menu_open(&state));

    let effect = press(&mut state, KeyCode::Char(' '));
    assert!(matches!(
        effect,
        ControllerEffect::PersistPreferences(ref prefs) if prefs.animations == Some(inherited)
    ));
}

#[test]
fn wide_enter_opens_option_list_that_previews_saves_and_restores() {
    let mut state = settings_state(SettingItem::UiTheme);
    assert!(render_to_text(&state, WIDE.width, WIDE.height).contains("Enter Choose"));
    let original = state.preferences().clone();

    assert_eq!(press(&mut state, KeyCode::Enter), ControllerEffect::None);
    let list = render_to_text(&state, WIDE.width, WIDE.height);
    assert!(list.contains("Tokyo Night"), "{list}");
    assert!(list.contains("Enter Save"), "{list}");
    assert!(list.contains("Esc Cancel"), "{list}");

    // Moving previews live without persisting; Esc restores the original theme.
    assert_eq!(press(&mut state, KeyCode::Down), ControllerEffect::None);
    assert_ne!(state.preferences(), &original);
    assert_eq!(press(&mut state, KeyCode::Esc), ControllerEffect::None);
    assert!(!menu_open(&state));
    assert_eq!(state.preferences(), &original);
    // Esc only closed the list; focus stays on the settings rows.
    assert!(matches!(
        state.overlay(),
        Some(Overlay::Settings(s)) if s.focus() == SettingsFocus::Items
    ));

    // Enter keeps the previewed option and persists it.
    press(&mut state, KeyCode::Enter);
    press(&mut state, KeyCode::Down);
    let previewed = state.preferences().theme_preset;
    let effect = press(&mut state, KeyCode::Enter);
    assert!(matches!(
        effect,
        ControllerEffect::PersistPreferences(ref prefs) if prefs.theme_preset == previewed
    ));
    assert!(!menu_open(&state));
    assert_eq!(state.settings_notice(), Some("Applied"));
}

#[test]
fn saving_an_unchanged_option_persists_nothing() {
    let mut state = settings_state(SettingItem::UiTheme);
    press(&mut state, KeyCode::Enter);
    assert_eq!(press(&mut state, KeyCode::Enter), ControllerEffect::None);
    assert!(!menu_open(&state));
}

#[test]
fn runtime_option_applies_runtime_preferences_on_save() {
    let mut state = settings_state(SettingItem::RetainedModelTurns);
    press(&mut state, KeyCode::Enter);
    press(&mut state, KeyCode::Down);
    let effect = press(&mut state, KeyCode::Enter);
    assert!(matches!(
        effect,
        ControllerEffect::ApplyRuntimePreferences(ref prefs)
            if prefs.retained_model_turns == Some(1)
    ));
}

#[test]
fn closing_settings_with_an_open_list_discards_the_preview() {
    let mut state = settings_state(SettingItem::UiTheme);
    let original = state.preferences().clone();
    press(&mut state, KeyCode::Enter);
    press(&mut state, KeyCode::Down);
    assert_ne!(state.preferences(), &original);

    let effect = handle_key_event(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
        &mut state,
    );
    assert_eq!(effect, ControllerEffect::None);
    assert!(state.overlay().is_none());
    assert_eq!(state.preferences(), &original);
}

#[test]
fn role_selector_cancel_restores_the_selected_role() {
    let mut state = settings_state(SettingItem::SubagentRoleSelector);
    let role = |state: &TuiState| match state.overlay() {
        Some(Overlay::Settings(settings)) => settings.selected_role().to_owned(),
        _ => String::new(),
    };
    let original = role(&state);

    press(&mut state, KeyCode::Enter);
    press(&mut state, KeyCode::End);
    assert_ne!(role(&state), original);
    press(&mut state, KeyCode::Esc);
    assert_eq!(role(&state), original);
}

#[test]
fn arrows_still_quick_change_rows_outside_the_list() {
    let mut state = settings_state(SettingItem::UiTheme);
    let effect = press(&mut state, KeyCode::Right);
    assert!(matches!(effect, ControllerEffect::PersistPreferences(_)));
    assert!(!menu_open(&state));
}

#[test]
fn mouse_opens_the_list_and_clicking_an_option_saves_it() {
    let mut state = settings_state(SettingItem::UiTheme);
    assert_eq!(click_text(&mut state, "UI theme"), ControllerEffect::None);
    assert!(menu_open(&state));

    // Category rail clicks are ignored while the list is open, so the preview cannot leak.
    assert_eq!(
        click_text(&mut state, "Interaction"),
        ControllerEffect::None
    );
    assert!(menu_open(&state));

    let effect = click_text(&mut state, "Tokyo Night");
    assert!(matches!(
        effect,
        ControllerEffect::PersistPreferences(ref prefs)
            if prefs.theme_preset == Some(ThemePreset::TokyoNight)
    ));
    assert!(!menu_open(&state));
}

#[test]
fn mouse_wheel_in_the_list_previews_the_highlighted_option() {
    let mut state = settings_state(SettingItem::UiTheme);
    let original = state.preferences().clone();
    press(&mut state, KeyCode::Enter);

    let center = Position::new(WIDE.width / 2, WIDE.height / 2);
    assert_eq!(
        handle_mouse_scroll_down(center, WIDE, &mut state),
        ControllerEffect::None
    );
    assert!(menu_open(&state));
    assert_ne!(state.preferences(), &original);

    press(&mut state, KeyCode::Esc);
    assert_eq!(state.preferences(), &original);
}

/// Settings opened on `item` with two providers configured and a custom compaction model
/// override bound to `provider` (`None` = inherit the session provider).
fn custom_compaction_state(item: SettingItem, provider: Option<&str>) -> TuiState {
    let mut state = settings_state(item);
    let mut preferences = TuiPreferences::default();
    preferences.context_compaction_model = Some(RoleModelOverride {
        provider: provider.map(str::to_owned),
        model: Some("my-custom-model".to_owned()),
        reasoning_effort: None,
    });
    let defaults = TuiSettingsDefaults {
        provider_aliases: vec!["compat".to_owned(), "alt".to_owned()],
        ..TuiSettingsDefaults::default()
    };
    state.configure_preferences(preferences, defaults);
    state.open_settings_item(item);
    state
}

#[test]
fn confirming_the_active_provider_option_keeps_a_custom_model_override() {
    for provider in [None, Some("alt")] {
        // Enter → Enter on the already-active option.
        let mut state = custom_compaction_state(SettingItem::CompactionProvider, provider);
        let original = state.preferences().clone();
        press(&mut state, KeyCode::Enter);
        assert_eq!(press(&mut state, KeyCode::Enter), ControllerEffect::None);
        assert!(!menu_open(&state));
        assert_eq!(state.preferences(), &original, "provider {provider:?}");

        // Previewing away and back, then saving, must not rewrite the model either. Inherit is
        // the first option and "alt" the last, so step inward and back out.
        let (away, back) = match provider {
            None => (KeyCode::Down, KeyCode::Up),
            Some(_) => (KeyCode::Up, KeyCode::Down),
        };
        press(&mut state, KeyCode::Enter);
        press(&mut state, away);
        assert_ne!(state.preferences(), &original, "preview moved {provider:?}");
        press(&mut state, back);
        assert_eq!(state.preferences(), &original, "preview {provider:?}");
        assert_eq!(press(&mut state, KeyCode::Enter), ControllerEffect::None);
        assert_eq!(state.preferences(), &original, "save {provider:?}");
    }
}

#[test]
fn choosing_a_different_provider_still_saves_it() {
    let mut state = custom_compaction_state(SettingItem::CompactionProvider, None);
    press(&mut state, KeyCode::Enter);
    press(&mut state, KeyCode::Down);
    let effect = press(&mut state, KeyCode::Enter);
    assert!(matches!(
        effect,
        ControllerEffect::ApplyRuntimePreferences(ref prefs)
            if prefs.context_compaction_model.as_ref().and_then(|o| o.provider.as_deref())
                == Some("compat")
    ));
}
