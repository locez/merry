use super::{load_form_seed_models, map_catalog_discovery_error, seed_model_items};
use crate::{
    config::{ConfiguredProviderKind, XdgPaths},
    provider_management::{ProviderDraft, ProviderManagementService},
    tui::provider_overlay::{ModelDiscoveryFailure, ModelListItem, ProviderFormValues},
};
use merry::providers::{ModelCatalogError, ModelCatalogErrorKind, ModelName, OpenAiProtocol};

#[test]
fn seed_model_items_appends_missing_candidates_without_duplicating() {
    let seeded = seed_model_items(
        vec![ModelListItem::new("cached-a", Some("owner"))],
        &[
            Some("cached-a"),
            None,
            Some("fallback-b"),
            Some("fallback-b"),
        ],
    );
    let ids = seeded.iter().map(ModelListItem::id).collect::<Vec<_>>();
    assert_eq!(ids, ["cached-a", "fallback-b"]);
}

#[test]
fn map_catalog_discovery_error_distinguishes_unsupported_and_other_errors() {
    let anthropic_404 = map_catalog_discovery_error(
        ModelCatalogError::new(ModelCatalogErrorKind::Unsupported, "HTTP 404"),
        true,
    );
    match anthropic_404 {
        ModelDiscoveryFailure::Unsupported(notice) => {
            assert!(notice.contains("OpenAI endpoint"), "{notice}");
            assert!(
                notice.chars().count() <= 64,
                "notice should fit narrow terminals: {notice}"
            );
        }
        other => panic!("expected Unsupported notice, got {other:?}"),
    }

    let openai_404 = map_catalog_discovery_error(
        ModelCatalogError::new(ModelCatalogErrorKind::Unsupported, "HTTP 404"),
        false,
    );
    match openai_404 {
        ModelDiscoveryFailure::Unsupported(notice) => {
            assert!(notice.contains("/models"), "{notice}");
            assert!(!notice.contains("OpenAI endpoint"), "{notice}");
        }
        other => panic!("expected Unsupported notice, got {other:?}"),
    }

    let auth_err = map_catalog_discovery_error(
        ModelCatalogError::new(ModelCatalogErrorKind::Authentication, "HTTP 401"),
        true,
    );
    assert!(matches!(auth_err, ModelDiscoveryFailure::Error(_)));
}

#[tokio::test]
async fn load_form_seed_models_uses_cache_only_when_kind_and_base_url_match() {
    let temp = tempfile::tempdir().expect("tempdir");
    let xdg = XdgPaths::from_parts(
        temp.path().join("home"),
        Some(temp.path().join("config")),
        Some(temp.path().join("state")),
    );
    let mut service = ProviderManagementService::new(xdg.clone()).expect("load service");
    let alias = crate::config::ProviderAlias::new("deepseek").expect("valid alias");
    let draft = ProviderDraft::new(
        "DeepSeek",
        alias.clone(),
        ConfiguredProviderKind::OpenAiCompatible,
        Some(OpenAiProtocol::ChatCompletions),
        "https://api.deepseek.com/v1",
        "sk-test-key",
        ModelName::new("deepseek-chat").expect("valid model"),
    )
    .expect("valid draft");
    service.save_provider(draft).await.expect("save provider");

    // Write a model cache file directly for the saved OpenAI provider.
    let cache_dir = xdg.model_catalog_cache_dir();
    std::fs::create_dir_all(&cache_dir).expect("cache dir");
    std::fs::write(
        cache_dir.join("deepseek.json"),
        r#"{"version":1,"fetched_at_unix_ms":1796310000000,"models":[{"id":"deepseek-chat","owner":"deepseek"},{"id":"deepseek-reasoner","owner":"deepseek"}]}"#,
    )
    .expect("write model cache");

    // 1. Matching kind + base_url (even with trailing slash) loads cache and seeds current model.
    let same_endpoint = ProviderFormValues {
        display_name: "DeepSeek".to_owned(),
        alias: "deepseek".to_owned(),
        kind: ConfiguredProviderKind::OpenAiCompatible,
        protocol: Some(OpenAiProtocol::ChatCompletions),
        base_url: "https://api.deepseek.com/v1/".to_owned(),
        api_key: String::new(),
        model: "deepseek-custom".to_owned(),
        reasoning_effort: String::new(),
        service_tier: None,
    };
    let seeded = load_form_seed_models(&service, Some("deepseek"), &same_endpoint)
        .await
        .expect("load matching seed");
    let ids = seeded.iter().map(ModelListItem::id).collect::<Vec<_>>();
    assert_eq!(
        ids,
        ["deepseek-chat", "deepseek-reasoner", "deepseek-custom"]
    );

    // 2. Switching kind/base_url to Anthropic skips stale OpenAI cache and keeps only form model.
    let switched_endpoint = ProviderFormValues {
        kind: ConfiguredProviderKind::Anthropic,
        protocol: None,
        base_url: "https://api.deepseek.com/anthropic".to_owned(),
        model: "deepseek-v4-pro".to_owned(),
        ..same_endpoint
    };
    let seeded = load_form_seed_models(&service, Some("deepseek"), &switched_endpoint)
        .await
        .expect("load switched seed");
    let ids = seeded.iter().map(ModelListItem::id).collect::<Vec<_>>();
    assert_eq!(ids, ["deepseek-v4-pro"]);
}
