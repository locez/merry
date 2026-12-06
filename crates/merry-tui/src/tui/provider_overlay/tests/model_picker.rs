use crate::tui::provider_overlay::{
    ModelListItem, ModelPickerOverlay, ModelPickerTarget, ProviderOverlayAction,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[test]
fn model_picker_shows_cached_models_while_loading_and_accepts_manual_search() {
    let mut picker = ModelPickerOverlay::new(
        "opencode".to_owned(),
        "OpenCode".to_owned(),
        vec![ModelListItem::new("cached-model", Some("gateway"))],
        true,
    );
    assert!(picker.is_loading());
    assert_eq!(picker.visible_models()[0].id(), "cached-model");

    for character in "manual-model".chars() {
        let _ = picker.handle_key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE));
    }

    assert_eq!(picker.manual_model(), Some("manual-model"));
}

#[test]
fn model_picker_multi_provider_tabs_paste_and_non_clobbering_merge() {
    let mut picker = ModelPickerOverlay::with_target(
        "openai".to_owned(),
        "OpenAI".to_owned(),
        vec![
            ModelListItem::new("gpt-5", Some("openai")).with_provider("openai", "OpenAI"),
            ModelListItem::new("gpt-5-mini", Some("openai")).with_provider("openai", "OpenAI"),
            ModelListItem::new("claude-sonnet-4", Some("anthropic"))
                .with_provider("anthropic", "Anthropic"),
        ],
        true,
        ModelPickerTarget::QuickSwitch,
    )
    .with_providers(vec![
        ("openai".to_owned(), "OpenAI".to_owned()),
        ("anthropic".to_owned(), "Anthropic".to_owned()),
    ])
    .with_active_selection(Some("openai"), Some("gpt-5-mini"));

    // Active model should be pre-selected on open.
    assert_eq!(
        picker.visible_models()[picker.selected()].id(),
        "gpt-5-mini"
    );

    // Tab cycles All -> openai (0) -> anthropic (1).
    picker.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(picker.provider_filter(), Some(0));
    assert_eq!(picker.visible_models().len(), 2);

    picker.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(picker.provider_filter(), Some(1));
    assert_eq!(picker.visible_models().len(), 1);
    assert_eq!(picker.visible_models()[0].id(), "claude-sonnet-4");

    // Shift+Tab steps back to openai (0), then All.
    picker.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    assert_eq!(picker.provider_filter(), Some(0));
    picker.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    assert_eq!(picker.provider_filter(), None);

    // Pasting into the search bar filters across providers without losing query.
    picker.insert_paste("sonnet");
    assert_eq!(picker.query(), "sonnet");
    assert_eq!(picker.visible_models().len(), 1);
    assert_eq!(picker.visible_models()[0].id(), "claude-sonnet-4");

    // Background merge for openai preserves anthropic items, query, and active openai model.
    picker.merge_models(
        "openai",
        vec![ModelListItem::new("gpt-5.1", Some("openai"))],
    );
    assert_eq!(picker.query(), "sonnet");
    assert_eq!(picker.visible_models().len(), 1);
    assert_eq!(picker.visible_models()[0].id(), "claude-sonnet-4");

    // First Esc clears query instead of closing the modal.
    assert_eq!(
        picker.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        ProviderOverlayAction::Consumed
    );
    assert_eq!(picker.query(), "");
    assert!(
        picker
            .visible_models()
            .iter()
            .any(|m| m.id() == "gpt-5-mini"),
        "active model must be preserved even if omitted from refreshed catalog"
    );
    assert!(
        picker.visible_models().iter().any(|m| m.id() == "gpt-5.1"),
        "refreshed catalog models must be merged in"
    );
    assert!(
        picker
            .visible_models()
            .iter()
            .any(|m| m.id() == "claude-sonnet-4"),
        "other provider models must stay intact"
    );

    // Selecting an Anthropic model emits SelectModel targeting anthropic.
    picker.insert_paste("sonnet");
    assert_eq!(
        picker.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        ProviderOverlayAction::SelectModel {
            alias: "anthropic".to_owned(),
            model: "claude-sonnet-4".to_owned(),
            target: ModelPickerTarget::QuickSwitch,
        }
    );
}
