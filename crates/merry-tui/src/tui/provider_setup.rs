//! First-run TUI provider setup wizard when no default provider/model is configured.

use super::controller_provider::chatgpt_siwc::{ChatGptSiwcFlow, handle_setup_siwc_event};
use super::{
    controller::{self, ModelDiscoveryCompletion, ModelDiscoveryKind},
    controller_provider::{
        format_connection_test_result, load_form_seed_models, map_management_discovery_error,
        model_list_items, provider_list_items, provider_workbench_pointer_action, seed_model_items,
    },
    overlay,
    preferences::{TuiPreferences, TuiPreferencesStore},
    provider_overlay::{
        ModelPickerOverlay, ModelPickerTarget, ProviderDraftMode, ProviderOverlayAction,
    },
    provider_render::provider_manager_pointer,
    render,
    state::TuiState,
    terminal::{self, TerminalSession},
    text_interaction::MouseInput,
};
use crate::{
    cli_error::{CliError, unexpected},
    config::{ConfiguredProviderKind, MerryConfig, ProviderAlias},
    provider_management::{ProviderDiscoveryDraft, ProviderManagementService},
};
use crossterm::event::KeyCode;
use tokio::{sync::mpsc, task::JoinSet};
use tokio_util::sync::CancellationToken;

pub(super) fn has_runtime_selection(
    config: Option<&MerryConfig>,
    preferences: &TuiPreferences,
) -> bool {
    let Some(config) = config else {
        return false;
    };
    let provider = preferences
        .provider
        .as_deref()
        .map(str::to_owned)
        .or_else(|| {
            config
                .configured_default_provider()
                .ok()
                .flatten()
                .map(|provider| provider.alias)
        })
        .or_else(|| match config.provider_aliases().as_slice() {
            [sole] => Some(sole.clone()),
            _ => None,
        });
    let Some(provider) = provider else {
        return false;
    };
    preferences.model_for_provider(&provider).is_some()
        || config
            .provider_profile(&provider)
            .ok()
            .and_then(|profile| profile.default_model().cloned())
            .is_some()
}

struct SetupDiscoveryState {
    tx: mpsc::Sender<ModelDiscoveryCompletion>,
    generation: u64,
    token: Option<CancellationToken>,
    tasks: JoinSet<()>,
}

impl SetupDiscoveryState {
    fn new(tx: mpsc::Sender<ModelDiscoveryCompletion>) -> Self {
        Self {
            tx,
            generation: 0,
            token: None,
            tasks: JoinSet::new(),
        }
    }

    fn cancel(&mut self) {
        if let Some(token) = self.token.take() {
            token.cancel();
        }
    }

    fn begin(
        &mut self,
    ) -> (
        u64,
        CancellationToken,
        mpsc::Sender<ModelDiscoveryCompletion>,
    ) {
        self.cancel();
        self.generation = self.generation.wrapping_add(1);
        let token = CancellationToken::new();
        self.token = Some(token.clone());
        (self.generation, token, self.tx.clone())
    }
}

impl Drop for SetupDiscoveryState {
    fn drop(&mut self) {
        self.cancel();
        self.tasks.abort_all();
    }
}

pub(super) async fn run_provider_setup(
    terminal: &mut TerminalSession,
    state: &mut TuiState,
    provider_management: &mut ProviderManagementService,
    preferences_store: &TuiPreferencesStore,
    mut preferences: TuiPreferences,
) -> Result<Option<TuiPreferences>, CliError> {
    open_setup_provider_manager(state, provider_management).await?;
    let (discovery_tx, mut discovery_rx) = mpsc::channel(4);
    let mut discovery = SetupDiscoveryState::new(discovery_tx);
    let mut siwc_flow = ChatGptSiwcFlow::new();

    let result: Result<Option<TuiPreferences>, CliError> = async {
        loop {
            terminal
                .draw(|frame| render::render(frame, state))
                .map_err(unexpected)?;
            tokio::select! {
                Some(result) = discovery.tasks.join_next(), if !discovery.tasks.is_empty() => {
                    result.map_err(unexpected)?;
                }
                Some(siwc_event) = siwc_flow.next_event(), if cfg!(feature = "chatgpt-siwc") => {
                    if let Some(done) = handle_setup_siwc_event(
                        siwc_event,
                        &mut siwc_flow,
                        provider_management,
                        state,
                        preferences_store,
                        &mut preferences,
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
                    match action {
                        ProviderOverlayAction::Consumed | ProviderOverlayAction::Back => {}
                        ProviderOverlayAction::OpenProviderManager => {
                            discovery.cancel();
                            open_setup_provider_manager(state, provider_management).await?;
                        }
                        ProviderOverlayAction::OpenModelPicker(alias)
                        | ProviderOverlayAction::RefreshModels(alias) => {
                            open_setup_model_picker(
                                state,
                                provider_management,
                                &alias,
                                &mut discovery,
                            )
                            .await?;
                        }
                        ProviderOverlayAction::CopyApiKey => {
                            copy_setup_api_key(terminal, state, provider_management).await;
                        }
                        ProviderOverlayAction::DiscoverFormModels {
                            original_alias,
                            values,
                        } => {
                            discovery.cancel();
                            let draft = match controller::provider_discovery_draft(
                                original_alias.as_deref(),
                                &values,
                            ) {
                                Ok(draft) => draft,
                                Err(error) => {
                                    state.set_provider_overlay_error(error.to_string());
                                    continue;
                                }
                            };
                            let alias = draft.alias().as_str().to_owned();
                            let is_anthropic = values.kind == ConfiguredProviderKind::Anthropic;
                            let initial_models = load_form_seed_models(
                                provider_management,
                                original_alias.as_deref(),
                                &values,
                            )
                            .await?;
                            if !state.open_provider_form_model_picker(
                                alias.clone(),
                                values.display_name.clone(),
                                initial_models,
                            ) {
                                state.set_provider_overlay_error(
                                    "provider form is no longer available for model discovery"
                                        .to_owned(),
                                );
                                continue;
                            }
                            spawn_setup_form_discovery(
                                provider_management.clone(),
                                alias,
                                is_anthropic,
                                draft,
                                &mut discovery,
                            );
                        }
                        ProviderOverlayAction::TestConnection {
                            original_alias,
                            values,
                        } => {
                            let draft = match controller::provider_discovery_draft(
                                original_alias.as_deref(),
                                &values,
                            ) {
                                Ok(draft) => draft,
                                Err(error) => {
                                    state.set_provider_form_notice(Some(format!("✗ {error}")));
                                    continue;
                                }
                            };
                            let is_anthropic = values.kind == ConfiguredProviderKind::Anthropic;
                            let (generation, token, tx) = discovery.begin();
                            let service = provider_management.clone();
                            discovery.tasks.spawn(async move {
                                let notice = format_connection_test_result(
                                    service.discover_from_draft(draft, token).await,
                                    is_anthropic,
                                );
                                let _ = tx
                                    .send(ModelDiscoveryCompletion {
                                        generation,
                                        kind: ModelDiscoveryKind::ConnectionTest(notice),
                                    })
                                    .await;
                            });
                        }
                        ProviderOverlayAction::TestSavedProvider(alias) => {
                            let alias_id = match ProviderAlias::new(&alias) {
                                Ok(alias) => alias,
                                Err(error) => {
                                    state.set_provider_form_notice(Some(format!("✗ {error}")));
                                    continue;
                                }
                            };
                            let is_anthropic = provider_management
                                .config()
                                .and_then(|config| config.provider_profile(alias_id.as_str()).ok())
                                .is_some_and(|profile| {
                                    profile.kind() == ConfiguredProviderKind::Anthropic
                                });
                            let (generation, token, tx) = discovery.begin();
                            let service = provider_management.clone();
                            discovery.tasks.spawn(async move {
                                let notice = format_connection_test_result(
                                    service.discover_and_cache(&alias_id, token).await,
                                    is_anthropic,
                                );
                                let _ = tx
                                    .send(ModelDiscoveryCompletion {
                                        generation,
                                        kind: ModelDiscoveryKind::ConnectionTest(notice),
                                    })
                                    .await;
                            });
                        }
                        ProviderOverlayAction::UpdateChatGptReasoning {
                            alias,
                            reasoning_effort,
                        } => {
                            let alias_id = ProviderAlias::new(&alias).map_err(unexpected)?;
                            let existing_default = provider_management
                                .editable_provider(&alias_id)
                                .ok()
                                .and_then(|profile| profile.default_model);
                            if let Err(error) = provider_management
                                .update_chatgpt_plan_settings(
                                    &alias_id,
                                    existing_default.as_ref(),
                                    reasoning_effort.as_ref(),
                                )
                                .await
                            {
                                state.set_provider_form_notice(Some(format!("✗ {error}")));
                                continue;
                            }
                            preferences
                                .set_reasoning_effort_for_provider(
                                    alias_id.as_str(),
                                    reasoning_effort,
                                )
                                .map_err(unexpected)?;
                            let save_error = preferences_store.save(&preferences).await.err();
                            state.replace_preferences(preferences.clone());
                            open_setup_provider_manager(state, provider_management).await?;
                            state.select_provider_manager_alias(alias_id.as_str());
                            state.focus_chatgpt_detail_field(
                                crate::tui::provider_overlay::ChatGptDetailField::ReasoningEffort,
                            );
                            let notice = match save_error {
                                Some(error) => format!(
                                    "✗ Thinking mode updated, but saving preferences failed: {error}"
                                ),
                                None => "✓ Thinking mode updated".to_owned(),
                            };
                            state.set_provider_form_notice(Some(notice));
                        }
                        #[cfg(feature = "chatgpt-siwc")]
                        ProviderOverlayAction::StartChatGptLogin { alias, reauth } => {
                            discovery.cancel();
                            match siwc_flow
                                .start_login(provider_management, alias.clone(), reauth)
                                .await
                            {
                                Ok(ssh_or_headless) => {
                                    state.begin_chatgpt_login(alias, ssh_or_headless);
                                }
                                Err(error) => {
                                    state.set_provider_form_notice(Some(format!(
                                        "✗ Could not start ChatGPT sign-in: {error}"
                                    )));
                                }
                            }
                        }
                        #[cfg(feature = "chatgpt-siwc")]
                        ProviderOverlayAction::SubmitChatGptCallbackUrl(raw) => {
                            match siwc_flow.submit_manual_callback_url(&raw) {
                                Ok(()) => state.mark_chatgpt_login_completing(),
                                Err(error) => state.set_chatgpt_login_error(Some(error)),
                            }
                        }
                        #[cfg(feature = "chatgpt-siwc")]
                        ProviderOverlayAction::CancelChatGptLogin => {
                            siwc_flow.cancel_and_wait().await;
                            state.finish_chatgpt_login();
                            state.set_provider_form_notice(Some(
                                "ChatGPT sign-in cancelled".to_owned(),
                            ));
                        }
                        #[cfg(feature = "chatgpt-siwc")]
                        ProviderOverlayAction::CopyChatGptAuthorizeUrl(url) => {
                            let system = crate::tui::clipboard::write_system_clipboard(&url).await;
                            let terminal_result = terminal.copy_text(&url);
                            let notice = if system.is_ok() || terminal_result.is_ok() {
                                "✓ Authorization URL copied to clipboard".to_owned()
                            } else {
                                "✗ Copy failed: clipboard is unavailable".to_owned()
                            };
                            state.set_provider_form_notice(Some(notice));
                        }
                        #[cfg(feature = "chatgpt-siwc")]
                        ProviderOverlayAction::SignOutChatGpt(alias) => {
                            if let Err(error) = siwc_flow
                                .start_sign_out(provider_management, alias)
                                .await
                            {
                                state.set_provider_form_notice(Some(format!(
                                    "✗ Could not sign out: {error}"
                                )));
                            } else {
                                state.set_provider_form_notice(Some(
                                    "Signing out of ChatGPT…".to_owned(),
                                ));
                            }
                        }
                        ProviderOverlayAction::RefreshFormModels => {
                            let Some((original_alias, values)) =
                                state.provider_form_discovery_request()
                            else {
                                state.set_provider_overlay_error(
                                    "provider form is no longer available for model discovery"
                                        .to_owned(),
                                );
                                continue;
                            };
                            let draft = match controller::provider_discovery_draft(
                                original_alias.as_deref(),
                                &values,
                            ) {
                                Ok(draft) => draft,
                                Err(error) => {
                                    state.set_provider_overlay_error(error.to_string());
                                    continue;
                                }
                            };
                            let alias = draft.alias().as_str().to_owned();
                            let is_anthropic = values.kind == ConfiguredProviderKind::Anthropic;
                            state.mark_model_picker_loading(&alias);
                            spawn_setup_form_discovery(
                                provider_management.clone(),
                                alias,
                                is_anthropic,
                                draft,
                                &mut discovery,
                            );
                        }
                        ProviderOverlayAction::DeleteProvider(alias) => {
                            let alias = ProviderAlias::new(&alias).map_err(unexpected)?;
                            if let Err(error) = provider_management.delete_provider(&alias).await {
                                state.set_provider_overlay_error(error.to_string());
                                continue;
                            }
                            preferences
                                .clear_provider_state(alias.as_str())
                                .map_err(unexpected)?;
                            let cleanup_err = preferences_store.save(&preferences).await.err();
                            state.replace_preferences(preferences.clone());
                            open_setup_provider_manager(state, provider_management).await?;
                            if let Some(error) = cleanup_err {
                                state.set_provider_overlay_error(format!(
                                    "Provider deleted, but its saved model preference could not be removed: {error}"
                                ));
                            }
                        }
                        ProviderOverlayAction::SaveProvider(values) => {
                            let (alias, model, draft) =
                                match values.to_draft(ProviderDraftMode::Create) {
                                    Ok(values) => values,
                                    Err(error) => {
                                        state.set_provider_overlay_error(error.to_string());
                                        continue;
                                    }
                                };
                            let reasoning_effort = draft.reasoning_effort().cloned();
                            if let Err(error) = provider_management.save_provider(draft).await {
                                state.set_provider_overlay_error(error.to_string());
                                continue;
                            }
                            preferences.provider = Some(alias.as_str().to_owned());
                            preferences
                                .set_model_for_provider(alias.as_str(), Some(model.as_str()))
                                .map_err(unexpected)?;
                            preferences
                                .set_reasoning_effort_for_provider(
                                    alias.as_str(),
                                    reasoning_effort,
                                )
                                .map_err(unexpected)?;
                            preferences_store
                                .save(&preferences)
                                .await
                                .map_err(unexpected)?;
                            return Ok(Some(preferences));
                        }
                        ProviderOverlayAction::UpdateProvider {
                            original_alias,
                            values,
                        } => {
                            let original_alias =
                                ProviderAlias::new(&original_alias).map_err(unexpected)?;
                            let (_, _, draft) = match values.to_draft(ProviderDraftMode::Update) {
                                Ok(values) => values,
                                Err(error) => {
                                    state.set_provider_overlay_error(error.to_string());
                                    continue;
                                }
                            };
                            if let Err(error) = provider_management
                                .update_provider(&original_alias, draft)
                                .await
                            {
                                state.set_provider_overlay_error(error.to_string());
                                continue;
                            }
                            open_setup_provider_manager(state, provider_management).await?;
                        }
                        ProviderOverlayAction::SelectProvider(alias) => {
                            let alias = ProviderAlias::new(&alias).map_err(unexpected)?;
                            preferences.provider = Some(alias.as_str().to_owned());
                            preferences_store
                                .save(&preferences)
                                .await
                                .map_err(unexpected)?;
                            discovery.cancel();
                            return Ok(Some(preferences));
                        }
                        ProviderOverlayAction::SelectModel {
                            alias,
                            model,
                            target: ModelPickerTarget::ProviderForm,
                        } => {
                            discovery.cancel();
                            let _ = alias;
                            if !state.select_provider_form_model(&model) {
                                state.set_provider_overlay_error(
                                    "provider form is no longer available for the selected model"
                                        .to_owned(),
                                );
                            }
                        }
                        ProviderOverlayAction::SelectModel { alias, model, .. } => {
                            let alias = ProviderAlias::new(&alias).map_err(unexpected)?;
                            preferences.provider = Some(alias.as_str().to_owned());
                            preferences
                                .set_model_for_provider(alias.as_str(), Some(&model))
                                .map_err(unexpected)?;
                            preferences_store
                                .save(&preferences)
                                .await
                                .map_err(unexpected)?;
                            discovery.cancel();
                            return Ok(Some(preferences));
                        }
                        ProviderOverlayAction::SelectReasoning { .. } => {}
                    }
                }
                completion = discovery_rx.recv() => {
                    if let Some(completion) = completion
                        && completion.generation == discovery.generation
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

    siwc_flow.shutdown().await;
    result
}

async fn copy_setup_api_key(
    terminal: &mut TerminalSession,
    state: &mut TuiState,
    provider_management: &ProviderManagementService,
) {
    let Some((original_alias, draft_api_key)) = state.provider_form_api_key_for_copy() else {
        return;
    };
    let secret = if let Some(draft) = draft_api_key {
        Ok(draft)
    } else if let Some(alias) = original_alias {
        ProviderAlias::new(&alias)
            .map_err(|error| error.to_string())
            .and_then(|alias| {
                provider_management
                    .copy_retained_api_key(&alias)
                    .map_err(|error| error.to_string())
            })
    } else {
        Err("No API key to copy".to_owned())
    };
    match secret {
        Ok(key) => {
            let system = crate::tui::clipboard::write_system_clipboard(&key).await;
            let terminal_result = terminal.copy_text(&key);
            let notice = if system.is_ok() || terminal_result.is_ok() {
                "API key copied to clipboard".to_owned()
            } else {
                "Copy failed: clipboard is unavailable".to_owned()
            };
            state.set_provider_form_notice(Some(notice));
        }
        Err(message) => {
            state.set_provider_form_notice(Some(message));
        }
    }
}

async fn open_setup_provider_manager(
    state: &mut TuiState,
    provider_management: &ProviderManagementService,
) -> Result<(), CliError> {
    let items = provider_list_items(provider_management, state).await?;
    if items.is_empty() && !cfg!(feature = "chatgpt-siwc") {
        state.open_provider_manager_adding(items);
    } else {
        state.open_provider_manager(items);
    }
    Ok(())
}

async fn open_setup_model_picker(
    state: &mut TuiState,
    provider_management: &ProviderManagementService,
    alias: &str,
    discovery: &mut SetupDiscoveryState,
) -> Result<(), CliError> {
    let alias_id = ProviderAlias::new(alias).map_err(unexpected)?;
    let profile = provider_management
        .config()
        .ok_or_else(|| unexpected("no provider config is loaded"))?
        .provider_profile(alias_id.as_str())
        .map_err(unexpected)?;
    let cached = provider_management
        .load_model_cache(&alias_id)
        .await
        .map_err(unexpected)?
        .map(model_list_items)
        .unwrap_or_default();
    let initial_models = seed_model_items(
        cached,
        &[
            state.preferences().model_for_provider(alias_id.as_str()),
            profile.default_model().map(|model| model.as_str()),
        ],
    );
    let is_anthropic = profile.kind() == ConfiguredProviderKind::Anthropic;
    state.open_model_picker_overlay(ModelPickerOverlay::new(
        alias_id.as_str().to_owned(),
        profile.display_name().to_owned(),
        initial_models,
        true,
    ));
    let (generation, token, tx) = discovery.begin();
    let service = provider_management.clone();
    discovery.tasks.spawn(async move {
        let alias_text = alias_id.as_str().to_owned();
        let result = service
            .discover_and_cache(&alias_id, token)
            .await
            .map(model_list_items)
            .map_err(|error| map_management_discovery_error(error, is_anthropic));
        let _ = tx
            .send(ModelDiscoveryCompletion {
                generation,
                kind: ModelDiscoveryKind::Catalog {
                    alias: alias_text,
                    result,
                },
            })
            .await;
    });
    Ok(())
}

fn spawn_setup_form_discovery(
    service: ProviderManagementService,
    alias: String,
    is_anthropic: bool,
    draft: ProviderDiscoveryDraft,
    discovery: &mut SetupDiscoveryState,
) {
    let (generation, token, tx) = discovery.begin();
    discovery.tasks.spawn(async move {
        let result = service
            .discover_from_draft(draft, token)
            .await
            .map(model_list_items)
            .map_err(|error| map_management_discovery_error(error, is_anthropic));
        let _ = tx
            .send(ModelDiscoveryCompletion {
                generation,
                kind: ModelDiscoveryKind::Catalog { alias, result },
            })
            .await;
    });
}
