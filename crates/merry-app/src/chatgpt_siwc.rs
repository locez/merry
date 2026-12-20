//! Local Sign in with ChatGPT (SIWC) credential store and interactive login coordinator.

use crate::{
    config::{
        ManagedProviderStore, ManagedProviderStoreError, MerryConfig, ProviderAlias,
        UpsertChatGptPlanOutcome, XdgPaths, secret_file,
    },
    preferences::{TuiPreferences, TuiPreferencesStore},
    provider_management::ProviderManagementService,
};
pub use merry::providers::siwc::{
    DEFAULT_RESOURCE, LoopbackCallbackParams, SiwcClientConfig, SiwcClientMode,
    parse_manual_callback_url,
};
use merry::providers::{
    AuthTokenError, BearerTokenFuture, BearerTokenProvider, BearerTokenRefresh,
    ModelCatalogProvider, ModelName, OpenAiProvider, OpenAiProviderConfig,
    siwc::{
        OidcDiscovery, PLAN_USAGE_SCOPE, PendingAuthorization, ReauthHint, SiwcError,
        SiwcLoopbackServer, SiwcOAuthClient, TokenExchangeOutput,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use thiserror::Error;
use tokio::sync::{Mutex, oneshot};
use tokio_util::sync::CancellationToken;

/// Default total timeout for interactive ChatGPT browser/manual login.
pub const DEFAULT_SIWC_LOGIN_TIMEOUT: Duration = Duration::from_secs(300);
const REFRESH_SKEW_SECS: u64 = 60;
const MODEL_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_CHATGPT_ALIAS: &str = "chatgpt";
const DEFAULT_CHATGPT_DISPLAY_NAME: &str = "ChatGPT";

/// Filesystem paths for the local SIWC credential store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiwcStorePaths {
    pub store_file: PathBuf,
    pub lock_file: PathBuf,
    pub login_lock_file: PathBuf,
}

impl SiwcStorePaths {
    #[must_use]
    pub fn from_xdg_paths(paths: &XdgPaths) -> Self {
        Self {
            store_file: paths.chatgpt_siwc_store_file(),
            lock_file: paths.chatgpt_siwc_lock_file(),
            login_lock_file: paths.chatgpt_siwc_login_lock_file(),
        }
    }

    #[must_use]
    pub fn from_providers_dir(dir: &Path) -> Self {
        Self {
            store_file: dir.join("chatgpt-siwc.json"),
            lock_file: dir.join("chatgpt-siwc.lock"),
            login_lock_file: dir.join("chatgpt-siwc.login.lock"),
        }
    }
}

/// High-level local SIWC authentication state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SiwcAuthState {
    SignedIn,
    ReauthRequired,
    SignedOut,
}

/// Redacted status snapshot safe for CLI and TUI display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiwcAuthStatus {
    pub state: SiwcAuthState,
    pub client_id: Option<String>,
    pub subject: Option<String>,
    pub email: Option<String>,
    pub name: Option<String>,
    pub expires_at_unix_secs: Option<u64>,
}

/// Result of signing out locally (and optionally revoking remotely).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiwcLogoutOutcome {
    pub had_session: bool,
    pub removed_registration: bool,
    pub revocation_warning: Option<String>,
}

/// Options controlling an interactive ChatGPT login session.
#[derive(Debug, Clone)]
pub struct ChatGptSiwcLoginOptions {
    pub provider_alias: String,
    pub reauth: bool,
    pub timeout: Duration,
    pub api_base_url: Option<String>,
}

impl Default for ChatGptSiwcLoginOptions {
    fn default() -> Self {
        Self {
            provider_alias: DEFAULT_CHATGPT_ALIAS.to_owned(),
            reauth: false,
            timeout: DEFAULT_SIWC_LOGIN_TIMEOUT,
            api_base_url: None,
        }
    }
}

/// Redacted summary returned after a completed ChatGPT sign-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiwcLoginOutcome {
    pub provider_alias: String,
    pub client_id: String,
    pub subject: String,
    pub email: Option<String>,
    pub default_model: Option<ModelName>,
    pub warnings: Vec<String>,
}

/// Errors produced by SIWC credential persistence and login coordination.
#[derive(Debug, Error)]
pub enum SiwcStoreError {
    #[error(
        "SIWC credential store at {path} is corrupt or unreadable ({reason}). Remove this file or re-run `merry auth login chatgpt`."
    )]
    CorruptStore { path: PathBuf, reason: String },
    #[error(
        "unsupported SIWC credential store version {actual} at {path} (expected {expected}). Remove this file or re-run `merry auth login chatgpt`."
    )]
    UnsupportedVersion {
        path: PathBuf,
        actual: u32,
        expected: u32,
    },
    #[error("another ChatGPT sign-in is already in progress")]
    LoginAlreadyInProgress,
    #[error("failed to {operation} SIWC store at {path}: {source}")]
    Io {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("failed to {operation} SIWC store: {source}")]
    TaskJoin {
        operation: &'static str,
        #[source]
        source: tokio::task::JoinError,
    },
    #[error(transparent)]
    OAuth(#[from] SiwcError),
    #[error(transparent)]
    Config(#[from] crate::config::ConfigError),
    #[error(transparent)]
    ManagedProvider(#[from] ManagedProviderStoreError),
}

impl SiwcStoreError {
    #[must_use]
    pub const fn is_cancelled(&self) -> bool {
        matches!(self, Self::OAuth(SiwcError::Cancelled))
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct SiwcDoc {
    version: u32,
    host_id: String,
    #[serde(default)]
    registration: Option<SiwcRegistration>,
    #[serde(default)]
    session: Option<SiwcSession>,
    #[serde(default)]
    terminal_reauth: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct SiwcRegistration {
    client_id: String,
    issuer: String,
    subject: String,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct SiwcSession {
    access_token: String,
    refresh_token: String,
    id_token: String,
    expires_at_unix_secs: u64,
    #[serde(default)]
    granted_scopes: Vec<String>,
}

/// Local SIWC credential store implementing [`BearerTokenProvider`] with
/// in-process and cross-process single-flight refresh locking.
pub struct ChatGptSiwcStore {
    paths: SiwcStorePaths,
    client: SiwcOAuthClient,
    refresh_lock: Arc<Mutex<()>>,
    discovery: Arc<Mutex<Option<OidcDiscovery>>>,
}

impl ChatGptSiwcStore {
    pub fn new(paths: SiwcStorePaths) -> Result<Self, SiwcError> {
        Self::with_client_config(paths, SiwcClientConfig::default_dynamic())
    }

    pub fn with_client_config(
        paths: SiwcStorePaths,
        config: SiwcClientConfig,
    ) -> Result<Self, SiwcError> {
        Ok(Self {
            paths,
            client: SiwcOAuthClient::new(config)?,
            refresh_lock: Arc::new(Mutex::new(())),
            discovery: Arc::new(Mutex::new(None)),
        })
    }

    pub async fn status(&self) -> Result<SiwcAuthStatus, SiwcStoreError> {
        let doc = load_doc_async(self.paths.store_file.clone()).await?;
        let state = match (&doc.registration, &doc.session, doc.terminal_reauth) {
            (Some(_), Some(s), false) if has_plan_scope(&s.granted_scopes) => {
                SiwcAuthState::SignedIn
            }
            (Some(_), _, _) => SiwcAuthState::ReauthRequired,
            (None, _, _) => SiwcAuthState::SignedOut,
        };
        Ok(SiwcAuthStatus {
            state,
            client_id: doc.registration.as_ref().map(|r| r.client_id.clone()),
            subject: doc.registration.as_ref().map(|r| r.subject.clone()),
            email: doc.registration.as_ref().and_then(|r| r.email.clone()),
            name: doc.registration.as_ref().and_then(|r| r.name.clone()),
            expires_at_unix_secs: doc.session.as_ref().map(|s| s.expires_at_unix_secs),
        })
    }

    pub async fn logout(
        &self,
        forget: bool,
        revoke_remote: bool,
        cancel: &CancellationToken,
    ) -> Result<SiwcLogoutOutcome, SiwcStoreError> {
        let paths = self.paths.clone();
        let (had_session, removed_registration, revoke_target) =
            run_blocking("logout", move || {
                let _lock = acquire_file_lock(&paths.lock_file, false)?;
                let mut doc = load_doc_sync(&paths.store_file)?;
                let target = match (&doc.registration, &doc.session) {
                    (Some(reg), Some(sess)) => {
                        Some((reg.client_id.clone(), sess.refresh_token.clone()))
                    }
                    _ => None,
                };
                let had_session = doc.session.take().is_some();
                doc.terminal_reauth = false;
                let removed_registration = forget && doc.registration.take().is_some();
                if had_session || removed_registration {
                    save_doc_sync(&paths.store_file, &doc)?;
                }
                Ok((had_session, removed_registration, target))
            })
            .await?;

        let mut revocation_warning = None;
        if revoke_remote && let Some((client_id, refresh_token)) = revoke_target {
            match self.discover(cancel).await {
                Ok(disc) => {
                    if let Err(err) = self
                        .client
                        .revoke_refresh_token(&disc, &client_id, &refresh_token, cancel)
                        .await
                    {
                        revocation_warning = Some(format!(
                            "local session cleared, but remote token revocation failed: {err}"
                        ));
                    }
                }
                Err(err) => {
                    revocation_warning = Some(format!(
                        "local session cleared, but OIDC discovery for revocation failed: {err}"
                    ));
                }
            }
        }
        Ok(SiwcLogoutOutcome {
            had_session,
            removed_registration,
            revocation_warning,
        })
    }

    pub(crate) async fn commit_login(
        &self,
        output: &TokenExchangeOutput,
    ) -> Result<(), SiwcStoreError> {
        let paths = self.paths.clone();
        let reg = SiwcRegistration {
            client_id: output.client_id.clone(),
            issuer: output.claims.issuer.clone(),
            subject: output.claims.subject.clone(),
            email: output.claims.email.clone(),
            name: output.claims.name.clone(),
        };
        let sess = SiwcSession {
            access_token: output.access_token.clone(),
            refresh_token: output.refresh_token.clone(),
            id_token: output.id_token.clone(),
            expires_at_unix_secs: output.expires_at_unix_secs,
            granted_scopes: output.granted_scopes.clone(),
        };
        run_blocking("commit login", move || {
            let _lock = acquire_file_lock(&paths.lock_file, false)?;
            let mut doc = load_doc_sync(&paths.store_file)?;
            ensure_host_id_urn(&mut doc.host_id);
            doc.registration = Some(reg);
            doc.session = Some(sess);
            doc.terminal_reauth = false;
            save_doc_sync(&paths.store_file, &doc)
        })
        .await?;
        Ok(())
    }

    async fn discover(&self, cancel: &CancellationToken) -> Result<OidcDiscovery, SiwcError> {
        let mut guard = self.discovery.lock().await;
        if let Some(disc) = guard.as_ref() {
            return Ok(disc.clone());
        }
        let disc = self.client.discover(cancel).await?;
        *guard = Some(disc.clone());
        Ok(disc)
    }

    async fn resolve_bearer_token(
        &self,
        refresh: BearerTokenRefresh,
    ) -> Result<String, AuthTokenError> {
        let now = now_unix_secs();
        if matches!(refresh, BearerTokenRefresh::IfNeeded) {
            let doc = load_doc_async(self.paths.store_file.clone())
                .await
                .map_err(|e| AuthTokenError::reauth_required(e.to_string()))?;
            if let Some(tok) = usable_access_token(&doc, now) {
                return Ok(tok.to_owned());
            }
        }

        // The IdP rotates refresh tokens on use. Keep lock acquisition, refresh,
        // and atomic persistence inside an independent task so dropping the
        // caller's future (e.g. Ctrl+C) cannot lose a rotated refresh token.
        let paths = self.paths.clone();
        let client = self.client.clone();
        let refresh_lock = Arc::clone(&self.refresh_lock);
        let discovery = Arc::clone(&self.discovery);
        tokio::spawn(async move {
            refresh_and_persist(paths, client, refresh_lock, discovery, refresh).await
        })
        .await
        .map_err(|e| AuthTokenError::transient(format!("SIWC refresh task failed: {e}")))?
    }
}

async fn refresh_and_persist(
    paths: SiwcStorePaths,
    client: SiwcOAuthClient,
    refresh_lock: Arc<Mutex<()>>,
    discovery: Arc<Mutex<Option<OidcDiscovery>>>,
    refresh: BearerTokenRefresh,
) -> Result<String, AuthTokenError> {
    let _in_proc_guard = refresh_lock.lock().await;
    let lock_path = paths.lock_file.clone();
    let file_lock = run_blocking("lock store", move || acquire_file_lock(&lock_path, false))
        .await
        .map_err(|e| AuthTokenError::transient(e.to_string()))?;

    let doc = load_doc_async(paths.store_file.clone())
        .await
        .map_err(|e| AuthTokenError::reauth_required(e.to_string()))?;
    let now = now_unix_secs();
    if let Some(tok) = usable_access_token(&doc, now) {
        let still_fresh = match &refresh {
            BearerTokenRefresh::IfNeeded => true,
            BearerTokenRefresh::AfterRejection { rejected_token } => tok != rejected_token,
        };
        if still_fresh {
            drop(file_lock);
            return Ok(tok.to_owned());
        }
    }

    let Some(reg) = &doc.registration else {
        return Err(AuthTokenError::not_signed_in(
            "ChatGPT session is signed out; run /providers or `merry auth login chatgpt`",
        ));
    };
    let Some(sess) = &doc.session else {
        return Err(AuthTokenError::reauth_required(
            "ChatGPT session requires re-authentication; run /providers or `merry auth login chatgpt`",
        ));
    };
    if doc.terminal_reauth {
        return Err(AuthTokenError::reauth_required(
            "ChatGPT session requires re-authentication; run /providers or `merry auth login chatgpt`",
        ));
    }

    let cancel = CancellationToken::new();
    let disc = {
        let mut guard = discovery.lock().await;
        if let Some(cached) = guard.as_ref() {
            cached.clone()
        } else {
            let fetched = client
                .discover(&cancel)
                .await
                .map_err(|e| AuthTokenError::transient(e.to_string()))?;
            *guard = Some(fetched.clone());
            fetched
        }
    };
    let sent_rt = sess.refresh_token.clone();
    match client
        .refresh_tokens(&disc, &reg.client_id, &sent_rt, &reg.subject, &cancel)
        .await
    {
        Ok(out) => {
            let store_path = paths.store_file.clone();
            let next_token = out.access_token.clone();
            let mut updated = doc.clone();
            if let Some(claims) = out.claims
                && let Some(ref mut r) = updated.registration
            {
                if claims.email.is_some() {
                    r.email = claims.email;
                }
                if claims.name.is_some() {
                    r.name = claims.name;
                }
            }
            updated.session = Some(SiwcSession {
                access_token: out.access_token,
                refresh_token: out.refresh_token.unwrap_or(sent_rt),
                id_token: out.id_token.unwrap_or_else(|| sess.id_token.clone()),
                expires_at_unix_secs: out.expires_at_unix_secs,
                granted_scopes: out
                    .granted_scopes
                    .unwrap_or_else(|| sess.granted_scopes.clone()),
            });
            updated.terminal_reauth = false;
            run_blocking("save refreshed session", move || {
                save_doc_sync(&store_path, &updated)
            })
            .await
            .map_err(|e| AuthTokenError::transient(e.to_string()))?;
            drop(file_lock);
            Ok(next_token)
        }
        Err(
            err @ (SiwcError::InvalidGrant(..)
            | SiwcError::MissingPlanUsageScope
            | SiwcError::InvalidIdToken(_)),
        ) => {
            let store_path = paths.store_file.clone();
            let _ = run_blocking("mark terminal reauth", move || {
                let mut latest = load_doc_sync(&store_path)?;
                // CAS: only clear if nobody else rotated/logged in while we refreshed.
                if latest
                    .session
                    .as_ref()
                    .is_some_and(|s| s.refresh_token == sent_rt)
                {
                    latest.session = None;
                    latest.terminal_reauth = true;
                    save_doc_sync(&store_path, &latest)?;
                }
                Ok(())
            })
            .await;
            drop(file_lock);
            Err(AuthTokenError::reauth_required(format!(
                "ChatGPT sign-in expired ({err}); run /providers or `merry auth login chatgpt`"
            )))
        }
        Err(err) => {
            drop(file_lock);
            Err(AuthTokenError::transient(err.to_string()))
        }
    }
}

impl BearerTokenProvider for ChatGptSiwcStore {
    fn bearer_token<'a>(&'a self, refresh: BearerTokenRefresh) -> BearerTokenFuture<'a> {
        Box::pin(async move { self.resolve_bearer_token(refresh).await })
    }
}

/// Active interactive ChatGPT sign-in session holding the single-login lock and loopback port.
pub struct ChatGptSiwcLoginSession {
    store: Arc<ChatGptSiwcStore>,
    xdg_paths: XdgPaths,
    options: ChatGptSiwcLoginOptions,
    discovery: OidcDiscovery,
    pending: PendingAuthorization,
    loopback: SiwcLoopbackServer,
    _login_lock: fs::File,
}

impl ChatGptSiwcLoginSession {
    pub async fn start(
        store: Arc<ChatGptSiwcStore>,
        xdg_paths: XdgPaths,
        options: ChatGptSiwcLoginOptions,
        cancel: &CancellationToken,
    ) -> Result<Self, SiwcStoreError> {
        let alias = ProviderAlias::new(&options.provider_alias)?;
        ManagedProviderStore::new(&xdg_paths)
            .validate_chatgpt_plan_target(&alias)
            .await?;

        let login_lock_path = store.paths.login_lock_file.clone();
        let login_lock = run_blocking("acquire login lock", move || {
            acquire_file_lock(&login_lock_path, true)
        })
        .await?;

        let paths = store.paths.clone();
        let reauth_flag = options.reauth;
        let expected_issuer = store.client.issuer().to_owned();
        let (host_id, reauth_hint) = run_blocking("prepare login state", move || {
            let _lock = acquire_file_lock(&paths.lock_file, false)?;
            let mut doc = load_doc_sync(&paths.store_file)?;
            if ensure_host_id_urn(&mut doc.host_id) {
                save_doc_sync(&paths.store_file, &doc)?;
            }
            let hint = doc
                .registration
                .as_ref()
                .filter(|reg| reg.issuer == expected_issuer)
                .map(|reg| ReauthHint {
                    client_id: Some(reg.client_id.clone()),
                    id_token_hint: reauth_flag
                        .then(|| doc.session.as_ref().map(|s| s.id_token.clone()))
                        .flatten(),
                    login_hint: reauth_flag.then(|| reg.email.clone()).flatten(),
                    prompt_consent: reauth_flag,
                });
            Ok((doc.host_id, hint))
        })
        .await?;

        let discovery = store.discover(cancel).await?;
        let loopback = SiwcLoopbackServer::bind().await?;
        let pending = store.client.begin_authorization(
            &discovery,
            &loopback.redirect_uri(),
            &host_id,
            reauth_hint,
        )?;

        Ok(Self {
            store,
            xdg_paths,
            options,
            discovery,
            pending,
            loopback,
            _login_lock: login_lock,
        })
    }

    #[must_use]
    pub fn authorize_url(&self) -> &str {
        &self.pending.authorize_url
    }

    #[must_use]
    pub fn redirect_uri(&self) -> &str {
        &self.pending.redirect_uri
    }

    #[must_use]
    pub const fn port(&self) -> u16 {
        self.loopback.port()
    }

    /// Waits for loopback or manual callback, exchanges tokens, persists credentials,
    /// discovers models (best-effort), and provisions `providers.toml`.
    pub async fn complete(
        self,
        mut manual_rx: Option<oneshot::Receiver<LoopbackCallbackParams>>,
        cancel: CancellationToken,
    ) -> Result<SiwcLoginOutcome, SiwcStoreError> {
        let cb = {
            let lb_cancel = cancel.child_token();
            let lb_fut = self.loopback.wait_for_callback(
                &self.pending.state,
                self.options.timeout,
                lb_cancel.clone(),
            );
            tokio::pin!(lb_fut);
            loop {
                tokio::select! {
                    res = &mut lb_fut => break res?,
                    manual = recv_optional(&mut manual_rx) => {
                        match manual {
                            Ok(params) => { lb_cancel.cancel(); break params; }
                            Err(_) => { manual_rx = None; }
                        }
                    }
                }
            }
        };

        let exchanged = self
            .store
            .client
            .exchange_code(&self.discovery, &self.pending, &cb, &cancel)
            .await?;
        self.store.commit_login(&exchanged).await?;

        let mut warnings = Vec::new();
        let alias = ProviderAlias::new(&self.options.provider_alias)?;

        // Best-effort post-login model discovery.
        let mut discovered_catalog = None;
        let token_provider: Arc<dyn BearerTokenProvider> = self.store.clone();
        let provider_cfg = OpenAiProviderConfig::chatgpt_plan(token_provider).and_then(|c| {
            match self.options.api_base_url.as_deref() {
                Some(url) => c.with_base_url(url),
                None => Ok(c),
            }
        });
        if let Ok(cfg) = provider_cfg
            && let Ok(provider) = OpenAiProvider::new(cfg)
        {
            let disc_cancel = cancel.child_token();
            match tokio::time::timeout(MODEL_DISCOVERY_TIMEOUT, provider.list_models(disc_cancel))
                .await
            {
                Ok(Ok(catalog)) => discovered_catalog = Some(catalog),
                Ok(Err(err)) => {
                    warnings.push(format!("signed in, but model discovery failed: {err}"))
                }
                Err(_) => warnings.push("signed in, but model discovery timed out".to_owned()),
            }
        }
        let first_model = discovered_catalog
            .as_ref()
            .and_then(|cat| cat.models().first().map(|e| e.id().clone()));

        let upsert = ManagedProviderStore::new(&self.xdg_paths)
            .upsert_chatgpt_plan(
                &alias,
                DEFAULT_CHATGPT_DISPLAY_NAME,
                first_model.as_ref(),
                None,
            )
            .await?;
        if upsert == UpsertChatGptPlanOutcome::ReadOnlyExisting {
            warnings
                .push("providers.toml is read-only; kept existing chatgpt-plan entry".to_owned());
        }

        if let Some(catalog) = discovered_catalog
            && let Ok(svc) = ProviderManagementService::new(self.xdg_paths.clone())
        {
            let _ = svc.save_model_cache(&alias, &catalog).await;
        }

        // Auto-activate as default provider when none is selected yet.
        let xdg = self.xdg_paths.clone();
        let loaded_cfg =
            run_blocking("load config", move || Ok(MerryConfig::load_optional(&xdg)?)).await?;
        let configured_default_model = loaded_cfg
            .as_ref()
            .and_then(|cfg| cfg.provider_profile(alias.as_str()).ok())
            .and_then(|p| p.default_model().cloned())
            .or(first_model);
        let has_config_default = loaded_cfg
            .as_ref()
            .and_then(|cfg| cfg.configured_default_provider().ok().flatten())
            .is_some();
        if !has_config_default {
            let prefs_store = TuiPreferencesStore::new(self.xdg_paths.tui_preferences_file());
            let mut prefs: TuiPreferences = prefs_store.load().await.unwrap_or_default();
            if prefs.provider.is_none() {
                prefs.provider = Some(alias.as_str().to_owned());
                if let Some(ref model) = configured_default_model {
                    let _ = prefs.set_model_for_provider(alias.as_str(), Some(model.as_str()));
                }
                let _ = prefs_store.save(&prefs).await;
            }
        }

        Ok(SiwcLoginOutcome {
            provider_alias: alias.as_str().to_owned(),
            client_id: exchanged.client_id,
            subject: exchanged.claims.subject,
            email: exchanged.claims.email,
            default_model: configured_default_model,
            warnings,
        })
    }
}

fn ensure_host_id_urn(host_id: &mut String) -> bool {
    let trimmed = host_id.trim();
    if trimmed.is_empty() {
        *host_id = format!("urn:uuid:{}", uuid::Uuid::new_v4());
        true
    } else if !trimmed.starts_with("urn:uuid:") {
        *host_id = format!("urn:uuid:{trimmed}");
        true
    } else {
        false
    }
}

async fn recv_optional(
    rx: &mut Option<oneshot::Receiver<LoopbackCallbackParams>>,
) -> Result<LoopbackCallbackParams, oneshot::error::RecvError> {
    match rx.as_mut() {
        Some(receiver) => receiver.await,
        None => std::future::pending().await,
    }
}

fn has_plan_scope(scopes: &[String]) -> bool {
    scopes.iter().any(|s| s == PLAN_USAGE_SCOPE)
}

fn usable_access_token(doc: &SiwcDoc, now: u64) -> Option<&str> {
    if doc.terminal_reauth || doc.registration.is_none() {
        return None;
    }
    let sess = doc.session.as_ref()?;
    if sess.expires_at_unix_secs > now.saturating_add(REFRESH_SKEW_SECS)
        && has_plan_scope(&sess.granted_scopes)
    {
        Some(&sess.access_token)
    } else {
        None
    }
}

fn acquire_file_lock(path: &Path, nonblocking: bool) -> Result<fs::File, SiwcStoreError> {
    let file =
        secret_file::open_private_lock_file_sync(path).map_err(|source| SiwcStoreError::Io {
            operation: "open lock file",
            path: path.to_path_buf(),
            source,
        })?;
    if nonblocking {
        file.try_lock().map_err(|err| match err {
            fs::TryLockError::WouldBlock => SiwcStoreError::LoginAlreadyInProgress,
            fs::TryLockError::Error(source) => SiwcStoreError::Io {
                operation: "acquire login lock",
                path: path.to_path_buf(),
                source,
            },
        })?;
    } else {
        file.lock().map_err(|source| SiwcStoreError::Io {
            operation: "acquire store lock",
            path: path.to_path_buf(),
            source,
        })?;
    }
    Ok(file)
}

fn load_doc_sync(path: &Path) -> Result<SiwcDoc, SiwcStoreError> {
    match fs::read(path) {
        Ok(bytes) => {
            let doc: SiwcDoc =
                serde_json::from_slice(&bytes).map_err(|source| SiwcStoreError::CorruptStore {
                    path: path.to_path_buf(),
                    reason: source.to_string(),
                })?;
            if doc.version != 1 {
                return Err(SiwcStoreError::UnsupportedVersion {
                    path: path.to_path_buf(),
                    actual: doc.version,
                    expected: 1,
                });
            }
            Ok(doc)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(SiwcDoc {
            version: 1,
            ..Default::default()
        }),
        Err(source) => Err(SiwcStoreError::Io {
            operation: "read",
            path: path.to_path_buf(),
            source,
        }),
    }
}

async fn load_doc_async(path: PathBuf) -> Result<SiwcDoc, SiwcStoreError> {
    run_blocking("read", move || load_doc_sync(&path)).await
}

fn save_doc_sync(path: &Path, doc: &SiwcDoc) -> Result<(), SiwcStoreError> {
    let mut doc = doc.clone();
    doc.version = 1;
    let bytes = serde_json::to_vec_pretty(&doc).map_err(|source| SiwcStoreError::CorruptStore {
        path: path.to_path_buf(),
        reason: source.to_string(),
    })?;
    secret_file::atomic_replace_private_file_sync(path, "chatgpt-siwc.json", &bytes).map_err(
        |source| SiwcStoreError::Io {
            operation: "write",
            path: path.to_path_buf(),
            source,
        },
    )
}

async fn run_blocking<T: Send + 'static>(
    operation: &'static str,
    f: impl FnOnce() -> Result<T, SiwcStoreError> + Send + 'static,
) -> Result<T, SiwcStoreError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|source| SiwcStoreError::TaskJoin { operation, source })?
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests;
