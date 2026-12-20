use super::*;
use crate::config::{MerryConfig, XdgPaths};
use merry::providers::ModelName;

#[tokio::test]
async fn managed_store_keeps_duplicate_endpoints_under_different_aliases() {
    let temp = tempfile::tempdir().expect("temp dir");
    let paths = XdgPaths::from_parts(
        temp.path().join("home"),
        Some(temp.path().join("config")),
        Some(temp.path().join("state")),
    );
    let store = ManagedProviderStore::new(&paths);
    let first = ManagedProviderDefinition::new(
        ProviderAlias::new("opencode-work").expect("valid alias"),
        "OpenCode Work",
        ModelName::new("deepseek-v4-pro").expect("valid model"),
        ConfiguredProviderKind::OpenAiCompatible,
        Some(OpenAiProtocol::ChatCompletions),
        "https://opencode.example.test/v1",
    )
    .expect("valid provider");
    let second = ManagedProviderDefinition::new(
        ProviderAlias::new("opencode-personal").expect("valid alias"),
        "OpenCode Personal",
        ModelName::new("claude-sonnet-test").expect("valid model"),
        ConfiguredProviderKind::OpenAiCompatible,
        Some(OpenAiProtocol::Responses),
        "https://opencode.example.test/v1",
    )
    .expect("valid provider");

    store.upsert(first, "sk-work").await.expect("first save");
    store
        .upsert(second, "sk-personal")
        .await
        .expect("second save");

    let registry = tokio::fs::read_to_string(paths.managed_providers_file())
        .await
        .expect("registry should exist");
    assert!(registry.contains("[providers.opencode-work]"));
    assert!(registry.contains("[providers.opencode-personal]"));
    assert!(!registry.contains("sk-work"));
    assert!(!registry.contains("sk-personal"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        assert_eq!(
            std::fs::metadata(paths.managed_config_dir())
                .expect("managed directory metadata")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(paths.managed_secrets_dir())
                .expect("secrets directory metadata")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(paths.managed_providers_file())
                .expect("registry metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let mut secrets = std::fs::read_dir(paths.managed_secrets_dir()).expect("secret entries");
        while let Some(entry) = secrets.next().transpose().expect("secret entry") {
            assert_eq!(
                entry
                    .metadata()
                    .expect("secret metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    let config = crate::config::MerryConfig::load_optional(&paths)
        .expect("merged config should load")
        .expect("providers should exist");
    assert_eq!(
        config
            .provider_profile("opencode-work")
            .expect("work profile")
            .display_name(),
        "OpenCode Work"
    );
    assert_eq!(
        config
            .provider_profile("opencode-personal")
            .expect("personal profile")
            .display_name(),
        "OpenCode Personal"
    );
    assert_eq!(
        config
            .provider_profile("opencode-work")
            .expect("work profile")
            .protocol(),
        Some(OpenAiProtocol::ChatCompletions)
    );
    assert_eq!(
        config
            .provider_profile("opencode-personal")
            .expect("personal profile")
            .protocol(),
        Some(OpenAiProtocol::Responses)
    );
}

#[tokio::test]
async fn failed_registry_replace_preserves_previous_registry_and_secret() {
    let temp = tempfile::tempdir().expect("temp dir");
    let paths = XdgPaths::from_parts(
        temp.path().join("home"),
        Some(temp.path().join("config")),
        Some(temp.path().join("state")),
    );
    let store = ManagedProviderStore::new(&paths);
    let definition = || {
        ManagedProviderDefinition::new(
            ProviderAlias::new("opencode").expect("valid alias"),
            "OpenCode",
            ModelName::new("deepseek-v4-pro").expect("valid model"),
            ConfiguredProviderKind::OpenAiCompatible,
            Some(OpenAiProtocol::ChatCompletions),
            "https://opencode.example.test/v1",
        )
        .expect("valid provider")
    };
    store
        .upsert(definition(), "sk-original")
        .await
        .expect("initial save");
    let original_registry = tokio::fs::read(paths.managed_providers_file())
        .await
        .expect("original registry");
    let original_secrets = secret_file_names(&paths).await;

    let error = store
        .with_registry_replace_failure_for_test()
        .upsert(definition(), "sk-replacement")
        .await
        .expect_err("injected replacement should fail");

    assert!(
        error
            .to_string()
            .contains("injected registry replacement failure")
    );
    assert_eq!(
        tokio::fs::read(paths.managed_providers_file())
            .await
            .expect("registry remains"),
        original_registry
    );
    assert_eq!(secret_file_names(&paths).await, original_secrets);
}

#[tokio::test]
async fn managed_store_updates_provider_without_rewriting_retained_secret() {
    let temp = tempfile::tempdir().expect("temp dir");
    let paths = XdgPaths::from_parts(
        temp.path().join("home"),
        Some(temp.path().join("config")),
        Some(temp.path().join("state")),
    );
    let store = ManagedProviderStore::new(&paths);
    let alias = ProviderAlias::new("opencode").expect("valid alias");
    store
        .upsert(
            ManagedProviderDefinition::new(
                alias.clone(),
                "OpenCode",
                ModelName::new("model-a").expect("valid model"),
                ConfiguredProviderKind::OpenAiCompatible,
                Some(OpenAiProtocol::ChatCompletions),
                "https://old.example.test/v1",
            )
            .expect("valid provider"),
            "sk-retained",
        )
        .await
        .expect("initial save");
    let original_secrets = secret_file_names(&paths).await;
    // Empty headers/extra_body tables are omitted on initial save; hand-edited
    // headers + mixed nested extra_body (sub-tables before scalars) survive update().
    let initial_raw = std::fs::read_to_string(paths.managed_providers_file()).unwrap();
    assert!(!initial_raw.contains("headers") && !initial_raw.contains("extra_body"));
    std::fs::write(
        paths.managed_providers_file(),
        format!(
            "{initial_raw}\n[providers.opencode.headers]\nX-Sess = \"${{session_id}}\"\n\n[providers.opencode.extra_body]\ntransforms = [\"middle-out\"]\n\n[providers.opencode.extra_body.provider]\nallow_fallbacks = false\n\n[providers.opencode.extra_body.provider.alpha]\norder = [\"anthropic\"]\n"
        ),
    )
    .unwrap();

    store
        .update(
            &alias,
            ManagedProviderDefinition::new(
                alias.clone(),
                "OpenCode Edited",
                ModelName::new("model-b").expect("valid model"),
                ConfiguredProviderKind::OpenAiCompatible,
                Some(OpenAiProtocol::Responses),
                "https://new.example.test/v1",
            )
            .expect("valid provider"),
            None,
        )
        .await
        .expect("provider update");

    assert_eq!(secret_file_names(&paths).await, original_secrets);
    let secret = tokio::fs::read_to_string(
        paths
            .managed_secrets_dir()
            .join(original_secrets.first().expect("secret file")),
    )
    .await
    .expect("secret contents");
    assert_eq!(secret.trim(), "sk-retained");
    let config = MerryConfig::load_optional(&paths)
        .expect("config load")
        .expect("config exists");
    let profile = config.provider_profile("opencode").expect("profile");
    assert_eq!(profile.display_name(), "OpenCode Edited");
    assert_eq!(profile.protocol(), Some(OpenAiProtocol::Responses));
    assert_eq!(
        profile.default_model().map(ModelName::as_str),
        Some("model-b")
    );
    let crate::config::EffectiveProviderConfig::OpenAiCompatible(updated) =
        config.provider_by_alias("opencode").unwrap()
    else {
        panic!("expected openai-compatible");
    };
    assert!(!updated.headers.is_empty());
    let mut probe = serde_json::json!({});
    updated.extra_body.apply_to(&mut probe);
    assert_eq!(probe["transforms"], serde_json::json!(["middle-out"]));
    assert_eq!(
        probe["provider"]["alpha"]["order"],
        serde_json::json!(["anthropic"])
    );
}

#[tokio::test]
async fn upsert_chatgpt_plan_respects_existing_model_conflicts_and_readonly_files() {
    let temp = tempfile::tempdir().expect("temp dir");
    let paths = XdgPaths::from_parts(
        temp.path().join("home"),
        Some(temp.path().join("config")),
        Some(temp.path().join("state")),
    )
    .with_data_home(temp.path().join("data"));
    let store = ManagedProviderStore::new(&paths);
    let alias = ProviderAlias::new("chatgpt").expect("valid alias");
    let first_model = ModelName::new("gpt-5.4").expect("valid model");
    let second_model = ModelName::new("gpt-5.4-mini").expect("valid model");

    // 1. First upsert writes `[providers.chatgpt]` with discovered default_model.
    assert_eq!(
        store
            .upsert_chatgpt_plan(&alias, "ChatGPT", Some(&first_model), None)
            .await
            .expect("initial upsert"),
        UpsertChatGptPlanOutcome::Written
    );
    // 2. Patching individual settings preserves sibling fields and re-login upsert preserves them.
    use ChatGptPlanSettingPatch as Patch;
    for patch in [
        Patch::ReasoningEffort(Some(ReasoningEffort::new("high").unwrap())),
        Patch::ServiceTier(Some(OpenAiServiceTier::Ultrafast)),
        Patch::ReasoningEffort(Some(ReasoningEffort::new("medium").unwrap())),
    ] {
        store
            .patch_chatgpt_plan_setting(&alias, patch)
            .await
            .unwrap();
    }
    let flex = Patch::ServiceTier(Some(OpenAiServiceTier::Flex));
    assert!(
        store
            .patch_chatgpt_plan_setting(&alias, flex)
            .await
            .is_err()
    );
    assert_eq!(
        store
            .upsert_chatgpt_plan(&alias, "ChatGPT", Some(&second_model), None)
            .await
            .expect("second upsert"),
        UpsertChatGptPlanOutcome::Written
    );
    let config = MerryConfig::load_optional(&paths)
        .expect("load config")
        .expect("config exists");
    let profile = config.provider_profile("chatgpt").expect("chatgpt profile");
    assert_eq!(profile.kind(), ConfiguredProviderKind::ChatGptPlan);
    assert_eq!(
        profile.default_model().map(ModelName::as_str),
        Some("gpt-5.4")
    );
    assert_eq!(
        profile.reasoning_effort().map(ReasoningEffort::as_str),
        Some("medium")
    );
    assert_eq!(profile.tier(), Some("ultrafast"));

    // 3. Read-only `providers.toml` with compatible `chatgpt-plan` returns ReadOnlyExisting.
    let providers_file = paths.managed_providers_file();
    let original_perms = std::fs::metadata(&providers_file)
        .expect("meta")
        .permissions();
    let mut readonly_perms = original_perms.clone();
    readonly_perms.set_readonly(true);
    std::fs::set_permissions(&providers_file, readonly_perms).expect("set readonly");
    assert_eq!(
        store
            .upsert_chatgpt_plan(&alias, "ChatGPT", Some(&second_model), None)
            .await
            .expect("readonly compatible should succeed"),
        UpsertChatGptPlanOutcome::ReadOnlyExisting
    );
    let _ = std::fs::set_permissions(&providers_file, original_perms);

    // 4. Existing non-chatgpt-plan alias fails closed.
    let api_alias = ProviderAlias::new("openai").expect("valid alias");
    store
        .upsert(
            ManagedProviderDefinition::new(
                api_alias.clone(),
                "OpenAI",
                first_model.clone(),
                ConfiguredProviderKind::OpenAiCompatible,
                Some(OpenAiProtocol::Responses),
                "https://api.openai.com/v1",
            )
            .expect("valid def"),
            "sk-secret",
        )
        .await
        .expect("save api provider");
    let err = store
        .upsert_chatgpt_plan(&api_alias, "ChatGPT", Some(&first_model), None)
        .await
        .expect_err("must refuse overwriting non-chatgpt-plan alias");
    assert!(err.to_string().contains("refusing to overwrite"));
}

#[tokio::test]
async fn unsupported_managed_providers_version_reports_file_path() {
    let temp = tempfile::tempdir().expect("temp dir");
    let paths = XdgPaths::from_parts(
        temp.path().join("home"),
        Some(temp.path().join("config")),
        Some(temp.path().join("state")),
    )
    .with_data_home(temp.path().join("data"));
    let providers_file = paths.managed_providers_file();
    tokio::fs::create_dir_all(providers_file.parent().expect("providers parent"))
        .await
        .expect("create providers dir");
    tokio::fs::write(&providers_file, "version = 99\n")
        .await
        .expect("write unsupported providers.toml");

    let config_err = MerryConfig::load_optional(&paths)
        .expect_err("unsupported providers.toml version must fail config load");
    let config_msg = config_err.to_string();
    assert!(
        config_msg.contains(&providers_file.display().to_string()) && config_msg.contains("99"),
        "expected path and version in config error: {config_msg}"
    );

    let store_err = ManagedProviderStore::new(&paths)
        .delete(&ProviderAlias::new("demo").expect("valid alias"))
        .await
        .expect_err("unsupported providers.toml version must fail store load");
    let store_msg = store_err.to_string();
    assert!(
        store_msg.contains(&providers_file.display().to_string()) && store_msg.contains("99"),
        "expected path and version in store error: {store_msg}"
    );
}

async fn secret_file_names(paths: &XdgPaths) -> BTreeSet<std::ffi::OsString> {
    let mut names = BTreeSet::new();
    let mut entries = tokio::fs::read_dir(paths.managed_secrets_dir())
        .await
        .expect("secrets dir");
    while let Some(entry) = entries.next_entry().await.expect("secret entry") {
        names.insert(entry.file_name());
    }
    names
}
