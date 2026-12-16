//! Provider overlay actions, SWR model discovery, and connection testing shared
//! by the live TUI controller and the first-run Provider Setup modal.

#[cfg(feature = "chatgpt-siwc")]
pub(in crate::tui) mod chatgpt_siwc;
#[cfg(not(feature = "chatgpt-siwc"))]
pub(in crate::tui) mod chatgpt_siwc {
    use super::ProviderDispatchTarget;
    use crate::{
        cli_error::CliError,
        provider_management::ProviderManagementService,
        tui::{
            preferences::{TuiPreferences, TuiPreferencesStore},
            state::TuiState,
        },
    };
    pub(in crate::tui) struct ChatGptSiwcFlow;
    pub(in crate::tui) enum ChatGptSiwcFlowEvent {}
    impl ChatGptSiwcFlow {
        pub(in crate::tui) fn new() -> Self {
            Self
        }
        pub(in crate::tui) async fn next_event(&mut self) -> Option<ChatGptSiwcFlowEvent> {
            std::future::pending().await
        }
        pub(in crate::tui) async fn shutdown(&mut self) {}
    }
    pub(in crate::tui) async fn handle_siwc_event(
        event: ChatGptSiwcFlowEvent,
        _: &mut ChatGptSiwcFlow,
        _: Option<&mut ProviderManagementService>,
        target: ProviderDispatchTarget<'_>,
        _: &mut TuiState,
        _: &TuiPreferencesStore,
    ) -> Result<Option<TuiPreferences>, CliError> {
        let _ = match target {
            ProviderDispatchTarget::Live(s) => s as *mut _ as usize,
            ProviderDispatchTarget::Setup(p) => p as *mut _ as usize,
        };
        match event {}
    }
}
mod discovery;
mod host_managed;
mod managed;
pub(in crate::tui) mod model_cards;
mod pointer;

use discovery::model_list_items;
pub(in crate::tui) use discovery::{ModelDiscoveryController, map_catalog_discovery_error};
#[cfg(test)]
use discovery::{load_form_seed_models, seed_model_items};
use host_managed::{
    dispatch_host_managed_provider_action, is_subagent_role_target, show_host_managed_notice,
    show_host_managed_provider_notice,
};
#[cfg(test)]
use managed::apply_chatgpt_setting_patch;
pub(in crate::tui) use managed::open_provider_manager_overlay;
use managed::{ManagedDispatchContext, dispatch_managed_provider_action, provider_list_items};
pub(in crate::tui) use pointer::{
    provider_workbench_pointer_action, provider_workbench_pointer_effect,
};

use super::{
    controller::apply_preferences_and_sync_model,
    preferences::{TuiPreferences, TuiPreferencesStore},
    provider_overlay::{ModelPickerTarget, ProviderOverlayAction},
    runtime::TuiRuntimeSession,
    state::TuiState,
    terminal::TerminalSession,
};
use crate::{
    cli_error::{CliError, unexpected},
    config::ProviderAlias,
    provider_management::ProviderManagementService,
};
use tokio::task::JoinSet;

/// Execution target for provider actions and ChatGPT SIWC events, shared by
/// both the live TUI session and the first-run Provider Setup modal.
pub(in crate::tui) enum ProviderDispatchTarget<'a> {
    Live(&'a mut TuiRuntimeSession),
    Setup(&'a mut TuiPreferences),
}

pub(in crate::tui) struct ProviderController<'a> {
    pub(in crate::tui) management: Option<&'a mut ProviderManagementService>,
    pub(in crate::tui) discovery: &'a mut ModelDiscoveryController,
    #[cfg(feature = "chatgpt-siwc")]
    pub(in crate::tui) siwc_flow: &'a mut chatgpt_siwc::ChatGptSiwcFlow,
}

/// Shared environment passed to [`dispatch_provider_action`].
pub(in crate::tui) struct ProviderDispatchEnv<'a> {
    pub(in crate::tui) preferences_store: &'a TuiPreferencesStore,
    pub(in crate::tui) providers: ProviderController<'a>,
    pub(in crate::tui) terminal: &'a mut TerminalSession,
    pub(in crate::tui) background_tasks: &'a mut JoinSet<()>,
}

/// Unified provider-action dispatcher for both live sessions (`Live`) and the
/// first-run Provider Setup modal (`Setup`).
///
/// Returns `Ok(Some(preferences))` only in `Setup` mode when the user completes
/// provider/model selection.
pub(in crate::tui) async fn dispatch_provider_action(
    action: ProviderOverlayAction,
    target: ProviderDispatchTarget<'_>,
    state: &mut TuiState,
    env: ProviderDispatchEnv<'_>,
) -> Result<Option<TuiPreferences>, CliError> {
    let ProviderDispatchEnv {
        preferences_store,
        providers:
            ProviderController {
                management,
                discovery,
                #[cfg(feature = "chatgpt-siwc")]
                siwc_flow,
            },
        terminal,
        background_tasks,
    } = env;

    // 1. Target-agnostic actions handled identically across managed/host-managed
    //    and live/setup modes before branching on `management`.
    match action {
        ProviderOverlayAction::Consumed | ProviderOverlayAction::Back => Ok(None),
        ProviderOverlayAction::CopyApiKey => {
            copy_provider_api_key(terminal, state, management.as_deref()).await;
            Ok(None)
        }
        #[cfg(feature = "chatgpt-siwc")]
        ProviderOverlayAction::CopyChatGptAuthorizeUrl(url) => {
            let notice = if copy_to_clipboard(terminal, &url).await {
                "✓ Authorization URL copied to clipboard"
            } else {
                "✗ Copy failed: clipboard is unavailable"
            };
            state.set_provider_form_notice(Some(notice.to_owned()));
            Ok(None)
        }
        ProviderOverlayAction::SelectReasoning {
            alias,
            model,
            reasoning_effort,
            target: picker_target,
        } => {
            if let ProviderDispatchTarget::Live(session) = target {
                apply_reasoning_action(
                    &alias,
                    &model,
                    reasoning_effort,
                    picker_target,
                    session,
                    state,
                    preferences_store,
                )
                .await?;
            }
            Ok(None)
        }
        ProviderOverlayAction::SelectModel {
            alias,
            model,
            target: picker_target,
        } => {
            dispatch_select_model(
                ModelSelectionInput {
                    alias: &alias,
                    model: &model,
                    picker_target,
                    management: management.as_deref(),
                    preferences_store,
                },
                target,
                discovery,
                state,
            )
            .await
        }
        other => {
            // 2. Host-managed live sessions (`management == None`) only support
            //    model discovery/refresh on the injected provider.
            let Some(management) = management else {
                if let ProviderDispatchTarget::Live(session) = target {
                    dispatch_host_managed_provider_action(
                        other,
                        session,
                        state,
                        discovery,
                        background_tasks,
                    );
                }
                return Ok(None);
            };

            // 3. Managed provider operations shared by live desktop & setup modal.
            dispatch_managed_provider_action(
                other,
                target,
                ManagedDispatchContext {
                    management,
                    discovery,
                    #[cfg(feature = "chatgpt-siwc")]
                    siwc_flow,
                    state,
                    preferences_store,
                    background_tasks,
                },
            )
            .await
        }
    }
}

async fn copy_to_clipboard(terminal: &mut TerminalSession, text: &str) -> bool {
    let system = crate::tui::clipboard::write_system_clipboard(text).await;
    let terminal_result = terminal.copy_text(text);
    system.is_ok() || terminal_result.is_ok()
}

async fn copy_provider_api_key(
    terminal: &mut TerminalSession,
    state: &mut TuiState,
    management: Option<&ProviderManagementService>,
) {
    let Some((original_alias, draft_api_key)) = state.provider_form_api_key_for_copy() else {
        return;
    };
    let secret = if let Some(draft) = draft_api_key {
        Ok(draft)
    } else if let Some(alias) = original_alias {
        match management {
            Some(management) => ProviderAlias::new(&alias)
                .map_err(|error| error.to_string())
                .and_then(|alias| {
                    management
                        .copy_retained_api_key(&alias)
                        .map_err(|error| error.to_string())
                }),
            None => Err("Providers are managed by the host application".to_owned()),
        }
    } else {
        Err("No API key to copy".to_owned())
    };
    match secret {
        Ok(key) => {
            let notice = if copy_to_clipboard(terminal, &key).await {
                "API key copied to clipboard"
            } else {
                "Copy failed: clipboard is unavailable"
            };
            state.set_provider_form_notice(Some(notice.to_owned()));
        }
        Err(message) => {
            state.set_provider_form_notice(Some(message));
        }
    }
}

async fn apply_reasoning_action(
    alias: &str,
    model: &str,
    reasoning_effort: Option<merry::providers::ReasoningEffort>,
    picker_target: ModelPickerTarget,
    session: &mut TuiRuntimeSession,
    state: &mut TuiState,
    preferences_store: &TuiPreferencesStore,
) -> Result<(), CliError> {
    match picker_target {
        ModelPickerTarget::QuickReasoning => {
            let mut preferences = state.preferences().clone();
            preferences
                .set_reasoning_effort_for_model(alias, model, reasoning_effort)
                .map_err(unexpected)?;
            if let Err(error) = apply_preferences_and_sync_model(session, state, &preferences).await
            {
                state.set_provider_overlay_error(format!("reasoning switch failed: {error:?}"));
                return Ok(());
            }
            preferences_store
                .save(&preferences)
                .await
                .map_err(unexpected)?;
            state.replace_preferences(preferences);
            state.close_overlay();
            Ok(())
        }
        ModelPickerTarget::SettingsReasoning(reasoning_target) => {
            apply_settings_reasoning_effect(
                reasoning_target,
                alias,
                model,
                reasoning_effort,
                session,
                state,
                preferences_store,
            )
            .await
        }
        _ => {
            state.back_overlay();
            Ok(())
        }
    }
}

struct ModelSelectionInput<'a> {
    alias: &'a str,
    model: &'a str,
    picker_target: ModelPickerTarget,
    management: Option<&'a ProviderManagementService>,
    preferences_store: &'a TuiPreferencesStore,
}

async fn dispatch_select_model(
    input: ModelSelectionInput<'_>,
    target: ProviderDispatchTarget<'_>,
    discovery: &mut ModelDiscoveryController,
    state: &mut TuiState,
) -> Result<Option<TuiPreferences>, CliError> {
    if matches!(input.picker_target, ModelPickerTarget::ProviderForm) {
        discovery.cancel();
        if input.management.is_none() {
            show_host_managed_provider_notice(state);
            return Ok(None);
        }
        if !state.select_provider_form_model(input.model) {
            state.set_provider_overlay_error(
                "provider form is no longer available for the selected model".to_owned(),
            );
        }
        return Ok(None);
    }
    match target {
        ProviderDispatchTarget::Setup(preferences) => {
            let alias = ProviderAlias::new(input.alias).map_err(unexpected)?;
            preferences.provider = Some(alias.as_str().to_owned());
            preferences
                .set_model_for_provider(alias.as_str(), Some(input.model))
                .map_err(unexpected)?;
            input
                .preferences_store
                .save(preferences)
                .await
                .map_err(unexpected)?;
            discovery.cancel();
            Ok(Some(preferences.clone()))
        }
        ProviderDispatchTarget::Live(session) => {
            let is_subagent_target = is_subagent_role_target(&input.picker_target);
            match input.picker_target {
                ModelPickerTarget::ActiveProvider
                | ModelPickerTarget::QuickSwitch
                | ModelPickerTarget::SettingsActiveModel => {
                    if input.management.is_none()
                        && !session
                            .configured_provider()
                            .is_some_and(|cfg| cfg.alias() == input.alias)
                    {
                        discovery.cancel();
                        show_host_managed_provider_notice(state);
                        return Ok(None);
                    }
                    apply_active_provider_model_effect(&input, discovery, session, state).await?;
                }
                ModelPickerTarget::RoleBinding(role_target) => {
                    if input.management.is_none() {
                        if is_subagent_target {
                            discovery.cancel();
                            show_host_managed_notice(
                                state,
                                "Subagent model overrides require managed provider configuration.",
                            );
                            return Ok(None);
                        }
                        if !session
                            .configured_provider()
                            .is_some_and(|cfg| cfg.alias() == input.alias)
                        {
                            discovery.cancel();
                            show_host_managed_provider_notice(state);
                            return Ok(None);
                        }
                    }
                    apply_role_model_effect(
                        role_target,
                        input.alias,
                        input.model,
                        discovery,
                        session,
                        state,
                        input.preferences_store,
                    )
                    .await?;
                }
                ModelPickerTarget::QuickReasoning | ModelPickerTarget::SettingsReasoning(_) => {
                    if input.management.is_none() {
                        discovery.cancel();
                        show_host_managed_provider_notice(state);
                    }
                }
                ModelPickerTarget::ProviderForm => unreachable!("handled above"),
            }
            Ok(None)
        }
    }
}

async fn apply_settings_reasoning_effect(
    reasoning_target: crate::tui::provider_selection::ReasoningBindingTarget,
    alias: &str,
    model: &str,
    reasoning_effort: Option<merry::providers::ReasoningEffort>,
    session: &mut TuiRuntimeSession,
    state: &mut TuiState,
    preferences_store: &TuiPreferencesStore,
) -> Result<(), CliError> {
    use crate::tui::provider_selection::ReasoningBindingTarget;
    let applies_live = matches!(
        reasoning_target,
        ReasoningBindingTarget::ActiveProvider
            | ReasoningBindingTarget::Compaction
            | ReasoningBindingTarget::ApprovalReview
    );
    let _ = state.restore_settings_after_picker();
    let previous = state.preferences().clone();
    state.apply_reasoning_binding(&reasoning_target, alias, model, reasoning_effort);
    if applies_live {
        let updated = state.preferences().clone();
        if let Err(error) = apply_preferences_and_sync_model(session, state, &updated).await {
            state.replace_preferences(previous);
            state.set_settings_notice(Some(format!("apply failed: {error:?}")));
            return Ok(());
        }
    }
    preferences_store
        .save(state.preferences())
        .await
        .map_err(unexpected)?;
    Ok(())
}

async fn apply_active_provider_model_effect(
    input: &ModelSelectionInput<'_>,
    discovery: &mut ModelDiscoveryController,
    session: &mut TuiRuntimeSession,
    state: &mut TuiState,
) -> Result<(), CliError> {
    let quick_switch = matches!(input.picker_target, ModelPickerTarget::QuickSwitch);
    let from_settings = matches!(input.picker_target, ModelPickerTarget::SettingsActiveModel);
    let alias = ProviderAlias::new(input.alias).map_err(unexpected)?;
    let mut preferences = state.preferences().clone();
    preferences.provider = Some(alias.as_str().to_owned());
    preferences
        .set_model_for_provider(alias.as_str(), Some(input.model))
        .map_err(unexpected)?;
    if let Err(error) = apply_preferences_and_sync_model(session, state, &preferences).await {
        state.set_provider_overlay_error(format!("switch failed: {error:?}"));
        return Ok(());
    }
    input
        .preferences_store
        .save(&preferences)
        .await
        .map_err(unexpected)?;
    state.replace_preferences(preferences);
    state.set_current_provider_is_managed_chatgpt(session.is_active_provider_managed_chatgpt());
    discovery.cancel();
    if quick_switch {
        state.close_overlay();
    } else if from_settings && state.restore_settings_after_picker() {
        state.set_settings_notice(Some("Applied".to_owned()));
    } else if let Some(management) = input.management {
        let items = provider_list_items(management, state).await?;
        state.open_provider_manager(items);
    } else {
        state.close_overlay();
    }
    Ok(())
}

async fn apply_role_model_effect(
    target: crate::tui::provider_selection::ModelBindingTarget,
    alias: &str,
    model: &str,
    discovery: &mut ModelDiscoveryController,
    session: &mut TuiRuntimeSession,
    state: &mut TuiState,
    preferences_store: &TuiPreferencesStore,
) -> Result<(), CliError> {
    use crate::tui::provider_selection::ModelBindingTarget;
    discovery.cancel();
    let _ = state.restore_settings_after_picker();
    let previous = state.preferences().clone();
    state.apply_role_model_binding(&target, alias, model, None);
    if matches!(
        target,
        ModelBindingTarget::ContextCompaction | ModelBindingTarget::ApprovalReview
    ) {
        let updated = state.preferences().clone();
        if let Err(error) = apply_preferences_and_sync_model(session, state, &updated).await {
            state.replace_preferences(previous);
            state.set_settings_notice(Some(format!("apply failed: {error:?}")));
            return Ok(());
        }
    }
    preferences_store
        .save(state.preferences())
        .await
        .map_err(unexpected)?;
    Ok(())
}

#[cfg(test)]
#[path = "controller_provider/tests.rs"]
mod tests;
