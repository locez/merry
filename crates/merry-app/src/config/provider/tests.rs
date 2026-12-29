use super::*;
use crate::config::{XdgPaths, managed_provider::derive_provider_alias};
use std::{collections::BTreeSet, path::PathBuf};

fn home() -> PathBuf {
    PathBuf::from("/home/alice")
}

#[test]
fn derives_readable_unique_managed_provider_aliases() {
    let used = BTreeSet::from(["opencode".to_owned(), "opencode-2".to_owned()]);

    assert_eq!(
        derive_provider_alias("OpenCode", &used)
            .expect("alias should derive")
            .as_str(),
        "opencode-3"
    );
    assert_eq!(
        derive_provider_alias("OpenCode Gateway", &BTreeSet::new())
            .expect("alias should derive")
            .as_str(),
        "opencode-gateway"
    );
    assert!(derive_provider_alias("Default", &BTreeSet::new()).is_err());
}

#[test]
fn provider_profile_preserves_display_name_and_default_model() {
    let paths = XdgPaths::from_parts(home(), None, None);
    let config = MerryConfig::load_with_managed_from_text(
        Some(
            r#"
[providers.default]
provider = "opencode"
model = "deepseek-v4-pro"
"#,
        ),
        Some(
            r#"
version = 1

[providers.opencode]
display_name = "OpenCode"
default_model = "deepseek-v4-pro"
reasoning_effort = "low"
type = "openai-compatible"
api_key_file = "secrets/opencode.key"
"#,
        ),
        &paths,
    )
    .expect("config should parse")
    .expect("config should exist");

    let profile = config
        .provider_profile("opencode")
        .expect("profile should resolve");

    assert_eq!(profile.alias().as_str(), "opencode");
    assert_eq!(profile.display_name(), "OpenCode");
    assert_eq!(
        profile
            .default_model()
            .map(merry::providers::ModelName::as_str),
        Some("deepseek-v4-pro")
    );
    assert_eq!(profile.protocol(), Some(OpenAiProtocol::Responses));
    assert_eq!(
        profile.reasoning_effort().map(ReasoningEffort::as_str),
        Some("low")
    );
    let provider = config
        .provider_by_alias("opencode")
        .expect("provider should resolve");
    assert!(matches!(
        provider,
        EffectiveProviderConfig::OpenAiCompatible(provider)
            if provider.reasoning_effort.as_ref().map(ReasoningEffort::as_str) == Some("low")
    ));
}

#[test]
fn parses_provider_config_and_retry_policy() {
    let paths = XdgPaths::from_parts(home(), None, None);
    let config = MerryConfig::load_with_managed_from_text(
        Some(
            r#"
[providers.default]
provider = "openai-compatible"
model = "gpt-4.1-mini"
reasoning_effort = "high"

[providers.retry]
enabled = true
max_attempts = 7
initial_delay_ms = 500
max_delay_ms = 120000
max_elapsed_ms = 300000
jitter = true
"#,
        ),
        Some(
            r#"
version = 1

[providers.openai-compatible]
type = "openai-compatible"
base_url = "https://api.example.test/v1"
api_key_file = "secrets/openai.key"
"#,
        ),
        &paths,
    )
    .expect("config should parse")
    .expect("config should be present");

    let default = config.default_provider().expect("provider should validate");
    assert_eq!(default.model, "gpt-4.1-mini");
    assert_eq!(
        default
            .reasoning_effort
            .as_ref()
            .map(|effort| effort.as_str()),
        Some("high")
    );
    let super::EffectiveProviderConfig::OpenAiCompatible(provider) = default.provider else {
        panic!("expected openai-compatible provider");
    };
    assert_eq!(
        provider.base_url.as_deref(),
        Some("https://api.example.test/v1")
    );
    assert_eq!(
        provider.api_key,
        ApiKeySource::File(PathBuf::from(
            "/home/alice/.local/share/merry/providers/secrets/openai.key"
        ))
    );
    let retry = config
        .provider_retry_policy()
        .expect("retry policy should validate")
        .expect("retry policy should be configured");
    assert!(retry.enabled());
    assert_eq!(retry.max_attempts(), 7);
    assert_eq!(retry.initial_delay(), std::time::Duration::from_millis(500));
    assert_eq!(retry.max_delay(), std::time::Duration::from_secs(120));
    assert_eq!(retry.max_elapsed(), std::time::Duration::from_secs(300));
    assert!(retry.jitter());
}

#[test]
fn rejects_named_providers_in_config_toml() {
    let paths = XdgPaths::from_parts(home(), None, None);
    let err = MerryConfig::load_optional_from_text(
        Some(
            r#"
[providers.openai-compatible]
base_url = "https://api.example.test/v1"
api_key = "sk-inline-secret"
"#,
        ),
        &paths,
    )
    .expect_err("named providers in config.toml must be rejected");
    assert!(matches!(err, ConfigError::Parse { .. }), "{err}");
    assert!(!err.to_string().contains("sk-inline-secret"));
}

fn load_managed(user: Option<&str>, managed: &str) -> MerryConfig {
    let paths = XdgPaths::from_parts(home(), None, None);
    MerryConfig::load_with_managed_from_text(user, Some(managed), &paths)
        .expect("config should parse")
        .expect("config should exist")
}

#[test]
fn default_level_service_tier_is_rejected_for_anthropic_providers() {
    let cfg = load_managed(
        Some(
            "[providers.default]\nprovider = \"claude\"\nmodel = \"claude-sonnet-test\"\nservice_tier = \"priority\"\n",
        ),
        "version = 1\n[providers.claude]\ntype = \"anthropic\"\napi_key_file = \"secrets/claude.key\"\n",
    );
    let err = cfg.default_provider().unwrap_err();
    assert!(
        err.to_string().contains("providers.default.service_tier is not supported for anthropic providers; use speed instead"),
        "unexpected error: {err}"
    );
}

#[test]
fn ultrafast_service_tier_requires_the_responses_protocol() {
    let build = |proto: &str, loc: &str| {
        let (dt, pt) = if loc == "default" {
            ("service_tier = \"ultrafast\"", "")
        } else {
            ("", "service_tier = \"ultrafast\"")
        };
        load_managed(
            Some(&format!(
                "[providers.default]\nprovider = \"compat\"\nmodel = \"gpt-test\"\n{dt}\n"
            )),
            &format!(
                "version = 1\n[providers.compat]\ntype = \"openai-compatible\"\nprotocol = \"{proto}\"\n{pt}\napi_key_file = \"secrets/compat.key\"\n"
            ),
        )
    };
    for loc in ["default", "named"] {
        let err = build("chat_completions", loc)
            .default_provider()
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("requires protocol = \"responses\""),
            "{loc}: {err}"
        );
        assert_eq!(
            build("responses", loc).default_provider().unwrap().tier,
            Some("ultrafast")
        );
    }
}

#[test]
fn parses_chat_completions_protocol_and_anthropic_provider() {
    let openai = load_managed(
        Some("[providers.default]\nprovider = \"compat\"\nmodel = \"gpt-test\"\n"),
        "version = 1\n[providers.compat]\ntype = \"openai-compatible\"\nprotocol = \"chat_completions\"\napi_key_file = \"secrets/compat.key\"\n",
    )
    .default_provider()
    .expect("default provider should validate");
    let EffectiveProviderConfig::OpenAiCompatible(openai) = openai.provider else {
        panic!("OpenAI-compatible provider expected");
    };
    assert_eq!(
        (openai.alias.as_str(), openai.protocol),
        ("compat", OpenAiProtocol::ChatCompletions)
    );

    let anthropic = load_managed(
        Some("[providers.default]\nprovider = \"claude\"\nmodel = \"claude-sonnet-test\"\n"),
        "version = 1\n[providers.claude]\ntype = \"anthropic\"\nbase_url = \"https://anthropic.example.test\"\napi_version = \"2023-06-01\"\ndefault_max_output_tokens = 2048\napi_key_file = \"secrets/claude.key\"\n",
    )
    .default_provider()
    .expect("default provider should validate");
    assert_eq!(
        (anthropic.alias.as_str(), anthropic.model.as_str()),
        ("claude", "claude-sonnet-test")
    );
    let EffectiveProviderConfig::Anthropic(anthropic) = anthropic.provider else {
        panic!("Anthropic provider expected");
    };
    assert_eq!(
        (
            anthropic.alias.as_str(),
            anthropic.default_max_output_tokens
        ),
        ("claude", Some(2048))
    );
}

#[test]
fn rejects_inline_api_key_or_missing_api_key_file_in_managed_store() {
    let paths = XdgPaths::from_parts(home(), None, None);
    let inline = MerryConfig::load_with_managed_from_text(
        None,
        Some(
            r#"
version = 1

[providers.openai-compatible]
type = "openai-compatible"
api_key = "sk-inline-secret"
"#,
        ),
        &paths,
    )
    .expect_err("managed store must reject inline api_key");
    assert!(matches!(inline, ConfigError::Parse { .. }), "{inline}");

    let missing_file = load_managed(
        None,
        "version = 1\n[providers.openai-compatible]\ntype = \"openai-compatible\"\n",
    )
    .provider_by_alias("openai-compatible")
    .expect_err("managed provider without api_key_file should fail");
    assert!(
        missing_file.to_string().contains("missing api_key_file"),
        "{missing_file}"
    );
}

#[test]
fn redacted_provider_debug_does_not_include_api_key_contents() {
    let file_provider = EffectiveOpenAiProviderConfig {
        model: Some("gpt-test".to_owned()),
        reasoning_effort: Some(ReasoningEffort::new("high").expect("valid effort")),
        service_tier: Some(OpenAiServiceTier::Priority),
        alias: "openai-compatible".to_owned(),
        protocol: OpenAiProtocol::Responses,
        base_url: Some("https://api.example.test/v1".to_owned()),
        files_api_enabled: None,
        headers: merry::providers::ProviderHeaders::default(),
        extra_body: merry::providers::ProviderExtraBody::default(),
        api_key: ApiKeySource::File(PathBuf::from(
            "/home/alice/.local/share/merry/providers/secrets/openai.key",
        )),
    };
    let file_debug = format!("{file_provider:?}");
    assert!(file_debug.contains("openai.key"));
    assert!(!file_debug.contains("sk-"));

    let inline_provider = EffectiveOpenAiProviderConfig {
        api_key: ApiKeySource::Inline(
            SecretString::new("MERRY_API_KEY", "sk-secret-inline").expect("valid key"),
        ),
        ..file_provider
    };
    let inline_debug = format!("{inline_provider:?}");
    assert!(inline_debug.contains("<redacted>"));
    assert!(!inline_debug.contains("sk-secret-inline"));
}

#[test]
fn provider_tier_and_speed_enforce_kind_protocol_and_key_boundaries() {
    for sp in ["fast", "standard"] {
        let toml = format!(
            "version = 1\n[providers.c]\ntype = \"anthropic\"\nspeed = \"{sp}\"\napi_key_file = \"s/c.key\"\n"
        );
        let cfg = load_managed(None, &toml);
        assert_eq!(cfg.provider_profile("c").unwrap().tier(), Some(sp));
        let ok = matches!(cfg.provider_by_alias("c").unwrap(), EffectiveProviderConfig::Anthropic(ref c) if c.speed.map(AnthropicSpeed::as_str) == Some(sp));
        assert!(ok);
    }
    let reject = |kind: &str, kv: &str, needle: &str| {
        let k = if kind == "chatgpt-plan" {
            ""
        } else {
            "api_key_file = \"s/k.key\"\n"
        };
        let toml = format!("version = 1\n[providers.p]\ntype = \"{kind}\"\n{kv}\n{k}");
        let err = load_managed(None, &toml).provider_profile("p").unwrap_err();
        assert!(err.to_string().contains(needle), "{err}");
    };
    reject("anthropic", "service_tier = \"fast\"", "use speed instead");
    reject("anthropic", "speed = \"ultrafast\"", "expected one of");
    reject(
        "openai-compatible",
        "speed = \"fast\"",
        "use service_tier instead",
    );
    reject(
        "chatgpt-plan",
        "speed = \"fast\"",
        "use service_tier instead",
    );
    for bad in ["fast", "auto", "flex", "scale"] {
        reject(
            "chatgpt-plan",
            &format!("service_tier = \"{bad}\""),
            "expected one of",
        );
    }
}

#[test]
fn chatgpt_plan_config_parses_service_tier_and_rejects_disallowed_fields() {
    let cfg = load_managed(
        None,
        "version = 1\n[providers.chatgpt]\ndisplay_name = \"ChatGPT\"\ndefault_model = \"gpt-5.4\"\ntype = \"chatgpt-plan\"\nreasoning_effort = \"medium\"\nservice_tier = \"ultrafast\"\n",
    );
    let profile = cfg.provider_profile("chatgpt").expect("chatgpt profile");
    assert_eq!(
        (
            profile.kind(),
            profile.display_name(),
            profile.protocol(),
            profile.tier()
        ),
        (
            ConfiguredProviderKind::ChatGptPlan,
            "ChatGPT",
            None,
            Some("ultrafast")
        )
    );
    assert!(matches!(
        cfg.provider_by_alias("chatgpt").expect("chatgpt effective provider"),
        EffectiveProviderConfig::ChatGptPlan(ref c) if c.service_tier == Some(OpenAiServiceTier::Ultrafast)
    ));
    for bad in [
        "api_key_file = \"secrets/k.key\"",
        "protocol = \"responses\"",
        "api_version = \"2023-06-01\"",
        "default_max_output_tokens = 1024",
        "[providers.chatgpt.headers]\nX-Test = \"1\"",
        "[providers.chatgpt.extra_body]\nstore = true",
    ] {
        let m = format!("version = 1\n[providers.chatgpt]\ntype = \"chatgpt-plan\"\n{bad}\n");
        assert!(
            load_managed(None, &m).provider_by_alias("chatgpt").is_err(),
            "{bad}"
        );
    }
}

#[test]
fn provider_headers_and_extra_body_validate_toml_boundaries_and_redact_debug() {
    let cfg = load_managed(
        None,
        r#"
version = 1
[providers.openrouter]
type = "openai-compatible"
api_key_file = "secrets/openrouter.key"
[providers.openrouter.headers]
X-Gateway-Secret = "super-secret-header-token"
X-Session-Id = "${session_id}"
[providers.openrouter.extra_body]
transforms = ["middle-out"]
[providers.openrouter.extra_body.provider]
secret_tag = "super-secret-body-value"
"#,
    );
    let debug = format!("{cfg:?}");
    assert!(debug.contains("X-Gateway-Secret") && !debug.contains("super-secret-header-token"));
    assert!(debug.contains("provider") && !debug.contains("super-secret-body-value"));
    assert!(matches!(
        cfg.provider_by_alias("openrouter").unwrap(),
        EffectiveProviderConfig::OpenAiCompatible(c)
            if !c.headers.is_empty() && !c.extra_body.is_empty()
    ));

    // TOML-specific rejections: datetime and deep nesting before ProviderExtraBody::new.
    for (snippet, needle) in [
        ("created_at = 2026-12-10T12:00:00Z", "datetime"),
        ("a.b.c.d.e.f.g.h.leaf = 1", "maximum nesting depth"),
    ] {
        let toml = format!(
            "version = 1\n[providers.p]\ntype = \"openai-compatible\"\napi_key_file = \"s/p.key\"\n[providers.p.extra_body]\n{snippet}\n"
        );
        let err = load_managed(None, &toml)
            .provider_by_alias("p")
            .unwrap_err();
        assert!(err.to_string().contains(needle), "{err}");
    }
}

#[test]
fn retry_policy_parses_wait_on_quota_exhausted_and_preserves_coding_defaults_with_preferences() {
    use crate::{
        preferences::TuiPreferences, runtime_selection::effective_retry_policy_with_preferences,
    };
    let paths = XdgPaths::from_parts(home(), None, None);
    let enabled_cfg = MerryConfig::load_with_managed_from_text(
        Some(
            r#"
[providers.retry]
enabled = true
wait_on_quota_exhausted = true
"#,
        ),
        None,
        &paths,
    )
    .expect("config should parse")
    .expect("config should exist");
    let parsed = enabled_cfg
        .provider_retry_policy()
        .expect("retry policy should validate")
        .expect("retry section present");
    assert!(parsed.enabled());
    assert!(parsed.quota_wait_enabled());

    // When config omits `[providers.retry]`, live TUI preferences must fall back
    // to `coding_agent_default()` (enabled = true), never `ModelRetryPolicy::disabled()`.
    let mut prefs = TuiPreferences::default();
    let default_live = effective_retry_policy_with_preferences(None, Some(&prefs));
    assert!(default_live.can_retry());
    assert!(!default_live.quota_wait_enabled());

    prefs.wait_on_quota_exhausted = Some(true);
    let quota_enabled_live = effective_retry_policy_with_preferences(None, Some(&prefs));
    assert!(quota_enabled_live.can_retry());
    assert!(quota_enabled_live.quota_wait_enabled());

    // TUI `Some(false)` overrides config `wait_on_quota_exhausted = true`.
    prefs.wait_on_quota_exhausted = Some(false);
    let overridden = effective_retry_policy_with_preferences(Some(parsed), Some(&prefs));
    assert!(!overridden.quota_wait_enabled());
}
