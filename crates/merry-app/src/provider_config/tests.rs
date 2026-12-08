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

    let pool = SiwcStorePool::new();
    let primary = super::runtime_primary_provider_from_config_with_override(
        Some(&config),
        Some("opencode"),
        None,
        &pool,
        crate::cli_error::usage_error,
    )
    .expect("profile default model should resolve");

    assert_eq!(primary.provider.name().as_str(), "opencode");
    assert_eq!(primary.model.as_str(), "deepseek-v4-pro");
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

    let pool = SiwcStorePool::new();
    let bundle = super::runtime_provider_bundle_from_config_with_overrides(
        Some(&config),
        None,
        None,
        super::RuntimeRoleOverrides::default(),
        &pool,
        crate::cli_error::usage_error,
    )
    .expect("runtime provider bundle should build");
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

    let pool = SiwcStorePool::new();
    let bundle = super::runtime_provider_bundle_from_config_with_overrides(
        Some(&config),
        Some("claude"),
        Some("claude-next"),
        super::RuntimeRoleOverrides::default(),
        &pool,
        crate::cli_error::usage_error,
    )
    .expect("runtime provider bundle should build");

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
    let pool = SiwcStorePool::new();
    let bundle = super::runtime_provider_bundle_from_config_with_overrides(
        Some(&config),
        None,
        None,
        super::RuntimeRoleOverrides::default(),
        &pool,
        crate::cli_error::CliError::Unexpected,
    )
    .expect("runtime provider bundle should build");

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
