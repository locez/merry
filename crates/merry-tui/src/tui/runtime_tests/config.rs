use super::*;
use crate::config::XdgPaths;
use crate::runtime_selection::{ConfigProviderOverrides, resolve_config_provider_selection};

fn load_provider_config(
    default_extra: &str,
    alt_extra: Option<&str>,
) -> (tempfile::TempDir, MerryConfig) {
    let temp = tempfile::tempdir().expect("tempdir");
    let config_toml = format!(
        "[providers.default]\nprovider = \"compat\"\nmodel = \"gpt-test\"\n{default_extra}\n"
    );
    let mut managed_toml = String::from(
        "version = 1\n\n[providers.compat]\ntype = \"openai-compatible\"\napi_key_file = \"secrets/compat.key\"\n",
    );
    if let Some(alt) = alt_extra {
        managed_toml.push_str(&format!(
            "\n[providers.alt]\ntype = \"openai-compatible\"\ndefault_model = \"alt-model\"\napi_key_file = \"secrets/alt.key\"\n{alt}\n"
        ));
    }
    let paths = XdgPaths::from_parts(
        std::path::PathBuf::from("/home/alice"),
        Some(temp.path().join("config")),
        Some(temp.path().join("state")),
    )
    .with_data_home(temp.path().join("data"));
    std::fs::create_dir_all(paths.managed_secrets_dir()).expect("secrets dir");
    std::fs::write(
        paths.managed_secrets_dir().join("compat.key"),
        "sk-compat\n",
    )
    .expect("compat key");
    std::fs::write(paths.managed_secrets_dir().join("alt.key"), "sk-alt\n").expect("alt key");
    let config =
        MerryConfig::load_with_managed_from_text(Some(&config_toml), Some(&managed_toml), &paths)
            .expect("config should parse")
            .expect("config should exist");
    (temp, config)
}

#[test]
fn default_tui_session_id_is_filesystem_safe() {
    let session_id = default_tui_session_id();

    assert!(!session_id.as_str().is_empty());
    assert!(
        session_id
            .as_str()
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    );
}

#[test]
fn tui_reasoning_preference_overrides_provider_default() {
    let (_temp, config) = load_provider_config("reasoning_effort = \"low\"", None);
    let mut preferences = TuiPreferences::default();
    preferences
        .set_reasoning_effort_for_model(
            "compat",
            "gpt-test",
            Some(merry::providers::ReasoningEffort::new("high").unwrap()),
        )
        .expect("reasoning preference should be valid");

    let resolved = resolve_config_provider_selection(
        &config,
        Some(&preferences),
        &ConfigProviderOverrides::default(),
        None,
        None,
        &SiwcStorePool::new(),
        usage_error,
    )
    .expect("provider selection should resolve");

    assert_eq!(
        resolved
            .generation
            .reasoning_effort()
            .map(|effort| effort.as_str()),
        Some("high")
    );
}

#[test]
fn selected_provider_reasoning_effort_is_used_when_preference_is_inherited() {
    let (_temp, config) = load_provider_config("", Some("reasoning_effort = \"high\""));
    let mut preferences = TuiPreferences::default();
    preferences.provider = Some("alt".to_owned());

    let resolved = resolve_config_provider_selection(
        &config,
        Some(&preferences),
        &ConfigProviderOverrides::default(),
        None,
        None,
        &SiwcStorePool::new(),
        usage_error,
    )
    .expect("provider selection should resolve");

    assert_eq!(
        resolved
            .generation
            .reasoning_effort()
            .map(|effort| effort.as_str()),
        Some("high")
    );
}

#[test]
fn selected_provider_does_not_inherit_the_default_provider_service_tier() {
    let (_temp, config) = load_provider_config("service_tier = \"priority\"", Some(""));

    assert_eq!(
        config
            .effective_provider_tier("alt")
            .expect("alt tier lookup"),
        None
    );
    assert_eq!(
        config.effective_provider_tier("compat").unwrap(),
        Some("priority")
    );
}

#[test]
fn tui_compaction_strategies_only_change_retained_model_turns() {
    let paths = XdgPaths::from_parts(std::path::PathBuf::from("/home/alice"), None, None);
    let config = MerryConfig::load_optional_from_text(
        Some(
            "[runtime.auto_compaction]\ntarget_output_tokens = 9000\nmax_accepted_output_bytes = 72000\nretained_model_turns = 5\n",
        ),
        &paths,
    )
    .expect("config should parse")
    .expect("config should exist");

    for (strategy, expected_turns) in [
        (crate::tui::preferences::CompactionStrategy::Compact, 3),
        (crate::tui::preferences::CompactionStrategy::Balanced, 5),
        (
            crate::tui::preferences::CompactionStrategy::PreserveDetail,
            7,
        ),
    ] {
        let mut preferences = TuiPreferences::default();
        preferences.compaction_strategy = Some(strategy);
        let policy = automatic_compaction_with_preferences(Some(&config), Some(&preferences))
            .expect("TUI compaction config should build")
            .policy();

        assert_eq!(policy.retained_model_turns(), expected_turns);
        assert_eq!(policy.target_output_tokens(), Some(9_000));
        assert_eq!(policy.max_accepted_output_bytes(), Some(72_000));
    }
}
