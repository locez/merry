mod chatgpt;
mod form;
mod manager;
mod model_picker;

pub(crate) use super::provider_selection::ModelPickerTarget;
use crate::config::ChatGptPlanSettingPatch;
#[cfg(feature = "chatgpt-siwc")]
pub(crate) use chatgpt::ChatGptLoginView;
pub(crate) use chatgpt::{
    ChatGptAccountSummary, ChatGptAuthBadge, ChatGptDetailField, cycle_optional_str,
};
pub(crate) use form::{
    ProviderDraftMode, ProviderFormField, ProviderFormOverlay, ProviderFormSeed, ProviderFormValues,
};
pub(crate) use manager::{
    ProviderListItem, ProviderListSelection, ProviderManagerOverlay, ProviderWorkbenchFocus,
};
use merry::providers::ReasoningEffort;
pub(crate) use model_picker::{ModelDiscoveryFailure, ModelListItem, ModelPickerOverlay};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProviderOverlayAction {
    Consumed,
    Back,
    OpenProviderManager,
    OpenModelPicker {
        alias: String,
        target: ModelPickerTarget,
    },
    DiscoverFormModels {
        original_alias: Option<String>,
        values: ProviderFormValues,
    },
    TestConnection {
        original_alias: Option<String>,
        values: ProviderFormValues,
    },
    TestSavedProvider(String),
    UpdateChatGptSetting {
        alias: String,
        change: ChatGptPlanSettingPatch,
    },
    #[cfg(feature = "chatgpt-siwc")]
    StartChatGptLogin {
        alias: String,
        reauth: bool,
    },
    #[cfg(feature = "chatgpt-siwc")]
    SubmitChatGptCallbackUrl(String),
    #[cfg(feature = "chatgpt-siwc")]
    CancelChatGptLogin,
    #[cfg(feature = "chatgpt-siwc")]
    CopyChatGptAuthorizeUrl(String),
    #[cfg(feature = "chatgpt-siwc")]
    SignOutChatGpt(String),
    CopyApiKey,
    SaveProvider(ProviderFormValues),
    UpdateProvider {
        original_alias: String,
        values: ProviderFormValues,
    },
    RefreshModels(String),
    RefreshFormModels,
    DeleteProvider(String),
    SelectProvider(String),
    SelectModel {
        alias: String,
        model: String,
        target: ModelPickerTarget,
    },
    SelectReasoning {
        alias: String,
        model: String,
        reasoning_effort: Option<ReasoningEffort>,
        target: ModelPickerTarget,
    },
}

#[cfg(test)]
mod tests;
