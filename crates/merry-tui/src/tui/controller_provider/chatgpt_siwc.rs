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
use merry_app::chatgpt_siwc::{
    ChatGptSiwcLoginOptions, ChatGptSiwcLoginSession, LoopbackCallbackParams, SiwcAuthState,
    SiwcLoginOutcome, parse_manual_callback_url,
};
use std::path::PathBuf;
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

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

pub(in crate::tui) enum SiwcEventTarget<'a> {
    Live(&'a mut TuiRuntimeSession),
    Setup(&'a mut TuiPreferences),
}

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

    pub(in crate::tui) fn cancel(&mut self) {
        if let Some(token) = self.active_cancel.take() {
            token.cancel();
        }
        self.manual_callback_tx = None;
        self.active_redirect_uri = None;
        self.generation = self.generation.wrapping_add(1);
    }

    pub(in crate::tui) async fn cancel_and_wait(&mut self) {
        self.cancel();
        while !self.tasks.is_empty() {
            tokio::select! {
                Some(_) = self.tasks.join_next() => {}
                _ = self.event_rx.recv() => {}
            }
        }
        while self.event_rx.try_recv().is_ok() {}
    }

    pub(in crate::tui) async fn shutdown(&mut self) {
        self.cancel();
        self.event_rx.close();
        while self.tasks.join_next().await.is_some() {}
    }

    pub(in crate::tui) async fn next_event(&mut self) -> Option<ChatGptSiwcFlowEvent> {
        loop {
            tokio::select! {
                Some(_) = self.tasks.join_next(), if !self.tasks.is_empty() => {}
                event = self.event_rx.recv() => return event,
            }
        }
    }

    pub(in crate::tui) async fn start_login_into_state(
        &mut self,
        management: &ProviderManagementService,
        state: &mut TuiState,
        alias: String,
        reauth: bool,
    ) {
        self.cancel_and_wait().await;
        let generation = self.generation;
        let ssh_or_headless = merry_app::browser::is_headless_or_ssh();
        let (providers_dir, api_base_url) = resolve_chatgpt_target(management, &alias);
        let store = match management.siwc_pool().get_or_create(&providers_dir) {
            Ok(store) => store,
            Err(e) => {
                state.set_provider_form_notice(Some(format!(
                    "✗ Could not start ChatGPT sign-in: {e}"
                )));
                return;
            }
        };
        let paths = management.paths().clone();
        let cancel = CancellationToken::new();
        let (manual_tx, manual_rx) = oneshot::channel();
        self.active_cancel = Some(cancel.clone());
        self.manual_callback_tx = Some(manual_tx);
        self.active_redirect_uri = None;

        let tx = self.event_tx.clone();
        let options = ChatGptSiwcLoginOptions {
            provider_alias: alias.clone(),
            reauth,
            api_base_url,
            ..Default::default()
        };
        self.tasks.spawn(async move {
            let session = match tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    let _ = tx.send(ChatGptSiwcFlowEvent::Cancelled { generation }).await;
                    return;
                }
                res = ChatGptSiwcLoginSession::start(store, paths, options, &cancel) => res,
            } {
                Ok(s) => s,
                Err(e) if e.is_cancelled() => {
                    let _ = tx
                        .send(ChatGptSiwcFlowEvent::Cancelled { generation })
                        .await;
                    return;
                }
                Err(e) => {
                    let _ = tx
                        .send(ChatGptSiwcFlowEvent::Finished {
                            generation,
                            result: Err(e.to_string()),
                        })
                        .await;
                    return;
                }
            };
            let auth_url = session.authorize_url().to_owned();
            let redirect_uri = session.redirect_uri().to_owned();
            let _ = tx
                .send(ChatGptSiwcFlowEvent::Started {
                    generation,
                    authorize_url: auth_url.clone(),
                    redirect_uri,
                })
                .await;
            let browser_task = (!ssh_or_headless).then(|| {
                let (tx_b, c_b) = (tx.clone(), cancel.clone());
                tokio::spawn(async move {
                    let res = tokio::select! {
                        biased;
                        () = c_b.cancelled() => return,
                        r = merry_app::browser::open_browser_url(&auth_url) => r,
                    };
                    if res.is_err() {
                        let _ = tx_b
                            .send(ChatGptSiwcFlowEvent::BrowserNotice {
                                generation,
                                notice:
                                    "Could not open browser automatically — press Y to copy the URL"
                                        .to_owned(),
                            })
                            .await;
                    }
                })
            });
            let res = session.complete(Some(manual_rx), cancel.clone()).await;
            cancel.cancel();
            if let Some(handle) = browser_task {
                let _ = handle.await;
            }
            let ev = match res {
                Ok(outcome) => ChatGptSiwcFlowEvent::Finished {
                    generation,
                    result: Ok(outcome),
                },
                Err(e) if e.is_cancelled() => ChatGptSiwcFlowEvent::Cancelled { generation },
                Err(e) => ChatGptSiwcFlowEvent::Finished {
                    generation,
                    result: Err(e.to_string()),
                },
            };
            let _ = tx.send(ev).await;
        });
        if let Some(m) = state.provider_manager_mut() {
            m.begin_chatgpt_login(alias, ssh_or_headless);
        }
    }

    pub(in crate::tui) fn submit_callback_into_state(&mut self, state: &mut TuiState, raw: &str) {
        let res = match self.active_redirect_uri.as_deref() {
            None => Err("Sign-in is still initializing; wait a moment and try again.".to_owned()),
            Some(expected) => parse_manual_callback_url(raw, expected)
                .map(|params| {
                    if let Some(tx) = self.manual_callback_tx.take() {
                        let _ = tx.send(params);
                    }
                })
                .map_err(|e| e.to_string()),
        };
        if let Some(m) = state.provider_manager_mut() {
            match res {
                Ok(()) => m.mark_chatgpt_login_completing(),
                Err(e) => m.set_chatgpt_login_error(Some(e)),
            }
        }
    }

    pub(in crate::tui) async fn cancel_into_state(&mut self, state: &mut TuiState) {
        self.cancel_and_wait().await;
        if let Some(m) = state.provider_manager_mut() {
            m.finish_chatgpt_login();
        }
        state.set_provider_form_notice(Some("ChatGPT sign-in cancelled".to_owned()));
    }

    pub(in crate::tui) async fn sign_out_into_state(
        &mut self,
        management: &ProviderManagementService,
        state: &mut TuiState,
        alias: String,
    ) {
        self.cancel_and_wait().await;
        let generation = self.generation;
        let (providers_dir, _) = resolve_chatgpt_target(management, &alias);
        let store = match management.siwc_pool().get_or_create(&providers_dir) {
            Ok(store) => store,
            Err(e) => {
                state.set_provider_form_notice(Some(format!("✗ Could not sign out: {e}")));
                return;
            }
        };
        let cancel = CancellationToken::new();
        self.active_cancel = Some(cancel.clone());
        let tx = self.event_tx.clone();
        self.tasks.spawn(async move {
            let result = store
                .logout(false, true, &cancel)
                .await
                .map(|o| o.revocation_warning)
                .map_err(|e| e.to_string());
            let _ = tx
                .send(ChatGptSiwcFlowEvent::SignedOut {
                    generation,
                    alias,
                    result,
                })
                .await;
        });
        state.set_provider_form_notice(Some("Signing out of ChatGPT…".to_owned()));
    }
}

impl Drop for ChatGptSiwcFlow {
    fn drop(&mut self) {
        self.cancel();
        self.tasks.abort_all();
    }
}

pub(super) async fn enrich_chatgpt_provider_items(
    items: &mut [ProviderListItem],
    management: &ProviderManagementService,
) {
    for item in items
        .iter_mut()
        .filter(|i| i.kind() == ConfiguredProviderKind::ChatGptPlan)
    {
        let (providers_dir, _) = resolve_chatgpt_target(management, item.alias());
        let summary = match management.siwc_pool().get_or_create(&providers_dir) {
            Ok(store) => match store.status().await {
                Ok(s) => ChatGptAccountSummary {
                    auth_badge: match s.state {
                        SiwcAuthState::SignedIn => ChatGptAuthBadge::SignedIn,
                        SiwcAuthState::ReauthRequired => ChatGptAuthBadge::ReauthRequired,
                        SiwcAuthState::SignedOut => ChatGptAuthBadge::SignedOut,
                    },
                    email: s.email,
                    subject_prefix: s.subject.as_deref().map(short_id),
                    client_id_prefix: s.client_id.as_deref().map(short_id),
                },
                Err(_) => unknown_summary(),
            },
            Err(_) => unknown_summary(),
        };
        item.set_chatgpt_account(Some(summary));
    }
}

/// Unified SIWC event handler for both live controller and first-run Provider Setup.
/// Returns `Ok(Some(preferences))` only in `Setup` mode when sign-in yields a ready selection.
pub(in crate::tui) async fn handle_siwc_event(
    event: ChatGptSiwcFlowEvent,
    siwc_flow: &mut ChatGptSiwcFlow,
    management: Option<&mut ProviderManagementService>,
    target: SiwcEventTarget<'_>,
    state: &mut TuiState,
    preferences_store: &TuiPreferencesStore,
) -> Result<Option<TuiPreferences>, CliError> {
    let event_gen = match &event {
        ChatGptSiwcFlowEvent::Started { generation, .. }
        | ChatGptSiwcFlowEvent::BrowserNotice { generation, .. }
        | ChatGptSiwcFlowEvent::Finished { generation, .. }
        | ChatGptSiwcFlowEvent::Cancelled { generation }
        | ChatGptSiwcFlowEvent::SignedOut { generation, .. } => *generation,
    };
    if event_gen != siwc_flow.generation {
        return Ok(None);
    }

    match event {
        ChatGptSiwcFlowEvent::Started {
            authorize_url,
            redirect_uri,
            ..
        } => {
            siwc_flow.active_redirect_uri = Some(redirect_uri.clone());
            if let Some(m) = state.provider_manager_mut() {
                m.update_chatgpt_login_started(authorize_url, redirect_uri);
            }
        }
        ChatGptSiwcFlowEvent::BrowserNotice { notice, .. } => {
            state.set_provider_form_notice(Some(notice));
        }
        ChatGptSiwcFlowEvent::Cancelled { .. } => {
            siwc_flow.cancel();
            if let Some(m) = state.provider_manager_mut() {
                m.finish_chatgpt_login();
            }
            state.set_provider_form_notice(Some("ChatGPT sign-in cancelled".to_owned()));
        }
        ChatGptSiwcFlowEvent::Finished {
            result: Err(error), ..
        } => {
            siwc_flow.cancel();
            if let Some(m) = state.provider_manager_mut() {
                m.finish_chatgpt_login();
            }
            state.set_provider_form_notice(Some(format!("✗ ChatGPT sign-in failed: {error}")));
        }
        ChatGptSiwcFlowEvent::Finished {
            result: Ok(outcome),
            ..
        } => {
            siwc_flow.cancel();
            let Some(management) = management else {
                if let Some(m) = state.provider_manager_mut() {
                    m.finish_chatgpt_login();
                }
                return Ok(None);
            };
            if let Err(error) = management.reload() {
                if let Some(m) = state.provider_manager_mut() {
                    m.finish_chatgpt_login();
                }
                state.set_provider_form_notice(Some(format!(
                    "✗ Signed in, but reloading config failed: {error}"
                )));
                return Ok(None);
            }
            match target {
                SiwcEventTarget::Live(session) => {
                    let Some(config) = management.config().cloned() else {
                        if let Some(m) = state.provider_manager_mut() {
                            m.finish_chatgpt_login();
                        }
                        state.set_provider_form_notice(Some(
                            "✗ Signed in, but no provider config is loaded".to_owned(),
                        ));
                        return Ok(None);
                    };
                    session.replace_config(config.clone());
                    state.replace_settings_defaults(
                        TuiSettingsDefaults::from_config(Some(&config))
                            .map_err(unexpected)?
                            .with_explicit_cli_flags(session.flag_overrides()),
                    );
                    let mut prefs = state.preferences().clone();
                    prefs.provider = Some(outcome.provider_alias.clone());
                    if prefs.model_for_provider(&outcome.provider_alias).is_none()
                        && let Some(model) = outcome.default_model.as_ref()
                    {
                        prefs
                            .set_model_for_provider(&outcome.provider_alias, Some(model.as_str()))
                            .map_err(unexpected)?;
                    }
                    let apply_err = session.apply_preferences(&prefs).await.err();
                    if apply_err.is_none() {
                        preferences_store.save(&prefs).await.map_err(unexpected)?;
                        state.replace_preferences(prefs);
                        state.set_model_label(session.model_label.clone());
                        state.set_reasoning_effort_label(session.reasoning_effort_label.clone());
                        state.set_current_provider_is_managed_chatgpt(
                            session.is_active_provider_managed_chatgpt(),
                        );
                        state.acknowledge_turn_outcome();
                    }
                    let items = provider_list_items(management, state).await?;
                    state.open_provider_manager(items);
                    if let Some(m) = state.provider_manager_mut() {
                        m.select_alias(&outcome.provider_alias);
                    }
                    let notice = apply_err.map_or_else(
                        || format_login_notice(&outcome),
                        |e| {
                            format!(
                                "✓ Signed in to ChatGPT ({}); choose a model or switch: {e}",
                                outcome.provider_alias
                            )
                        },
                    );
                    state.set_provider_form_notice(Some(notice));
                }
                SiwcEventTarget::Setup(prefs) => {
                    prefs.provider = Some(outcome.provider_alias.clone());
                    if let Some(model) = outcome.default_model.as_ref() {
                        prefs
                            .set_model_for_provider(&outcome.provider_alias, Some(model.as_str()))
                            .map_err(unexpected)?;
                    }
                    preferences_store.save(prefs).await.map_err(unexpected)?;
                    state.replace_preferences(prefs.clone());
                    if has_runtime_selection(management.config(), prefs) {
                        return Ok(Some(prefs.clone()));
                    }
                    let items = provider_list_items(management, state).await?;
                    state.open_provider_manager(items);
                    if let Some(m) = state.provider_manager_mut() {
                        m.select_alias(&outcome.provider_alias);
                    }
                    state.set_provider_form_notice(Some(
                        "✓ Signed in to ChatGPT — press M to choose a model".to_owned(),
                    ));
                }
            }
        }
        ChatGptSiwcFlowEvent::SignedOut { alias, result, .. } => {
            siwc_flow.cancel();
            if state.provider_manager_mut().is_some()
                && let Some(management) = management
            {
                let items = provider_list_items(management, state).await?;
                state.open_provider_manager(items);
                if let Some(m) = state.provider_manager_mut() {
                    m.select_alias(&alias);
                }
            }
            let notice = match result {
                Ok(None) => "✓ Signed out of ChatGPT".to_owned(),
                Ok(Some(warning)) => format!("✓ Signed out ({warning})"),
                Err(error) => format!("✗ Sign-out failed: {error}"),
            };
            state.set_provider_form_notice(Some(notice));
        }
    }
    Ok(None)
}

fn resolve_chatgpt_target(
    management: &ProviderManagementService,
    alias: &str,
) -> (PathBuf, Option<String>) {
    if let Some(config) = management.config()
        && let Ok(EffectiveProviderConfig::ChatGptPlan(cfg)) = config.provider_by_alias(alias)
    {
        return (cfg.providers_dir, cfg.base_url);
    }
    (management.paths().managed_config_dir(), None)
}

fn unknown_summary() -> ChatGptAccountSummary {
    ChatGptAccountSummary {
        auth_badge: ChatGptAuthBadge::Unknown,
        email: None,
        subject_prefix: None,
        client_id_prefix: None,
    }
}

fn short_id(raw: &str) -> String {
    let p: String = raw.chars().take(12).collect();
    if raw.chars().count() > 12 {
        format!("{p}...")
    } else {
        p
    }
}

fn format_login_notice(outcome: &SiwcLoginOutcome) -> String {
    let sub = short_id(&outcome.subject);
    let account = outcome.email.as_deref().unwrap_or(&sub);
    match outcome.warnings.first() {
        Some(w) => format!("✓ Signed in as {account} ({w})"),
        None => format!("✓ Signed in to ChatGPT as {account}"),
    }
}
