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
api_key_file = "secrets/compat.key"

[providers.alt]
type = "openai-compatible"
reasoning_effort = "max ultra"
api_key_file = "secrets/alt.key"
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
        show_tips: Some(false),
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
async fn rejects_unsupported_preferences_versions_with_typed_error() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let path = temp.path().join("merry/tui-preferences.toml");
    tokio::fs::create_dir_all(path.parent().expect("preferences parent"))
        .await
        .expect("preferences parent");
    let store = TuiPreferencesStore::new(path.clone());

    for (version, body) in [
        (
            1,
            "version = 1\nprovider = \"opencode\"\nmodel = \"deepseek-v4-pro\"\n",
        ),
        (
            2,
            "version = 2\nprovider = \"opencode\"\nmodels = { opencode = \"model-a\" }\nreasoning_effort = \"high\"\n",
        ),
        (
            3,
            "version = 3\nprovider = \"compat\"\ncontext_window_tokens = 128000\n",
        ),
        (5, "version = 5\nfuture_field = true\n"),
    ] {
        tokio::fs::write(&path, body)
            .await
            .expect("write preferences");
        let error = store
            .load()
            .await
            .expect_err("non-v4 preferences must fail with UnsupportedVersion");
        assert!(
            matches!(
                &error,
                PreferencesError::UnsupportedVersion {
                    path: error_path,
                    path_version,
                    supported_version: 4,
                } if *path_version == version && error_path == &path
            ),
            "version {version}: unexpected error {error:?}"
        );
        let rendered = error.to_string();
        assert!(
            rendered.contains(&path.display().to_string()) && rendered.contains("Remove this file"),
            "version {version}: error should expose path and reset hint: {rendered}"
        );
    }

    tokio::fs::write(&path, "version = 4\nmax_reading_width = 10\n")
        .await
        .expect("write invalid v4 preferences");
    let invalid = store
        .load()
        .await
        .expect_err("out-of-range field must fail with InvalidFile");
    assert!(
        matches!(
            &invalid,
            PreferencesError::InvalidFile {
                path: error_path,
                ..
            } if error_path == &path
        ),
        "unexpected error: {invalid:?}"
    );
    assert!(invalid.to_string().contains(&path.display().to_string()));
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
async fn rejects_legacy_boolean_permission_preferences() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let path = temp.path().join("merry/tui-preferences.toml");
    tokio::fs::create_dir_all(path.parent().expect("preferences parent"))
        .await
        .expect("preferences parent");
    let store = TuiPreferencesStore::new(path.clone());

    for field in ["network", "ssh_agent", "gpg_agent", "dbus"] {
        tokio::fs::write(
            &path,
            format!("version = 4\n\n[permissions]\n{field} = true\n"),
        )
        .await
        .expect("write boolean preference");
        assert!(
            matches!(store.load().await, Err(PreferencesError::Parse { .. })),
            "boolean {field} preference must be rejected"
        );
    }
}

#[tokio::test]
async fn show_tips_preserves_v4_compat_and_config_precedence() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let path = temp.path().join("merry/tui-preferences.toml");
    tokio::fs::create_dir_all(path.parent().expect("preferences parent"))
        .await
        .expect("preferences parent");
    let store = TuiPreferencesStore::new(path.clone());

    // Existing v4 file without `show_tips` loads cleanly with `None`.
    tokio::fs::write(&path, "version = 4\ncode_theme = \"dracula\"\n")
        .await
        .expect("write legacy v4 preferences");
    let legacy = store.load().await.expect("v4 file without show_tips loads");
    assert_eq!(legacy.show_tips, None);

    // Default preferences omit `show_tips` when serialized.
    store
        .save(&TuiPreferences::default())
        .await
        .expect("default save");
    let raw_default = tokio::fs::read_to_string(&path).await.unwrap();
    assert!(!raw_default.contains("show_tips"));

    // Explicit `show_tips` values round-trip cleanly.
    let disabled = TuiPreferences {
        show_tips: Some(false),
        ..TuiPreferences::default()
    };
    store.save(&disabled).await.expect("disabled save");
    let loaded_disabled = store.load().await.expect("reload disabled");
    assert_eq!(loaded_disabled.show_tips, Some(false));

    let enabled = TuiPreferences {
        show_tips: Some(true),
        ..TuiPreferences::default()
    };
    store.save(&enabled).await.expect("enabled save");
    let loaded_enabled = store.load().await.expect("reload enabled");
    assert_eq!(loaded_enabled.show_tips, Some(true));

    // Precedence: default (true) < config.toml < tui-preferences.toml.
    let no_config = TuiSettingsDefaults::from_config(None).expect("no-config defaults");
    assert!(no_config.show_tips);

    let paths = crate::config::XdgPaths::from_parts(PathBuf::from("/home/alice"), None, None);
    let cfg_false = crate::config::MerryConfig::load_optional_from_text(
        Some("[tui]\nshow_tips = false"),
        &paths,
    )
    .expect("config parse")
    .expect("config present");
    let from_cfg_false =
        TuiSettingsDefaults::from_config(Some(&cfg_false)).expect("config defaults");
    assert!(!from_cfg_false.show_tips);
    assert!(!legacy.show_tips.unwrap_or(from_cfg_false.show_tips));
    assert!(loaded_enabled.show_tips.unwrap_or(from_cfg_false.show_tips));
    assert!(!loaded_disabled.show_tips.unwrap_or(no_config.show_tips));
}
