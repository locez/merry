//! Pointer click translation for the Provider Workbench overlay.

use crate::tui::{
    controller::ControllerEffect,
    overlay::Overlay,
    provider_overlay::{ModelPickerTarget, ProviderOverlayAction},
    provider_render::ProviderWorkbenchPointer,
    state::TuiState,
};

pub(in crate::tui) fn provider_workbench_pointer_action(
    pointer: ProviderWorkbenchPointer,
    state: &mut TuiState,
) -> ProviderOverlayAction {
    match pointer {
        ProviderWorkbenchPointer::Close => {
            #[cfg(feature = "chatgpt-siwc")]
            if let Some(Overlay::ProviderManager(manager)) = state.overlay()
                && manager.is_chatgpt_login_active()
            {
                return ProviderOverlayAction::CancelChatGptLogin;
            }
            ProviderOverlayAction::Back
        }
        ProviderWorkbenchPointer::BackToList => {
            #[cfg(feature = "chatgpt-siwc")]
            if let Some(Overlay::ProviderManager(manager)) = state.overlay()
                && manager.is_chatgpt_login_active()
            {
                return ProviderOverlayAction::CancelChatGptLogin;
            }
            if let Some(Overlay::ProviderManager(manager)) = state.overlay_mut() {
                manager.focus_list();
            }
            ProviderOverlayAction::Consumed
        }
        ProviderWorkbenchPointer::SelectProvider(index) => {
            if let Some(Overlay::ProviderManager(manager)) = state.overlay_mut() {
                manager.select(index);
            }
            ProviderOverlayAction::Consumed
        }
        ProviderWorkbenchPointer::OpenCompactProvider(index) => {
            if let Some(Overlay::ProviderManager(manager)) = state.overlay_mut() {
                manager.select(index);
                manager.open_compact_detail();
            }
            ProviderOverlayAction::Consumed
        }
        ProviderWorkbenchPointer::AddProvider => {
            if let Some(Overlay::ProviderManager(manager)) = state.overlay_mut() {
                manager.start_inline_add();
            }
            ProviderOverlayAction::Consumed
        }
        #[cfg(feature = "chatgpt-siwc")]
        ProviderWorkbenchPointer::SignInChatGpt | ProviderWorkbenchPointer::ChatGptSignIn => {
            match state.overlay_mut() {
                Some(Overlay::ProviderManager(manager)) => manager.trigger_chatgpt_sign_in(),
                _ => ProviderOverlayAction::Consumed,
            }
        }
        #[cfg(feature = "chatgpt-siwc")]
        ProviderWorkbenchPointer::ChatGptSignOut => match state.overlay_mut() {
            Some(Overlay::ProviderManager(manager)) => manager.trigger_chatgpt_sign_out(),
            _ => ProviderOverlayAction::Consumed,
        },
        #[cfg(feature = "chatgpt-siwc")]
        ProviderWorkbenchPointer::ChatGptCopyUrl => match state.overlay() {
            Some(Overlay::ProviderManager(manager)) => manager.trigger_chatgpt_copy_url(),
            _ => ProviderOverlayAction::Consumed,
        },
        #[cfg(feature = "chatgpt-siwc")]
        ProviderWorkbenchPointer::ChatGptCallbackInput => {
            if let Some(Overlay::ProviderManager(manager)) = state.overlay_mut() {
                manager.click_chatgpt_callback_input();
            }
            ProviderOverlayAction::Consumed
        }
        #[cfg(feature = "chatgpt-siwc")]
        ProviderWorkbenchPointer::ChatGptCancelLogin => match state.overlay() {
            Some(Overlay::ProviderManager(manager)) => manager.trigger_chatgpt_cancel_login(),
            _ => ProviderOverlayAction::Consumed,
        },
        ProviderWorkbenchPointer::Field(field) => match state.overlay_mut() {
            Some(Overlay::ProviderManager(manager)) => manager.click_detail_field(field),
            _ => ProviderOverlayAction::Consumed,
        },
        ProviderWorkbenchPointer::CopyApiKey => match state.overlay_mut() {
            Some(Overlay::ProviderManager(manager)) => manager.trigger_detail_copy_api_key(),
            _ => ProviderOverlayAction::Consumed,
        },
        ProviderWorkbenchPointer::BrowseModels => match state.overlay_mut() {
            Some(Overlay::ProviderManager(manager)) => manager.trigger_detail_model_discovery(),
            _ => ProviderOverlayAction::Consumed,
        },
        ProviderWorkbenchPointer::ChatGptBrowseModels => match state.overlay_mut() {
            Some(Overlay::ProviderManager(manager)) => manager.trigger_chatgpt_browse_models(),
            _ => ProviderOverlayAction::Consumed,
        },
        ProviderWorkbenchPointer::ChatGptCycleReasoning => match state.overlay_mut() {
            Some(Overlay::ProviderManager(m)) => m.trigger_chatgpt_field(
                crate::tui::provider_overlay::ChatGptDetailField::ReasoningEffort,
                Some(1),
            ),
            _ => ProviderOverlayAction::Consumed,
        },
        ProviderWorkbenchPointer::ChatGptCycleServiceTier => match state.overlay_mut() {
            Some(Overlay::ProviderManager(m)) => m.trigger_chatgpt_field(
                crate::tui::provider_overlay::ChatGptDetailField::ServiceTier,
                Some(1),
            ),
            _ => ProviderOverlayAction::Consumed,
        },
        ProviderWorkbenchPointer::SetActive => match state.overlay_mut() {
            Some(Overlay::ProviderManager(manager)) => {
                manager.focus_list();
                match manager.selected_item() {
                    Some(item) if item.model().is_some() => {
                        ProviderOverlayAction::SelectProvider(item.alias().to_owned())
                    }
                    Some(item) => ProviderOverlayAction::OpenModelPicker {
                        alias: item.alias().to_owned(),
                        target: ModelPickerTarget::ActiveProvider,
                    },
                    None => ProviderOverlayAction::Consumed,
                }
            }
            _ => ProviderOverlayAction::Consumed,
        },
        ProviderWorkbenchPointer::TestConnection => match state.overlay_mut() {
            Some(Overlay::ProviderManager(manager)) => manager.trigger_test_connection(),
            _ => ProviderOverlayAction::Consumed,
        },
        ProviderWorkbenchPointer::DeleteSelected => match state.overlay_mut() {
            Some(Overlay::ProviderManager(manager)) => manager.trigger_delete_selected(),
            _ => ProviderOverlayAction::Consumed,
        },
    }
}

pub(in crate::tui) fn provider_workbench_pointer_effect(
    pointer: ProviderWorkbenchPointer,
    state: &mut TuiState,
) -> ControllerEffect {
    let action = provider_workbench_pointer_action(pointer, state);
    match action {
        ProviderOverlayAction::Back => {
            state.back_overlay();
            ControllerEffect::None
        }
        ProviderOverlayAction::Consumed => ControllerEffect::None,
        other => ControllerEffect::Provider(other),
    }
}
