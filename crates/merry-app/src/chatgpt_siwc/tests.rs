use super::*;
use crate::testing::siwc_mock::MockSiwcIdp;
use merry::providers::siwc::{PLAN_USAGE_SCOPES, VerifiedIdTokenClaims};
use std::sync::atomic::Ordering;

fn temp_xdg() -> (tempfile::TempDir, XdgPaths) {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = XdgPaths::from_parts(
        dir.path().join("home"),
        Some(dir.path().join("config")),
        Some(dir.path().join("state")),
    )
    .with_data_home(dir.path().join("data"));
    (dir, paths)
}

fn expired_exchange(issuer: &str) -> TokenExchangeOutput {
    TokenExchangeOutput {
        client_id: "oaiapp_test123".to_owned(),
        access_token: "at_expired".to_owned(),
        refresh_token: "rt_initial".to_owned(),
        id_token: "id_initial".to_owned(),
        expires_at_unix_secs: 1,
        granted_scopes: PLAN_USAGE_SCOPES.iter().map(|s| (*s).to_owned()).collect(),
        claims: VerifiedIdTokenClaims {
            issuer: issuer.to_owned(),
            subject: "user_abc123".to_owned(),
            email: Some("alice@example.com".to_owned()),
            name: Some("Alice".to_owned()),
        },
    }
}

#[tokio::test]
async fn concurrent_refreshes_across_stores_serialize_to_single_idp_call() {
    let (_dir, paths) = temp_xdg();
    let idp = MockSiwcIdp::start().await;
    let cfg = SiwcClientConfig::new(
        &idp.issuer,
        DEFAULT_RESOURCE,
        SiwcClientMode::Dynamic {
            agent_name_hint: "merry".into(),
        },
    )
    .unwrap();
    let store_a = Arc::new(
        ChatGptSiwcStore::with_client_config(SiwcStorePaths::from_xdg_paths(&paths), cfg.clone())
            .unwrap(),
    );
    let store_b = Arc::new(
        ChatGptSiwcStore::with_client_config(SiwcStorePaths::from_xdg_paths(&paths), cfg).unwrap(),
    );
    store_a
        .commit_login(&expired_exchange(&idp.issuer))
        .await
        .unwrap();

    let (r1, r2, r3) = tokio::join!(
        store_a.bearer_token(BearerTokenRefresh::IfNeeded),
        store_a.bearer_token(BearerTokenRefresh::IfNeeded),
        store_b.bearer_token(BearerTokenRefresh::IfNeeded),
    );
    assert_eq!(r1.unwrap(), "at_rotated_1");
    assert_eq!(r2.unwrap(), "at_rotated_1");
    assert_eq!(r3.unwrap(), "at_rotated_1");
    assert_eq!(idp.refresh_hits.load(Ordering::SeqCst), 1);

    // AfterRejection with current token forces rotation; AfterRejection with already-stale token reuses rotated token.
    assert_eq!(
        store_a
            .bearer_token(BearerTokenRefresh::AfterRejection {
                rejected_token: "at_rotated_1".to_owned(),
            })
            .await
            .unwrap(),
        "at_rotated_2"
    );
    assert_eq!(
        store_b
            .bearer_token(BearerTokenRefresh::AfterRejection {
                rejected_token: "at_rotated_1".to_owned(),
            })
            .await
            .unwrap(),
        "at_rotated_2"
    );
    assert_eq!(idp.refresh_hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn invalid_grant_marks_reauth_required_and_corrupt_store_is_redacted() {
    let (_dir, paths) = temp_xdg();
    let idp = MockSiwcIdp::start().await;
    idp.fail_refresh_invalid_grant.store(true, Ordering::SeqCst);
    let cfg = SiwcClientConfig::new(
        &idp.issuer,
        DEFAULT_RESOURCE,
        SiwcClientMode::Dynamic {
            agent_name_hint: "merry".into(),
        },
    )
    .unwrap();
    let store =
        ChatGptSiwcStore::with_client_config(SiwcStorePaths::from_xdg_paths(&paths), cfg).unwrap();
    store
        .commit_login(&expired_exchange(&idp.issuer))
        .await
        .unwrap();

    let err = store
        .bearer_token(BearerTokenRefresh::IfNeeded)
        .await
        .expect_err("must fail");
    assert!(matches!(err, AuthTokenError::ReauthRequired { .. }));
    assert_eq!(
        store.status().await.unwrap().state,
        SiwcAuthState::ReauthRequired
    );

    // Logout --forget removes registration; revoke 500 surfaces warning without failing local clear.
    idp.fail_revoke.store(true, Ordering::SeqCst);
    store
        .commit_login(&expired_exchange(&idp.issuer))
        .await
        .unwrap();
    let out = store
        .logout(true, true, &CancellationToken::new())
        .await
        .unwrap();
    assert!(out.had_session && out.removed_registration && out.revocation_warning.is_some());
    assert_eq!(
        store.status().await.unwrap().state,
        SiwcAuthState::SignedOut
    );

    // Corrupt store never leaks raw secret bytes in errors.
    fs::write(paths.chatgpt_siwc_store_file(), "{SECRET_SHOULD_NOT_APPEAR").unwrap();
    let corrupt = store.status().await.expect_err("corrupt").to_string();
    assert!(!corrupt.contains("SECRET_SHOULD_NOT_APPEAR"), "{corrupt}");
}

#[tokio::test]
async fn login_session_manual_callback_survives_eof_and_enforces_single_lock() {
    let (_dir, paths) = temp_xdg();
    let idp = MockSiwcIdp::start().await;
    let cfg = SiwcClientConfig::new(
        &idp.issuer,
        DEFAULT_RESOURCE,
        SiwcClientMode::Dynamic {
            agent_name_hint: "merry".into(),
        },
    )
    .unwrap();
    let store = Arc::new(
        ChatGptSiwcStore::with_client_config(SiwcStorePaths::from_xdg_paths(&paths), cfg).unwrap(),
    );
    let cancel = CancellationToken::new();
    let opts = ChatGptSiwcLoginOptions {
        api_base_url: Some(format!("{}/v1", idp.issuer)),
        ..Default::default()
    };
    let session =
        ChatGptSiwcLoginSession::start(Arc::clone(&store), paths.clone(), opts.clone(), &cancel)
            .await
            .expect("start login");

    // Concurrent login attempt is rejected while lock is held.
    assert!(matches!(
        ChatGptSiwcLoginSession::start(Arc::clone(&store), paths.clone(), opts, &cancel).await,
        Err(SiwcStoreError::LoginAlreadyInProgress)
    ));

    assert!(
        session
            .authorize_url()
            .contains("ext_agent_host_id=urn%3Auuid%3A"),
        "expected urn:uuid host_id in {}",
        session.authorize_url()
    );
    idp.set_nonce_from_authorize_url(session.authorize_url());
    let state = MockSiwcIdp::state_from_authorize_url(session.authorize_url());
    let cb_url = format!(
        "{}?code=code_123&state={state}&client_id=oaiapp_test123",
        session.redirect_uri()
    );
    let parsed = parse_manual_callback_url(&cb_url, session.redirect_uri()).unwrap();

    let (tx, rx) = oneshot::channel();
    assert!(tx.send(parsed).is_ok());
    let outcome = session.complete(Some(rx), cancel).await.expect("complete");
    assert_eq!(outcome.provider_alias, "chatgpt");
    assert_eq!(
        outcome.default_model.as_ref().map(ModelName::as_str),
        Some("gpt-5.4")
    );
    assert_eq!(store.status().await.unwrap().state, SiwcAuthState::SignedIn);

    // Persisted providers.toml and preferences synced.
    let loaded = MerryConfig::load_optional(&paths).unwrap().expect("config");
    assert_eq!(
        loaded.provider_profile("chatgpt").unwrap().kind(),
        crate::config::ConfiguredProviderKind::ChatGptPlan
    );

    // Non-reauth re-login with same issuer reuses client_id without id_token_hint/login_hint/prompt.
    let relogin = ChatGptSiwcLoginSession::start(
        Arc::clone(&store),
        paths.clone(),
        ChatGptSiwcLoginOptions::default(),
        &CancellationToken::new(),
    )
    .await
    .expect("relogin");
    let relogin_url = relogin.authorize_url().to_owned();
    assert!(
        relogin_url.contains("client_id=oaiapp_test123"),
        "{relogin_url}"
    );
    assert!(!relogin_url.contains("id_token_hint="), "{relogin_url}");
    assert!(!relogin_url.contains("login_hint="), "{relogin_url}");
    assert!(!relogin_url.contains("prompt=consent"), "{relogin_url}");
    drop(relogin);

    // Explicit --reauth with same issuer includes id_token_hint, login_hint, and prompt=consent.
    let reauth = ChatGptSiwcLoginSession::start(
        Arc::clone(&store),
        paths.clone(),
        ChatGptSiwcLoginOptions {
            reauth: true,
            ..Default::default()
        },
        &CancellationToken::new(),
    )
    .await
    .expect("reauth");
    let reauth_url = reauth.authorize_url().to_owned();
    assert!(
        reauth_url.contains("client_id=oaiapp_test123"),
        "{reauth_url}"
    );
    assert!(reauth_url.contains("id_token_hint="), "{reauth_url}");
    assert!(
        reauth_url.contains("login_hint=alice%40example.com"),
        "{reauth_url}"
    );
    assert!(reauth_url.contains("prompt=consent"), "{reauth_url}");
    drop(reauth);

    // Different issuer must NOT reuse previous issuer's client_id or hints.
    let other_idp = MockSiwcIdp::start().await;
    let other_cfg = SiwcClientConfig::new(
        &other_idp.issuer,
        DEFAULT_RESOURCE,
        SiwcClientMode::Dynamic {
            agent_name_hint: "merry".into(),
        },
    )
    .unwrap();
    let other_store = Arc::new(
        ChatGptSiwcStore::with_client_config(SiwcStorePaths::from_xdg_paths(&paths), other_cfg)
            .unwrap(),
    );
    let other_session = ChatGptSiwcLoginSession::start(
        other_store,
        paths.clone(),
        ChatGptSiwcLoginOptions {
            reauth: true,
            ..Default::default()
        },
        &CancellationToken::new(),
    )
    .await
    .expect("other issuer login");
    let other_url = other_session.authorize_url().to_owned();
    assert!(
        other_url.contains("client_id=dynamic_agent_client"),
        "{other_url}"
    );
    assert!(!other_url.contains("oaiapp_test123"), "{other_url}");
    assert!(!other_url.contains("id_token_hint="), "{other_url}");
}

#[tokio::test]
async fn dropped_caller_still_persists_rotated_refresh_token() {
    let (_dir, paths) = temp_xdg();
    let idp = MockSiwcIdp::start().await;
    let cfg = SiwcClientConfig::new(
        &idp.issuer,
        DEFAULT_RESOURCE,
        SiwcClientMode::Dynamic {
            agent_name_hint: "merry".into(),
        },
    )
    .unwrap();
    let store = Arc::new(
        ChatGptSiwcStore::with_client_config(SiwcStorePaths::from_xdg_paths(&paths), cfg).unwrap(),
    );
    store
        .commit_login(&expired_exchange(&idp.issuer))
        .await
        .unwrap();

    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    *idp.refresh_gate.lock().unwrap() = Some((entered_tx, release_rx));

    let store_bg = Arc::clone(&store);
    let caller =
        tokio::spawn(async move { store_bg.bearer_token(BearerTokenRefresh::IfNeeded).await });
    entered_rx.await.expect("refresh reached mock IDP");

    // Cancel/drop the caller while refresh HTTP call is in flight, then release IDP response.
    caller.abort();
    let _ = caller.await;
    let _ = release_tx.send(());

    // Subsequent caller must observe the rotated token persisted to disk without a second IDP call.
    let token = store
        .bearer_token(BearerTokenRefresh::IfNeeded)
        .await
        .expect("persisted rotated token");
    assert_eq!(token, "at_rotated_1");
    assert_eq!(idp.refresh_hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn corrupt_and_unsupported_siwc_store_errors_include_file_path() {
    let (_tmp, paths) = temp_xdg();
    let store_paths = SiwcStorePaths::from_xdg_paths(&paths);
    let store_file = store_paths.store_file.clone();
    tokio::fs::create_dir_all(store_file.parent().expect("store parent"))
        .await
        .unwrap();
    let store = ChatGptSiwcStore::new(store_paths).unwrap();

    tokio::fs::write(&store_file, b"{not valid json")
        .await
        .unwrap();
    let corrupt = store.status().await.expect_err("corrupt store must fail");
    assert!(matches!(
        &corrupt,
        SiwcStoreError::CorruptStore { path, .. } if path == &store_file
    ));
    assert!(
        corrupt
            .to_string()
            .contains(&store_file.display().to_string())
    );

    tokio::fs::write(&store_file, br#"{"version":99,"host_id":"h"}"#)
        .await
        .unwrap();
    let unsupported = store
        .status()
        .await
        .expect_err("unsupported version must fail");
    assert!(matches!(
        &unsupported,
        SiwcStoreError::UnsupportedVersion {
            path,
            actual: 99,
            expected: 1,
        } if path == &store_file
    ));
    let rendered = unsupported.to_string();
    assert!(
        rendered.contains(&store_file.display().to_string()) && rendered.contains("99"),
        "expected path and version in SIWC error: {rendered}"
    );
}
