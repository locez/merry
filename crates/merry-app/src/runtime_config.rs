use crate::cli_error::{CliError, unexpected};
use crate::coding::ActionProcessBackendOptions;
use crate::config::{self, EffectiveLogSettings, MerryConfig, XdgPaths};
use crate::program_resume::OSC7577_ISOLATED_ENV_VARS;
use merry::coding::MemoryLayout;
use merry::paths::{HostPathPolicy, user_home_dir};
use merry::permissions::{CapabilityPolicy, HostIntegration};
use merry::process::{GpgAgentSockets, ProcessEnvIsolation};
use merry::providers::ReasoningEffort;
#[cfg(test)]
use merry::providers::{GenerationConfig, ServiceTier};
use merry::{CompactionConfig, HistoryRetention};
use std::{env, ffi::OsString, path::PathBuf};

pub fn validate_loaded_config(
    config: Option<&MerryConfig>,
    paths: &XdgPaths,
) -> Result<(), config::ConfigError> {
    let _ = paths.state_dir();
    let Some(config) = config else {
        return Ok(());
    };
    let _ = effective_log_settings(Some(config), paths)?;
    let _ = automatic_compaction_config(Some(config))?;
    let _ = history_retention_config(Some(config))?;
    let _ = subagents_config(Some(config))?;
    let _ = config.trusted_global_path_rules()?;
    let _ = config.permission_review_rules()?;
    let _ = config.process_environment_overrides()?;
    let _ = config.skill_roots()?;
    let _ = config.runtime_models()?;
    let _ = config.profile();
    let _ = config.cli_defaults()?;
    let tui_config = config.tui_config()?;
    crate::config::validate_tui_config(&tui_config)?;
    config.validate_provider_settings_if_present()?;
    Ok(())
}

pub fn effective_log_settings(
    config: Option<&MerryConfig>,
    paths: &XdgPaths,
) -> Result<Option<EffectiveLogSettings>, config::ConfigError> {
    config
        .map(|config| config.effective_log_settings(paths))
        .transpose()
        .map(Option::flatten)
}

pub fn automatic_compaction_config(
    config: Option<&MerryConfig>,
) -> Result<CompactionConfig, config::ConfigError> {
    config
        .map(MerryConfig::automatic_compaction_config)
        .transpose()
        .map(Option::unwrap_or_default)
}

pub fn history_retention_config(
    config: Option<&MerryConfig>,
) -> Result<HistoryRetention, config::ConfigError> {
    config
        .map(MerryConfig::history_retention)
        .transpose()
        .map(Option::unwrap_or_default)
}

pub fn subagents_config(
    config: Option<&MerryConfig>,
) -> Result<config::SubagentsConfig, config::ConfigError> {
    config
        .map(MerryConfig::subagents_config)
        .transpose()
        .map(Option::unwrap_or_default)
}

#[cfg(test)]
pub fn generation_config(
    config: Option<&MerryConfig>,
) -> Result<GenerationConfig, config::ConfigError> {
    let reasoning_effort = main_reasoning_effort(config)?;
    let service_tier = main_service_tier(config)?;
    Ok(GenerationConfig::default()
        .with_reasoning_effort(reasoning_effort)
        .with_service_tier(service_tier))
}

#[cfg(test)]
pub fn main_service_tier(
    config: Option<&MerryConfig>,
) -> Result<Option<ServiceTier>, config::ConfigError> {
    Ok(config
        .map(MerryConfig::configured_default_provider)
        .transpose()?
        .flatten()
        .and_then(|provider| provider.service_tier))
}

pub fn main_reasoning_effort(
    config: Option<&MerryConfig>,
) -> Result<Option<ReasoningEffort>, config::ConfigError> {
    Ok(config
        .map(MerryConfig::configured_default_provider)
        .transpose()?
        .flatten()
        .and_then(|provider| provider.reasoning_effort))
}

fn action_process_env_isolation() -> ProcessEnvIsolation {
    ProcessEnvIsolation::default()
        .extend_removed_vars(OSC7577_ISOLATED_ENV_VARS.into_iter().map(OsString::from))
        .expect("static OSC 7577 environment variable names are valid")
}

/// Builds the action backend inputs that need no asynchronous discovery.
///
/// GnuPG socket discovery has to run on the async runtime, so this is the
/// synchronous base for [`prepared_action_process_backend_options_with_overrides`], which every
/// product surface uses. Trusted global configuration preauthorizes those
/// paths here; the per-action endpoint checks still happen in the process backend.
fn action_process_backend_options(
    config: Option<&MerryConfig>,
    extra_denied_paths: &[PathBuf],
) -> Result<ActionProcessBackendOptions, config::ConfigError> {
    let home = config
        .map(|config| config.home().to_path_buf())
        .or_else(user_home_dir)
        .unwrap_or_else(|| {
            if cfg!(windows) {
                env::temp_dir()
            } else {
                PathBuf::from("/home/merry")
            }
        });
    let policy = host_path_policy_with_extra_denied(config, extra_denied_paths)?;
    let mut options = ActionProcessBackendOptions::new().with_default_development_baseline(&home);
    if let Some(config) = config {
        options = options.extend_path_rules(config.trusted_global_path_rules()?);
    }
    // Configured skill roots and durable memory stay writable; Merry's config
    // directory (`$XDG_CONFIG_HOME/merry`, containing `config.toml`) and
    // runtime state (`$XDG_STATE_HOME/merry`) stay read-only so sandboxed
    // actions can inspect config and history without mutating sandbox/policy
    // controls; managed credentials stay denied through the shared
    // HostPathPolicy.
    options = options.with_host_path_policy(&policy);
    let environment_overrides: Vec<(OsString, OsString)> = config
        .map(MerryConfig::process_environment_overrides)
        .transpose()?
        .unwrap_or_default()
        .into_iter()
        .map(|(name, value)| (OsString::from(name), OsString::from(value)))
        .collect();
    let network_policy = config.map_or(CapabilityPolicy::Ask, MerryConfig::network_policy);
    let browser_allow_local = config.is_none_or(MerryConfig::browser_allow_local);
    Ok(options
        .with_network_policy(network_policy)
        .with_browser_allow_local(browser_allow_local)
        .with_environment_overrides(environment_overrides)
        .with_env_isolation(action_process_env_isolation())
        // Trusted global config is the user's own preauthorization or denial
        // for the inner action sandbox; endpoints are still validated per action.
        .with_host_integrations(
            config
                .map(MerryConfig::host_integrations)
                .unwrap_or_default(),
        )
        .with_denied_host_integrations(
            config
                .map(MerryConfig::denied_host_integrations)
                .unwrap_or_default(),
        ))
}

pub fn host_path_policy(
    config: Option<&MerryConfig>,
) -> Result<HostPathPolicy, config::ConfigError> {
    host_path_policy_with_extra_denied(config, &[])
}

pub fn host_path_policy_with_extra_denied(
    config: Option<&MerryConfig>,
    extra_denied_paths: &[PathBuf],
) -> Result<HostPathPolicy, config::ConfigError> {
    let base = if let Some(config) = config {
        config.host_path_policy()?
    } else {
        XdgPaths::from_env()?.host_path_policy()
    };
    let memory_root = MemoryLayout::memory_root_from_env().ok();
    Ok(base
        .extend_denied(extra_denied_paths.iter().cloned())
        .with_durable_memory_root(memory_root))
}

/// Applies per-workspace persisted permissions (`extra_paths`, `allowed_domains`,
/// and `network`) onto base [`ActionProcessBackendOptions`].
///
/// Base `Deny` ceilings (from `config.toml` or `TuiProcessConfig::Local`) are
/// preserved: a workspace `network = "allow"` cannot override a base
/// `network = "deny"`, and saved workspace paths use
/// [`merry::permissions::PathAccessRuleSource::WorkspacePermissions`] so they
/// cannot override `TrustedGlobalConfig` hard ceilings or built-in product
/// protections.
#[must_use]
pub fn apply_workspace_permissions_to_backend_options(
    mut options: ActionProcessBackendOptions,
    workspace_permissions: &crate::workspace_permissions::WorkspacePermissions,
) -> ActionProcessBackendOptions {
    let extra_rules = workspace_permissions.path_access_rules();
    if !extra_rules.is_empty() {
        options = options.extend_path_rules(extra_rules);
    }
    let effective_network =
        workspace_permissions.effective_network_policy(options.network_policy());
    if !workspace_permissions.allowed_domains.is_empty() {
        options =
            options.with_allowed_domains(workspace_permissions.allowed_domains.iter().cloned());
    }
    options.with_network_policy(effective_network)
}

/// Applies permission overrides onto base [`ActionProcessBackendOptions`] in
/// strict monotonic precedence order:
///
/// `base (config.toml / host Deny ceiling) < workspace-permissions.json < tui-preferences.toml`
///
/// Any `CapabilityPolicy::Deny` configured in `base` acts as an unliftable
/// hard ceiling for both `workspace_permissions` and `overrides`. Otherwise,
/// explicit `overrides` (TUI preferences) strictly override saved workspace
/// permissions without allowing a lower layer to silently revive a relaxed
/// setting.
#[must_use]
pub fn apply_permission_layers_to_backend_options(
    mut options: ActionProcessBackendOptions,
    workspace_permissions: Option<&crate::workspace_permissions::WorkspacePermissions>,
    overrides: &crate::preferences::TuiPermissionPreferences,
) -> ActionProcessBackendOptions {
    let base_network_denied = options.network_policy() == CapabilityPolicy::Deny;
    let base_denied_integrations = options.denied_host_integrations().to_vec();

    if let Some(workspace) = workspace_permissions {
        options = apply_workspace_permissions_to_backend_options(options, workspace);
    }

    if let Some(network) = overrides.network
        && !base_network_denied
    {
        options = options.with_network_policy(network);
    }
    for (integration, override_policy) in [
        (HostIntegration::SshAgent, overrides.ssh_agent),
        (HostIntegration::GpgAgent, overrides.gpg_agent),
        (HostIntegration::SessionBus, overrides.dbus),
    ] {
        if let Some(policy) = override_policy
            && !base_denied_integrations.contains(&integration)
        {
            options = options.with_host_integration_policy(integration, policy);
        }
    }
    options
}

pub async fn prepared_action_process_backend_options_with_overrides(
    config: Option<&MerryConfig>,
    mode: crate::coding::SandboxMode,
    workspace_permissions: Option<&crate::workspace_permissions::WorkspacePermissions>,
    overrides: &crate::preferences::TuiPermissionPreferences,
    extra_denied_paths: &[PathBuf],
) -> Result<ActionProcessBackendOptions, CliError> {
    let base = action_process_backend_options(config, extra_denied_paths).map_err(unexpected)?;
    let options =
        apply_permission_layers_to_backend_options(base, workspace_permissions, overrides);
    if !mode.uses_action_sandbox() {
        return Ok(options);
    }
    let paths = XdgPaths::from_env().map_err(unexpected)?;
    let home = config
        .map(MerryConfig::home)
        .unwrap_or_else(|| paths.home());
    let gpg_enabled = options
        .host_integrations()
        .contains(&HostIntegration::GpgAgent);
    match GpgAgentSockets::discover(home, options.environment_overrides())
        .await
        .map_err(unexpected)?
    {
        Some(sockets) => {
            if gpg_enabled {
                sockets.validate_public_key_access().map_err(unexpected)?;
            }
            Ok(options.with_gpg_agent_sockets(sockets))
        }
        None if gpg_enabled => Err(unexpected(
            "gpg_agent requires gpgconf in PATH for socket discovery",
        )),
        None => Ok(options),
    }
}

#[cfg(all(test, feature = "sandbox", target_os = "linux"))]
mod network_tests;

#[cfg(all(
    test,
    feature = "sandbox",
    any(target_os = "linux", target_os = "macos")
))]
mod sandbox_tests;

#[cfg(test)]
mod tests {
    use super::{action_process_backend_options, generation_config, validate_loaded_config};
    use crate::config::{MerryConfig, XdgPaths};
    use merry::coding::MemoryLayout;
    use merry::permissions::PathAccessRuleSource;
    use merry::providers::ServiceTier;
    use std::{fs, path::PathBuf};

    #[test]
    fn configured_host_integrations_preauthorize_inner_actions() {
        use merry::permissions::HostIntegration;

        let paths = XdgPaths::from_parts(PathBuf::from("/home/alice"), None, None);
        let config = MerryConfig::load_optional_from_text(
            Some("[permissions]\nssh_agent = true\ngpg_agent = true\ndbus = true\n"),
            &paths,
        )
        .unwrap()
        .unwrap();
        // `MerryConfig::host_integrations()` parsing is covered by the config
        // module; this test owns the mapping into the action backend options.
        let options = action_process_backend_options(Some(&config), &[]).unwrap();
        assert_eq!(
            options.host_integrations(),
            [
                HostIntegration::SshAgent,
                HostIntegration::SessionBus,
                HostIntegration::GpgAgent,
            ]
        );

        let unconfigured =
            MerryConfig::load_optional_from_text(Some("[permissions]\nnetwork = true\n"), &paths)
                .unwrap()
                .unwrap();
        let options = action_process_backend_options(Some(&unconfigured), &[]).unwrap();
        assert!(
            options.host_integrations().is_empty(),
            "only integrations enabled by trusted config may be preauthorized"
        );
    }

    #[test]
    fn action_backend_preauthorizes_explicit_path_access() {
        let paths = XdgPaths::from_parts(PathBuf::from("/home/alice"), None, None);
        let config = MerryConfig::load_optional_from_text(
            Some(
                r#"
[permissions]
readonly_paths = ["/srv/trusted-readonly"]
readwrite_paths = ["/srv/trusted-writable"]
"#,
            ),
            &paths,
        )
        .expect("config should parse")
        .expect("config should be present");

        let options = action_process_backend_options(Some(&config), &[])
            .expect("action backend options should build");
        let readonly = options
            .path_rules()
            .iter()
            .find(|rule| rule.path() == std::path::Path::new("/srv/trusted-readonly"))
            .expect("configured read-only path should remain visible to the inner runner");
        assert_eq!(readonly.access(), merry::permissions::PathAccess::ReadOnly);
        assert_eq!(readonly.source(), PathAccessRuleSource::TrustedGlobalConfig);

        let writable = options
            .path_rules()
            .iter()
            .find(|rule| rule.path() == std::path::Path::new("/srv/trusted-writable"))
            .expect("configured writable ceiling should remain visible to the inner runner");
        assert_eq!(writable.access(), merry::permissions::PathAccess::ReadWrite);
        assert_eq!(writable.source(), PathAccessRuleSource::TrustedGlobalConfig);
    }

    #[test]
    fn action_backend_grants_only_the_memory_root() {
        let root = MemoryLayout::memory_root_from_env().expect("this process has a home directory");
        let options =
            action_process_backend_options(None, &[]).expect("action backend options should build");
        let rule = options
            .path_rules()
            .iter()
            .find(|rule| rule.path() == root)
            .expect("memory root should be granted");
        assert_eq!(rule.access(), merry::permissions::PathAccess::ReadWrite);
        assert_eq!(rule.source(), PathAccessRuleSource::DurableMemory);
        assert!(options.path_rules().iter().all(|rule| {
            rule.source() != PathAccessRuleSource::DurableMemory || rule.path() == root
        }));
    }

    #[test]
    fn managed_only_provider_catalog_passes_eager_config_validation() {
        let temp = tempfile::tempdir().expect("temp dir");
        let paths = XdgPaths::from_parts(
            temp.path().join("home"),
            Some(temp.path().join("config")),
            Some(temp.path().join("state")),
        );
        fs::create_dir_all(paths.managed_secrets_dir()).expect("managed secrets dir");
        fs::write(
            paths.managed_secrets_dir().join("opencode.key"),
            "sk-test\n",
        )
        .expect("managed secret");
        fs::write(
            paths.managed_providers_file(),
            r#"
version = 1

[providers.opencode]
display_name = "OpenCode"
default_model = "deepseek-v4-pro"
type = "openai-compatible"
base_url = "https://opencode.example.test/v1"
api_key_file = "secrets/opencode.key"
"#,
        )
        .expect("managed provider registry");
        let config = MerryConfig::load_optional(&paths)
            .expect("config should load")
            .expect("managed catalog should be present");

        validate_loaded_config(Some(&config), &paths)
            .expect("provider catalog should not require a default selection");
    }

    #[test]
    fn generation_config_uses_provider_default_reasoning_effort() {
        let paths = XdgPaths::from_parts(PathBuf::from("/home/alice"), None, None);
        let config = MerryConfig::load_with_managed_from_text(
            Some(
                r#"
[providers.default]
provider = "openai-compatible"
model = "gpt-test"
reasoning_effort = "high"
"#,
            ),
            Some(
                r#"
version = 1

[providers.openai-compatible]
reasoning_effort = "low"
api_key_file = "secrets/openai.key"
"#,
            ),
            &paths,
        )
        .expect("config should parse")
        .expect("config should be present");

        let generation = generation_config(Some(&config)).expect("generation config should load");

        assert_eq!(
            generation.reasoning_effort().map(|effort| effort.as_str()),
            Some("high")
        );
    }

    #[test]
    fn generation_config_preserves_provider_reasoning_default_when_unset() {
        let paths = XdgPaths::from_parts(PathBuf::from("/home/alice"), None, None);
        let config = MerryConfig::load_with_managed_from_text(
            Some(
                r#"
[providers.default]
provider = "openai-compatible"
model = "gpt-test"
"#,
            ),
            Some(
                r#"
version = 1

[providers.openai-compatible]
api_key_file = "secrets/openai.key"
"#,
            ),
            &paths,
        )
        .expect("config should parse")
        .expect("config should be present");

        let generation = generation_config(Some(&config)).expect("generation config should load");

        assert_eq!(
            generation.reasoning_effort().map(|effort| effort.as_str()),
            None
        );
    }

    #[test]
    fn generation_config_uses_provider_default_service_tier_over_named_provider() {
        let paths = XdgPaths::from_parts(PathBuf::from("/home/alice"), None, None);
        let config = MerryConfig::load_with_managed_from_text(
            Some(
                r#"
[providers.default]
provider = "openai-compatible"
model = "gpt-test"
service_tier = "priority"
"#,
            ),
            Some(
                r#"
version = 1

[providers.openai-compatible]
service_tier = "flex"
api_key_file = "secrets/openai.key"
"#,
            ),
            &paths,
        )
        .expect("config should parse")
        .expect("config should be present");

        let generation = generation_config(Some(&config)).expect("generation config should load");

        assert_eq!(generation.service_tier(), Some(ServiceTier::Priority));
    }

    #[test]
    fn generation_config_falls_back_to_named_provider_service_tier() {
        let paths = XdgPaths::from_parts(PathBuf::from("/home/alice"), None, None);
        let config = MerryConfig::load_with_managed_from_text(
            Some(
                r#"
[providers.default]
provider = "openai-compatible"
model = "gpt-test"
"#,
            ),
            Some(
                r#"
version = 1

[providers.openai-compatible]
service_tier = "flex"
api_key_file = "secrets/openai.key"
"#,
            ),
            &paths,
        )
        .expect("config should parse")
        .expect("config should be present");

        let generation = generation_config(Some(&config)).expect("generation config should load");

        assert_eq!(generation.service_tier(), Some(ServiceTier::Flex));
    }

    #[test]
    fn generation_config_omits_service_tier_when_unset() {
        let paths = XdgPaths::from_parts(PathBuf::from("/home/alice"), None, None);
        let config = MerryConfig::load_with_managed_from_text(
            Some(
                r#"
[providers.default]
provider = "openai-compatible"
model = "gpt-test"
"#,
            ),
            Some(
                r#"
version = 1

[providers.openai-compatible]
api_key_file = "secrets/openai.key"
"#,
            ),
            &paths,
        )
        .expect("config should parse")
        .expect("config should be present");

        let generation = generation_config(Some(&config)).expect("generation config should load");

        assert_eq!(generation.service_tier(), None);
    }

    #[test]
    fn invalid_service_tier_is_rejected() {
        let paths = XdgPaths::from_parts(PathBuf::from("/home/alice"), None, None);
        let config = MerryConfig::load_with_managed_from_text(
            Some(
                r#"
[providers.default]
provider = "openai-compatible"
model = "gpt-test"
"#,
            ),
            Some(
                r#"
version = 1

[providers.openai-compatible]
service_tier = "turbo"
api_key_file = "secrets/openai.key"
"#,
            ),
            &paths,
        )
        .expect("config should parse")
        .expect("config should be present");

        let error = generation_config(Some(&config)).expect_err("service tier should be rejected");

        assert!(
            error
                .to_string()
                .contains("providers.openai-compatible.service_tier is invalid"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn service_tier_is_rejected_for_anthropic_providers() {
        let paths = XdgPaths::from_parts(PathBuf::from("/home/alice"), None, None);
        let config = MerryConfig::load_with_managed_from_text(
            Some(
                r#"
[providers.default]
provider = "anthropic"
model = "claude-test"
"#,
            ),
            Some(
                r#"
version = 1

[providers.anthropic]
service_tier = "priority"
api_key_file = "secrets/anthropic.key"
"#,
            ),
            &paths,
        )
        .expect("config should parse")
        .expect("config should be present");

        let error = generation_config(Some(&config)).expect_err("service tier should be rejected");

        assert!(
            error
                .to_string()
                .contains("service_tier is only supported for openai-compatible providers"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn default_level_service_tier_is_rejected_for_anthropic_providers() {
        let paths = XdgPaths::from_parts(PathBuf::from("/home/alice"), None, None);
        let config = MerryConfig::load_with_managed_from_text(
            Some(
                r#"
[providers.default]
provider = "anthropic"
model = "claude-test"
service_tier = "priority"
"#,
            ),
            Some(
                r#"
version = 1

[providers.anthropic]
api_key_file = "secrets/anthropic.key"
"#,
            ),
            &paths,
        )
        .expect("config should parse")
        .expect("config should be present");

        let error = generation_config(Some(&config)).expect_err("service tier should be rejected");

        assert!(
            error.to_string().contains(
                "providers.default.service_tier is only supported for openai-compatible providers"
            ),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn action_process_backend_options_isolate_osc7577_token_environment_variable() {
        let isolation = super::action_process_env_isolation();
        for var in crate::program_resume::OSC7577_ISOLATED_ENV_VARS {
            assert!(
                isolation.is_explicitly_removed(std::ffi::OsStr::new(var)),
                "expected {var} to be stripped from child process environments"
            );
        }
        let temp = tempfile::tempdir().expect("tempdir");
        let options = action_process_backend_options(None, &[])
            .expect("options should build")
            .with_environment_overrides([(
                std::ffi::OsString::from(crate::program_resume::OSC7577_TOKEN_ENV_VAR),
                std::ffi::OsString::from("secret-token"),
            )]);
        assert!(
            merry::process::LocalProcessBackend::new(
                temp.path(),
                merry::process::ProcessBackendMode::Host,
                options,
            )
            .is_err(),
            "backend should enforce OSC 7577 token env isolation"
        );
    }

    #[test]
    fn action_backend_options_forward_browser_allow_local_and_workspace_allowed_domains() {
        let paths = XdgPaths::from_parts(PathBuf::from("/home/alice"), None, None);
        let config = MerryConfig::load_optional_from_text(
            Some("[permissions]\nnetwork = \"ask\"\n[browser]\nallow_local = false\n"),
            &paths,
        )
        .expect("config parses")
        .expect("config exists");
        let base = action_process_backend_options(Some(&config), &[]).expect("options build");
        assert!(!base.browser_allow_local());

        let ws = crate::workspace_permissions::WorkspacePermissions {
            allowed_domains: vec!["docs.rs".to_owned(), "crates.io".to_owned()],
            ..Default::default()
        };
        let merged = super::apply_workspace_permissions_to_backend_options(base, &ws);
        assert!(!merged.browser_allow_local());
        assert_eq!(merged.allowed_domains(), ["docs.rs", "crates.io"]);
    }

    #[test]
    fn permission_layering_enforces_strict_monotonic_precedence_and_config_deny_ceilings() {
        use crate::preferences::TuiPermissionPreferences;
        use crate::workspace_permissions::WorkspacePermissions;
        use merry::permissions::{CapabilityPolicy, HostIntegration};

        let paths = XdgPaths::from_parts(PathBuf::from("/home/alice"), None, None);

        // 1. config.toml Deny ceiling cannot be lifted by workspace-permissions.json or TUI prefs.
        let denied_cfg = MerryConfig::load_optional_from_text(
            Some("[permissions]\nnetwork = \"deny\"\nssh_agent = \"deny\"\n"),
            &paths,
        )
        .expect("parse")
        .expect("present");
        let base_denied = action_process_backend_options(Some(&denied_cfg), &[]).expect("options");
        let ws_allow = WorkspacePermissions {
            network: Some(CapabilityPolicy::Allow),
            ..Default::default()
        };
        let tui_allow = TuiPermissionPreferences {
            network: Some(CapabilityPolicy::Allow),
            ssh_agent: Some(CapabilityPolicy::Allow),
            ..Default::default()
        };
        let effective = super::apply_permission_layers_to_backend_options(
            base_denied,
            Some(&ws_allow),
            &tui_allow,
        );
        assert_eq!(
            effective.network_policy(),
            CapabilityPolicy::Deny,
            "config.toml network=deny ceiling must not be lifted by workspace or TUI preferences"
        );
        assert!(
            effective
                .denied_host_integrations()
                .contains(&HostIntegration::SshAgent),
            "config.toml ssh_agent=deny ceiling must not be lifted by TUI preferences"
        );

        // 2. When config.toml is Ask, explicit TUI preference (Ask) strictly overrides
        //    saved workspace-permissions.json (Allow) with zero silent revival.
        let ask_cfg = MerryConfig::load_optional_from_text(
            Some("[permissions]\nnetwork = \"ask\"\n"),
            &paths,
        )
        .expect("parse")
        .expect("present");
        let base_ask = action_process_backend_options(Some(&ask_cfg), &[]).expect("options");
        let tui_ask = TuiPermissionPreferences {
            network: Some(CapabilityPolicy::Ask),
            ..Default::default()
        };
        let overridden = super::apply_permission_layers_to_backend_options(
            base_ask.clone(),
            Some(&ws_allow),
            &tui_ask,
        );
        assert_eq!(
            overridden.network_policy(),
            CapabilityPolicy::Ask,
            "explicit TUI network=ask must override saved workspace network=allow"
        );

        // 3. When TUI preference is Inherit (None), saved workspace network=allow applies.
        let inherited = super::apply_permission_layers_to_backend_options(
            base_ask,
            Some(&ws_allow),
            &TuiPermissionPreferences::default(),
        );
        assert_eq!(inherited.network_policy(), CapabilityPolicy::Allow);
    }
}
