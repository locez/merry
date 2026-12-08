//! Non-blocking ChatGPT SIWC sign-in / sign-out orchestration shared by the live
//! TUI controller and the first-run Provider Setup wizard.

use super::provider_list_items;
use crate::{
    cli_error::{CliError, unexpected},
    config::{ConfiguredProviderKind, EffectiveProviderConfig},
    provider_management::ProviderManagementService,
    tui::{
        preferences::{TuiPreferences, TuiPreferencesStore, TuiSettingsDefaults},
        provider_overlay::{ChatGptAccountSummary, ChatGptAuthBadge, ProviderListItem},
        provider_setup::has_runtime_selection,
        runtime::TuiRuntimeSession,
        state::TuiState,
    },
};
use merry_app::chatgpt_siwc_login::{
    ChatGptSiwcLoginOptions, ChatGptSiwcLoginSession, DEFAULT_SIWC_LOGIN_TIMEOUT,
    LoopbackCallbackParams, SiwcLoginOutcome, parse_manual_callback_url,
};
use merry_app::chatgpt_siwc_store::SiwcAuthState;
use std::path::PathBuf;
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

/// Asynchronous lifecycle events emitted by [`ChatGptSiwcFlow`].
pub(in crate::tui) enum ChatGptSiwcFlowEvent {
    Started {
        generation: u64,
        authorize_url: String,
        redirect_uri: String,
    },
    BrowserNotice {
        generation: u64,
        notice: String,
    },
    Finished {
        generation: u64,
        result: Result<SiwcLoginOutcome, String>,
    },
    Cancelled {
        generation: u64,
    },
    SignedOut {
        generation: u64,
        alias: String,
        result: Result<Option<String>, String>,
    },
}

/// Owns the bounded background tasks, cancellation token, and manual-callback
/// channel for interactive ChatGPT SIWC sign-in / sign-out inside the TUI.
pub(in crate::tui) struct ChatGptSiwcFlow {
    event_tx: mpsc::Sender<ChatGptSiwcFlowEvent>,
    event_rx: mpsc::Receiver<ChatGptSiwcFlowEvent>,
    tasks: JoinSet<()>,
    active_cancel: Option<CancellationToken>,
    manual_callback_tx: Option<oneshot::Sender<LoopbackCallbackParams>>,
    active_redirect_uri: Option<String>,
    generation: u64,
}

impl ChatGptSiwcFlow {
    pub(in crate::tui) fn new() -> Self {
        let (event_tx, event_rx) = mpsc::channel(8);
        Self {
            event_tx,
            event_rx,
            tasks: JoinSet::new(),
            active_cancel: None,
            manual_callback_tx: None,
            active_redirect_uri: None,
            generation: 0,
        }
    }

    pub(in crate::tui) const fn generation(&self) -> u64 {
        self.generation
    }

    pub(in crate::tui) fn cancel(&mut self) {
        if let Some(token) = self.active_cancel.take() {
            token.cancel();
        }
        self.manual_callback_tx = None;
        self.active_redirect_uri = None;
        self.generation = self.generation.wrapping_add(1);
    }

    /// Cancels any active login/logout task and waits for every spawned task to
    /// exit while draining stale events, releasing `chatgpt-siwc.login.lock` and
    /// the loopback callback port deterministically before retrying.
    pub(in crate::tui) async fn cancel_and_wait(&mut self) {
        self.cancel();
        while !self.tasks.is_empty() {
            tokio::select! {
                Some(result) = self.tasks.join_next() => {
                    if let Err(error) = result {
                        tracing::warn!(error = %error, "ChatGPT SIWC background task failed");
                    }
                }
                _ = self.event_rx.recv() => {}
            }
        }
        while self.event_rx.try_recv().is_ok() {}
    }

    /// Cancels any active login/logout task and awaits every spawned task so
    /// loopback ports and `chatgpt-siwc.login.lock` are released deterministically.
    pub(in crate::tui) async fn shutdown(&mut self) {
        self.cancel();
        self.event_rx.close();
        while let Some(result) = self.tasks.join_next().await {
            if let Err(error) = result {
                tracing::warn!(error = %error, "ChatGPT SIWC background task failed");
            }
        }
    }

    /// Waits for the next flow event while reaping completed background tasks.
    pub(in crate::tui) async fn next_event(&mut self) -> Option<ChatGptSiwcFlowEvent> {
        loop {
            tokio::select! {
                Some(result) = self.tasks.join_next(), if !self.tasks.is_empty() => {
                    if let Err(error) = result {
                        tracing::warn!(error = %error, "ChatGPT SIWC background task failed");
                    }
                }
                event = self.event_rx.recv() => {
                    return event;
                }
            }
        }
    }

    /// Starts a non-blocking ChatGPT SIWC login flow and returns whether an SSH
    /// or headless environment was detected (used to default-focus the callback
    /// paste input).
    pub(in crate::tui) async fn start_login(
        &mut self,
        management: &ProviderManagementService,
        alias: String,
        reauth: bool,
    ) -> Result<bool, String> {
        self.cancel_and_wait().await;
        let generation = self.generation;
        let ssh_or_headless = merry_app::browser::is_headless_or_ssh();
        let (providers_dir, registration_id, api_base_url) =
            resolve_chatgpt_target(management, &alias);
        let store = management
            .siwc_pool()
            .get_or_create(&providers_dir, registration_id.as_deref())
            .map_err(|error| error.to_string())?;
        let paths = management.paths().clone();
        let cancel = CancellationToken::new();
        let (manual_tx, manual_rx) = oneshot::channel::<LoopbackCallbackParams>();
        self.active_cancel = Some(cancel.clone());
        self.manual_callback_tx = Some(manual_tx);
        self.active_redirect_uri = None;

        let tx = self.event_tx.clone();
        let options = ChatGptSiwcLoginOptions {
            reauth,
            alias: Some(alias),
            api_base_url,
        };
        self.tasks.spawn(async move {
            let start_result = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    let _ = tx.send(ChatGptSiwcFlowEvent::Cancelled { generation }).await;
                    return;
                }
                res = ChatGptSiwcLoginSession::start(paths, store, options, &cancel) => res,
            };
            let session = match start_result {
                Ok(session) => session,
                Err(error) if error.is_cancelled() => {
                    let _ = tx
                        .send(ChatGptSiwcFlowEvent::Cancelled { generation })
                        .await;
                    return;
                }
                Err(error) => {
                    let _ = tx
                        .send(ChatGptSiwcFlowEvent::Finished {
                            generation,
                            result: Err(error.to_string()),
                        })
                        .await;
                    return;
                }
            };

            let authorize_url = session.authorize_url().to_owned();
            let redirect_uri = session.redirect_uri().to_owned();
            // Emit `Started` immediately so `Y` copy and manual callback paste work
            // without waiting up to 2s for the platform browser launcher.
            let _ = tx
                .send(ChatGptSiwcFlowEvent::Started {
                    generation,
                    authorize_url: authorize_url.clone(),
                    redirect_uri,
                })
                .await;

            let browser_task = if ssh_or_headless {
                None
            } else {
                let url = authorize_url;
                let tx_browser = tx.clone();
                let cancel_browser = cancel.clone();
                Some(tokio::spawn(async move {
                    let open_result = tokio::select! {
                        biased;
                        () = cancel_browser.cancelled() => return,
                        res = merry_app::browser::open_browser_url(&url) => res,
                    };
                    if open_result.is_err() {
                        let _ = tx_browser
                            .send(ChatGptSiwcFlowEvent::BrowserNotice {
                                generation,
                                notice:
                                    "Could not open browser automatically — press Y to copy the URL"
                                        .to_owned(),
                            })
                            .await;
                    }
                }))
            };

            let complete_result = session
                .complete(DEFAULT_SIWC_LOGIN_TIMEOUT, Some(manual_rx), cancel.clone())
                .await;
            cancel.cancel();
            if let Some(handle) = browser_task {
                let _ = handle.await;
            }

            match complete_result {
                Ok(outcome) => {
                    let _ = tx
                        .send(ChatGptSiwcFlowEvent::Finished {
                            generation,
                            result: Ok(outcome),
                        })
                        .await;
                }
                Err(error) if error.is_cancelled() => {
                    let _ = tx
                        .send(ChatGptSiwcFlowEvent::Cancelled { generation })
                        .await;
                }
                Err(error) => {
                    let _ = tx
                        .send(ChatGptSiwcFlowEvent::Finished {
                            generation,
                            result: Err(error.to_string()),
                        })
                        .await;
                }
            }
        });
        Ok(ssh_or_headless)
    }

    pub(in crate::tui) fn record_started_redirect_uri(&mut self, redirect_uri: String) {
        self.active_redirect_uri = Some(redirect_uri);
    }

    pub(in crate::tui) fn submit_manual_callback_url(&mut self, raw: &str) -> Result<(), String> {
        let Some(expected_redirect_uri) = self.active_redirect_uri.as_deref() else {
            return Err("Sign-in is still initializing; wait a moment and try again.".to_owned());
        };
        let params = parse_manual_callback_url(raw, expected_redirect_uri)
            .map_err(|error| error.to_string())?;
        if let Some(tx) = self.manual_callback_tx.take() {
            let _ = tx.send(params);
        }
        Ok(())
    }

    pub(in crate::tui) async fn start_sign_out(
        &mut self,
        management: &ProviderManagementService,
        alias: String,
    ) -> Result<(), String> {
        self.cancel_and_wait().await;
        let generation = self.generation;
        let (providers_dir, registration_id, _) = resolve_chatgpt_target(management, &alias);
        let store = management
            .siwc_pool()
            .get_or_create(&providers_dir, registration_id.as_deref())
            .map_err(|error| error.to_string())?;
        let cancel = CancellationToken::new();
        self.active_cancel = Some(cancel.clone());
        let tx = self.event_tx.clone();
        self.tasks.spawn(async move {
            let result = store
                .logout(false, true, &cancel)
                .await
                .map(|outcome| outcome.revocation_warning)
                .map_err(|error| error.to_string());
            let _ = tx
                .send(ChatGptSiwcFlowEvent::SignedOut {
                    generation,
                    alias,
                    result,
                })
                .await;
        });
        Ok(())
    }
}

impl Drop for ChatGptSiwcFlow {
    fn drop(&mut self) {
        self.cancel();
        self.tasks.abort_all();
    }
}

/// Populates redacted ChatGPT account status badges on `ChatGptPlan` items.
pub(super) async fn enrich_chatgpt_provider_items(
    items: &mut [ProviderListItem],
    management: &ProviderManagementService,
) {
    for item in items.iter_mut() {
        if item.kind() != ConfiguredProviderKind::ChatGptPlan {
            continue;
        }
        let (providers_dir, registration_id, _) = resolve_chatgpt_target(management, item.alias());
        let summary = match management
            .siwc_pool()
            .get_or_create(&providers_dir, registration_id.as_deref())
        {
            Ok(store) => match store.status().await {
                Ok(status) => ChatGptAccountSummary {
                    auth_badge: match status.state {
                        SiwcAuthState::SignedIn => ChatGptAuthBadge::SignedIn,
                        SiwcAuthState::ReauthRequired => ChatGptAuthBadge::ReauthRequired,
                        SiwcAuthState::SignedOut => ChatGptAuthBadge::SignedOut,
                    },
                    email: status.email,
                    subject_prefix: status.subject_prefix,
                    client_id_prefix: status.client_id_prefix,
                },
                Err(_) => unknown_account_summary(),
            },
            Err(_) => unknown_account_summary(),
        };
        item.set_chatgpt_account(Some(summary));
    }
}

/// Handles a [`ChatGptSiwcFlowEvent`] inside the live TUI controller, hot-reloading
/// runtime provider state and clearing `AuthBlocked` on re-authentication.
pub(in crate::tui) async fn handle_live_siwc_event(
    event: ChatGptSiwcFlowEvent,
    siwc_flow: &mut ChatGptSiwcFlow,
    management: Option<&mut ProviderManagementService>,
    session: &mut TuiRuntimeSession,
    state: &mut TuiState,
    preferences_store: &TuiPreferencesStore,
) -> Result<(), CliError> {
    if event_generation(&event) != siwc_flow.generation() {
        return Ok(());
    }
    match event {
        ChatGptSiwcFlowEvent::Started {
            authorize_url,
            redirect_uri,
            ..
        } => {
            siwc_flow.record_started_redirect_uri(redirect_uri.clone());
            state.update_chatgpt_login_started(authorize_url, redirect_uri);
        }
        ChatGptSiwcFlowEvent::BrowserNotice { notice, .. } => {
            state.set_provider_form_notice(Some(notice));
        }
        ChatGptSiwcFlowEvent::Cancelled { .. } => {
            siwc_flow.cancel();
            state.finish_chatgpt_login();
            state.set_provider_form_notice(Some("ChatGPT sign-in cancelled".to_owned()));
        }
        ChatGptSiwcFlowEvent::Finished { result, .. } => {
            siwc_flow.cancel();
            match result {
                Ok(outcome) => {
                    let Some(management) = management else {
                        state.finish_chatgpt_login();
                        return Ok(());
                    };
                    if !outcome.commit.has_plan_usage_scope {
                        state.finish_chatgpt_login();
                        let items = provider_list_items(management, state).await?;
                        state.open_provider_manager(items);
                        state.set_provider_form_notice(Some(format_login_success_notice(&outcome)));
                        return Ok(());
                    }
                    if let Err(error) = management.reload() {
                        state.finish_chatgpt_login();
                        state.set_provider_form_notice(Some(format!(
                            "✗ Signed in, but reloading config failed: {error}"
                        )));
                        return Ok(());
                    }
                    let Some(config) = management.config().cloned() else {
                        state.finish_chatgpt_login();
                        state.set_provider_form_notice(Some(
                            "✗ Signed in, but no provider config is loaded".to_owned(),
                        ));
                        return Ok(());
                    };
                    session.replace_config(config.clone());
                    state.replace_settings_defaults(
                        TuiSettingsDefaults::from_config(Some(&config))
                            .map_err(unexpected)?
                            .with_explicit_cli_flags(session.flag_overrides()),
                    );
                    let mut preferences = state.preferences().clone();
                    preferences.provider = Some(outcome.alias.clone());
                    if preferences.model_for_provider(&outcome.alias).is_none()
                        && let Some(model) = outcome.default_model.as_deref()
                    {
                        preferences
                            .set_model_for_provider(&outcome.alias, Some(model))
                            .map_err(unexpected)?;
                    }
                    let apply_error = session.apply_preferences(&preferences).await.err();
                    if apply_error.is_none() {
                        preferences_store
                            .save(&preferences)
                            .await
                            .map_err(unexpected)?;
                        state.replace_preferences(preferences);
                        state.set_model_label(session.model_label.clone());
                        state.set_reasoning_effort_label(session.reasoning_effort_label.clone());
                        state.set_current_provider_is_managed_chatgpt(
                            session.is_active_provider_managed_chatgpt(),
                        );
                        // Clear OSC 7501 `blocked(auth)` so the conversation resumes seamlessly.
                        state.acknowledge_turn_outcome();
                    }
                    let items = provider_list_items(management, state).await?;
                    state.open_provider_manager(items);
                    state.select_provider_manager_alias(&outcome.alias);
                    let notice = if let Some(error) = apply_error {
                        format!(
                            "✓ Signed in to ChatGPT ({}); choose a model or switch: {error}",
                            outcome.alias
                        )
                    } else {
                        format_login_success_notice(&outcome)
                    };
                    state.set_provider_form_notice(Some(notice));
                }
                Err(error) => {
                    state.finish_chatgpt_login();
                    state.set_provider_form_notice(Some(format!(
                        "✗ ChatGPT sign-in failed: {error}"
                    )));
                }
            }
        }
        ChatGptSiwcFlowEvent::SignedOut { alias, result, .. } => {
            siwc_flow.cancel();
            let manager_open = matches!(
                state.overlay(),
                Some(crate::tui::overlay::Overlay::ProviderManager(_))
            );
            if manager_open && let Some(management) = management {
                let items = provider_list_items(management, state).await?;
                state.open_provider_manager(items);
                state.select_provider_manager_alias(&alias);
            }
            match result {
                Ok(None) => {
                    state.set_provider_form_notice(Some("✓ Signed out of ChatGPT".to_owned()))
                }
                Ok(Some(warning)) => {
                    state.set_provider_form_notice(Some(format!("✓ Signed out ({warning})")));
                }
                Err(error) => {
                    state.set_provider_form_notice(Some(format!("✗ Sign-out failed: {error}")));
                }
            }
        }
    }
    Ok(())
}

/// Handles a [`ChatGptSiwcFlowEvent`] inside the first-run Provider Setup wizard.
/// Returns `Ok(Some(preferences))` when sign-in completed with a usable provider
/// and model so the wizard can transition straight into the live session.
pub(in crate::tui) async fn handle_setup_siwc_event(
    event: ChatGptSiwcFlowEvent,
    siwc_flow: &mut ChatGptSiwcFlow,
    management: &mut ProviderManagementService,
    state: &mut TuiState,
    preferences_store: &TuiPreferencesStore,
    preferences: &mut TuiPreferences,
) -> Result<Option<TuiPreferences>, CliError> {
    if event_generation(&event) != siwc_flow.generation() {
        return Ok(None);
    }
    match event {
        ChatGptSiwcFlowEvent::Started {
            authorize_url,
            redirect_uri,
            ..
        } => {
            siwc_flow.record_started_redirect_uri(redirect_uri.clone());
            state.update_chatgpt_login_started(authorize_url, redirect_uri);
            Ok(None)
        }
        ChatGptSiwcFlowEvent::BrowserNotice { notice, .. } => {
            state.set_provider_form_notice(Some(notice));
            Ok(None)
        }
        ChatGptSiwcFlowEvent::Cancelled { .. } => {
            siwc_flow.cancel();
            state.finish_chatgpt_login();
            state.set_provider_form_notice(Some("ChatGPT sign-in cancelled".to_owned()));
            Ok(None)
        }
        ChatGptSiwcFlowEvent::Finished { result, .. } => {
            siwc_flow.cancel();
            match result {
                Ok(outcome) => {
                    if !outcome.commit.has_plan_usage_scope {
                        state.finish_chatgpt_login();
                        let items = provider_list_items(management, state).await?;
                        state.open_provider_manager(items);
                        state.set_provider_form_notice(Some(format_login_success_notice(&outcome)));
                        return Ok(None);
                    }
                    management.reload().map_err(unexpected)?;
                    preferences.provider = Some(outcome.alias.clone());
                    if let Some(model) = outcome.default_model.as_deref() {
                        preferences
                            .set_model_for_provider(&outcome.alias, Some(model))
                            .map_err(unexpected)?;
                    }
                    preferences_store
                        .save(preferences)
                        .await
                        .map_err(unexpected)?;
                    state.replace_preferences(preferences.clone());
                    if has_runtime_selection(management.config(), preferences) {
                        return Ok(Some(preferences.clone()));
                    }
                    let items = provider_list_items(management, state).await?;
                    state.open_provider_manager(items);
                    state.select_provider_manager_alias(&outcome.alias);
                    state.set_provider_form_notice(Some(
                        "✓ Signed in to ChatGPT — press M to choose a model".to_owned(),
                    ));
                    Ok(None)
                }
                Err(error) => {
                    state.finish_chatgpt_login();
                    state.set_provider_form_notice(Some(format!(
                        "✗ ChatGPT sign-in failed: {error}"
                    )));
                    Ok(None)
                }
            }
        }
        ChatGptSiwcFlowEvent::SignedOut { alias, result, .. } => {
            siwc_flow.cancel();
            let items = provider_list_items(management, state).await?;
            state.open_provider_manager(items);
            state.select_provider_manager_alias(&alias);
            match result {
                Ok(None) => {
                    state.set_provider_form_notice(Some("✓ Signed out of ChatGPT".to_owned()))
                }
                Ok(Some(warning)) => {
                    state.set_provider_form_notice(Some(format!("✓ Signed out ({warning})")));
                }
                Err(error) => {
                    state.set_provider_form_notice(Some(format!("✗ Sign-out failed: {error}")));
                }
            }
            Ok(None)
        }
    }
}

fn event_generation(event: &ChatGptSiwcFlowEvent) -> u64 {
    match event {
        ChatGptSiwcFlowEvent::Started { generation, .. }
        | ChatGptSiwcFlowEvent::BrowserNotice { generation, .. }
        | ChatGptSiwcFlowEvent::Finished { generation, .. }
        | ChatGptSiwcFlowEvent::Cancelled { generation }
        | ChatGptSiwcFlowEvent::SignedOut { generation, .. } => *generation,
    }
}

fn resolve_chatgpt_target(
    management: &ProviderManagementService,
    alias: &str,
) -> (PathBuf, Option<String>, Option<String>) {
    if let Some(config) = management.config()
        && let Ok(EffectiveProviderConfig::ChatGptPlan(cfg)) = config.provider_by_alias(alias)
    {
        return (cfg.providers_dir, cfg.registration_id, cfg.base_url);
    }
    (management.paths().managed_config_dir(), None, None)
}

fn unknown_account_summary() -> ChatGptAccountSummary {
    ChatGptAccountSummary {
        auth_badge: ChatGptAuthBadge::Unknown,
        email: None,
        subject_prefix: None,
        client_id_prefix: None,
    }
}

fn format_login_success_notice(outcome: &SiwcLoginOutcome) -> String {
    let account = outcome
        .commit
        .email
        .as_deref()
        .unwrap_or(&outcome.commit.subject_prefix);
    if let Some(warning) = outcome.warnings.first() {
        format!("✓ Signed in as {account} ({warning})")
    } else if outcome.providers_toml_read_only {
        format!("✓ Signed in as {account} (using existing read-only providers.toml)")
    } else {
        format!("✓ Signed in to ChatGPT as {account}")
    }
}
