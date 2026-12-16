use crate::config::ConfiguredProviderKind;
use crate::tui::provider_overlay::{
    ModelPickerTarget, ProviderListItem, ProviderManagerOverlay, ProviderOverlayAction,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::providers::OpenAiProtocol;

#[test]
fn provider_manager_keeps_duplicate_endpoint_profiles_as_distinct_rows() {
    let manager = ProviderManagerOverlay::new(
        vec![
            ProviderListItem::new(
                "work",
                "OpenCode Work",
                ConfiguredProviderKind::OpenAiCompatible,
                Some(OpenAiProtocol::ChatCompletions),
                Some("model-work"),
            ),
            ProviderListItem::new(
                "personal",
                "OpenCode Personal",
                ConfiguredProviderKind::OpenAiCompatible,
                Some(OpenAiProtocol::ChatCompletions),
                Some("model-personal"),
            ),
        ],
        Some("work"),
    );

    assert_eq!(manager.items().len(), 2);
    assert_eq!(manager.items()[0].alias(), "work");
    assert_eq!(manager.items()[1].alias(), "personal");
}

#[test]
fn provider_manager_requires_confirmation_before_deleting_managed_provider() {
    let mut manager = ProviderManagerOverlay::new(
        vec![ProviderListItem::new(
            "opencode",
            "OpenCode",
            ConfiguredProviderKind::OpenAiCompatible,
            Some(OpenAiProtocol::ChatCompletions),
            Some("model-a"),
        )],
        None,
    );
    let delete = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE);

    assert_eq!(manager.handle_key(delete), ProviderOverlayAction::Consumed);
    assert!(
        manager
            .notice()
            .is_some_and(|notice| notice.contains("again"))
    );
    assert_eq!(
        manager.handle_key(delete),
        ProviderOverlayAction::DeleteProvider("opencode".to_owned())
    );
}

#[test]
fn provider_manager_enter_switches_the_resolved_model_and_e_edits() {
    let item = ProviderListItem::new(
        "opencode",
        "OpenCode",
        ConfiguredProviderKind::OpenAiCompatible,
        Some(OpenAiProtocol::ChatCompletions),
        Some("model-a"),
    );
    let mut switch_manager = ProviderManagerOverlay::new(vec![item.clone()], None);
    let mut edit_manager = ProviderManagerOverlay::new(vec![item.clone()], None);
    let mut model_manager = ProviderManagerOverlay::new(vec![item], None);

    assert_eq!(
        switch_manager.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        ProviderOverlayAction::SelectProvider("opencode".to_owned())
    );
    assert_eq!(
        edit_manager.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE)),
        ProviderOverlayAction::Consumed
    );
    assert_eq!(
        edit_manager.focus(),
        crate::tui::provider_overlay::ProviderWorkbenchFocus::Detail
    );
    assert_eq!(
        model_manager.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE)),
        ProviderOverlayAction::OpenModelPicker {
            alias: "opencode".to_owned(),
            target: ModelPickerTarget::ActiveProvider,
        }
    );
}

#[test]
fn provider_manager_enter_opens_models_when_no_model_is_resolved() {
    let mut manager = ProviderManagerOverlay::new(
        vec![ProviderListItem::new(
            "opencode",
            "OpenCode",
            ConfiguredProviderKind::OpenAiCompatible,
            Some(OpenAiProtocol::ChatCompletions),
            None,
        )],
        None,
    );

    assert_eq!(
        manager.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        ProviderOverlayAction::OpenModelPicker {
            alias: "opencode".to_owned(),
            target: ModelPickerTarget::ActiveProvider,
        }
    );
}

#[test]
fn provider_manager_refuses_to_delete_active_provider() {
    let delete = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE);
    let mut active_manager = ProviderManagerOverlay::new(
        vec![ProviderListItem::new(
            "active",
            "Active",
            ConfiguredProviderKind::Anthropic,
            None,
            Some("model-b"),
        )],
        Some("active"),
    );
    assert_eq!(
        active_manager.handle_key(delete),
        ProviderOverlayAction::Consumed
    );
    assert!(
        active_manager
            .notice()
            .is_some_and(|notice| notice.contains("active"))
    );
}
