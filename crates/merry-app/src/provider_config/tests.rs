use super::SiwcStorePool;
use crate::config::{MerryConfig, XdgPaths};
use merry::coding::RuntimeModelRole;
use merry::providers::ModelCatalogProvider;
use std::path::PathBuf;

fn load_managed_test_config(
    user_text: Option<&str>,
    managed_text: &str,
    secrets: &[(&str, &str)],
) -> (tempfile::TempDir, MerryConfig) {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let paths = XdgPaths::from_parts(
        PathBuf::from("/home/alice"),
        Some(temp.path().join("config")),
        Some(temp.path().join("state")),
    )
    .with_data_home(temp.path().join("data"));
    std::fs::create_dir_all(paths.managed_secrets_dir()).expect("secrets dir should exist");
    for (name, value) in secrets {
        std::fs::write(paths.managed_secrets_dir().join(name), value)
            .expect("secret file should write");
    }
    let config = MerryConfig::load_with_managed_from_text(user_text, Some(managed_text), &paths)
        .expect("config should parse")
        .expect("config should exist");
    (temp, config)
}

#[test]
fn materialized_provider_exposes_profile_and_catalog_boundaries() {
    let (_temp, config) = load_managed_test_config(
        Some(
            r#"
[providers.default]
provider = "opencode"
model = "deepseek-v4-pro"
"#,
        ),
        r#"
version = 1

[providers.opencode]
display_name = "OpenCode"
default_model = "deepseek-v4-pro"
type = "openai-compatible"
protocol = "chat_completions"
base_url = "https://opencode.example.test/v1"
api_key_file = "secrets/opencode.key"
"#,
        &[("opencode.key", "sk-test\n")],
    );

    let pool = SiwcStorePool::new();
    let resolved = super::materialized_provider_from_config(
        &config,
        "opencode",
        &pool,
        crate::cli_error::usage_error,
    )
    .expect("provider should materialize");
    let _catalog: std::sync::Arc<dyn ModelCatalogProvider> = resolved.model_catalog.clone();

    assert_eq!(resolved.profile.display_name(), "OpenCode");
    assert_eq!(resolved.profile.alias().as_str(), "opencode");
    assert_eq!(resolved.inference.name().as_str(), "opencode");
}

#[test]
fn managed_only_provider_selection_builds_without_global_default() {
    let (_temp, config) = load_managed_test_config(
        None,
        r#"
version = 1

[providers.opencode]
display_name = "OpenCode"
default_model = "deepseek-v4-pro"
type = "openai-compatible"
protocol = "chat_completions"
base_url = "https://opencode.example.test/v1"
api_key_file = "secrets/opencode.key"
"#,
        &[("opencode.key", "sk-test\n")],
    );

    let bundle = load_bundle(&config, Some("opencode"), None);

    assert_eq!(bundle.primary.provider.name().as_str(), "opencode");
    assert_eq!(bundle.primary.model.as_str(), "deepseek-v4-pro");
}

fn load_bundle(
    config: &MerryConfig,
    provider: Option<&str>,
    model: Option<&str>,
) -> super::RuntimeProviderBundle {
    let pool = SiwcStorePool::new();
    let overrides = crate::runtime_selection::ConfigProviderOverrides {
        cli_alias: provider,
        model: model.map(|value| merry::providers::ModelName::new(value).expect("valid model")),
        ..Default::default()
    };
    crate::runtime_selection::resolve_config_provider_selection(
        config,
        None,
        &overrides,
        None,
        None,
        &pool,
        crate::cli_error::usage_error,
    )
    .expect("runtime provider bundle should build")
    .bundle
}

#[test]
fn runtime_bundle_builds_anthropic_primary_and_openai_role_override() {
    let (_temp, config) = load_managed_test_config(
        Some(
            r#"
[providers.default]
provider = "claude"
model = "claude-primary"

[models.context_compaction]
provider = "compat"
model = "gpt-compact"
"#,
        ),
        r#"
version = 1

[providers.claude]
type = "anthropic"
api_key_file = "secrets/claude.key"

[providers.compat]
type = "openai-compatible"
protocol = "chat_completions"
api_key_file = "secrets/compat.key"
"#,
        &[
            ("claude.key", "sk-ant-test\n"),
            ("compat.key", "sk-openai-test\n"),
        ],
    );

    let bundle = load_bundle(&config, None, None);
    assert_eq!(bundle.primary.provider.name().as_str(), "claude");
    assert_eq!(bundle.primary.model.as_str(), "claude-primary");
    let compaction = bundle
        .context_compaction
        .expect("compaction override should be present");
    assert_eq!(compaction.provider().name().as_str(), "compat");
    assert_eq!(compaction.model().as_str(), "gpt-compact");
}

#[test]
fn runtime_bundle_overrides_only_the_primary_provider_and_model() {
    let (_temp, config) = load_managed_test_config(
        Some(
            r#"
[providers.default]
provider = "compat"
model = "gpt-default"

[models.context_compaction]
provider = "compat"
model = "gpt-compact"
"#,
        ),
        r#"
version = 1

[providers.compat]
type = "openai-compatible"
api_key_file = "secrets/compat.key"

[providers.claude]
type = "anthropic"
api_key_file = "secrets/claude.key"
"#,
        &[
            ("compat.key", "sk-openai-test\n"),
            ("claude.key", "sk-ant-test\n"),
        ],
    );

    let bundle = load_bundle(&config, Some("claude"), Some("claude-next"));

    assert_eq!(bundle.primary.provider.name().as_str(), "claude");
    assert_eq!(bundle.primary.model.as_str(), "claude-next");
    let compaction = bundle
        .context_compaction
        .expect("compaction override should remain configured");
    assert_eq!(compaction.provider().name().as_str(), "compat");
    assert_eq!(compaction.model().as_str(), "gpt-compact");
}

#[test]
fn openai_provider_bundle_materializes_models_and_roles() {
    let (_temp, config) = load_managed_test_config(
        Some(
            r#"
[providers.default]
provider = "openai-compatible"
model = "gpt-primary"

[providers.retry]
enabled = true
max_attempts = 3

[models.context_compaction]
model = "gpt-compact"

[models.approval_review]
model = "gpt-review"
"#,
        ),
        r#"
version = 1

[providers.openai-compatible]
protocol = "chat_completions"
api_key_file = "secrets/openai.key"
"#,
        &[("openai.key", "sk-managed-secret\n")],
    );
    let bundle = load_bundle(&config, None, None);

    assert_eq!(bundle.primary.model.as_str(), "gpt-primary");
    let context_compaction = bundle
        .context_compaction
        .expect("context compaction provider should be materialized");
    assert_eq!(
        context_compaction.role(),
        RuntimeModelRole::ContextCompaction
    );
    assert_eq!(context_compaction.model().as_str(), "gpt-compact");
    let approval_review = bundle
        .approval_review
        .expect("approval review provider should be materialized");
    assert_eq!(approval_review.role(), RuntimeModelRole::ApprovalReview);
    assert_eq!(approval_review.model().as_str(), "gpt-review");
    assert_eq!(
        bundle
            .retry_policy
            .expect("retry policy should be materialized")
            .max_attempts(),
        3
    );
}

#[test]
fn chatgpt_plan_materialization_respects_feature_flag_and_parses_in_both_builds() {
    let (_temp, config) = load_managed_test_config(
        None,
        r#"
version = 1

[providers.chatgpt]
display_name = "ChatGPT"
default_model = "gpt-5.4"
type = "chatgpt-plan"
"#,
        &[],
    );
    // Config parsing succeeds regardless of `chatgpt-siwc` feature (D5).
    let profile = config
        .provider_profile("chatgpt")
        .expect("chatgpt-plan profile parses");
    assert_eq!(
        profile.kind(),
        crate::config::ConfiguredProviderKind::ChatGptPlan
    );

    let pool = SiwcStorePool::new();
    let materialized = super::materialized_provider_from_config(
        &config,
        "chatgpt",
        &pool,
        crate::cli_error::usage_error,
    );
    #[cfg(feature = "chatgpt-siwc")]
    {
        let resolved = materialized.expect("chatgpt-plan should materialize when enabled");
        assert_eq!(resolved.inference.name().as_str(), "chatgpt");
    }
    #[cfg(not(feature = "chatgpt-siwc"))]
    {
        let error = materialized
            .err()
            .expect("chatgpt-plan must fail closed when feature is disabled");
        assert!(error.to_string().contains("chatgpt-siwc"));
    }
}

#[test]
fn primary_and_role_providers_keep_independent_service_tier_and_speed() {
    let user = "[providers.default]\nprovider = \"openai\"\nmodel = \"gpt-5.4\"\nservice_tier = \"priority\"\n\
        [models.context_compaction]\nprovider = \"claude\"\nmodel = \"claude-opus-4-6\"\n\
        [models.approval_review]\nprovider = \"openai-chat\"\nmodel = \"gpt-5-mini\"\n\
        [subagents.roles.explorer]\nmodel = \"gpt-5.4\"\n\
        [subagents.roles.worker]\nprovider = \"openai\"\nmodel = \"gpt-5.4\"\n";
    let managed = "version = 1\n\
        [providers.openai]\ntype = \"openai-compatible\"\nprotocol = \"responses\"\nservice_tier = \"ultrafast\"\napi_key_file = \"secrets/o.key\"\n\
        [providers.claude]\ntype = \"anthropic\"\nspeed = \"fast\"\napi_key_file = \"secrets/c.key\"\n\
        [providers.openai-chat]\ntype = \"openai-compatible\"\nprotocol = \"chat_completions\"\nservice_tier = \"flex\"\napi_key_file = \"secrets/o.key\"\n";
    let (tmp, cfg) = load_managed_test_config(
        Some(user),
        managed,
        &[("o.key", "sk-o\n"), ("c.key", "sk-c\n")],
    );
    let b = load_bundle(&cfg, None, None);
    let cc = b.context_compaction.unwrap();
    let ar = b.approval_review.unwrap();
    assert_eq!(b.primary.provider.active_tier(), Some("priority"));
    assert_eq!(cc.provider().active_tier(), Some("fast"));
    assert_eq!(ar.provider().active_tier(), Some("flex"));

    // Subagent provider_cache must not collide between default tier ("priority") and named tier ("ultrafast").
    let pool = SiwcStorePool::new();
    let sub = cfg.subagents_config().unwrap();
    let coding = super::build_coding_subagents_config(
        super::CodingSubagentsBuildContext {
            merry_config: Some(&cfg),
            subagents: &sub,
            workspace_root: tmp.path(),
            workspace_writable: false,
            runtime_controlled: false,
            preferences: None,
            model_cards: None,
            paths: None,
            siwc_pool: &pool,
        },
        crate::cli_error::usage_error,
    )
    .unwrap();
    let role_tier = |name| {
        coding
            .role_catalog()
            .role(name)
            .unwrap()
            .model_override
            .as_ref()
            .unwrap()
            .provider
            .active_tier()
    };
    assert_eq!(
        (role_tier("explorer"), role_tier("worker")),
        (Some("priority"), Some("ultrafast"))
    );
}

#[test]
fn provider_config_builders_forward_headers_and_extra_body() {
    let managed = r#"
version = 1
[providers.gw]
type = "openai-compatible"
protocol = "chat_completions"
api_key_file = "secrets/gw.key"
[providers.gw.headers]
x-opencode-session = "${session_id}"
[providers.gw.extra_body]
enable_thinking = true
[providers.cl]
type = "anthropic"
api_key_file = "secrets/gw.key"
[providers.cl.headers]
anthropic-beta = "context-1m-2025-08-07"
[providers.cl.extra_body]
metadata = { tenant = "acme" }
"#;
    let (_tmp, cfg) = load_managed_test_config(None, managed, &[("gw.key", "sk-gw\n")]);
    let crate::config::EffectiveProviderConfig::OpenAiCompatible(gw) =
        cfg.provider_by_alias("gw").unwrap()
    else {
        panic!("expected openai-compatible");
    };
    let built_gw =
        super::build_openai_provider_config(gw.clone(), None, crate::cli_error::usage_error)
            .unwrap();
    let sid = merry::SessionId::new("s-1").unwrap();
    assert_eq!(built_gw.headers().resolve(Some(&sid)).len(), 1);
    assert!(!built_gw.extra_body().is_empty());
    assert!(built_gw.capabilities().supports_structured_output());
    let no_structured = merry::providers::ModelCard {
        supports_structured_output: Some(false),
        ..merry::providers::ModelCard::default()
    };
    let built_gw_override = super::build_openai_provider_config(
        gw,
        Some(&no_structured),
        crate::cli_error::usage_error,
    )
    .unwrap();
    assert!(
        !built_gw_override
            .capabilities()
            .supports_structured_output()
    );

    let crate::config::EffectiveProviderConfig::Anthropic(cl) =
        cfg.provider_by_alias("cl").unwrap()
    else {
        panic!("expected anthropic");
    };
    let built_cl =
        super::build_anthropic_provider_config(cl.clone(), None, crate::cli_error::usage_error)
            .unwrap();
    assert_eq!(built_cl.headers().resolve(None).len(), 1);
    assert!(!built_cl.extra_body().is_empty());
    assert!(!built_cl.capabilities().supports_structured_output());
    assert!(!built_cl.capabilities().supports_json_object());
    let with_structured = merry::providers::ModelCard {
        supports_structured_output: Some(true),
        ..merry::providers::ModelCard::default()
    };
    let built_cl_override = super::build_anthropic_provider_config(
        cl,
        Some(&with_structured),
        crate::cli_error::usage_error,
    )
    .unwrap();
    assert!(
        built_cl_override
            .capabilities()
            .supports_structured_output()
    );
    assert!(!built_cl_override.capabilities().supports_json_object());
}
