use super::*;
use crate::coding::{AutoFallback, PermissionMode, SandboxMode};
use crate::config::{
    BrandMarkMode, ConfiguredProviderKind, CopyButtonPosition, HeaderItemKind, TextSizingMode,
};
use merry::providers::{OpenAiProtocol, ReasoningEffort};
use std::path::PathBuf;

#[test]
fn settings_defaults_keep_reasoning_effort_per_provider() {
    let paths = crate::config::XdgPaths::from_parts(PathBuf::from("/home/alice"), None, None);
    let config = crate::config::MerryConfig::load_with_managed_from_text(
        Some(
            r#"
[providers.default]
provider = "compat"
model = "gpt-test"
reasoning_effort = "high"
"#,
        ),
        Some(
            r#"
version = 1

[providers.compat]
type = "openai-compatible"
reasoning_effort = "low"
api_key_file = "managed/secrets/compat.key"

[providers.alt]
type = "openai-compatible"
reasoning_effort = "max ultra"
api_key_file = "managed/secrets/alt.key"
"#,
        ),
        &paths,
    )
    .expect("config should parse")
    .expect("config should exist");

    let defaults =
        TuiSettingsDefaults::from_config(Some(&config)).expect("settings defaults should load");

    assert_eq!(
        defaults
            .reasoning_effort_for_provider(Some("compat"))
            .map(ReasoningEffort::as_str),
        Some("high")
    );
    assert_eq!(
        defaults
            .reasoning_effort_for_provider(Some("alt"))
            .map(ReasoningEffort::as_str),
        Some("max ultra")
    );
}

#[test]
fn settings_defaults_fall_back_to_sole_configured_provider_when_default_table_absent() {
    let paths = crate::config::XdgPaths::from_parts(PathBuf::from("/home/alice"), None, None);
    let config = crate::config::MerryConfig::load_with_managed_from_text(
        None,
        Some(
            r#"
version = 1

[providers.chatgpt]
type = "chatgpt-plan"
default_model = "gpt-5.4"
"#,
        ),
        &paths,
    )
    .expect("config should parse")
    .expect("config should exist");

    let defaults =
        TuiSettingsDefaults::from_config(Some(&config)).expect("settings defaults should load");
    assert_eq!(defaults.provider.as_deref(), Some("chatgpt"));
    assert_eq!(defaults.model.as_deref(), Some("gpt-5.4"));
}

#[tokio::test]
async fn preferences_store_round_trips_tui_roles_and_permissions() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let store = TuiPreferencesStore::new(temp.path().join("merry/tui-preferences.toml"));
    let mut preferences = TuiPreferences {
        code_theme: CodeTheme::CatppuccinMocha,
        animations: Some(false),
        brand_mark: Some(BrandMarkMode::Snowflake),
        max_reading_width: Some(120),
        text_sizing: Some(TextSizingMode::Auto),
        header_items: Some(vec![HeaderItemKind::Model, HeaderItemKind::Tokens]),
        mouse_scroll_lines: Some(6),
        show_successful_command_output: Some(false),
        copy_button_position: Some(CopyButtonPosition::BottomLeft),
        keymap: BTreeMap::from([("toggle_plan".to_owned(), "ctrl+k".to_owned())]),
        provider: Some("anthropic".to_owned()),
        context_compaction_model: Some(RoleModelOverride {
            provider: Some("compat".to_owned()),
            model: Some("gpt-5-mini".to_owned()),
            reasoning_effort: None,
        }),
        approval_review_model: Some(RoleModelOverride {
            provider: Some("compat".to_owned()),
            model: Some("gpt-5-nano".to_owned()),
            reasoning_effort: None,
        }),
        subagent_default_model: Some(RoleModelOverride {
            provider: Some("anthropic".to_owned()),
            model: Some("claude-sonnet".to_owned()),
            reasoning_effort: Some(ReasoningEffort::new("medium").expect("valid effort")),
        }),
        subagent_roles: BTreeMap::from([(
            "explore".to_owned(),
            SubagentRolePreferenceOverride {
                enabled: Some(true),
                provider: Some("compat".to_owned()),
                model: Some("gpt-5-mini".to_owned()),
                reasoning_effort: Some(ReasoningEffort::new("low").expect("valid effort")),
                max_model_turns: Some(12),
                timeout_secs: Some(180),
            },
        )]),
        retained_model_turns: Some(4),
        subagents_enabled: Some(true),
        subagent_max_threads: Some(6),
        subagent_limit_behavior: Some(SubagentLimitBehaviorPref::Fail),
        max_parallel_tool_calls: Some(8),
        permissions: TuiPermissionPreferences {
            sandbox: Some(SandboxMode::Workspace),
            permission_mode: Some(PermissionMode::Auto),
            auto_fallback: Some(AutoFallback::Deny),
            network: Some(merry::permissions::CapabilityPolicy::Deny),
            ssh_agent: Some(merry::permissions::CapabilityPolicy::Allow),
            gpg_agent: Some(merry::permissions::CapabilityPolicy::Ask),
            dbus: Some(merry::permissions::CapabilityPolicy::Deny),
        },
        ..TuiPreferences::default()
    };
    preferences
        .set_model_for_provider("anthropic", Some("claude-test"))
        .expect("valid model preference");
    preferences
        .set_reasoning_effort_for_model(
            "anthropic",
            "claude-test",
            Some(ReasoningEffort::new("high").unwrap()),
        )
        .expect("valid reasoning preference");
    preferences
        .set_context_window_for_model(
            "anthropic",
            "claude-test",
            std::num::NonZeroU64::new(272_000),
        )
        .expect("valid context window preference");
    use ConfiguredProviderKind as K;
    preferences
        .set_tier_for_provider("anthropic", K::Anthropic, None, Some("fast"))
        .unwrap();
    let proto = Some(OpenAiProtocol::Responses);
    preferences
        .set_tier_for_provider("compat", K::OpenAiCompatible, proto, Some("ultrafast"))
        .unwrap();
    store.save(&preferences).await.expect("preferences save");
    let raw = tokio::fs::read_to_string(store.path()).await.unwrap();
    assert!(raw.contains("speed = \"fast\"") && raw.contains("service_tier = \"ultrafast\""));
    let loaded = store.load().await.expect("preferences load");
    assert_eq!(loaded, preferences);
    assert_eq!(
        loaded.tier_for_provider("anthropic", K::Anthropic, None),
        Some("fast")
    );
    assert_eq!(
        loaded.tier_for_provider("compat", K::OpenAiCompatible, proto),
        Some("ultrafast")
    );
    assert_eq!(
        loaded.tier_for_provider(
            "compat",
            K::OpenAiCompatible,
            Some(OpenAiProtocol::ChatCompletions)
        ),
        None
    );
    assert_eq!(loaded.tier_for_provider("compat", K::Anthropic, None), None);
    assert_eq!(
        loaded.tier_for_provider("anthropic", K::OpenAiCompatible, None),
        None
    );
    let mut cleaned = loaded.clone();
    assert!(cleaned.clear_unsupported_tier(
        "compat",
        K::OpenAiCompatible,
        Some(OpenAiProtocol::ChatCompletions)
    ));
    assert_eq!(
        cleaned.tier_for_provider("compat", K::OpenAiCompatible, proto),
        None
    );
    assert!(store.path().is_file());
}

#[tokio::test]
async fn migrates_legacy_model_into_the_selected_provider_history() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let path = temp.path().join("merry/tui-preferences.toml");
    tokio::fs::create_dir_all(path.parent().expect("preferences parent"))
        .await
        .expect("preferences parent");
    tokio::fs::write(
        &path,
        r#"
version = 1
provider = "opencode"
model = "deepseek-v4-pro"
"#,
    )
    .await
    .expect("v1 preferences");
    let store = TuiPreferencesStore::new(path);

    let migrated = store
        .load_with_default_provider(Some("anthropic"))
        .await
        .expect("v1 preferences should migrate");

    assert_eq!(migrated.provider.as_deref(), Some("opencode"));
    assert_eq!(
        migrated.model_for_provider("opencode"),
        Some("deepseek-v4-pro")
    );
    assert_eq!(migrated.model_for_provider("anthropic"), None);
}

#[tokio::test]
async fn migrates_version_two_reasoning_only_to_its_selected_provider() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let path = temp.path().join("merry/tui-preferences.toml");
    tokio::fs::create_dir_all(path.parent().expect("preferences parent"))
        .await
        .expect("preferences parent");
    tokio::fs::write(
        &path,
        r#"
version = 2
provider = "opencode"
models = { opencode = "model-a", anthropic = "model-b" }
reasoning_effort = "max ultra"
"#,
    )
    .await
    .expect("v2 preferences");
    let store = TuiPreferencesStore::new(path);

    let migrated = store
        .load_with_default_provider(Some("anthropic"))
        .await
        .expect("v2 preferences should migrate");

    assert_eq!(migrated.model_for_provider("opencode"), Some("model-a"));
    assert_eq!(migrated.model_for_provider("anthropic"), Some("model-b"));
    assert_eq!(
        migrated
            .reasoning_effort_for_model("opencode", "model-a")
            .map(ReasoningEffort::as_str),
        Some("max ultra")
    );
    assert_eq!(
        migrated.reasoning_effort_for_model("anthropic", "model-b"),
        None
    );
}

#[tokio::test]
async fn migrates_version_three_global_window_and_provider_reasoning_into_per_model_slots() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let path = temp.path().join("merry/tui-preferences.toml");
    tokio::fs::create_dir_all(path.parent().expect("preferences parent"))
        .await
        .expect("preferences parent");
    tokio::fs::write(
        &path,
        r#"
version = 3
provider = "compat"
context_window_tokens = 128000

[provider_states.compat]
reasoning_effort = "high"

[provider_states.anthropic]
model = "claude-opus-4-6"
reasoning_effort = "medium"
"#,
    )
    .await
    .expect("v3 preferences");
    let store = TuiPreferencesStore::new(path);

    let migrated = store
        .load_with_defaults(Some("compat"), |alias| {
            (alias == "compat").then(|| "gpt-5.4".to_owned())
        })
        .await
        .expect("v3 preferences should migrate");

    assert_eq!(
        migrated
            .context_window_for_model("compat", "gpt-5.4")
            .map(std::num::NonZeroU64::get),
        Some(128_000)
    );
    assert_eq!(
        migrated.context_window_for_model("anthropic", "claude-opus-4-6"),
        None
    );
    assert_eq!(
        migrated
            .reasoning_effort_for_model("compat", "gpt-5.4")
            .map(ReasoningEffort::as_str),
        Some("high")
    );
    assert_eq!(
        migrated
            .reasoning_effort_for_model("anthropic", "claude-opus-4-6")
            .map(ReasoningEffort::as_str),
        Some("medium")
    );
}

#[test]
fn per_model_overrides_isolate_models_and_prune_on_reset() {
    let mut preferences = TuiPreferences::default();
    preferences
        .set_context_window_for_model("proxy", "model-a", std::num::NonZeroU64::new(64_000))
        .expect("set a");
    preferences
        .set_context_window_for_model("proxy", "model-b", std::num::NonZeroU64::new(1_000_000))
        .expect("set b");
    assert_eq!(
        preferences
            .context_window_for_model("proxy", "model-a")
            .map(std::num::NonZeroU64::get),
        Some(64_000)
    );
    assert_eq!(
        preferences
            .context_window_for_model("proxy", "model-b")
            .map(std::num::NonZeroU64::get),
        Some(1_000_000)
    );
    preferences
        .set_context_window_for_model("proxy", "model-a", None)
        .expect("reset a");
    assert_eq!(
        preferences.context_window_for_model("proxy", "model-a"),
        None
    );
    assert_eq!(
        preferences
            .context_window_for_model("proxy", "model-b")
            .map(std::num::NonZeroU64::get),
        Some(1_000_000)
    );
    assert!(
        preferences
            .set_context_window_for_model("proxy", "bad\nmodel", std::num::NonZeroU64::new(64_000))
            .is_err()
    );
}

#[test]
fn clear_provider_state_cleans_dangling_role_bindings() {
    let mut preferences = TuiPreferences {
        provider: Some("old".to_owned()),
        context_compaction_model: Some(RoleModelOverride {
            provider: Some("old".to_owned()),
            model: Some("gpt-old".to_owned()),
            reasoning_effort: None,
        }),
        subagent_roles: BTreeMap::from([(
            "explore".to_owned(),
            SubagentRolePreferenceOverride {
                enabled: Some(true),
                provider: Some("old".to_owned()),
                model: Some("gpt-old".to_owned()),
                reasoning_effort: None,
                max_model_turns: Some(10),
                timeout_secs: None,
            },
        )]),
        ..TuiPreferences::default()
    };
    preferences
        .set_model_for_provider("old", Some("gpt-old"))
        .expect("valid");

    preferences
        .clear_provider_state("old")
        .expect("clear should succeed");

    assert_eq!(preferences.model_for_provider("old"), None);
    assert_eq!(preferences.context_compaction_model, None);
    let explore = preferences
        .subagent_roles
        .get("explore")
        .expect("non-provider overrides survive");
    assert_eq!(explore.provider, None);
    assert_eq!(explore.model, None);
    assert_eq!(explore.max_model_turns, Some(10));
}

#[test]
fn provider_state_keeps_one_model_and_reasoning_pair() {
    let mut preferences = TuiPreferences::default();
    preferences
        .set_model_and_reasoning_for_provider(
            "opencode",
            "model-a",
            ReasoningEffort::new("high").expect("valid effort"),
        )
        .expect("valid provider state");
    preferences
        .set_model_and_reasoning_for_provider(
            "opencode",
            "model-b",
            ReasoningEffort::new("max ultra").expect("valid effort"),
        )
        .expect("valid provider state");

    assert_eq!(preferences.model_for_provider("opencode"), Some("model-b"));
    assert_eq!(
        preferences
            .reasoning_effort_for_model("opencode", "model-a")
            .map(ReasoningEffort::as_str),
        Some("high")
    );
    assert_eq!(
        preferences
            .reasoning_effort_for_model("opencode", "model-b")
            .map(ReasoningEffort::as_str),
        Some("max ultra")
    );
}

#[tokio::test]
async fn loads_legacy_boolean_permission_preferences_as_capability_policies() {
    use merry::permissions::CapabilityPolicy;

    let temp = tempfile::tempdir().expect("tempdir should be created");
    let path = temp.path().join("merry/tui-preferences.toml");
    tokio::fs::create_dir_all(path.parent().expect("preferences parent"))
        .await
        .expect("preferences parent");
    tokio::fs::write(
        &path,
        r#"
version = 3

[permissions]
network = false
ssh_agent = true
gpg_agent = false
dbus = true
"#,
    )
    .await
    .expect("write legacy preferences");

    let store = TuiPreferencesStore::new(path);
    let loaded = store.load().await.expect("legacy preferences should load");
    assert_eq!(loaded.permissions.network, Some(CapabilityPolicy::Deny));
    assert_eq!(loaded.permissions.ssh_agent, Some(CapabilityPolicy::Allow));
    assert_eq!(loaded.permissions.gpg_agent, Some(CapabilityPolicy::Ask));
    assert_eq!(loaded.permissions.dbus, Some(CapabilityPolicy::Allow));
}
