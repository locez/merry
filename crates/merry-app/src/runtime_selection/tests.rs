use super::*;
use crate::{
    cli_error::usage_error,
    config::{
        ConfigError, XdgPaths,
        env_provider::{
            ENV_API_KEY, ENV_API_KEY_FILE, ENV_BASE_URL, ENV_CONTEXT_WINDOW_TOKENS, ENV_MODEL,
            ENV_PROVIDER, ENV_REASONING_EFFORT, ENV_SERVICE_TIER,
        },
    },
};
use std::collections::BTreeMap;

fn env_from(pairs: &[(&str, &str)]) -> EnvProviderConfig {
    let map: BTreeMap<String, String> = pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    EnvProviderConfig::from_lookup(
        std::path::Path::new("/home/alice"),
        Some(std::path::Path::new("/work")),
        |name| Ok::<_, ConfigError>(map.get(name).cloned()),
    )
    .expect("env config should parse")
}

fn managed_config(
    user_text: Option<&str>,
    managed_text: &str,
    secrets: &[(&str, &str)],
) -> (tempfile::TempDir, MerryConfig) {
    let temp = tempfile::tempdir().expect("tempdir");
    let paths = XdgPaths::from_parts(
        PathBuf::from("/home/alice"),
        Some(temp.path().join("config")),
        Some(temp.path().join("state")),
    )
    .with_data_home(temp.path().join("data"));
    std::fs::create_dir_all(paths.managed_secrets_dir()).expect("secrets dir");
    for (name, value) in secrets {
        std::fs::write(paths.managed_secrets_dir().join(name), value).expect("secret");
    }
    let config = MerryConfig::load_with_managed_from_text(user_text, Some(managed_text), &paths)
        .expect("config parses")
        .expect("config exists");
    (temp, config)
}

#[test]
fn resolves_from_tui_preferences_without_providers_default() {
    let (_temp, config) = managed_config(
        None,
        r#"
version = 1

[providers.opencode]
display_name = "OpenCode"
default_model = "deepseek-v4-pro"
type = "openai-compatible"
protocol = "responses"
api_key_file = "secrets/opencode.key"

[providers.claude]
display_name = "Claude"
default_model = "claude-sonnet-4-5"
type = "anthropic"
api_key_file = "secrets/claude.key"
"#,
        &[("opencode.key", "sk-openai\n"), ("claude.key", "sk-ant\n")],
    );
    let mut prefs = TuiPreferences::default();
    prefs.provider = Some("claude".to_owned());
    prefs
        .set_model_and_reasoning_for_provider(
            "claude",
            "claude-opus-4-1",
            ReasoningEffort::new("high").unwrap(),
        )
        .unwrap();
    prefs
        .set_context_window_for_model("claude", "claude-opus-4-1", NonZeroU64::new(200_000))
        .unwrap();
    prefs.approval_review_model = Some(RoleModelOverride {
        provider: Some("opencode".to_owned()),
        model: Some("gpt-review".to_owned()),
        reasoning_effort: Some(ReasoningEffort::new("low").unwrap()),
    });

    let resolved = resolve_runtime_selection(
        Some(&config),
        Some(&prefs),
        &EnvProviderConfig::default(),
        &ProviderOverrideArgs::default(),
        None,
        None,
        usage_error,
    )
    .expect("selection should resolve from TUI preferences without [providers.default]");

    assert_eq!(resolved.bundle.primary.provider.name().as_str(), "claude");
    assert_eq!(resolved.bundle.primary.model.as_str(), "claude-opus-4-1");
    assert_eq!(
        resolved
            .generation
            .reasoning_effort()
            .map(ReasoningEffort::as_str),
        Some("high")
    );
    assert_eq!(
        resolved.context_window_tokens.map(NonZeroU64::get),
        Some(200_000)
    );
    let review = resolved
        .bundle
        .approval_review
        .expect("approval review role should resolve");
    assert_eq!(review.provider().name().as_str(), "opencode");
    assert_eq!(review.model().as_str(), "gpt-review");
    assert_eq!(
        review.reasoning_effort().map(ReasoningEffort::as_str),
        Some("low")
    );
}

#[test]
fn falls_back_to_sole_managed_provider_when_no_default_or_preference_exists() {
    let (_temp, config) = managed_config(
        None,
        r#"
version = 1

[providers.opencode]
default_model = "deepseek-v4-pro"
type = "openai-compatible"
api_key_file = "secrets/opencode.key"
"#,
        &[("opencode.key", "sk-openai\n")],
    );

    let resolved = resolve_runtime_selection(
        Some(&config),
        None,
        &EnvProviderConfig::default(),
        &ProviderOverrideArgs::default(),
        None,
        None,
        usage_error,
    )
    .expect("sole managed provider should resolve");

    assert_eq!(resolved.bundle.primary.provider.name().as_str(), "opencode");
    assert_eq!(resolved.bundle.primary.model.as_str(), "deepseek-v4-pro");
}

#[test]
fn inline_env_provider_runs_without_any_disk_config() {
    let temp = tempfile::tempdir().expect("tempdir");
    let secret_file = temp.path().join("api.key");
    std::fs::write(&secret_file, "sk-from-file\n").expect("write secret");
    let secret_path_str = secret_file.to_str().expect("utf8 path");
    let env_cfg = env_from(&[
        (ENV_API_KEY_FILE, secret_path_str),
        (ENV_BASE_URL, "https://api.example.test/v1"),
        (ENV_MODEL, "gpt-4.1-mini"),
        (ENV_REASONING_EFFORT, "medium"),
        (ENV_SERVICE_TIER, "flex"),
        (ENV_CONTEXT_WINDOW_TOKENS, "64000"),
    ]);

    let resolved = resolve_runtime_selection(
        None,
        None,
        &env_cfg,
        &ProviderOverrideArgs::default(),
        None,
        None,
        usage_error,
    )
    .expect("inline env provider should resolve with zero disk config");

    assert_eq!(resolved.bundle.primary.provider.name().as_str(), "env");
    assert_eq!(resolved.bundle.primary.model.as_str(), "gpt-4.1-mini");
    assert_eq!(
        resolved
            .generation
            .reasoning_effort()
            .map(ReasoningEffort::as_str),
        Some("medium")
    );
    assert_eq!(resolved.bundle.primary.provider.active_tier(), Some("flex"));
    assert_eq!(
        resolved.context_window_tokens.map(NonZeroU64::get),
        Some(64_000)
    );
    assert_eq!(resolved.denied_secret_paths, vec![secret_file]);
}

#[test]
fn cli_flags_beat_env_which_beats_preferences() {
    let (_temp, config) = managed_config(
        None,
        r#"
version = 1

[providers.first]
default_model = "first-model"
type = "openai-compatible"
protocol = "responses"
api_key_file = "secrets/first.key"

[providers.second]
default_model = "second-model"
type = "openai-compatible"
protocol = "responses"
api_key_file = "secrets/second.key"
"#,
        &[("first.key", "sk-1\n"), ("second.key", "sk-2\n")],
    );
    let mut prefs = TuiPreferences::default();
    prefs.provider = Some("first".to_owned());
    let env_cfg = env_from(&[
        (ENV_PROVIDER, "second"),
        (ENV_MODEL, "env-model"),
        (ENV_REASONING_EFFORT, "low"),
    ]);
    let cli_args = ProviderOverrideArgs {
        provider: None,
        model: Some("cli-model".to_owned()),
        reasoning_effort: Some("high".to_owned()),
        service_tier: Some("priority".to_owned()),
    };

    let resolved = resolve_runtime_selection(
        Some(&config),
        Some(&prefs),
        &env_cfg,
        &cli_args,
        None,
        None,
        usage_error,
    )
    .expect("precedence resolution should succeed");

    assert_eq!(resolved.bundle.primary.provider.name().as_str(), "second");
    assert_eq!(resolved.bundle.primary.model.as_str(), "cli-model");
    assert_eq!(
        resolved
            .generation
            .reasoning_effort()
            .map(ReasoningEffort::as_str),
        Some("high")
    );
    assert_eq!(
        resolved.bundle.primary.provider.active_tier(),
        Some("priority")
    );
}

#[test]
fn cli_provider_conflicts_with_inline_env_provider() {
    let env_cfg = env_from(&[(ENV_API_KEY, "sk-inline"), (ENV_MODEL, "gpt-test")]);
    let err = resolve_runtime_selection(
        None,
        None,
        &env_cfg,
        &ProviderOverrideArgs {
            provider: Some("opencode".to_owned()),
            ..ProviderOverrideArgs::default()
        },
        None,
        None,
        usage_error,
    )
    .err()
    .expect("--provider + MERRY_API_KEY must fail closed");
    assert!(matches!(err, CliError::Usage(msg) if msg.contains("--provider")));
}

#[test]
fn cli_and_env_service_tier_validate_against_resolved_provider_spec() {
    let (_temp, config) = managed_config(
        None,
        "version = 1\n\
         [providers.claude]\ndefault_model = \"claude-opus-4-6\"\ntype = \"anthropic\"\napi_key_file = \"secrets/c.key\"\n\
         [providers.chat]\ndefault_model = \"gpt-5.4\"\ntype = \"openai-compatible\"\nprotocol = \"chat_completions\"\napi_key_file = \"secrets/o.key\"\n",
        &[("c.key", "sk-ant\n"), ("o.key", "sk-chat\n")],
    );
    let run = |env: &[(&str, &str)], provider: Option<&str>, tier: Option<&str>| {
        resolve_runtime_selection(
            Some(&config),
            None,
            &env_from(env),
            &ProviderOverrideArgs {
                provider: provider.map(str::to_owned),
                service_tier: tier.map(str::to_owned),
                ..ProviderOverrideArgs::default()
            },
            None,
            None,
            usage_error,
        )
        .map(|r| r.bundle.primary.provider.active_tier())
    };
    assert_eq!(
        run(&[], Some("claude"), Some("fast")).unwrap(),
        Some("fast")
    );
    assert!(run(&[], Some("claude"), Some("ultrafast")).is_err());
    assert_eq!(
        run(
            &[(ENV_PROVIDER, "claude"), (ENV_SERVICE_TIER, "standard")],
            None,
            None
        )
        .unwrap(),
        Some("standard")
    );
    assert!(
        run(
            &[(ENV_PROVIDER, "chat"), (ENV_SERVICE_TIER, "ultrafast")],
            None,
            None
        )
        .is_err()
    );
}

#[test]
fn non_thinking_card_suppresses_inherited_provider_effort_but_preserves_explicit_override() {
    let (_temp, config) = managed_config(
        None,
        r#"
version = 1

[providers.openai]
default_model = "gpt-4o-mini"
type = "openai-compatible"
protocol = "responses"
base_url = "https://api.openai.com/v1"
reasoning_effort = "high"
api_key_file = "secrets/o.key"
"#,
        &[("o.key", "sk-openai\n")],
    );
    let temp = tempfile::tempdir().expect("tempdir");
    let cache = temp.path().join("model-cards.json");
    std::fs::write(
        &cache,
        r#"{
            "version": 1,
            "source_url": "https://models.dev/api.json",
            "fetched_at_unix_ms": 1,
            "providers": {
                "openai": {
                    "gpt-4o-mini": {
                        "context_window": 128000,
                        "reasoning": {"supported": false}
                    }
                }
            }
        }"#,
    )
    .expect("cache write");
    let registry = ModelCardRegistry::load_from_cache_path(&cache, "https://models.dev/api.json");

    // Inherited provider default "high" is suppressed for non-thinking model.
    let inherited = resolve_runtime_selection(
        Some(&config),
        None,
        &EnvProviderConfig::default(),
        &ProviderOverrideArgs::default(),
        Some(&registry),
        None,
        usage_error,
    )
    .expect("resolved");
    assert_eq!(inherited.generation.reasoning_effort(), None);
    assert_eq!(
        inherited.catalog_context_window,
        Some(CatalogContextWindowHint::ModelRegistry(
            NonZeroU64::new(128_000).unwrap()
        ))
    );

    // Explicit per-model override still wins.
    let mut prefs = TuiPreferences::default();
    prefs
        .set_reasoning_effort_for_model(
            "openai",
            "gpt-4o-mini",
            Some(ReasoningEffort::new("low").unwrap()),
        )
        .unwrap();
    let explicit = resolve_runtime_selection(
        Some(&config),
        Some(&prefs),
        &EnvProviderConfig::default(),
        &ProviderOverrideArgs::default(),
        Some(&registry),
        None,
        usage_error,
    )
    .expect("resolved explicit");
    assert_eq!(
        explicit
            .generation
            .reasoning_effort()
            .map(ReasoningEffort::as_str),
        Some("low")
    );

    // Inline env provider uses MERRY_BASE_URL to hit ModelCardRegistry.
    let env_cfg = env_from(&[
        (ENV_API_KEY, "sk-inline"),
        (ENV_BASE_URL, "https://api.openai.com/v1"),
        (ENV_MODEL, "gpt-4o-mini"),
    ]);
    let inline = resolve_runtime_selection(
        None,
        None,
        &env_cfg,
        &ProviderOverrideArgs::default(),
        Some(&registry),
        None,
        usage_error,
    )
    .expect("resolved inline");
    assert_eq!(
        inline.catalog_context_window,
        Some(CatalogContextWindowHint::ModelRegistry(
            NonZeroU64::new(128_000).unwrap()
        ))
    );
}
