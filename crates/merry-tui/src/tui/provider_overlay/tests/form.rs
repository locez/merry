use crate::config::ConfiguredProviderKind;
use crate::tui::provider_overlay::{
    ProviderDraftMode, ProviderFormField, ProviderFormOverlay, ProviderFormSeed,
    ProviderOverlayAction,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::providers::{OpenAiProtocol, ReasoningEffort};
use std::collections::BTreeSet;

fn type_text(form: &mut ProviderFormOverlay, text: &str) {
    for character in text.chars() {
        let _ = form.handle_key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE));
    }
}

#[test]
fn provider_form_masks_secret_and_never_debugs_it() {
    let mut form = ProviderFormOverlay::new(BTreeSet::new());
    for _ in 0..4 {
        let _ = form.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    }
    assert_eq!(form.selected_field(), ProviderFormField::ApiKey);
    form.insert_paste("sk-super-secret");

    assert_eq!(form.masked_api_key(), "***************");
    assert!(!format!("{form:?}").contains("sk-super-secret"));
    assert!(format!("{form:?}").contains("<redacted>"));
}

#[test]
fn provider_form_derives_readable_alias_and_advances_tab_to_kind() {
    let mut form = ProviderFormOverlay::new(BTreeSet::new());
    assert_eq!(form.alias(), "openai");
    type_text(&mut form, "OpenCode Gateway");
    assert_eq!(form.alias(), "opencode-gateway");

    form.insert_paste(" Plus");
    assert_eq!(form.alias(), "opencode-gateway-plus");

    let _ = form.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(form.selected_field(), ProviderFormField::Kind);
    let _ = form.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    assert_eq!(form.selected_field(), ProviderFormField::DisplayName);
}

#[test]
fn provider_form_derives_alias_without_colliding_with_existing_provider() {
    let mut form =
        ProviderFormOverlay::new(BTreeSet::from(["opencode".to_owned(), "openai".to_owned()]));
    assert_eq!(form.alias(), "openai-2");
    type_text(&mut form, "OpenCode");

    assert_eq!(form.alias(), "opencode-2");
}

#[test]
fn provider_form_falls_back_to_kind_slug_for_non_ascii_and_reserved_names() {
    let used = BTreeSet::from([
        "openai".to_owned(),
        "anthropic".to_owned(),
        "gemini".to_owned(),
    ]);
    let right = KeyEvent::new(KeyCode::Right, KeyModifiers::NONE);

    for name in ["谷歌", "Default", "Managed", "Retry"] {
        let mut form = ProviderFormOverlay::new(used.clone());
        form.insert_paste(name);
        form.select_field(ProviderFormField::ApiKey);
        form.insert_paste("sk-valid-key");
        form.select_field(ProviderFormField::Model);
        form.insert_paste("model-x");
        form.select_field(ProviderFormField::Kind);

        let mut expected_aliases = vec!["openai-2", "anthropic-2"];
        if cfg!(feature = "gemini") {
            expected_aliases.push("gemini-2");
        }
        expected_aliases.push("openai-2");

        for (step, expected_alias) in expected_aliases.into_iter().enumerate() {
            if step > 0 {
                let _ = form.handle_key(right);
            }
            assert_eq!(form.alias(), expected_alias, "name={name:?} step={step}");
            let action = form.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
            let ProviderOverlayAction::SaveProvider(values) = action else {
                panic!("expected SaveProvider action, got {action:?}");
            };
            let (alias, _model, draft) = values
                .to_draft(ProviderDraftMode::Create)
                .expect("derived fallback alias must pass draft validation");
            assert_eq!(alias.as_str(), expected_alias);
            assert_eq!(draft.alias().as_str(), expected_alias);
            assert_eq!(values.display_name, name);
        }
    }
}

#[test]
fn provider_form_exposes_openai_protocol_selection() {
    let mut form = ProviderFormOverlay::new(BTreeSet::new());
    assert_eq!(form.protocol(), Some(OpenAiProtocol::Responses));
    for _ in 0..2 {
        let _ = form.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    }

    let _ = form.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));

    assert_eq!(form.selected_field(), ProviderFormField::Protocol);
    assert_eq!(form.protocol(), Some(OpenAiProtocol::ChatCompletions));
}

#[test]
fn provider_form_exposes_reasoning_effort_selection() {
    let mut form = ProviderFormOverlay::new(BTreeSet::new());
    for _ in 0..6 {
        let _ = form.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    }
    assert_eq!(form.selected_field(), ProviderFormField::ReasoningEffort);
    assert_eq!(form.reasoning_effort(), None);

    let _ = form.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
    assert_eq!(
        form.reasoning_effort()
            .as_ref()
            .map(ReasoningEffort::as_str),
        Some("minimal")
    );
    let _ = form.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
    assert_eq!(
        form.reasoning_effort()
            .as_ref()
            .map(ReasoningEffort::as_str),
        Some("low")
    );
}

#[test]
fn provider_form_supports_builtin_and_custom_reasoning_efforts() {
    let mut form = ProviderFormOverlay::new(BTreeSet::new());
    for _ in 0..6 {
        let _ = form.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    }

    for expected in ["minimal", "low", "medium", "high", "xhigh", "max", "ultra"] {
        let _ = form.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
        assert_eq!(form.reasoning_effort_text(), expected);
    }

    let _ = form.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
    for _ in 0.."ultra".len() {
        let _ = form.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    }
    form.insert_paste("max ultra");
    assert_eq!(
        form.reasoning_effort()
            .as_ref()
            .map(ReasoningEffort::as_str),
        Some("max ultra")
    );
}

#[test]
fn provider_edit_form_prefills_values_retains_secret_and_preserves_alias() {
    let mut form = ProviderFormOverlay::edit(
        ProviderFormSeed {
            original_alias: "opencode".to_owned(),
            display_name: "OpenCode".to_owned(),
            alias: "opencode".to_owned(),
            kind: ConfiguredProviderKind::OpenAiCompatible,
            protocol: Some(OpenAiProtocol::Responses),
            base_url: "https://api.openai.com/v1".to_owned(),
            model: "model-a".to_owned(),
            reasoning_effort: None,
            tier: None,
        },
        BTreeSet::from(["opencode".to_owned()]),
    );
    assert_eq!(form.field(ProviderFormField::DisplayName), "OpenCode");
    assert_eq!(form.alias(), "opencode");
    assert_eq!(form.masked_api_key(), "•••••••••••• (saved)");

    // Editing DisplayName must keep original_alias unchanged.
    form.insert_paste(" Renamed");
    assert_eq!(
        form.field(ProviderFormField::DisplayName),
        "OpenCode Renamed"
    );
    assert_eq!(form.alias(), "opencode");

    let _ = form.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(form.selected_field(), ProviderFormField::Kind);
    let _ = form.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(form.selected_field(), ProviderFormField::Protocol);
    let _ = form.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    for _ in 0..6 {
        let _ = form.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    }

    let action = form.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    assert!(matches!(
        action,
        ProviderOverlayAction::UpdateProvider { original_alias, values }
            if original_alias == "opencode"
                && values.alias == "opencode"
                && values.display_name == "OpenCode Renamed"
                && values.protocol == Some(OpenAiProtocol::ChatCompletions)
                && values.api_key.is_empty()
    ));
}

#[test]
fn provider_form_model_enter_discovers_before_explicit_save() {
    let mut form = ProviderFormOverlay::edit(
        ProviderFormSeed {
            original_alias: "opencode".to_owned(),
            display_name: "OpenCode".to_owned(),
            alias: "opencode".to_owned(),
            kind: ConfiguredProviderKind::OpenAiCompatible,
            protocol: Some(OpenAiProtocol::ChatCompletions),
            base_url: "https://opencode.example.test/v1".to_owned(),
            model: "model-a".to_owned(),
            reasoning_effort: None,
            tier: None,
        },
        BTreeSet::from(["opencode".to_owned()]),
    );
    for _ in 0..5 {
        let _ = form.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    }

    let discover = form.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    assert!(matches!(
        discover,
        ProviderOverlayAction::DiscoverFormModels {
            original_alias: Some(original_alias),
            values,
        } if original_alias == "opencode" && values.model == "model-a"
    ));

    for _ in 0..3 {
        let _ = form.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    }
    assert_eq!(form.selected_field(), ProviderFormField::Save);
    assert!(matches!(
        form.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        ProviderOverlayAction::UpdateProvider { original_alias, values }
            if original_alias == "opencode" && values.model == "model-a"
    ));
}

#[test]
fn provider_form_ctrl_s_saves_from_any_field() {
    let mut form = ProviderFormOverlay::new(BTreeSet::new());

    let action = form.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));

    assert!(matches!(action, ProviderOverlayAction::SaveProvider(_)));
}

#[test]
fn provider_form_kind_and_protocol_toggle_preserves_independent_slots_and_clears_ultrafast() {
    let mut form = ProviderFormOverlay::edit(
        ProviderFormSeed {
            original_alias: "gateway".to_owned(),
            display_name: "Custom Gateway".to_owned(),
            alias: "gateway".to_owned(),
            kind: ConfiguredProviderKind::OpenAiCompatible,
            protocol: Some(OpenAiProtocol::Responses),
            base_url: "https://gateway.internal.test/v1".to_owned(),
            model: "gpt-custom".to_owned(),
            reasoning_effort: Some(ReasoningEffort::new("high").expect("valid effort")),
            tier: Some("ultrafast"),
        },
        BTreeSet::from(["gateway".to_owned()]),
    );
    form.select_field(ProviderFormField::ApiKey);
    form.insert_paste("sk-draft-secret");
    let right = KeyEvent::new(KeyCode::Right, KeyModifiers::NONE);

    // Toggle API type OpenAI-compatible -> Anthropic: independent slot starts Unset and cycles Fast mode.
    form.select_field(ProviderFormField::Kind);
    let _ = form.handle_key(right);
    assert_eq!(form.kind(), ConfiguredProviderKind::Anthropic);
    assert_eq!(
        form.field(ProviderFormField::BaseUrl),
        "https://gateway.internal.test/v1"
    );
    assert_eq!(form.field(ProviderFormField::ApiKey), "sk-draft-secret");
    assert_eq!(form.field(ProviderFormField::Model), "gpt-custom");
    assert_eq!((form.tier(), form.tier_label()), (None, "Unset"));

    form.select_field(ProviderFormField::ServiceTier);
    let _ = form.handle_key(right);
    assert_eq!((form.tier(), form.tier_label()), (Some("fast"), "fast"));
    let _ = form.handle_key(right);
    assert_eq!(form.tier(), Some("standard"));
    let _ = form.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    assert_eq!(form.tier(), None);
    let _ = form.handle_key(right);
    assert_eq!(form.tier(), Some("fast"));

    // Toggle past Gemini (when enabled) back to OpenAI-compatible: preserves ultrafast slot; ChatCompletions clears ultrafast to None.
    form.select_field(ProviderFormField::Kind);
    let _ = form.handle_key(right);
    if cfg!(feature = "gemini") {
        assert_eq!(
            (form.kind(), form.tier(), form.tier_label()),
            (ConfiguredProviderKind::Gemini, None, "N/A")
        );
        let _ = form.handle_key(right);
    }
    assert_eq!(
        (form.kind(), form.tier()),
        (ConfiguredProviderKind::OpenAiCompatible, Some("ultrafast"))
    );
    assert_eq!(
        form.field(ProviderFormField::BaseUrl),
        "https://gateway.internal.test/v1"
    );
    assert_eq!(form.field(ProviderFormField::ApiKey), "sk-draft-secret");

    form.select_field(ProviderFormField::Protocol);
    let _ = form.handle_key(right);
    assert_eq!(
        (form.protocol(), form.tier()),
        (Some(OpenAiProtocol::ChatCompletions), None)
    );
    assert_eq!(
        form.notice(),
        Some("Cleared service tier (ultrafast is Responses-only)")
    );
    assert_eq!(form.field(ProviderFormField::ApiKey), "sk-draft-secret");

    // Switching back to Anthropic still remembers Anthropic's Fast mode slot.
    form.select_field(ProviderFormField::Kind);
    let _ = form.handle_key(right);
    assert_eq!(form.tier(), Some("fast"));
}

#[test]
fn provider_form_kind_toggle_updates_builtin_default_base_url_only() {
    let mut form = ProviderFormOverlay::new(BTreeSet::new());
    assert_eq!(
        form.field(ProviderFormField::BaseUrl),
        "https://api.openai.com/v1"
    );

    form.select_field(ProviderFormField::Kind);
    let _ = form.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert_eq!(
        form.field(ProviderFormField::BaseUrl),
        "https://api.anthropic.com"
    );

    let _ = form.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    if cfg!(feature = "gemini") {
        assert_eq!(
            form.field(ProviderFormField::BaseUrl),
            "https://generativelanguage.googleapis.com"
        );
        let _ = form.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    }
    assert_eq!(
        form.field(ProviderFormField::BaseUrl),
        "https://api.openai.com/v1"
    );
}

#[test]
fn provider_form_ctrl_y_requests_copy_for_saved_and_draft_api_keys() {
    let mut add_form = ProviderFormOverlay::new(BTreeSet::new());
    add_form.select_field(ProviderFormField::ApiKey);
    assert_eq!(
        add_form.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL)),
        ProviderOverlayAction::Consumed
    );
    assert_eq!(add_form.notice(), Some("No API key to copy"));

    add_form.insert_paste("sk-new-key");
    assert_eq!(
        add_form.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL)),
        ProviderOverlayAction::CopyApiKey
    );
    assert_eq!(
        add_form.api_key_copy_source(),
        (None, Some("sk-new-key".to_owned()))
    );

    let mut edit_form = ProviderFormOverlay::edit(
        ProviderFormSeed {
            original_alias: "saved".to_owned(),
            display_name: "Saved".to_owned(),
            alias: "saved".to_owned(),
            kind: ConfiguredProviderKind::OpenAiCompatible,
            protocol: Some(OpenAiProtocol::Responses),
            base_url: "https://api.openai.com/v1".to_owned(),
            model: "gpt-5".to_owned(),
            reasoning_effort: None,
            tier: None,
        },
        BTreeSet::from(["saved".to_owned()]),
    );
    edit_form.select_field(ProviderFormField::ApiKey);
    assert_eq!(
        edit_form.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL)),
        ProviderOverlayAction::CopyApiKey
    );
    assert_eq!(
        edit_form.api_key_copy_source(),
        (Some("saved".to_owned()), None)
    );
}
