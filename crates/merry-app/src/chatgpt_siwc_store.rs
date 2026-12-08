//! Local Sign in with ChatGPT (SIWC) credential store, dual-layer refresh
//! locking, detached rotation persistence, and `BearerTokenProvider`
//! implementation.

mod storage;

pub use merry::providers::siwc::{DEFAULT_RESOURCE, SiwcClientConfig, SiwcClientMode};
pub use storage::{
    SiwcAuthState, SiwcAuthStatus, SiwcCommitOutcome, SiwcLoginLockGuard, SiwcLogoutOutcome,
    SiwcStoreError, SiwcStorePaths,
};

use crate::config::secret_file;
use merry::providers::{
    AuthTokenError, BearerTokenFuture, BearerTokenProvider, BearerTokenRefresh,
    siwc::{
        OidcDiscovery, PLAN_USAGE_SCOPE, ReauthHint, SiwcError, SiwcOAuthClient,
        TokenExchangeOutput,
    },
};
use std::{fmt, fs, io, sync::Arc};
use storage::{
    DEFAULT_REGISTRATION_ID, SiwcClientModeRecord, SiwcOAuthProvenance, SiwcRegistration,
    SiwcSession, SiwcStoreDocument, acquire_store_lock, ensure_host_id_under_lock_sync,
    map_siwc_to_auth, map_store_to_auth, now_unix_secs, read_document_sync,
    read_valid_host_id_sync, redact_prefix, release_store_lock, resolve_registration, sha256_bytes,
    write_document_sync,
};
use tokio::{
    sync::{Mutex, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

const PROACTIVE_REFRESH_SKEW_SECS: u64 = 60;

#[derive(Clone)]
struct PendingSessionWrite {
    registration_id: String,
    authorization_id: String,
    session: SiwcSession,
}

#[derive(Clone, PartialEq, Eq)]
struct TerminalReauthSnapshot {
    registration_id: String,
    authorization_id: String,
    refresh_token_sha256: [u8; 32],
    reason: String,
}

type InflightRx = watch::Receiver<Option<Result<String, AuthTokenError>>>;

struct InflightGuard {
    slot: Arc<std::sync::Mutex<Option<InflightRx>>>,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.slot.lock() {
            *guard = None;
        }
    }
}

#[derive(Default)]
struct SiwcRefreshState {
    pending_save: Option<PendingSessionWrite>,
    last_task: Option<JoinHandle<()>>,
    terminal_reauth: Option<TerminalReauthSnapshot>,
}

/// Local disk-backed SIWC credential store implementing [`BearerTokenProvider`].
#[derive(Clone)]
pub struct ChatGptSiwcStore {
    paths: SiwcStorePaths,
    registration_id: Option<String>,
    client_config: SiwcClientConfig,
    oauth_client: Arc<SiwcOAuthClient>,
    cached_discovery: Arc<Mutex<Option<(String, OidcDiscovery)>>>,
    inflight: Arc<std::sync::Mutex<Option<InflightRx>>>,
    refresh_gate: Arc<Mutex<SiwcRefreshState>>,
    #[cfg(test)]
    fail_next_save: Arc<std::sync::atomic::AtomicBool>,
}

impl fmt::Debug for ChatGptSiwcStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChatGptSiwcStore")
            .field("store_file", &self.paths.store_file)
            .field("registration_id", &self.registration_id)
            .field("issuer", &self.client_config.issuer())
            .finish()
    }
}

impl ChatGptSiwcStore {
    /// Creates a store targeting `paths` with the default OpenAI SIWC dynamic config.
    pub fn new(paths: SiwcStorePaths, registration_id: Option<String>) -> Result<Self, SiwcError> {
        Self::with_client_config(paths, registration_id, SiwcClientConfig::default_dynamic())
    }

    /// Creates a store with an explicit [`SiwcClientConfig`].
    pub fn with_client_config(
        paths: SiwcStorePaths,
        registration_id: Option<String>,
        client_config: SiwcClientConfig,
    ) -> Result<Self, SiwcError> {
        let oauth_client = Arc::new(SiwcOAuthClient::new(client_config.clone())?);
        Ok(Self {
            paths,
            registration_id,
            client_config,
            oauth_client,
            cached_discovery: Arc::new(Mutex::new(None)),
            inflight: Arc::new(std::sync::Mutex::new(None)),
            refresh_gate: Arc::new(Mutex::new(SiwcRefreshState::default())),
            #[cfg(test)]
            fail_next_save: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        })
    }

    /// Returns the shared [`SiwcOAuthClient`].
    #[must_use]
    pub fn oauth_client(&self) -> &Arc<SiwcOAuthClient> {
        &self.oauth_client
    }

    /// Awaits and reclaims any owned background refresh task handle cleanly.
    pub async fn shutdown(&self) {
        let handle = {
            let mut state = self.refresh_gate.lock().await;
            state.last_task.take()
        };
        if let Some(handle) = handle
            && let Err(error) = handle.await
        {
            tracing::warn!(error = %error, "SIWC background refresh task exited abnormally");
        }
    }

    /// Ensures the device-local `chatgpt-siwc-host-id` (`urn:uuid:<uuid-v4>`)
    /// exists and returns its stable value.
    pub async fn ensure_host_id(&self) -> Result<String, SiwcStoreError> {
        let path = self.paths.host_id_file.clone();
        if let Ok(Some(existing)) =
            tokio::task::spawn_blocking(move || read_valid_host_id_sync(&path)).await
        {
            return Ok(existing);
        }
        let lock = acquire_store_lock(&self.paths.lock_file).await?;
        let path = self.paths.host_id_file.clone();
        let result = tokio::task::spawn_blocking(move || ensure_host_id_under_lock_sync(&path))
            .await
            .map_err(|error| SiwcStoreError::Io {
                operation: "join host_id task",
                source: io::Error::other(error),
            })?;
        release_store_lock(lock).await;
        result
    }

    /// Acquires the non-blocking interactive login lock (`chatgpt-siwc.login.lock`).
    pub async fn acquire_login_lock(&self) -> Result<SiwcLoginLockGuard, SiwcStoreError> {
        let path = self.paths.login_lock_file.clone();
        tokio::task::spawn_blocking(move || {
            let file = secret_file::open_private_lock_file_sync(&path).map_err(|source| {
                SiwcStoreError::Io {
                    operation: "open login lock",
                    source,
                }
            })?;
            match file.try_lock() {
                Ok(()) => Ok(SiwcLoginLockGuard { file: Some(file) }),
                Err(fs::TryLockError::WouldBlock) => Err(SiwcStoreError::LoginInProgress),
                Err(fs::TryLockError::Error(source)) => Err(SiwcStoreError::Io {
                    operation: "acquire login lock",
                    source,
                }),
            }
        })
        .await
        .map_err(|error| SiwcStoreError::Io {
            operation: "join login lock task",
            source: io::Error::other(error),
        })?
    }

    /// Fetches (and caches) OIDC discovery metadata for the configured issuer.
    pub async fn discover_for_configured_issuer(
        &self,
        cancel: &CancellationToken,
    ) -> Result<OidcDiscovery, SiwcError> {
        let issuer = self.client_config.issuer().to_owned();
        if let Some(cached) = self.get_cached_discovery(&issuer).await {
            return Ok(cached);
        }
        let discovered = self.oauth_client.discover(cancel).await?;
        let mut slot = self.cached_discovery.lock().await;
        *slot = Some((issuer, discovered.clone()));
        Ok(discovered)
    }

    /// Builds optional [`ReauthHint`] from the current stored registration.
    ///
    /// Normal login (`force_reauth == false`) reuses the existing dynamically
    /// registered `client_id` without attaching `login_hint` / `id_token_hint`
    /// so the user may freely switch accounts. `--reauth` (`force_reauth == true`)
    /// attaches `prompt=consent` along with `login_hint` and `id_token_hint`.
    pub async fn existing_reauth_hint(
        &self,
        force_reauth: bool,
    ) -> Result<Option<ReauthHint>, SiwcStoreError> {
        let doc = self.read_document_async().await?;
        let Some((_, reg)) = resolve_registration(&doc, self.registration_id.as_deref()) else {
            return Ok(None);
        };
        if reg.issuer != self.client_config.issuer() {
            return Ok(None);
        }
        let client_id = Some(reg.client_id.clone());
        if !force_reauth {
            return Ok(Some(ReauthHint {
                client_id,
                id_token_hint: None,
                login_hint: None,
                prompt_consent: false,
            }));
        }
        Ok(Some(ReauthHint {
            client_id,
            id_token_hint: reg.session.as_ref().map(|s| s.id_token.clone()),
            login_hint: reg.email.clone(),
            prompt_consent: true,
        }))
    }

    /// Persists a verified token exchange into `chatgpt-siwc.json` under the
    /// cross-process lock, clearing stale default sessions on account switch.
    pub async fn commit_login(
        &self,
        output: &TokenExchangeOutput,
    ) -> Result<SiwcCommitOutcome, SiwcStoreError> {
        let lock = acquire_store_lock(&self.paths.lock_file).await?;
        let store_path = self.paths.store_file.clone();
        let target_reg = self.registration_id.clone();
        let mode_record = match self.client_config.mode() {
            SiwcClientMode::Dynamic { .. } => SiwcClientModeRecord::Dynamic,
            SiwcClientMode::Static { .. } => SiwcClientModeRecord::Static,
        };
        let output = output.clone();
        let now = now_unix_secs();

        let commit_result = tokio::task::spawn_blocking(move || {
            let mut doc = read_document_sync(&store_path)?;
            let is_explicit_target = target_reg.is_some();
            let reg_id = if let Some(explicit) = target_reg {
                explicit
            } else if let Some((existing_id, _)) = doc.registrations.iter().find(|(_, reg)| {
                reg.issuer == output.claims.issuer && reg.subject == output.claims.subject
            }) {
                existing_id.clone()
            } else if !doc.registrations.contains_key(DEFAULT_REGISTRATION_ID) {
                DEFAULT_REGISTRATION_ID.to_owned()
            } else {
                format!("reg_{}", uuid::Uuid::new_v4().simple())
            };

            // When updating the default registration to a different account, clear
            // the previous default registration's session so no idle refresh token
            // remains on disk.
            if !is_explicit_target
                && let Some(prev_default) = doc.default_registration_id.as_deref()
                && prev_default != reg_id
                && let Some(prev_reg) = doc.registrations.get_mut(prev_default)
            {
                prev_reg.session = None;
                prev_reg.updated_at_unix_secs = now;
            }

            let created_at = doc
                .registrations
                .get(&reg_id)
                .map_or(now, |existing| existing.created_at_unix_secs);
            let session = SiwcSession {
                authorization_id: uuid::Uuid::new_v4().to_string(),
                oauth_provenance: SiwcOAuthProvenance {
                    issuer: output.claims.issuer.clone(),
                    client_id: output.client_id.clone(),
                },
                access_token: output.access_token.clone(),
                refresh_token: output.refresh_token.clone(),
                id_token: output.id_token.clone(),
                expires_at_unix_secs: output.expires_at_unix_secs,
                granted_scopes: output.granted_scopes.clone(),
                refreshed_at_unix_secs: now,
            };
            let registration = SiwcRegistration {
                issuer: output.claims.issuer.clone(),
                client_id: output.client_id.clone(),
                client_mode: mode_record,
                subject: output.claims.subject.clone(),
                email: output.claims.email.clone(),
                created_at_unix_secs: created_at,
                updated_at_unix_secs: now,
                session: Some(session),
            };
            doc.registrations.insert(reg_id.clone(), registration);
            if !is_explicit_target || doc.default_registration_id.is_none() {
                doc.default_registration_id = Some(reg_id.clone());
            }
            write_document_sync(&store_path, &doc)?;

            let has_plan_usage_scope = output.has_plan_usage_scope();
            Ok::<SiwcCommitOutcome, SiwcStoreError>(SiwcCommitOutcome {
                registration_id: reg_id,
                email: output.claims.email,
                subject_prefix: redact_prefix(&output.claims.subject, 12),
                client_id_prefix: redact_prefix(&output.client_id, 14),
                has_plan_usage_scope,
                expires_at_unix_secs: output.expires_at_unix_secs,
            })
        })
        .await
        .map_err(|error| SiwcStoreError::Io {
            operation: "join commit_login task",
            source: io::Error::other(error),
        })?;

        if commit_result.is_ok() {
            let mut gate = self.refresh_gate.lock().await;
            gate.terminal_reauth = None;
            gate.pending_save = None;
        }
        release_store_lock(lock).await;

        commit_result
    }

    /// Performs best-effort remote RFC 7009 revocation (when `revoke_remote` is
    /// true) outside the file lock, then clears the local session (and removes
    /// the registration when `forget_registration` is true).
    pub async fn logout(
        &self,
        forget_registration: bool,
        revoke_remote: bool,
        cancel: &CancellationToken,
    ) -> Result<SiwcLogoutOutcome, SiwcStoreError> {
        let initial_doc = self.read_document_async().await?;
        let revocation_target = resolve_registration(&initial_doc, self.registration_id.as_deref())
            .and_then(|(_, reg)| {
                reg.session.as_ref().map(|session| {
                    (
                        reg.issuer.clone(),
                        reg.client_id.clone(),
                        session.refresh_token.clone(),
                    )
                })
            });

        let mut revocation_warning = None;
        if revoke_remote && let Some((issuer, client_id, refresh_token)) = revocation_target {
            match self.discover_for_issuer(&issuer, cancel).await {
                Ok(discovery) => {
                    if let Err(error) = self
                        .oauth_client
                        .revoke_refresh_token(&discovery, &client_id, &refresh_token, cancel)
                        .await
                    {
                        revocation_warning = Some(format!(
                            "remote ChatGPT token revocation failed (local session still cleared): {error}"
                        ));
                    }
                }
                Err(error) => {
                    revocation_warning = Some(format!(
                        "could not discover revocation endpoint (local session still cleared): {error}"
                    ));
                }
            }
        }

        let lock = acquire_store_lock(&self.paths.lock_file).await?;
        let store_path = self.paths.store_file.clone();
        let target_reg = self.registration_id.clone();
        let now = now_unix_secs();

        let outcome_res = tokio::task::spawn_blocking(move || {
            let mut doc = read_document_sync(&store_path)?;
            let resolved_id =
                resolve_registration(&doc, target_reg.as_deref()).map(|(id, _)| id.to_owned());
            let Some(reg_id) = resolved_id else {
                return Ok::<SiwcLogoutOutcome, SiwcStoreError>(SiwcLogoutOutcome {
                    had_session: false,
                    forgot_registration: false,
                    revocation_warning: None,
                });
            };
            let had_session = doc
                .registrations
                .get(&reg_id)
                .is_some_and(|reg| reg.session.is_some());
            if forget_registration {
                doc.registrations.remove(&reg_id);
                if doc.default_registration_id.as_deref() == Some(reg_id.as_str()) {
                    doc.default_registration_id = doc.registrations.keys().next().cloned();
                }
            } else if let Some(reg) = doc.registrations.get_mut(&reg_id) {
                reg.session = None;
                reg.updated_at_unix_secs = now;
            }
            write_document_sync(&store_path, &doc)?;
            Ok(SiwcLogoutOutcome {
                had_session,
                forgot_registration: forget_registration,
                revocation_warning: None,
            })
        })
        .await
        .map_err(|error| SiwcStoreError::Io {
            operation: "join logout task",
            source: io::Error::other(error),
        })?;

        if outcome_res.is_ok() {
            let mut gate = self.refresh_gate.lock().await;
            gate.terminal_reauth = None;
            gate.pending_save = None;
        }
        release_store_lock(lock).await;

        let mut outcome = outcome_res?;
        outcome.revocation_warning = revocation_warning;
        Ok(outcome)
    }

    /// Returns a read-only redacted status view of the targeted registration.
    pub async fn status(&self) -> Result<SiwcAuthStatus, SiwcStoreError> {
        let doc = self.read_document_async().await?;
        let now = now_unix_secs();
        let Some((reg_id, reg)) = resolve_registration(&doc, self.registration_id.as_deref())
        else {
            return Ok(SiwcAuthStatus {
                state: SiwcAuthState::SignedOut,
                registration_id: None,
                email: None,
                subject_prefix: None,
                client_id_prefix: None,
                has_plan_usage_scope: false,
                expires_at_unix_secs: None,
                is_expired: false,
            });
        };
        let (state, has_plan_usage_scope, expires_at_unix_secs, is_expired) = match &reg.session {
            Some(session) => {
                let has_scope = session
                    .granted_scopes
                    .iter()
                    .any(|scope| scope == PLAN_USAGE_SCOPE);
                let expired = now >= session.expires_at_unix_secs;
                let state = if has_scope {
                    SiwcAuthState::SignedIn
                } else {
                    SiwcAuthState::ReauthRequired
                };
                (
                    state,
                    has_scope,
                    Some(session.expires_at_unix_secs),
                    expired,
                )
            }
            None => (SiwcAuthState::ReauthRequired, false, None, true),
        };
        Ok(SiwcAuthStatus {
            state,
            registration_id: Some(reg_id.to_owned()),
            email: reg.email.clone(),
            subject_prefix: Some(redact_prefix(&reg.subject, 12)),
            client_id_prefix: Some(redact_prefix(&reg.client_id, 14)),
            has_plan_usage_scope,
            expires_at_unix_secs,
            is_expired,
        })
    }

    async fn read_document_async(&self) -> Result<SiwcStoreDocument, SiwcStoreError> {
        let path = self.paths.store_file.clone();
        tokio::task::spawn_blocking(move || read_document_sync(&path))
            .await
            .map_err(|error| SiwcStoreError::Io {
                operation: "join read store task",
                source: io::Error::other(error),
            })?
    }

    async fn get_cached_discovery(&self, issuer: &str) -> Option<OidcDiscovery> {
        let guard = self.cached_discovery.lock().await;
        guard
            .as_ref()
            .filter(|(cached_issuer, _)| cached_issuer == issuer)
            .map(|(_, discovery)| discovery.clone())
    }

    async fn discover_for_issuer(
        &self,
        issuer: &str,
        cancel: &CancellationToken,
    ) -> Result<OidcDiscovery, SiwcError> {
        if let Some(cached) = self.get_cached_discovery(issuer).await {
            return Ok(cached);
        }
        let discovered = if issuer == self.client_config.issuer() {
            self.oauth_client.discover(cancel).await?
        } else {
            let alt_cfg = SiwcClientConfig::new(
                issuer.to_owned(),
                self.client_config.resource().to_owned(),
                self.client_config.mode().clone(),
            )?
            .with_proxy_policy(self.client_config.proxy_policy().clone());
            SiwcOAuthClient::new(alt_cfg)?.discover(cancel).await?
        };
        let mut slot = self.cached_discovery.lock().await;
        *slot = Some((issuer.to_owned(), discovered.clone()));
        Ok(discovered)
    }

    fn live_inflight(&self) -> Option<InflightRx> {
        let mut slot = self
            .inflight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(rx) = slot.as_ref() {
            if rx.has_changed().is_ok() {
                return Some(rx.clone());
            }
            // Sender dropped (e.g., task panicked); discard dead receiver.
            *slot = None;
        }
        None
    }

    async fn resolve_bearer_token(
        &self,
        refresh: BearerTokenRefresh,
    ) -> Result<String, AuthTokenError> {
        // 1. Lock-free fast path when no pending_save and no live inflight refresh exist.
        let fast_path_snapshot = {
            let state = self.refresh_gate.lock().await;
            if state.pending_save.is_none() && self.live_inflight().is_none() {
                Some(state.terminal_reauth.clone())
            } else {
                None
            }
        };
        if let Some(terminal_reauth) = fast_path_snapshot {
            let doc = self
                .read_document_async()
                .await
                .map_err(map_store_to_auth)?;
            if let Some(result) = evaluate_cached_document(
                &doc,
                self.registration_id.as_deref(),
                &refresh,
                terminal_reauth.as_ref(),
                now_unix_secs(),
            ) {
                return result;
            }
        }

        // 2. Locked refresh path with bounded 1x re-entry to prevent stale token
        // passthrough when an AfterRejection coalesces onto an in-flight IfNeeded.
        for attempt in 0..2 {
            let mut rx = {
                let mut state = self.refresh_gate.lock().await;
                if let Some(existing_rx) = self.live_inflight() {
                    existing_rx
                } else {
                    let prev_task = state.last_task.take();
                    let (tx, rx) = watch::channel(None);
                    {
                        let mut slot = self
                            .inflight
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        *slot = Some(rx.clone());
                    }
                    let store = self.clone();
                    let refresh_for_task = refresh.clone();
                    let inflight_slot = Arc::clone(&self.inflight);
                    let handle = tokio::spawn(async move {
                        let _guard = InflightGuard {
                            slot: inflight_slot,
                        };
                        if let Some(prev) = prev_task
                            && let Err(error) = prev.await
                        {
                            tracing::warn!(error = %error, "previous SIWC refresh task panicked");
                        }
                        let outcome = store.run_locked_refresh(refresh_for_task).await;
                        drop(_guard);
                        let _ = tx.send(Some(outcome));
                    });
                    state.last_task = Some(handle);
                    rx
                }
            };

            let outcome = wait_for_watch_result(&mut rx).await;
            if attempt == 0
                && let BearerTokenRefresh::AfterRejection { ref rejected_token } = refresh
                && let Ok(ref token) = outcome
                && token == rejected_token
            {
                // Coalesced onto an earlier IfNeeded that returned the same rejected
                // token; loop once more to perform a forced refresh.
                continue;
            }
            return outcome;
        }

        Err(AuthTokenError::transient(
            "ChatGPT token refresh did not produce a fresh token",
        ))
    }

    async fn run_locked_refresh(
        &self,
        refresh: BearerTokenRefresh,
    ) -> Result<String, AuthTokenError> {
        let cancel = CancellationToken::new();

        // Step A0: Pre-lock discovery cache warm-up so a 30s discovery timeout is
        // never added to the cross-process file lock hold window.
        let _ = self.discover_for_configured_issuer(&cancel).await;

        // Step A: Non-blocking async 50ms poll for cross-process `chatgpt-siwc.lock`.
        let lock = acquire_store_lock(&self.paths.lock_file)
            .await
            .map_err(map_store_to_auth)?;

        let result = self.run_refresh_under_lock(refresh, &cancel).await;

        // Step H: Release file lock before returning (inflight cleared by drop guard).
        release_store_lock(lock).await;
        result
    }

    async fn run_refresh_under_lock(
        &self,
        refresh: BearerTokenRefresh,
        cancel: &CancellationToken,
    ) -> Result<String, AuthTokenError> {
        // Step B: Flush any memory-buffered `pending_save` first.
        let pending = {
            let state = self.refresh_gate.lock().await;
            state.pending_save.clone()
        };
        let mut unflushed_pending = None;
        if let Some(pending) = pending {
            let flushed = self
                .persist_refreshed_session(&pending.registration_id, pending.session.clone(), None)
                .await
                .is_ok();
            if flushed {
                let mut state = self.refresh_gate.lock().await;
                state.pending_save = None;
            } else {
                // Keep the in-memory rotated session so Step C/D never reuse the
                // already-consumed refresh token still sitting on disk.
                unflushed_pending = Some(pending);
            }
        }

        // Step C: Reload disk under lock (overlaying any still-unflushed pending
        // rotation) and adopt if already fresh / rotated.
        let mut doc = self
            .read_document_async()
            .await
            .map_err(map_store_to_auth)?;
        if let Some(pending) = unflushed_pending
            && let Some(reg) = doc.registrations.get_mut(&pending.registration_id)
            && reg
                .session
                .as_ref()
                .is_some_and(|s| s.authorization_id == pending.authorization_id)
        {
            reg.session = Some(pending.session);
        }
        let terminal_reauth = {
            let state = self.refresh_gate.lock().await;
            state.terminal_reauth.clone()
        };
        if let Some(fast) = evaluate_cached_document(
            &doc,
            self.registration_id.as_deref(),
            &refresh,
            terminal_reauth.as_ref(),
            now_unix_secs(),
        ) {
            return fast;
        }

        let Some((reg_id, reg)) = resolve_registration(&doc, self.registration_id.as_deref())
        else {
            return Err(AuthTokenError::not_signed_in(
                "not signed in to ChatGPT; run `merry auth login chatgpt` or `/providers`",
            ));
        };
        let reg_id = reg_id.to_owned();
        let Some(current_session) = reg.session.clone() else {
            return Err(AuthTokenError::reauth_required(
                "ChatGPT session requires sign-in",
            ));
        };
        let issuer = reg.issuer.clone();
        let client_id = reg.client_id.clone();
        let expected_subject = reg.subject.clone();

        // Step D: Execute rotating refresh request via cached discovery.
        let discovery = self
            .discover_for_issuer(&issuer, cancel)
            .await
            .map_err(map_siwc_to_auth)?;
        let refresh_result = self
            .oauth_client
            .refresh_tokens(
                &discovery,
                &client_id,
                &current_session.refresh_token,
                &expected_subject,
                cancel,
            )
            .await;

        match refresh_result {
            Ok(refreshed) => {
                // Step E: CAS verify `authorization_id` unchanged, persist atomically.
                let next_session = SiwcSession {
                    authorization_id: current_session.authorization_id.clone(),
                    oauth_provenance: current_session.oauth_provenance.clone(),
                    access_token: refreshed.access_token.clone(),
                    refresh_token: refreshed
                        .refresh_token
                        .unwrap_or_else(|| current_session.refresh_token.clone()),
                    id_token: refreshed
                        .id_token
                        .unwrap_or_else(|| current_session.id_token.clone()),
                    expires_at_unix_secs: refreshed.expires_at_unix_secs,
                    granted_scopes: refreshed
                        .granted_scopes
                        .unwrap_or_else(|| current_session.granted_scopes.clone()),
                    refreshed_at_unix_secs: now_unix_secs(),
                };
                let next_email = refreshed.claims.and_then(|claims| claims.email);
                let save_outcome = self
                    .persist_refreshed_session(&reg_id, next_session.clone(), next_email)
                    .await;
                match save_outcome {
                    Ok(()) => {
                        let mut state = self.refresh_gate.lock().await;
                        state.terminal_reauth = None;
                        state.pending_save = None;
                    }
                    Err(error) => {
                        tracing::warn!(
                            error = %error,
                            "failed to persist rotated ChatGPT session; retaining pending write in memory"
                        );
                        let mut state = self.refresh_gate.lock().await;
                        state.pending_save = Some(PendingSessionWrite {
                            registration_id: reg_id,
                            authorization_id: next_session.authorization_id.clone(),
                            session: next_session,
                        });
                    }
                }
                Ok(refreshed.access_token)
            }
            Err(SiwcError::InvalidGrant { code, .. }) => {
                // Step F: Reload disk once to check whether another process already
                // rotated or re-logged in before declaring terminal ReauthRequired.
                let reloaded = self
                    .read_document_async()
                    .await
                    .map_err(map_store_to_auth)?;
                if let Some((_, latest_reg)) =
                    resolve_registration(&reloaded, Some(reg_id.as_str()))
                    && let Some(latest_session) = latest_reg.session.as_ref()
                    && (latest_session.authorization_id != current_session.authorization_id
                        || latest_session.refresh_token != current_session.refresh_token)
                {
                    // Disk already contains a newer session; NEVER clear it or set
                    // terminal_reauth. Adopt if fresh & distinct from rejected_token,
                    // otherwise ask caller to retry against the rotated session.
                    let now = now_unix_secs();
                    let fresh = now.saturating_add(PROACTIVE_REFRESH_SKEW_SECS)
                        < latest_session.expires_at_unix_secs;
                    let matches_rejection = matches!(
                        &refresh,
                        BearerTokenRefresh::AfterRejection { rejected_token }
                            if latest_session.access_token == *rejected_token
                    );
                    if fresh && !matches_rejection {
                        return Ok(latest_session.access_token.clone());
                    }
                    return Err(AuthTokenError::transient(
                        "ChatGPT session was concurrently updated; retry token acquisition",
                    ));
                }

                // Clear local session with CAS verification (retaining registration
                // metadata) and record snapshot-scoped terminal_reauth until disk changes.
                let reason =
                    format!("ChatGPT session expired or revoked ({code}); please sign in again");
                let _ = self
                    .clear_session_under_lock(
                        &reg_id,
                        &current_session.authorization_id,
                        &current_session.refresh_token,
                    )
                    .await;
                let snapshot = TerminalReauthSnapshot {
                    registration_id: reg_id,
                    authorization_id: current_session.authorization_id,
                    refresh_token_sha256: sha256_bytes(current_session.refresh_token.as_bytes()),
                    reason: reason.clone(),
                };
                let mut state = self.refresh_gate.lock().await;
                state.terminal_reauth = Some(snapshot);
                state.pending_save = None;
                Err(AuthTokenError::reauth_required(reason))
            }
            Err(other) => {
                // Step G: Transient failure leaves disk credentials untouched.
                Err(map_siwc_to_auth(other))
            }
        }
    }

    async fn persist_refreshed_session(
        &self,
        reg_id: &str,
        next_session: SiwcSession,
        next_email: Option<String>,
    ) -> Result<(), SiwcStoreError> {
        #[cfg(test)]
        if self
            .fail_next_save
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(SiwcStoreError::Io {
                operation: "injected persist failure",
                source: io::Error::other("injected disk write failure"),
            });
        }

        let store_path = self.paths.store_file.clone();
        let reg_id = reg_id.to_owned();
        let now = now_unix_secs();
        tokio::task::spawn_blocking(move || {
            let mut doc = read_document_sync(&store_path)?;
            if let Some(reg) = doc.registrations.get_mut(&reg_id) {
                let auth_matches = reg
                    .session
                    .as_ref()
                    .is_some_and(|s| s.authorization_id == next_session.authorization_id);
                if !auth_matches {
                    // Concurrent re-login or logout superseded this session; do not clobber.
                    return Ok(());
                }
                reg.session = Some(next_session);
                if let Some(email) = next_email {
                    reg.email = Some(email);
                }
                reg.updated_at_unix_secs = now;
                write_document_sync(&store_path, &doc)?;
            }
            Ok(())
        })
        .await
        .map_err(|error| SiwcStoreError::Io {
            operation: "join persist task",
            source: io::Error::other(error),
        })?
    }

    async fn clear_session_under_lock(
        &self,
        reg_id: &str,
        expected_authorization_id: &str,
        expected_refresh_token: &str,
    ) -> Result<(), SiwcStoreError> {
        let store_path = self.paths.store_file.clone();
        let reg_id = reg_id.to_owned();
        let expected_auth = expected_authorization_id.to_owned();
        let expected_rt = expected_refresh_token.to_owned();
        let now = now_unix_secs();
        tokio::task::spawn_blocking(move || {
            let mut doc = read_document_sync(&store_path)?;
            if let Some(reg) = doc.registrations.get_mut(&reg_id)
                && reg.session.as_ref().is_some_and(|session| {
                    session.authorization_id == expected_auth
                        && session.refresh_token == expected_rt
                })
            {
                reg.session = None;
                reg.updated_at_unix_secs = now;
                write_document_sync(&store_path, &doc)?;
            }
            Ok(())
        })
        .await
        .map_err(|error| SiwcStoreError::Io {
            operation: "join clear_session task",
            source: io::Error::other(error),
        })?
    }
}

impl BearerTokenProvider for ChatGptSiwcStore {
    fn bearer_token<'a>(&'a self, refresh: BearerTokenRefresh) -> BearerTokenFuture<'a> {
        Box::pin(self.resolve_bearer_token(refresh))
    }
}

fn evaluate_cached_document(
    doc: &SiwcStoreDocument,
    explicit_reg_id: Option<&str>,
    refresh: &BearerTokenRefresh,
    terminal_reauth: Option<&TerminalReauthSnapshot>,
    now: u64,
) -> Option<Result<String, AuthTokenError>> {
    let Some((reg_id, reg)) = resolve_registration(doc, explicit_reg_id) else {
        return Some(Err(AuthTokenError::not_signed_in(
            "not signed in to ChatGPT; run `merry auth login chatgpt` or `/providers`",
        )));
    };
    let Some(session) = reg.session.as_ref() else {
        return Some(Err(AuthTokenError::reauth_required(
            "ChatGPT session is signed out; please sign in again",
        )));
    };
    if let Some(snapshot) = terminal_reauth
        && snapshot.registration_id == reg_id
        && snapshot.authorization_id == session.authorization_id
        && snapshot.refresh_token_sha256 == sha256_bytes(session.refresh_token.as_bytes())
    {
        return Some(Err(AuthTokenError::reauth_required(&snapshot.reason)));
    }
    if !session
        .granted_scopes
        .iter()
        .any(|scope| scope == PLAN_USAGE_SCOPE)
    {
        return Some(Err(AuthTokenError::reauth_required(
            "ChatGPT authorization is missing plan usage scope; please sign in again",
        )));
    }
    let fresh = now.saturating_add(PROACTIVE_REFRESH_SKEW_SECS) < session.expires_at_unix_secs;
    match refresh {
        BearerTokenRefresh::IfNeeded if fresh => Some(Ok(session.access_token.clone())),
        BearerTokenRefresh::AfterRejection { rejected_token }
            if fresh && session.access_token != *rejected_token =>
        {
            Some(Ok(session.access_token.clone()))
        }
        _ => None,
    }
}

async fn wait_for_watch_result(
    rx: &mut watch::Receiver<Option<Result<String, AuthTokenError>>>,
) -> Result<String, AuthTokenError> {
    if let Some(value) = rx.borrow().clone() {
        return value;
    }
    while rx.changed().await.is_ok() {
        if let Some(value) = rx.borrow().clone() {
            return value;
        }
    }
    Err(AuthTokenError::transient(
        "ChatGPT token refresh task terminated before reporting a result",
    ))
}

#[cfg(test)]
mod tests;
