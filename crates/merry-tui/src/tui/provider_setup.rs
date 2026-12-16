//! First-run TUI provider setup wizard when no default provider/model is configured.

use super::{
    controller::ModelDiscoveryKind,
    controller_provider::{
        ModelDiscoveryController, ProviderController, ProviderDispatchEnv, ProviderDispatchTarget,
        chatgpt_siwc::{ChatGptSiwcFlow, handle_siwc_event},
        dispatch_provider_action, open_provider_manager_overlay, provider_workbench_pointer_action,
    },
    overlay,
    preferences::{TuiPreferences, TuiPreferencesStore},
    provider_overlay::ProviderOverlayAction,
    provider_render::provider_manager_pointer,
    render,
    state::TuiState,
    terminal::{self, TerminalSession},
    text_interaction::MouseInput,
};
use crate::{
    cli_error::{CliError, unexpected, usage_error},
    config::MerryConfig,
    provider_management::ProviderManagementService,
    runtime_selection::select_provider_alias,
};
use crossterm::event::KeyCode;
use tokio::{sync::mpsc, task::JoinSet};

pub(super) fn has_runtime_selection(
    config: Option<&MerryConfig>,
    preferences: &TuiPreferences,
) -> bool {
    let Some(config) = config else {
        return false;
    };
    let Ok(provider) = select_provider_alias(config, Some(preferences), None, None, usage_error)
    else {
        return false;
    };
    preferences.model_for_provider(&provider).is_some()
        || config
            .configured_default_provider()
            .ok()
            .flatten()
            .is_some_and(|default| default.alias == provider)
        || config
            .provider_profile(&provider)
            .ok()
            .and_then(|profile| profile.default_model().cloned())
            .is_some()
}

pub(super) async fn run_provider_setup(
    terminal: &mut TerminalSession,
    state: &mut TuiState,
    provider_management: &mut ProviderManagementService,
    preferences_store: &TuiPreferencesStore,
    mut preferences: TuiPreferences,
) -> Result<Option<TuiPreferences>, CliError> {
    open_provider_manager_overlay(state, provider_management).await?;
    let (discovery_tx, mut discovery_rx) = mpsc::channel(4);
    let mut discovery = ModelDiscoveryController::new(discovery_tx);
    let mut tasks = JoinSet::new();
    let mut siwc_flow = ChatGptSiwcFlow::new();

    let result: Result<Option<TuiPreferences>, CliError> = async {
        loop {
            terminal
                .draw(|frame| render::render(frame, state))
                .map_err(unexpected)?;
            tokio::select! {
                Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                    result.map_err(unexpected)?;
                }
                Some(siwc_event) = siwc_flow.next_event(), if cfg!(feature = "chatgpt-siwc") => {
                    if let Some(done) = handle_siwc_event(
                        siwc_event,
                        &mut siwc_flow,
                        Some(provider_management),
                        ProviderDispatchTarget::Setup(&mut preferences),
                        state,
                        preferences_store,
                    )
                    .await?
                    {
                        return Ok(Some(done));
                    }
                }
                event = terminal.next_event() => {
                    let Some(event) = event.map_err(unexpected)? else {
                        return Ok(None);
                    };
                    let pending_action = match event {
                        terminal::TerminalEvent::Key(key) => {
                            if key.code == KeyCode::Char('q')
                                && key.modifiers.contains(crossterm::event::KeyModifiers::CONTROL)
                            {
                                return Ok(None);
                            }
                            let result = state
                                .overlay_mut()
                                .expect("provider setup always owns an overlay")
                                .handle_key(key);
                            match result {
                                overlay::OverlayKeyResult::Close => return Ok(None),
                                overlay::OverlayKeyResult::Back => {
                                    state.back_overlay();
                                    if state.overlay().is_none() {
                                        return Ok(None);
                                    }
                                    None
                                }
                                overlay::OverlayKeyResult::Provider(action) => Some(action),
                                _ => None,
                            }
                        }
                        terminal::TerminalEvent::Mouse(MouseInput::Down(position)) => {
                            let size = terminal.size().map_err(unexpected)?;
                            let area = ratatui::layout::Rect::new(0, 0, size.width, size.height);
                            let pointer = match state.overlay() {
                                Some(overlay::Overlay::ProviderManager(manager)) => {
                                    provider_manager_pointer(area, manager, position)
                                }
                                _ => None,
                            };
                            pointer.map(|pointer| {
                                let action = provider_workbench_pointer_action(pointer, state);
                                if action == ProviderOverlayAction::Back {
                                    state.back_overlay();
                                }
                                action
                            })
                        }
                        terminal::TerminalEvent::Paste(text) => {
                            state.insert_overlay_paste(&text);
                            None
                        }
                        terminal::TerminalEvent::Resize
                        | terminal::TerminalEvent::Mouse(_)
                        | terminal::TerminalEvent::MouseScrollUp(_)
                        | terminal::TerminalEvent::MouseScrollDown(_) => None,
                    };
                    if state.overlay().is_none() {
                        return Ok(None);
                    }
                    let Some(action) = pending_action else {
                        continue;
                    };
                    if let Some(done) = dispatch_provider_action(
                        action,
                        ProviderDispatchTarget::Setup(&mut preferences),
                        state,
                        ProviderDispatchEnv {
                            preferences_store,
                            providers: ProviderController {
                                management: Some(provider_management),
                                discovery: &mut discovery,
                                #[cfg(feature = "chatgpt-siwc")]
                                siwc_flow: &mut siwc_flow,
                            },
                            terminal,
                            background_tasks: &mut tasks,
                        },
                    )
                    .await?
                    {
                        return Ok(Some(done));
                    }
                }
                completion = discovery_rx.recv() => {
                    if let Some(completion) = completion
                        && completion.generation == discovery.generation()
                    {
                        match completion.kind {
                            ModelDiscoveryKind::Catalog { alias, result } => {
                                state.update_model_picker(&alias, result);
                            }
                            ModelDiscoveryKind::ConnectionTest(notice) => {
                                state.set_provider_form_notice(Some(notice));
                            }
                        }
                    }
                }
            }
        }
    }
    .await;

    discovery.cancel();
    discovery_rx.close();
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    siwc_flow.shutdown().await;
    result
}
