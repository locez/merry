use super::{CodingSubagentsBuildContext, SiwcStorePool, build_coding_subagents_config};
use crate::cli_error::usage_error;
use crate::coding::CodingSubagentsConfig;
use crate::config::{MerryConfig, SubagentsConfig, XdgPaths};
use std::path::{Path, PathBuf};

fn config_from_text(text: &str) -> MerryConfig {
    let paths = XdgPaths::from_parts(PathBuf::from("/home/alice"), None, None);
    MerryConfig::load_optional_from_text(Some(text), &paths)
        .expect("config text should parse")
        .expect("config should be present")
}

const PROVIDER_ONLY: &str = r#"
[providers.default]
provider = "openai-compatible"
model = "gpt-4.1"
"#;

fn workspace_with_role(name: &str, contents: &str) -> tempfile::TempDir {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let roles_dir = temp.path().join(".merry").join("roles");
    std::fs::create_dir_all(&roles_dir).expect("roles dir should be created");
    std::fs::write(roles_dir.join(name), contents).expect("role file should be written");
    temp
}

fn build(
    config: &MerryConfig,
    subagents: &SubagentsConfig,
    root: &Path,
    workspace_writable: bool,
) -> Result<CodingSubagentsConfig, crate::cli_error::CliError> {
    let siwc_pool = SiwcStorePool::new();
    build_coding_subagents_config(
        CodingSubagentsBuildContext {
            merry_config: Some(config),
            subagents,
            workspace_root: root,
            workspace_writable,
            runtime_controlled: false,
            preferences: None,
            model_cards: None,
            paths: None,
            siwc_pool: &siwc_pool,
        },
        usage_error,
    )
}

fn subagents_of(config: &MerryConfig) -> SubagentsConfig {
    config
        .subagents_config()
        .expect("subagents config should validate")
}

// `CodingSubagentsConfig` does not implement `Debug`, so `expect_err` is
// unavailable here.
fn expect_build_error(
    config: &MerryConfig,
    subagents: &SubagentsConfig,
    root: &Path,
    workspace_writable: bool,
) -> String {
    match build(config, subagents, root, workspace_writable) {
        Ok(_) => {
            panic!("build should have been rejected (workspace_writable={workspace_writable})")
        }
        Err(error) => error.to_string(),
    }
}

#[test]
fn read_only_workspace_skips_valid_project_role() {
    let temp = workspace_with_role(
        "security.toml",
        r#"
base = "review"
description = "SENTINEL_PROJECT_DESCRIPTION"
max_model_turns = 25
"#,
    );
    let config = config_from_text(PROVIDER_ONLY);
    let subagents = subagents_of(&config);

    let read_only = build(&config, &subagents, temp.path(), false).expect("build should succeed");
    assert!(
        read_only.role_catalog().role("security").is_none(),
        "an untrusted workspace must not contribute project roles"
    );

    let trusted = build(&config, &subagents, temp.path(), true).expect("build should succeed");
    let role = trusted
        .role_catalog()
        .role("security")
        .expect("a trusted workspace keeps loading project roles");
    assert_eq!(role.description, "SENTINEL_PROJECT_DESCRIPTION");
    assert_eq!(role.max_model_turns_override, Some(25));
}

#[test]
fn read_only_workspace_never_reads_or_validates_project_role_files() {
    let oversized = format!("description = \"{}\"\n", "x".repeat(70 * 1024));
    let cases: [(&str, &str, &str); 3] = [
        (
            "not a role!.toml",
            "description = \"ignored\"\n",
            "invalid subagent role name",
        ),
        ("huge.toml", oversized.as_str(), "exceeds 65536 bytes"),
        (
            "bad.toml",
            "description = \"unterminated\n",
            "TOML parse error",
        ),
    ];

    let config = config_from_text(PROVIDER_ONLY);
    let subagents = subagents_of(&config);
    for (file_name, contents, expected) in cases {
        let temp = workspace_with_role(file_name, contents);

        build(&config, &subagents, temp.path(), false)
            .unwrap_or_else(|error| panic!("declining trust must skip {file_name}: {error}"));

        let error = expect_build_error(&config, &subagents, temp.path(), true);
        assert!(
            error.contains(expected),
            "a trusted workspace must report {file_name} with {expected:?}, got: {error}"
        );
    }
}

#[test]
fn read_only_workspace_does_not_load_a_user_role_prompt_file() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    std::fs::create_dir_all(temp.path().join(".merry/prompts")).expect("prompts dir");
    std::fs::write(
        temp.path().join(".merry/prompts/browser.md"),
        "SENTINEL_PROMPT_FILE_BODY\n",
    )
    .expect("prompt file should be written");
    let config = config_from_text(
        r#"
[providers.default]
provider = "openai-compatible"
model = "gpt-4.1"

[subagents.roles.browser]
base = "explore"
description = "UI verification specialist"
prompt_file = ".merry/prompts/browser.md"
instructions = "SENTINEL_INLINE_INSTRUCTIONS"
max_model_turns = 12
"#,
    );
    let subagents = subagents_of(&config);

    let read_only = build(&config, &subagents, temp.path(), false).expect("build should succeed");
    let role = read_only
        .role_catalog()
        .role("browser")
        .expect("the user role itself still applies");
    let instructions = role
        .instructions
        .as_deref()
        .expect("inline instructions survive");
    assert_eq!(
        instructions, "SENTINEL_INLINE_INSTRUCTIONS",
        "the repository file must not reach role instructions; only the \
         user's inline instructions remain"
    );
    assert_eq!(
        role.max_model_turns_override,
        Some(12),
        "other user-owned fields keep working"
    );

    let trusted = build(&config, &subagents, temp.path(), true).expect("build should succeed");
    let trusted_instructions = trusted
        .role_catalog()
        .role("browser")
        .expect("role is present")
        .instructions
        .clone()
        .expect("instructions are present");
    assert!(
        trusted_instructions.contains("SENTINEL_PROMPT_FILE_BODY"),
        "a trusted workspace still loads the prompt file, got: {trusted_instructions}"
    );
}

#[test]
fn read_only_workspace_does_not_resolve_a_missing_prompt_file_path() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let config = config_from_text(
        r#"
[providers.default]
provider = "openai-compatible"
model = "gpt-4.1"

[subagents.roles.browser]
base = "explore"
description = "UI verification specialist"
prompt_file = ".merry/prompts/missing.md"
"#,
    );
    let subagents = subagents_of(&config);

    build(&config, &subagents, temp.path(), false)
        .expect("declining trust must not resolve the prompt_file path");

    let error = expect_build_error(&config, &subagents, temp.path(), true);
    assert!(
        error.contains("prompt_file") && error.contains("missing.md"),
        "a trusted workspace reports the missing prompt file, got: {error}"
    );
}

#[test]
fn read_only_workspace_keeps_project_roles_from_widening_model_turn_bounds() {
    let temp = workspace_with_role(
        "greedy.toml",
        r#"
description = "inflated budget"
max_model_turns = 500
"#,
    );
    let config = config_from_text(
        r#"
[providers.default]
provider = "openai-compatible"
model = "gpt-4.1"

[subagents.default]
max_model_turns = 80
"#,
    );
    let subagents = subagents_of(&config);

    let read_only = build(&config, &subagents, temp.path(), false).expect("build should succeed");
    assert_eq!(
        read_only.limits().max_model_turns(),
        Some(80),
        "an untrusted project role must not widen an explicit model-turn ceiling"
    );

    let trusted = build(&config, &subagents, temp.path(), true).expect("build should succeed");
    assert_eq!(
        trusted.limits().max_model_turns(),
        Some(500),
        "a trusted project role keeps widening an explicit ceiling"
    );
}

#[test]
fn toggle_naming_a_skipped_project_role_is_reported_in_a_read_only_workspace() {
    let temp = workspace_with_role(
        "security.toml",
        r#"
base = "review"
description = "security auditor"
"#,
    );
    let config = config_from_text(
        r#"
[providers.default]
provider = "openai-compatible"
model = "gpt-4.1"

[subagents.toggle]
security = false
"#,
    );
    let subagents = subagents_of(&config);

    let error = expect_build_error(&config, &subagents, temp.path(), false);
    assert!(
        error.contains("unknown subagent role") && error.contains("security"),
        "the failure names the unavailable role, got: {error}"
    );

    let trusted = build(&config, &subagents, temp.path(), true).expect("build should succeed");
    let role = trusted
        .role_catalog()
        .role("security")
        .expect("a trusted workspace loads the project role");
    assert!(
        !role.enabled,
        "a trusted workspace still applies the user toggle"
    );
}

#[test]
fn user_role_inheriting_a_skipped_project_role_fails_in_read_only_workspace() {
    let temp = workspace_with_role(
        "security.toml",
        r#"
base = "review"
description = "security auditor"
"#,
    );
    let config = config_from_text(
        r#"
[providers.default]
provider = "openai-compatible"
model = "gpt-4.1"

[subagents.roles.appsec]
base = "security"
description = "application security reviewer"
"#,
    );
    let subagents = subagents_of(&config);

    let error = expect_build_error(&config, &subagents, temp.path(), false);
    assert!(
        error.contains("unknown base role") && error.contains("security"),
        "the failure names the unresolvable base, got: {error}"
    );

    let trusted = build(&config, &subagents, temp.path(), true).expect("build should succeed");
    assert!(
        trusted.role_catalog().role("appsec").is_some(),
        "a trusted workspace still resolves the project base role"
    );
}

#[test]
fn read_only_workspace_keeps_user_roles_and_toggles() {
    let temp = workspace_with_role("security.toml", "description = \"project role\"\n");
    let config = config_from_text(
        r#"
[providers.default]
provider = "openai-compatible"
model = "gpt-4.1"

[subagents.toggle]
review = false

[subagents.roles.browser]
base = "explore"
description = "UI verification specialist"
max_model_turns = 12
"#,
    );
    let subagents = subagents_of(&config);

    let built = build(&config, &subagents, temp.path(), false).expect("build should succeed");
    let catalog = built.role_catalog();

    let browser = catalog
        .role("browser")
        .expect("user-defined roles stay available in a read-only workspace");
    assert_eq!(browser.description, "UI verification specialist");
    assert_eq!(browser.max_model_turns_override, Some(12));
    assert!(
        !catalog
            .role("review")
            .expect("built-in review role is present")
            .enabled,
        "a user toggle for a built-in role still applies"
    );
    assert!(
        catalog.role("security").is_none(),
        "the project role is still skipped"
    );
}

#[test]
fn user_role_overrides_same_named_project_role_in_both_trust_modes() {
    let temp = workspace_with_role(
        "explore.toml",
        r#"
description = "PROJECT_OWNED_DESCRIPTION"
max_model_turns = 7
"#,
    );
    let config = config_from_text(
        r#"
[providers.default]
provider = "openai-compatible"
model = "gpt-4.1"

[subagents.roles.explore]
description = "USER_OWNED_DESCRIPTION"
"#,
    );
    let subagents = subagents_of(&config);

    let read_only = build(&config, &subagents, temp.path(), false).expect("build should succeed");
    let read_only_role = read_only
        .role_catalog()
        .role("explore")
        .expect("built-in explore role is present");
    assert_eq!(read_only_role.description, "USER_OWNED_DESCRIPTION");
    assert_eq!(
        read_only_role.max_model_turns_override, None,
        "the skipped project role contributes no budget overlay"
    );

    let trusted = build(&config, &subagents, temp.path(), true).expect("build should succeed");
    let trusted_role = trusted
        .role_catalog()
        .role("explore")
        .expect("built-in explore role is present");
    assert_eq!(trusted_role.description, "USER_OWNED_DESCRIPTION");
    assert_eq!(
        trusted_role.max_model_turns_override,
        Some(7),
        "the project overlay still supplies fields the user role omits"
    );
}

#[test]
fn subagent_model_override_resolves_its_own_preference_and_catalog_window() {
    let temp = tempfile::tempdir().expect("tempdir");
    let paths = XdgPaths::from_parts(
        PathBuf::from("/home/alice"),
        Some(temp.path().join("config")),
        Some(temp.path().join("state")),
    )
    .with_data_home(temp.path().join("data"));
    std::fs::create_dir_all(paths.managed_secrets_dir()).expect("secrets dir");
    std::fs::write(paths.managed_secrets_dir().join("main.key"), "sk-test\n").expect("key");
    let user_cfg = r#"
[providers.default]
provider = "main"
model = "gpt-4.1"

[subagents.roles.explore]
model = "claude-haiku-4-5"
"#;
    let managed_cfg = r#"
version = 1

[providers.main]
display_name = "Main"
default_model = "gpt-4.1"
type = "openai-compatible"
protocol = "chat_completions"
base_url = "https://api.example.invalid/v1"
api_key_file = "secrets/main.key"
"#;
    let config =
        MerryConfig::load_with_managed_from_text(Some(user_cfg), Some(managed_cfg), &paths)
            .expect("config parses")
            .expect("config present");
    let subagents = subagents_of(&config);
    let mut prefs = crate::preferences::TuiPreferences::default();
    prefs
        .set_context_window_for_model("main", "gpt-4.1", std::num::NonZeroU64::new(200_000))
        .expect("set primary window");
    prefs
        .set_context_window_for_model(
            "main",
            "claude-haiku-4-5",
            std::num::NonZeroU64::new(64_000),
        )
        .expect("set override window");

    let siwc_pool = SiwcStorePool::new();
    let built = build_coding_subagents_config(
        CodingSubagentsBuildContext {
            merry_config: Some(&config),
            subagents: &subagents,
            workspace_root: temp.path(),
            workspace_writable: false,
            runtime_controlled: false,
            preferences: Some(&prefs),
            model_cards: None,
            paths: Some(&paths),
            siwc_pool: &siwc_pool,
        },
        usage_error,
    )
    .expect("build succeeds");
    let override_cfg = built
        .role_catalog()
        .role("explore")
        .expect("explore role")
        .model_override
        .as_ref()
        .expect("explore model override");
    assert_eq!(override_cfg.model.as_str(), "claude-haiku-4-5");
    assert_eq!(
        override_cfg.context_window_tokens,
        std::num::NonZeroU64::new(64_000),
        "override model must resolve its own preference window, not primary's 200k"
    );
}
