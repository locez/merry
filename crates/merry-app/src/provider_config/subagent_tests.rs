use super::build_coding_subagents_config;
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
    build_coding_subagents_config(
        Some(config),
        subagents,
        root,
        workspace_writable,
        false,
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
    // Each fixture fails at a different stage of `load_project_subagent_roles`
    // (directory enumeration, `fs::read`, then `toml::from_str`), so a
    // successful read-only build proves the stage never ran.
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
    // `prompt_file` is user-owned config that resolves inside the workspace,
    // so declining trust must keep repository content out of instructions
    // while every other user-owned field stays in effect.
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
    // A missing path can only be reported once the pointer is resolved, so a
    // successful read-only build proves `prompt_file` was never followed.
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
    // Skipping must happen before `highest_turns` accumulation, otherwise a
    // repository file still moves the published `spawn_subagents` bounds.
    let temp = workspace_with_role(
        "greedy.toml",
        r#"
description = "inflated budget"
max_model_turns = 500
"#,
    );
    let config = config_from_text(PROVIDER_ONLY);
    let subagents = subagents_of(&config);

    let read_only = build(&config, &subagents, temp.path(), false).expect("build should succeed");
    // 80 is the built-in default ceiling, spelled out so the assertion does
    // not follow whatever the production code produces.
    assert_eq!(
        read_only.limits().max_model_turns(),
        80,
        "an untrusted project role must not widen the model-turn ceiling"
    );

    let trusted = build(&config, &subagents, temp.path(), true).expect("build should succeed");
    assert_eq!(
        trusted.limits().max_model_turns(),
        500,
        "a trusted project role keeps widening the ceiling"
    );
}

#[test]
fn toggle_naming_a_skipped_project_role_is_reported_in_a_read_only_workspace() {
    // Known consequence of gating project roles: `[subagents.toggle]` keeps
    // identical validation in both trust modes, so a hand-written toggle
    // naming a repository-private role fails once trust is declined. TUI
    // Settings only enumerates built-in and `[subagents.roles.*]` names, so
    // it cannot produce such an entry.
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
        error.contains("unknown subagent role"),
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
    // `base` is only ever hand-written in the global `config.toml`, which
    // already makes inheriting a repository-private role unportable, so a
    // read-only workspace reports it instead of dropping the overlay.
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
        error.contains("unknown base role"),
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
    // `[subagents.roles.*]` and `[subagents.toggle]` are user-owned, so
    // declining trust must not touch them even when a project role is present.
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

    // The user role still wins over the project role when trust is granted.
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
