//! Workspace-trust gating for project-local `.merry/roles/*.toml` discovery.
//!
//! These tests pin the asymmetry fixed for issue #111: an untrusted
//! (read-only) workspace must not discover, read, or parse repository-owned
//! role files, while user-owned `[subagents.roles.*]` and `[subagents.toggle]`
//! layers keep working in both trust modes.

use super::build_coding_subagents_config;
use crate::cli_error::usage_error;
use crate::coding::CodingSubagentsConfig;
use crate::config::{MerryConfig, SubagentsConfig, XdgPaths};
use std::path::{Path, PathBuf};

/// Builds a [`MerryConfig`] from `config.toml` text without touching real
/// XDG directories.
fn config_from_text(text: &str) -> MerryConfig {
    let paths = XdgPaths::from_parts(PathBuf::from("/home/alice"), None, None);
    MerryConfig::load_optional_from_text(Some(text), &paths)
        .expect("config text should parse")
        .expect("config should be present")
}

/// Minimal `config.toml` with a resolvable default provider.
const PROVIDER_ONLY: &str = r#"
[providers.default]
provider = "openai-compatible"
model = "gpt-4.1"
"#;

/// Creates a workspace containing `.merry/roles/<name>` with `contents`.
fn workspace_with_role(name: &str, contents: &str) -> tempfile::TempDir {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let roles_dir = temp.path().join(".merry").join("roles");
    std::fs::create_dir_all(&roles_dir).expect("roles dir should be created");
    std::fs::write(roles_dir.join(name), contents).expect("role file should be written");
    temp
}

/// Invokes the function under test for one trust mode.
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

/// Returns the rendered failure for a build that must be rejected.
///
/// `CodingSubagentsConfig` intentionally does not implement `Debug`, so
/// `expect_err` is unavailable here.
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
fn read_only_workspace_does_not_parse_malformed_project_role() {
    // A parse error can only surface if the file was actually read, so a
    // successful build is positive evidence that discovery never ran.
    let temp = workspace_with_role("bad.toml", "description = \"unterminated\n");
    let config = config_from_text(PROVIDER_ONLY);
    let subagents = subagents_of(&config);

    build(&config, &subagents, temp.path(), false)
        .expect("declining trust must not surface repository parse errors");

    let trusted = build(&config, &subagents, temp.path(), true);
    assert!(
        trusted.is_err(),
        "a trusted workspace keeps reporting malformed project roles"
    );
}

#[test]
fn read_only_workspace_ignores_oversized_project_role_file() {
    let oversized = format!("description = \"{}\"\n", "x".repeat(70 * 1024));
    let temp = workspace_with_role("huge.toml", &oversized);
    let config = config_from_text(PROVIDER_ONLY);
    let subagents = subagents_of(&config);

    build(&config, &subagents, temp.path(), false)
        .expect("declining trust must not surface the role size limit");
    assert!(
        build(&config, &subagents, temp.path(), true).is_err(),
        "a trusted workspace keeps enforcing the role size limit"
    );
}

#[test]
fn read_only_workspace_ignores_invalid_project_role_filename() {
    let temp = workspace_with_role("not a role!.toml", "description = \"ignored\"\n");
    let config = config_from_text(PROVIDER_ONLY);
    let subagents = subagents_of(&config);

    build(&config, &subagents, temp.path(), false)
        .expect("declining trust must not surface role identifier validation");
    assert!(
        build(&config, &subagents, temp.path(), true).is_err(),
        "a trusted workspace keeps rejecting invalid role filenames"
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
    let configured_ceiling = subagents.limits().max_model_turns();

    let read_only = build(&config, &subagents, temp.path(), false).expect("build should succeed");
    assert_eq!(
        read_only.limits().max_model_turns(),
        configured_ceiling,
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
fn read_only_workspace_ignores_toggle_naming_a_skipped_project_role() {
    // `apply_toggles` rejects unknown role names, so skipping Layer 1 would
    // otherwise turn a working setup into a startup failure.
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

    build(&config, &subagents, temp.path(), false)
        .expect("a toggle naming a skipped project role must not fail startup");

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
    // `[subagents.roles.*].base` is only ever hand-written in the global
    // `config.toml`; TUI Settings never persists it. Inheriting from a
    // repository-private role is therefore already unportable, so a read-only
    // workspace keeps reporting it instead of silently dropping the overlay.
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
fn misspelled_user_role_base_is_reported_in_both_trust_modes() {
    // Skipping Layer 1 must not downgrade a plain typo in user-owned config
    // into a silently missing role.
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let config = config_from_text(
        r#"
[providers.default]
provider = "openai-compatible"
model = "gpt-4.1"

[subagents.roles.auditor]
base = "codre"
description = "typo in base"
"#,
    );
    let subagents = subagents_of(&config);

    for workspace_writable in [false, true] {
        let error = expect_build_error(&config, &subagents, temp.path(), workspace_writable);
        assert!(
            error.contains("unknown base role \"codre\""),
            "the failure names the typo (workspace_writable={workspace_writable}), got: {error}"
        );
    }
}

#[test]
fn user_role_chain_order_does_not_depend_on_workspace_trust() {
    // `[subagents.roles.*]` is a `BTreeMap`, so `aaa` is overlaid before
    // `zzz` enters the catalog. Both trust modes must agree that this config
    // is rejected; a trust-dependent verdict would make user-owned config
    // behave differently from one repository to the next.
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let config = config_from_text(
        r#"
[providers.default]
provider = "openai-compatible"
model = "gpt-4.1"

[subagents.roles.aaa]
base = "zzz"

[subagents.roles.zzz]
base = "coder"
"#,
    );
    let subagents = subagents_of(&config);

    for workspace_writable in [false, true] {
        let error = expect_build_error(&config, &subagents, temp.path(), workspace_writable);
        assert!(
            error.contains("unknown base role \"zzz\""),
            "the failure names the forward reference (workspace_writable={workspace_writable}), got: {error}"
        );
    }
}

#[test]
fn trusted_workspace_still_rejects_a_toggle_naming_an_unknown_role() {
    // The read-only toggle filter must not leak into the trusted path.
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let config = config_from_text(
        r#"
[providers.default]
provider = "openai-compatible"
model = "gpt-4.1"

[subagents.toggle]
nonexistent = false
"#,
    );
    let subagents = subagents_of(&config);

    let error = expect_build_error(&config, &subagents, temp.path(), true);
    assert!(
        error.contains("unknown subagent role"),
        "the failure names the unknown role, got: {error}"
    );
}

#[test]
fn read_only_workspace_keeps_user_roles_and_toggles() {
    // Layer 2 and Layer 3 are user-owned, so declining trust must not touch
    // them even when a project role file is present.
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

    // Layer 2 still wins over Layer 1 when the workspace is trusted.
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
fn missing_project_roles_directory_behaves_identically_in_both_trust_modes() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let config = config_from_text(PROVIDER_ONLY);
    let subagents = subagents_of(&config);

    let read_only = build(&config, &subagents, temp.path(), false).expect("build should succeed");
    let trusted = build(&config, &subagents, temp.path(), true).expect("build should succeed");

    assert_eq!(
        read_only.role_catalog().enabled_role_summaries(),
        trusted.role_catalog().enabled_role_summaries(),
        "without project roles both trust modes expose the same role catalog"
    );
    assert_eq!(
        read_only.limits().max_model_turns(),
        trusted.limits().max_model_turns()
    );
}
