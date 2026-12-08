//! Shared 7-step Sign in with ChatGPT (SIWC) login coordinator reused by both
//! `merry-cli` (`merry auth login chatgpt`) and `merry-tui` (Provider Workbench).

use crate::{
    chatgpt_siwc_store::{ChatGptSiwcStore, SiwcCommitOutcome, SiwcLoginLockGuard, SiwcStoreError},
    config::{
        ManagedProviderStore, MerryConfig, ProviderAlias, UpsertChatGptPlanOutcome, XdgPaths,
    },
    preferences::TuiPreferencesStore,
    provider_management::ProviderManagementService,
};
pub use merry::providers::siwc::{LoopbackCallbackParams, parse_manual_callback_url};
use merry::providers::{
    ModelCatalog, ModelCatalogProvider, ModelName, OpenAiProvider, OpenAiProviderConfig,
    siwc::{OidcDiscovery, PendingAuthorization, SiwcError, SiwcLoopbackServer},
};
use std::{sync::Arc, time::Duration};
use thiserror::Error;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

/// Default maximum time to wait for the browser loopback callback.
pub const DEFAULT_SIWC_LOGIN_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Best-effort timeout for post-login `GET /v1/models` discovery.
pub const POST_LOGIN_MODEL_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);
/// Default managed provider alias created/updated for ChatGPT plan auth.
pub const DEFAULT_CHATGPT_PROVIDER_ALIAS: &str = "chatgpt";
/// Default managed provider display name for ChatGPT plan auth.
pub const DEFAULT_CHATGPT_PROVIDER_DISPLAY_NAME: &str = "ChatGPT";

/// Options controlling a [`ChatGptSiwcLoginSession`].
#[derive(Debug, Clone, Default)]
pub struct ChatGptSiwcLoginOptions {
    /// When `true`, sends `prompt=consent` + stored `login_hint`/`id_token_hint`.
    pub reauth: bool,
    /// Optional provider alias override (defaults to `"chatgpt"`).
    pub alias: Option<String>,
    /// Optional Responses API base URL override (defaults to `https://api.openai.com/v1`).
    pub api_base_url: Option<String>,
}

/// Errors produced by [`ChatGptSiwcLoginSession`].
#[derive(Debug, Error)]
pub enum SiwcLoginError {
    #[error(transparent)]
    Store(#[from] SiwcStoreError),
    #[error(transparent)]
    OAuth(#[from] SiwcError),
    #[error("{0}")]
    Provisioning(String),
}

impl SiwcLoginError {
    /// Returns `true` when sign-in was cancelled via the cancellation token.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::OAuth(SiwcError::Cancelled))
    }
}

/// Redacted result returned once a [`ChatGptSiwcLoginSession`] succeeds.
#[derive(Debug, Clone)]
pub struct SiwcLoginOutcome {
    pub alias: String,
    pub commit: SiwcCommitOutcome,
    pub discovered_catalog: Option<ModelCatalog>,
    pub default_model: Option<String>,
    pub providers_toml_read_only: bool,
    pub activated_default_provider: bool,
    pub warnings: Vec<String>,
}

/// Active interactive Sign in with ChatGPT session holding the single-login
/// lock, loopback callback server, discovery metadata, and PKCE state.
pub struct ChatGptSiwcLoginSession {
    _login_lock: SiwcLoginLockGuard,
    paths: XdgPaths,
    store: Arc<ChatGptSiwcStore>,
    discovery: OidcDiscovery,
    pending: PendingAuthorization,
    loopback: SiwcLoopbackServer,
    options: ChatGptSiwcLoginOptions,
}

impl ChatGptSiwcLoginSession {
    /// Runs steps 1–4 of the SIWC login flow:
    /// 1. Acquire non-blocking `chatgpt-siwc.login.lock`;
    /// 2. Ensure stable device `chatgpt-siwc-host-id`;
    /// 3. Bind IPv4 loopback server (`127.0.0.1:1455` fallback `:0`);
    /// 4. Run OIDC discovery and build the PKCE S256 authorization URL.
    pub async fn start(
        paths: XdgPaths,
        store: Arc<ChatGptSiwcStore>,
        options: ChatGptSiwcLoginOptions,
        cancel: &CancellationToken,
    ) -> Result<Self, SiwcLoginError> {
        let alias_str = options
            .alias
            .as_deref()
            .unwrap_or(DEFAULT_CHATGPT_PROVIDER_ALIAS);
        let alias = ProviderAlias::new(alias_str)
            .map_err(|error| SiwcLoginError::Provisioning(error.to_string()))?;
        ManagedProviderStore::new(&paths)
            .validate_chatgpt_plan_target(&alias)
            .await
            .map_err(|error| SiwcLoginError::Provisioning(error.to_string()))?;

        let login_lock = store.acquire_login_lock().await?;
        let host_id = store.ensure_host_id().await?;
        let loopback = SiwcLoopbackServer::bind().await?;
        let discovery = store.discover_for_configured_issuer(cancel).await?;
        let reauth_hint = store.existing_reauth_hint(options.reauth).await?;
        let pending = store.oauth_client().begin_authorization(
            &discovery,
            &loopback.redirect_uri(),
            &host_id,
            reauth_hint,
        )?;
        Ok(Self {
            _login_lock: login_lock,
            paths,
            store,
            discovery,
            pending,
            loopback,
            options,
        })
    }

    /// Returns the full browser authorization URL to open or display.
    #[must_use]
    pub fn authorize_url(&self) -> &str {
        self.pending.authorize_url()
    }

    /// Returns the bound loopback `redirect_uri`.
    #[must_use]
    pub fn redirect_uri(&self) -> &str {
        self.pending.redirect_uri()
    }

    /// Returns the bound loopback TCP port.
    #[must_use]
    pub const fn port(&self) -> u16 {
        self.loopback.port()
    }

    /// Parses and validates a manually pasted callback URL against this session's
    /// bound `redirect_uri`.
    pub fn parse_manual_callback(
        &self,
        input: &str,
    ) -> Result<LoopbackCallbackParams, SiwcLoginError> {
        parse_manual_callback_url(input, self.pending.redirect_uri()).map_err(Into::into)
    }

    /// Completes steps 5–7 of the SIWC login flow by racing the loopback server
    /// against an optional manual-callback receiver and `cancel`:
    /// 5. Validate callback (`state` first) + exchange code + RS256 JWKS verify;
    /// 6. Commit session atomically to `chatgpt-siwc.json`;
    /// 7. Best-effort 10s `GET /v1/models` discovery (and provider provisioning).
    pub async fn complete(
        self,
        timeout: Duration,
        manual_rx: Option<oneshot::Receiver<LoopbackCallbackParams>>,
        cancel: CancellationToken,
    ) -> Result<SiwcLoginOutcome, SiwcLoginError> {
        let loopback_cancel = cancel.child_token();
        let loopback_fut =
            self.loopback
                .wait_for_callback(self.pending.state(), timeout, loopback_cancel.clone());

        let callback_params = match manual_rx {
            Some(manual_rx) => {
                tokio::pin!(loopback_fut);
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        loopback_cancel.cancel();
                        return Err(SiwcError::Cancelled.into());
                    }
                    manual = manual_rx => {
                        match manual {
                            Ok(params) => {
                                loopback_cancel.cancel();
                                params
                            }
                            Err(_) => {
                                // Manual channel dropped (e.g. stdin EOF); keep waiting
                                // solely on loopback + cancellation without aborting loopback.
                                tokio::select! {
                                    biased;
                                    () = cancel.cancelled() => {
                                        loopback_cancel.cancel();
                                        return Err(SiwcError::Cancelled.into());
                                    }
                                    res = &mut loopback_fut => res?,
                                }
                            }
                        }
                    }
                    res = &mut loopback_fut => res?,
                }
            }
            None => loopback_fut.await?,
        };

        // Step 5: Validate callback + exchange code + RS256 JWKS verification.
        let validated = self
            .store
            .oauth_client()
            .validate_callback(&self.pending, &callback_params)?;
        let exchanged = self
            .store
            .oauth_client()
            .exchange_code(&self.discovery, &self.pending, &validated, &cancel)
            .await?;

        // Step 6: Commit session atomically to `chatgpt-siwc.json`.
        let commit = self.store.commit_login(&exchanged).await?;

        // Step 7: When plan usage scope was granted, run best-effort 10s `GET /v1/models`,
        // upsert `[providers.chatgpt]`, persist ordered model cache, and auto-activate if no
        // provider is active. When only identity scopes were granted (e.g. ChatGPT Free or
        // declined plan usage), retain the verified sign-in without enabling inference.
        let alias_str = self
            .options
            .alias
            .clone()
            .unwrap_or_else(|| DEFAULT_CHATGPT_PROVIDER_ALIAS.to_owned());
        let alias = ProviderAlias::new(&alias_str)
            .map_err(|error| SiwcLoginError::Provisioning(error.to_string()))?;
        let mut warnings = Vec::new();
        if !commit.has_plan_usage_scope {
            warnings.push(
                "ChatGPT sign-in succeeded, but plan usage scope (`chatgpt.tokens.use.direct`) \
                 was not granted (requires an eligible ChatGPT Plus/Pro/Team plan); \
                 inference cannot use this ChatGPT plan."
                    .to_owned(),
            );
            return Ok(SiwcLoginOutcome {
                alias: alias.as_str().to_owned(),
                commit,
                discovered_catalog: None,
                default_model: None,
                providers_toml_read_only: false,
                activated_default_provider: false,
                warnings,
            });
        }
        let discovered_catalog = best_effort_discover_models(
            &self.store,
            alias.as_str(),
            self.options.api_base_url.as_deref(),
            &cancel,
        )
        .await
        .unwrap_or_else(|warning| {
            warnings.push(warning);
            None
        });
        let first_model: Option<ModelName> = discovered_catalog
            .as_ref()
            .and_then(|catalog| catalog.models().first())
            .map(|entry| entry.id().clone());

        let managed_store = ManagedProviderStore::new(&self.paths);
        let upsert_outcome = managed_store
            .upsert_chatgpt_plan(
                &alias,
                DEFAULT_CHATGPT_PROVIDER_DISPLAY_NAME,
                first_model.as_ref(),
                None,
                None,
            )
            .await
            .map_err(|error| SiwcLoginError::Provisioning(error.to_string()))?;
        let providers_toml_read_only = upsert_outcome == UpsertChatGptPlanOutcome::ReadOnlyExisting;
        if providers_toml_read_only {
            warnings.push(format!(
                "{} is read-only; kept existing [providers.{}] entry",
                self.paths.managed_providers_file().display(),
                alias.as_str()
            ));
        }

        if let Some(ref catalog) = discovered_catalog {
            match ProviderManagementService::new(self.paths.clone()) {
                Ok(service) => {
                    if let Err(error) = service.save_model_cache(&alias, catalog).await {
                        warnings.push(format!("failed to save ChatGPT model cache: {error}"));
                    }
                }
                Err(error) => {
                    warnings.push(format!("failed to initialize model cache store: {error}"));
                }
            }
        }

        let paths_for_config = self.paths.clone();
        let loaded_config = tokio::task::spawn_blocking(move || {
            MerryConfig::load_optional(&paths_for_config).ok().flatten()
        })
        .await
        .ok()
        .flatten();

        let profile_default_model = loaded_config
            .as_ref()
            .and_then(|cfg| cfg.provider_profile(alias.as_str()).ok())
            .and_then(|profile| profile.default_model().cloned());
        let effective_default_model = profile_default_model
            .clone()
            .or_else(|| first_model.clone());

        let mut activated_default_provider = false;
        let has_config_default = loaded_config
            .as_ref()
            .and_then(|cfg| cfg.configured_default_provider().ok())
            .flatten()
            .is_some();
        let prefs_store = TuiPreferencesStore::new(self.paths.tui_preferences_file());
        if let Ok(mut prefs) = prefs_store.load_with_default_provider(None).await {
            let mut prefs_dirty = false;
            if prefs.provider.is_none() && !has_config_default {
                prefs.provider = Some(alias.as_str().to_owned());
                activated_default_provider = true;
                prefs_dirty = true;
            }
            if providers_toml_read_only
                && prefs.model_for_provider(alias.as_str()).is_none()
                && profile_default_model.is_none()
                && let Some(ref model) = first_model
                && prefs
                    .set_model_for_provider(alias.as_str(), Some(model.as_str()))
                    .is_ok()
            {
                prefs_dirty = true;
            }
            if prefs_dirty && let Err(error) = prefs_store.save(&prefs).await {
                warnings.push(format!(
                    "could not persist default ChatGPT provider preference: {error}"
                ));
                activated_default_provider = false;
            }
        }

        Ok(SiwcLoginOutcome {
            alias: alias.as_str().to_owned(),
            commit,
            discovered_catalog,
            default_model: effective_default_model.map(|m| m.as_str().to_owned()),
            providers_toml_read_only,
            activated_default_provider,
            warnings,
        })
    }
}

async fn best_effort_discover_models(
    store: &Arc<ChatGptSiwcStore>,
    alias: &str,
    api_base_url: Option<&str>,
    parent_cancel: &CancellationToken,
) -> Result<Option<ModelCatalog>, String> {
    let mut cfg = OpenAiProviderConfig::chatgpt_plan(Arc::clone(store) as _)
        .map_err(|error| format!("could not initialize ChatGPT model discovery: {error}"))?
        .with_provider_name(alias)
        .map_err(|error| format!("invalid provider alias for model discovery: {error}"))?;
    if let Some(base_url) = api_base_url {
        cfg = cfg
            .with_base_url(base_url)
            .map_err(|error| format!("invalid base_url for model discovery: {error}"))?;
    }
    let provider = OpenAiProvider::new(cfg)
        .map_err(|error| format!("could not construct ChatGPT provider for discovery: {error}"))?;
    let cancel = parent_cancel.child_token();
    match tokio::time::timeout(
        POST_LOGIN_MODEL_DISCOVERY_TIMEOUT,
        provider.list_models(cancel.clone()),
    )
    .await
    {
        Ok(Ok(catalog)) => Ok(Some(catalog)),
        Ok(Err(error)) => Err(format!(
            "ChatGPT sign-in succeeded, but fetching models failed ({error}); pass `--model` or pick a model in `/providers`"
        )),
        Err(_) => {
            cancel.cancel();
            Err("ChatGPT sign-in succeeded, but fetching models timed out after 10s; pass `--model` or pick a model in `/providers`".to_owned())
        }
    }
}
