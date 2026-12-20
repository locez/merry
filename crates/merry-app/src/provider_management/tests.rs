use super::{ProviderDiscoveryDraft, ProviderDraft, ProviderManagementService};
use crate::config::{ConfiguredProviderKind, ProviderAlias, XdgPaths};
use merry::providers::OpenAiProtocol;
use merry::providers::ReasoningEffort;
use merry::providers::{
    ModelCatalog, ModelCatalogEntry, ModelCatalogError, ModelCatalogFuture, ModelCatalogProvider,
    ModelName,
};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[test]
fn provider_draft_debug_redacts_credentials() {
    let draft = ProviderDraft::new(
        "OpenCode",
        ProviderAlias::new("opencode").expect("valid alias"),
        ConfiguredProviderKind::OpenAiCompatible,
        Some(OpenAiProtocol::ChatCompletions),
        "https://opencode.example.test/v1",
        "sk-super-secret",
        ModelName::new("deepseek-v4-pro").expect("valid model"),
    )
    .expect("valid draft");

    let debug = format!("{draft:?}");
    assert!(debug.contains("<redacted>"));
    assert!(!debug.contains("sk-super-secret"));
}

#[test]
fn provider_draft_creation_requires_credentials_but_updates_can_retain_them() {
    let alias = ProviderAlias::new("opencode").expect("valid alias");
    let model = ModelName::new("model-a").expect("valid model");
    for secret in ["", " ", " secret", "secret\n"] {
        assert!(
            ProviderDraft::new(
                "OpenCode",
                alias.clone(),
                ConfiguredProviderKind::OpenAiCompatible,
                Some(OpenAiProtocol::Responses),
                "https://provider.example.test/v1",
                secret,
                model.clone(),
            )
            .is_err()
        );
    }
    let update = ProviderDraft::for_update(
        "OpenCode",
        alias,
        ConfiguredProviderKind::OpenAiCompatible,
        Some(OpenAiProtocol::Responses),
        "https://provider.example.test/v1",
        None,
        model,
    )
    .expect("updates may retain an existing credential");
    assert!(format!("{update:?}").contains("<unchanged>"));
}

#[test]
fn provider_discovery_draft_requires_new_credentials_and_redacts_them() {
    let alias = ProviderAlias::new("opencode").expect("valid alias");
    let missing = ProviderDiscoveryDraft::new(
        alias.clone(),
        None,
        ConfiguredProviderKind::OpenAiCompatible,
        Some(OpenAiProtocol::ChatCompletions),
        "https://opencode.example.test/v1",
        None,
    )
    .expect_err("new providers need credentials for discovery");
    assert!(missing.to_string().contains("enter an API key"));

    let draft = ProviderDiscoveryDraft::new(
        alias,
        None,
        ConfiguredProviderKind::OpenAiCompatible,
        Some(OpenAiProtocol::ChatCompletions),
        "https://opencode.example.test/v1",
        Some("sk-super-secret"),
    )
    .expect("valid discovery draft");
    let debug = format!("{draft:?}");
    assert!(debug.contains("<redacted>"));
    assert!(!debug.contains("sk-super-secret"));
}

#[test]
fn provider_discovery_draft_allows_retained_credentials_when_editing() {
    let draft = ProviderDiscoveryDraft::new(
        ProviderAlias::new("opencode").expect("valid alias"),
        Some(ProviderAlias::new("opencode").expect("valid original alias")),
        ConfiguredProviderKind::OpenAiCompatible,
        Some(OpenAiProtocol::Responses),
        "https://opencode.example.test/v1",
        None,
    )
    .expect("editing may retain the stored credential");

    assert!(format!("{draft:?}").contains("<retained>"));
}

#[tokio::test]
async fn provider_discovery_resolves_the_managed_credential_for_edits() {
    let (_temp, paths) = test_paths();
    let mut service = ProviderManagementService::new(paths).expect("service");
    let alias = ProviderAlias::new("opencode").expect("valid alias");
    service
        .save_provider(
            ProviderDraft::new(
                "OpenCode",
                alias.clone(),
                ConfiguredProviderKind::OpenAiCompatible,
                Some(OpenAiProtocol::ChatCompletions),
                "https://opencode.example.test/v1",
                "sk-retained-secret",
                ModelName::new("model-a").expect("valid model"),
            )
            .expect("valid provider"),
        )
        .await
        .expect("save provider");

    let credential = service
        .resolve_retained_api_key(&alias)
        .expect("retained credential");

    assert_eq!(credential, "sk-retained-secret");
}

#[tokio::test]
async fn add_provider_does_not_overwrite_existing_managed_alias() {
    let (_temp, paths) = test_paths();
    let mut service = ProviderManagementService::new(paths.clone()).expect("service");
    service
        .save_provider(
            ProviderDraft::new(
                "OpenCode Original",
                ProviderAlias::new("opencode").expect("alias"),
                ConfiguredProviderKind::OpenAiCompatible,
                Some(OpenAiProtocol::ChatCompletions),
                "https://first.example.test/v1",
                "sk-first",
                ModelName::new("model-a").expect("model"),
            )
            .expect("draft"),
        )
        .await
        .expect("first provider save");

    let error = service
        .save_provider(
            ProviderDraft::new(
                "OpenCode Replacement",
                ProviderAlias::new("opencode").expect("alias"),
                ConfiguredProviderKind::OpenAiCompatible,
                Some(OpenAiProtocol::Responses),
                "https://second.example.test/v1",
                "sk-second",
                ModelName::new("model-b").expect("model"),
            )
            .expect("draft"),
        )
        .await
        .expect_err("add must not overwrite an existing managed alias");

    assert!(error.to_string().contains("already exists"));
    assert_eq!(secret_file_count(&paths).await, 1);
    assert_eq!(
        service
            .profiles()
            .expect("profiles")
            .into_iter()
            .next()
            .expect("profile")
            .display_name(),
        "OpenCode Original"
    );
}

#[tokio::test]
async fn deletes_only_managed_provider_and_removes_its_secret() {
    let (_temp, paths) = test_paths();
    let mut service = ProviderManagementService::new(paths.clone()).expect("service");
    service
        .save_provider(
            ProviderDraft::new(
                "OpenCode",
                ProviderAlias::new("opencode").expect("alias"),
                ConfiguredProviderKind::OpenAiCompatible,
                Some(OpenAiProtocol::ChatCompletions),
                "https://opencode.example.test/v1",
                "sk-managed",
                ModelName::new("model-a").expect("model"),
            )
            .expect("draft"),
        )
        .await
        .expect("provider save");
    assert_eq!(secret_file_count(&paths).await, 1);

    service
        .delete_provider(&ProviderAlias::new("opencode").expect("alias"))
        .await
        .expect("managed provider delete");

    assert!(service.profiles().expect("profiles").is_empty());
    assert_eq!(secret_file_count(&paths).await, 0);
}

#[tokio::test]
async fn edits_managed_provider_and_retains_api_key_when_blank() {
    let (_temp, paths) = test_paths();
    let mut service = ProviderManagementService::new(paths.clone()).expect("service");
    let alias = ProviderAlias::new("opencode").expect("alias");
    service
        .save_provider(
            ProviderDraft::new(
                "OpenCode",
                alias.clone(),
                ConfiguredProviderKind::OpenAiCompatible,
                Some(OpenAiProtocol::ChatCompletions),
                "https://old.example.test/v1",
                "sk-retained",
                ModelName::new("model-a").expect("model"),
            )
            .expect("draft")
            .with_reasoning_effort(Some(ReasoningEffort::new("medium").expect("valid effort"))),
        )
        .await
        .expect("provider save");

    let editable = service.editable_provider(&alias).expect("editable profile");
    assert_eq!(editable.display_name, "OpenCode");
    assert_eq!(editable.protocol, Some(OpenAiProtocol::ChatCompletions));
    assert_eq!(
        editable
            .reasoning_effort
            .as_ref()
            .map(ReasoningEffort::as_str),
        Some("medium")
    );
    service
        .update_provider(
            &alias,
            ProviderDraft::for_update(
                "OpenCode Edited",
                alias.clone(),
                ConfiguredProviderKind::OpenAiCompatible,
                Some(OpenAiProtocol::Responses),
                "https://new.example.test/v1",
                None,
                ModelName::new("model-b").expect("model"),
            )
            .expect("update draft")
            .with_reasoning_effort_text("max ultra")
            .expect("valid custom effort"),
        )
        .await
        .expect("provider update");

    let updated = service.editable_provider(&alias).expect("updated profile");
    assert_eq!(updated.display_name, "OpenCode Edited");
    assert_eq!(updated.protocol, Some(OpenAiProtocol::Responses));
    assert_eq!(updated.base_url, "https://new.example.test/v1");
    assert_eq!(
        updated.default_model.as_ref().map(ModelName::as_str),
        Some("model-b")
    );
    assert_eq!(
        updated
            .reasoning_effort
            .as_ref()
            .map(ReasoningEffort::as_str),
        Some("max ultra")
    );
    assert_eq!(secret_file_count(&paths).await, 1);
    let mut secrets = tokio::fs::read_dir(paths.managed_secrets_dir())
        .await
        .expect("secret directory");
    let secret_path = secrets
        .next_entry()
        .await
        .expect("secret entry")
        .expect("secret file")
        .path();
    assert_eq!(
        tokio::fs::read_to_string(secret_path)
            .await
            .expect("secret contents")
            .trim(),
        "sk-retained"
    );
}

#[tokio::test]
async fn model_cache_is_available_before_refresh_and_survives_failure() {
    let (_temp, paths) = test_paths();
    let service = ProviderManagementService::new(paths).expect("service");
    let alias = ProviderAlias::new("opencode").expect("alias");
    let cached = catalog(&["cached-model"]);
    service
        .save_model_cache(&alias, &cached)
        .await
        .expect("cache save");

    assert_eq!(
        service
            .load_model_cache(&alias)
            .await
            .expect("cache load")
            .expect("cache exists")
            .models()[0]
            .id()
            .as_str(),
        "cached-model"
    );
    let failing: Arc<dyn ModelCatalogProvider> = Arc::new(ScriptedCatalog::Failure);
    service
        .discover_and_cache_with(&alias, failing, CancellationToken::new())
        .await
        .expect_err("refresh should fail");
    assert_eq!(
        service
            .load_model_cache(&alias)
            .await
            .expect("cache load")
            .expect("old cache remains")
            .models()[0]
            .id()
            .as_str(),
        "cached-model"
    );
}

#[tokio::test]
async fn successful_refresh_replaces_cache_and_cancelled_refresh_does_not() {
    let (_temp, paths) = test_paths();
    let service = ProviderManagementService::new(paths).expect("service");
    let alias = ProviderAlias::new("opencode").expect("alias");
    service
        .save_model_cache(&alias, &catalog(&["old-model"]))
        .await
        .expect("old cache");
    let success: Arc<dyn ModelCatalogProvider> =
        Arc::new(ScriptedCatalog::Success(catalog(&["new-model"])));
    service
        .discover_and_cache_with(&alias, success, CancellationToken::new())
        .await
        .expect("refresh succeeds");
    assert_eq!(
        service
            .load_model_cache(&alias)
            .await
            .expect("cache load")
            .expect("cache exists")
            .models()[0]
            .id()
            .as_str(),
        "new-model"
    );

    let token = CancellationToken::new();
    token.cancel();
    let cancelled: Arc<dyn ModelCatalogProvider> = Arc::new(ScriptedCatalog::Cancelled);
    service
        .discover_and_cache_with(&alias, cancelled, token)
        .await
        .expect_err("cancelled refresh");
    assert_eq!(
        service
            .load_model_cache(&alias)
            .await
            .expect("cache load")
            .expect("cache remains")
            .models()[0]
            .id()
            .as_str(),
        "new-model"
    );
}

#[tokio::test]
async fn update_provider_preserves_service_tier_optional_fields_and_copies_retained_key() {
    let (_temp, paths) = test_paths();
    let mut service = ProviderManagementService::new(paths.clone()).expect("service");
    let alias = ProviderAlias::new("gateway").expect("alias");

    let initial = ProviderDraft::new(
        "Gateway",
        alias.clone(),
        ConfiguredProviderKind::OpenAiCompatible,
        Some(OpenAiProtocol::Responses),
        "https://gateway.example.test/v1",
        "sk-super-secret-value",
        ModelName::new("gpt-5").expect("model"),
    )
    .expect("valid draft")
    .with_tier(Some("ultrafast"))
    .expect("valid service tier");
    service
        .save_provider(initial)
        .await
        .expect("save should succeed");

    assert_eq!(
        service
            .copy_retained_api_key(&alias)
            .expect("retained api key should resolve"),
        "sk-super-secret-value"
    );

    // Inject optional Anthropic fields into providers.toml to verify update preserves them.
    let providers_path = paths.managed_providers_file();
    let mut toml_text = tokio::fs::read_to_string(&providers_path)
        .await
        .expect("providers.toml");
    toml_text.push_str("api_version = \"2023-06-01\"\ndefault_max_output_tokens = 8192\n");
    tokio::fs::write(&providers_path, toml_text)
        .await
        .expect("write providers.toml");

    let updated = ProviderDraft::for_update(
        "Gateway Updated",
        alias.clone(),
        ConfiguredProviderKind::OpenAiCompatible,
        Some(OpenAiProtocol::Responses),
        "https://gateway.example.test/v1",
        None,
        ModelName::new("gpt-5-mini").expect("model"),
    )
    .expect("valid update draft")
    .with_tier(Some("fast"))
    .expect("valid service tier");
    service
        .update_provider(&alias, updated)
        .await
        .expect("update should succeed");

    let editable = service.editable_provider(&alias).expect("editable");
    assert_eq!(editable.display_name, "Gateway Updated");
    assert_eq!(editable.tier, Some("fast"));
    assert_eq!(
        service
            .copy_retained_api_key(&alias)
            .expect("retained key survives update"),
        "sk-super-secret-value"
    );
    let saved_toml = tokio::fs::read_to_string(&providers_path)
        .await
        .expect("updated providers.toml");
    assert!(saved_toml.contains("api_version = \"2023-06-01\""));
    assert!(saved_toml.contains("default_max_output_tokens = 8192"));

    let claude = ProviderAlias::new("claude").unwrap();
    let ant = ProviderDraft::new(
        "Claude",
        claude.clone(),
        ConfiguredProviderKind::Anthropic,
        None,
        "https://api.anthropic.com",
        "sk-ant-test",
        ModelName::new("claude-sonnet-4-5").unwrap(),
    )
    .unwrap()
    .with_tier(Some("fast"))
    .unwrap();
    service.save_provider(ant).await.unwrap();
    assert_eq!(
        service.editable_provider(&claude).unwrap().tier,
        Some("fast")
    );
    assert!(
        tokio::fs::read_to_string(&providers_path)
            .await
            .unwrap()
            .contains("speed = \"fast\"")
    );
}

#[tokio::test]
async fn model_cache_preserves_server_ordering_and_chatgpt_plan_allows_missing_default_model() {
    let (_temp, paths) = test_paths();
    let alias = ProviderAlias::new("chatgpt").expect("valid alias");
    let store = crate::config::ManagedProviderStore::new(&paths);
    store
        .upsert_chatgpt_plan(&alias, "ChatGPT", None, None)
        .await
        .expect("upsert chatgpt-plan without default_model");

    let service = ProviderManagementService::new(paths.clone()).expect("service");
    let editable = service
        .editable_provider(&alias)
        .expect("chatgpt-plan with no default_model is editable");
    assert_eq!(editable.kind, ConfiguredProviderKind::ChatGptPlan);
    assert_eq!(editable.default_model, None);

    // Server-recommended non-alphabetical order must survive save + reload.
    let ordered = ModelCatalog::from_ordered(vec![
        ModelCatalogEntry::new(ModelName::new("gpt-5.4").unwrap(), None).unwrap(),
        ModelCatalogEntry::new(ModelName::new("alpha-model").unwrap(), None).unwrap(),
        ModelCatalogEntry::new(ModelName::new("zeta-model").unwrap(), None).unwrap(),
    ]);
    service
        .save_model_cache(&alias, &ordered)
        .await
        .expect("save ordered cache");
    let loaded = service
        .load_model_cache(&alias)
        .await
        .expect("load ordered cache")
        .expect("cache exists");
    let ids = loaded
        .models()
        .iter()
        .map(|m| m.id().as_str())
        .collect::<Vec<_>>();
    assert_eq!(ids, vec!["gpt-5.4", "alpha-model", "zeta-model"]);
}

#[cfg(feature = "chatgpt-siwc")]
#[tokio::test]
async fn delete_provider_preserves_shared_siwc_session_and_clears_last_reference() {
    use crate::chatgpt_siwc::SiwcAuthState;
    use merry::providers::siwc::{PLAN_USAGE_SCOPES, TokenExchangeOutput, VerifiedIdTokenClaims};

    let (_temp, paths) = test_paths();
    let managed = crate::config::ManagedProviderStore::new(&paths);
    let alias_a = ProviderAlias::new("chatgpt").expect("alias a");
    let alias_b = ProviderAlias::new("chatgpt-alt").expect("alias b");

    managed
        .upsert_chatgpt_plan(&alias_a, "ChatGPT", None, None)
        .await
        .expect("upsert a");
    managed
        .upsert_chatgpt_plan(&alias_b, "ChatGPT Alt", None, None)
        .await
        .expect("upsert b");

    let mut service = ProviderManagementService::new(paths.clone()).expect("service");
    let store = service
        .siwc_pool()
        .get_or_create(&paths.managed_config_dir())
        .expect("siwc store");
    store
        .commit_login(&TokenExchangeOutput {
            client_id: "oaiapp_test".to_owned(),
            access_token: "at-shared".to_owned(),
            refresh_token: "rt-shared".to_owned(),
            id_token: "id-shared".to_owned(),
            expires_at_unix_secs: 4_000_000_000,
            granted_scopes: PLAN_USAGE_SCOPES.iter().map(|s| (*s).to_owned()).collect(),
            claims: VerifiedIdTokenClaims {
                issuer: "https://auth.openai.com".to_owned(),
                subject: "user_shared".to_owned(),
                email: Some("shared@example.com".to_owned()),
                name: None,
            },
        })
        .await
        .expect("commit shared session");

    service.delete_provider(&alias_a).await.expect("delete a");
    assert_eq!(
        store.status().await.expect("status").state,
        SiwcAuthState::SignedIn
    );

    service.delete_provider(&alias_b).await.expect("delete b");
    assert_eq!(
        store.status().await.expect("status").state,
        SiwcAuthState::ReauthRequired
    );
}

enum ScriptedCatalog {
    Success(ModelCatalog),
    Failure,
    Cancelled,
}

impl ModelCatalogProvider for ScriptedCatalog {
    fn list_models<'a>(&'a self, token: CancellationToken) -> ModelCatalogFuture<'a> {
        Box::pin(async move {
            if token.is_cancelled() || matches!(self, Self::Cancelled) {
                return Err(ModelCatalogError::cancelled());
            }
            match self {
                Self::Success(catalog) => Ok(catalog.clone()),
                Self::Failure => Err(ModelCatalogError::new(
                    merry::providers::ModelCatalogErrorKind::Transport,
                    "fixture transport failure",
                )),
                Self::Cancelled => unreachable!(),
            }
        })
    }
}

fn catalog(models: &[&str]) -> ModelCatalog {
    ModelCatalog::new(
        models
            .iter()
            .map(|model| {
                ModelCatalogEntry::new(ModelName::new(model).expect("valid model"), Some("fixture"))
                    .expect("catalog entry")
            })
            .collect(),
    )
}

fn test_paths() -> (tempfile::TempDir, XdgPaths) {
    let temp = tempfile::tempdir().expect("tempdir");
    let paths = XdgPaths::from_parts(
        temp.path().join("home"),
        Some(temp.path().join("config")),
        Some(temp.path().join("state")),
    );
    (temp, paths)
}

async fn secret_file_count(paths: &XdgPaths) -> usize {
    let mut entries = tokio::fs::read_dir(paths.managed_secrets_dir())
        .await
        .expect("secrets directory");
    let mut count = 0;
    while entries.next_entry().await.expect("secret entry").is_some() {
        count += 1;
    }
    count
}

#[tokio::test]
async fn discover_from_draft_forwards_retained_headers_only_for_matching_url_and_kind() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    async fn serve_one(body: &'static [u8]) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (mut raw, mut buf) = (Vec::new(), [0_u8; 2048]);
            while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = sock.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
            }
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all(hdr.as_bytes()).await;
            let _ = sock.write_all(body).await;
            String::from_utf8_lossy(&raw).into_owned()
        });
        (format!("http://{addr}"), handle)
    }

    let (_temp, paths) = test_paths();
    let alias = ProviderAlias::new("gateway").unwrap();
    let (origin_a, req_a) =
        serve_one(br#"{"object":"list","data":[{"id":"m1","owned_by":"gw"}]}"#).await;
    crate::config::ManagedProviderStore::new(&paths)
        .upsert(
            crate::config::ManagedProviderDefinition::new(
                alias.clone(),
                "Gateway",
                ModelName::new("m1").unwrap(),
                ConfiguredProviderKind::OpenAiCompatible,
                Some(OpenAiProtocol::Responses),
                &format!("{origin_a}/v1"),
            )
            .unwrap(),
            "sk-gw",
        )
        .await
        .unwrap();
    let raw = std::fs::read_to_string(paths.managed_providers_file()).unwrap();
    std::fs::write(
        paths.managed_providers_file(),
        format!(
            "{raw}\n[providers.gateway.headers]\nX-Gw = \"secret\"\nx-sess = \"${{session_id}}\"\n"
        ),
    )
    .unwrap();
    let svc = ProviderManagementService::new(paths.clone()).unwrap();

    // Same URL (ignoring trailing slash) forwards static headers and omits ${session_id}.
    let draft = ProviderDiscoveryDraft::new(
        alias.clone(),
        Some(alias.clone()),
        ConfiguredProviderKind::OpenAiCompatible,
        Some(OpenAiProtocol::Responses),
        &format!("{origin_a}/v1/"),
        None,
    )
    .unwrap();
    assert_eq!(
        svc.discover_from_draft(draft, CancellationToken::new())
            .await
            .unwrap()
            .models()
            .len(),
        1
    );
    let cap_a = req_a.await.unwrap().to_ascii_lowercase();
    assert!(cap_a.contains("x-gw: secret\r\n") && !cap_a.contains("x-sess"));

    // Changed URL withholds hidden headers.
    let (origin_b, req_b) = serve_one(br#"{"object":"list","data":[{"id":"m2"}]}"#).await;
    let changed = ProviderDiscoveryDraft::new(
        alias.clone(),
        Some(alias.clone()),
        ConfiguredProviderKind::OpenAiCompatible,
        Some(OpenAiProtocol::Responses),
        &format!("{origin_b}/v1"),
        None,
    )
    .unwrap();
    let _ = svc
        .discover_from_draft(changed, CancellationToken::new())
        .await
        .unwrap();
    assert!(!req_b.await.unwrap().to_ascii_lowercase().contains("x-gw"));

    // Invalid saved headers fail closed even when draft supplies an inline API key.
    std::fs::write(
        paths.managed_providers_file(),
        format!("{raw}\n[providers.gateway.headers]\nX-Sess = \"${{sessionId}}\"\n"),
    )
    .unwrap();
    let bad_svc = ProviderManagementService::new(paths).unwrap();
    let inline = ProviderDiscoveryDraft::new(
        alias.clone(),
        Some(alias),
        ConfiguredProviderKind::OpenAiCompatible,
        Some(OpenAiProtocol::Responses),
        &format!("{origin_a}/v1"),
        Some("sk-new"),
    )
    .unwrap();
    let err = bad_svc
        .discover_from_draft(inline, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("unsupported placeholder"), "{err}");
}

#[tokio::test]
async fn stale_or_corrupt_model_cache_is_removed_and_treated_as_miss() {
    let (_temp, paths) = test_paths();
    let alias = ProviderAlias::new("gateway").unwrap();
    let cache_file = paths.model_catalog_cache_dir().join("gateway.json");
    tokio::fs::create_dir_all(cache_file.parent().expect("cache parent"))
        .await
        .unwrap();
    let svc = ProviderManagementService::new(paths).unwrap();

    for invalid_payload in [
        r#"{"version":99,"fetched_at_unix_ms":1,"models":[]}"#,
        r#"{not valid json"#,
    ] {
        tokio::fs::write(&cache_file, invalid_payload)
            .await
            .unwrap();
        let loaded = svc
            .load_model_cache(&alias)
            .await
            .expect("stale/corrupt model cache should self-heal to miss");
        assert!(loaded.is_none());
        assert!(
            !cache_file.exists(),
            "stale/corrupt cache file should be deleted"
        );
    }
}
