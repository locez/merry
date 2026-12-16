use super::*;
use crate::child_runtime::tests::{default_governance, live_env_for};
use merry_llm::testing::FakeModelProvider;
use merry_runtime::CatalogContextWindowHint;

fn fake_provider() -> Arc<dyn ModelProvider> {
    Arc::new(FakeModelProvider::new(Vec::new()))
}

fn live_env_for_test(
    provider: Arc<dyn ModelProvider>,
    model: &str,
    retry_policy: ModelRetryPolicy,
    generation: GenerationConfig,
    tools: Vec<ToolName>,
    writable: bool,
) -> LiveAgentEnv {
    let mut env = live_env_for(Path::new("."), provider, model, tools, default_governance());
    env.primary_retry_policy = retry_policy;
    env.primary_generation_config = generation;
    env.workspace_scope = if writable {
        ChildWorkspaceScope::workspace_root()
    } else {
        ChildWorkspaceScope::read_only_workspace_root()
    };
    env
}

#[test]
fn resolves_four_level_model_and_generation_inheritance() {
    let mut catalog =
        SubagentRoleCatalog::builtin().with_default_override(SubagentDefaultOverride {
            model_override: Some(SubagentModelOverride {
                provider: fake_provider(),
                model: ModelName::new("default-sub-model").expect("valid"),
                context_window_tokens: NonZeroU64::new(128_000),
                catalog_context_window: None,
            }),
            reasoning_effort: Some(ReasoningEffort::new("medium").expect("valid")),
            max_model_turns: None,
            timeout_secs: Some(500),
            max_total_tokens: Some(400_000),
        });
    catalog
        .apply_role_overlay(
            "explore",
            SubagentRoleOverlay {
                model_override: Some(SubagentModelOverride {
                    provider: fake_provider(),
                    model: ModelName::new("explore-fast-model").expect("valid"),
                    context_window_tokens: NonZeroU64::new(64_000),
                    catalog_context_window: Some(CatalogContextWindowHint::ModelRegistry(
                        NonZeroU64::new(64_000).expect("non-zero"),
                    )),
                }),
                reasoning_effort: Some(ReasoningEffort::new("low").expect("valid")),
                ..Default::default()
            },
        )
        .expect("explore overlay valid");

    let live_parent_retry = ModelRetryPolicy::coding_agent_default().with_quota_wait_enabled(true);
    let parent_gen = GenerationConfig::default()
        .with_reasoning_effort(Some(ReasoningEffort::new("high").expect("valid")));
    let parent_tools = tool_names(&[
        "read_file",
        "apply_patch",
        "run_process",
        "read_background_process",
        "stop_background_process",
        "request_permissions",
        "web_fetch",
        "spawn_subagents",
        "send_subagent_message",
        "wait_subagents",
        "cancel_subagents",
    ]);
    let mut parent_env = live_env_for_test(
        fake_provider(),
        "live-switched-parent",
        live_parent_retry,
        parent_gen.clone(),
        parent_tools.clone(),
        true,
    );
    parent_env.primary_context_window = NonZeroU64::new(200_000);
    parent_env.primary_catalog_context_window = Some(CatalogContextWindowHint::ModelRegistry(
        NonZeroU64::new(200_000).expect("non-zero"),
    ));
    let scope = ChildWorkspaceScope::workspace_root();

    // Role override wins over default & live parent AND isolates context window (64k, not 200k).
    let explore_task = SubagentTaskSpec::new("Find callers.", Some(80))
        .expect("valid")
        .with_max_model_turns_explicit(false)
        .with_role(Some("explore".to_owned()))
        .expect("valid");
    let resolved_explore = resolve_subagent_runtime(
        &catalog,
        &SubagentResolutionInput {
            parent_env: &parent_env,
            task: &explore_task,
            workspace_scope: &scope,
            max_depth: 1,
            max_model_turns_cap: Some(120),
        },
    )
    .expect("explore resolves");
    assert_eq!(resolved_explore.model.as_str(), "explore-fast-model");
    assert_eq!(resolved_explore.retry_policy, Some(live_parent_retry));
    assert_eq!(
        resolved_explore.context_window_tokens,
        NonZeroU64::new(64_000)
    );
    assert!(!resolved_explore.inherits_parent_primary_model);
    assert_eq!(
        resolved_explore
            .generation_config
            .reasoning_effort()
            .map(ReasoningEffort::as_str),
        Some("low")
    );
    assert!(!resolved_explore.workspace_writable);
    assert_eq!(resolved_explore.max_model_turns, Some(120));
    assert_eq!(resolved_explore.timeout_secs, Some(500));
    assert_eq!(resolved_explore.max_total_tokens, Some(400_000));
    assert!(
        !resolved_explore
            .allowed_tools
            .iter()
            .any(|t| t.as_str() == "apply_patch" || t.as_str() == "wait_subagents")
    );

    // Task reasoning_effort (Level 1) overrides role & default.
    let explicit_effort_task = explore_task
        .clone()
        .with_reasoning_effort(Some(ReasoningEffort::new("xhigh").expect("valid")));
    let resolved_override = resolve_subagent_runtime(
        &catalog,
        &SubagentResolutionInput {
            parent_env: &parent_env,
            task: &explicit_effort_task,
            workspace_scope: &scope,
            max_depth: 1,
            max_model_turns_cap: Some(120),
        },
    )
    .expect("resolves");
    assert_eq!(
        resolved_override
            .generation_config
            .reasoning_effort()
            .map(ReasoningEffort::as_str),
        Some("xhigh")
    );

    // Without default/role model overrides, live parent model, window & generation win;
    // parent RO narrows coder to RO.
    let bare_catalog = SubagentRoleCatalog::builtin();
    let mut ro_parent = live_env_for_test(
        fake_provider(),
        "live-switched-parent",
        live_parent_retry,
        parent_gen,
        parent_tools,
        false,
    );
    ro_parent.primary_context_window = NonZeroU64::new(200_000);
    let coder_task = SubagentTaskSpec::new("Implement.", Some(80))
        .expect("valid")
        .with_max_model_turns_explicit(false);
    let resolved_coder = resolve_subagent_runtime(
        &bare_catalog,
        &SubagentResolutionInput {
            parent_env: &ro_parent,
            task: &coder_task,
            workspace_scope: &scope,
            max_depth: 1,
            max_model_turns_cap: Some(120),
        },
    )
    .expect("coder resolves");
    assert_eq!(resolved_coder.model.as_str(), "live-switched-parent");
    assert_eq!(
        resolved_coder.context_window_tokens,
        NonZeroU64::new(200_000)
    );
    assert!(resolved_coder.inherits_parent_primary_model);
    assert_eq!(
        resolved_coder
            .generation_config
            .reasoning_effort()
            .map(ReasoningEffort::as_str),
        Some("high")
    );
    assert!(!resolved_coder.workspace_writable);
    assert!(
        !resolved_coder
            .allowed_tools
            .iter()
            .any(|t| t.as_str() == "apply_patch")
    );
    assert!(
        !resolved_coder
            .allowed_tools
            .iter()
            .any(|t| t.as_str() == "wait_subagents")
    );
}

#[test]
fn prunes_orphaned_background_tools_when_run_process_is_absent_and_respects_toggles() {
    let mut catalog = SubagentRoleCatalog::builtin();
    catalog
        .apply_role_overlay(
            "browser",
            SubagentRoleOverlay {
                base: Some("review".to_owned()),
                description: Some("UI verification".to_owned()),
                allowed_tools: Some(tool_names(&[
                    "browser_tab",
                    "browser_network",
                    "read_background_process",
                    "stop_background_process",
                    "request_permissions",
                    "wait_subagents",
                ])),
                ..Default::default()
            },
        )
        .expect("browser role overlay valid");

    let parent_env = live_env_for_test(
        fake_provider(),
        "fallback",
        ModelRetryPolicy::disabled(),
        GenerationConfig::default(),
        tool_names(&[
            "read_file",
            "browser_tab",
            "browser_network",
            "read_background_process",
            "stop_background_process",
            "request_permissions",
            "wait_subagents",
        ]),
        true,
    );
    let task = SubagentTaskSpec::new("Check UI.", Some(20))
        .expect("valid")
        .with_role(Some("browser".to_owned()))
        .expect("valid");
    let resolved = resolve_subagent_runtime(
        &catalog,
        &SubagentResolutionInput {
            parent_env: &parent_env,
            task: &task,
            workspace_scope: &ChildWorkspaceScope::workspace_root(),
            max_depth: 1,
            max_model_turns_cap: Some(80),
        },
    )
    .expect("browser role resolves");
    let names: Vec<&str> = resolved
        .allowed_tools
        .iter()
        .map(ToolName::as_str)
        .collect();
    assert_eq!(
        names,
        vec!["browser_tab", "browser_network", "request_permissions"]
    );

    let mut toggles = BTreeMap::new();
    toggles.insert("review".to_owned(), false);
    catalog.apply_toggles(&toggles).expect("toggle succeeds");
    let review_task = SubagentTaskSpec::new("Review.", Some(20))
        .expect("valid")
        .with_role(Some("review".to_owned()))
        .expect("valid");
    let err = resolve_subagent_runtime(
        &catalog,
        &SubagentResolutionInput {
            parent_env: &parent_env,
            task: &review_task,
            workspace_scope: &ChildWorkspaceScope::workspace_root(),
            max_depth: 1,
            max_model_turns_cap: Some(80),
        },
    )
    .err()
    .expect("disabled role must fail");
    assert!(matches!(err, SubagentRoleError::DisabledRole { .. }));
}

#[test]
fn explicit_role_max_model_turns_beats_default_override_without_magic_numbers() {
    let mut catalog =
        SubagentRoleCatalog::builtin().with_default_override(SubagentDefaultOverride {
            max_model_turns: Some(120),
            ..Default::default()
        });
    catalog
        .apply_role_overlay(
            "coder",
            SubagentRoleOverlay {
                max_model_turns: Some(80),
                ..Default::default()
            },
        )
        .expect("coder overlay valid");
    catalog
        .apply_role_overlay(
            "custom_helper",
            SubagentRoleOverlay {
                description: Some("custom helper".to_owned()),
                ..Default::default()
            },
        )
        .expect("custom role overlay valid");

    let parent_env = live_env_for_test(
        fake_provider(),
        "fallback",
        ModelRetryPolicy::disabled(),
        GenerationConfig::default(),
        Vec::new(),
        true,
    );
    let scope = ChildWorkspaceScope::workspace_root();

    let coder_task = SubagentTaskSpec::new("Code.", Some(120))
        .expect("valid")
        .with_max_model_turns_explicit(false)
        .with_role(Some("coder".to_owned()))
        .expect("valid");
    let resolved_coder = resolve_subagent_runtime(
        &catalog,
        &SubagentResolutionInput {
            parent_env: &parent_env,
            task: &coder_task,
            workspace_scope: &scope,
            max_depth: 1,
            max_model_turns_cap: Some(200),
        },
    )
    .expect("coder resolves");
    assert_eq!(resolved_coder.max_model_turns, Some(80));

    let custom_task = SubagentTaskSpec::new("Help.", Some(120))
        .expect("valid")
        .with_max_model_turns_explicit(false)
        .with_role(Some("custom_helper".to_owned()))
        .expect("valid");
    let resolved_custom = resolve_subagent_runtime(
        &catalog,
        &SubagentResolutionInput {
            parent_env: &parent_env,
            task: &custom_task,
            workspace_scope: &scope,
            max_depth: 1,
            max_model_turns_cap: Some(200),
        },
    )
    .expect("custom resolves");
    assert_eq!(resolved_custom.max_model_turns, Some(120));
}

#[test]
fn builtin_and_custom_roles_default_to_unbounded_budgets_and_single_role_cap_stays_isolated() {
    let mut catalog = SubagentRoleCatalog::builtin();
    for name in ["explore", "coder", "review"] {
        let role = catalog.role(name).expect("built-in role exists");
        assert_eq!(role.default_max_model_turns, None, "{name} turns");
        assert_eq!(role.max_model_turns_override, None, "{name} override");
        assert_eq!(role.default_timeout_secs, None, "{name} timeout");
        assert_eq!(role.max_total_tokens, None, "{name} tokens");
    }

    catalog
        .apply_role_overlay(
            "custom_researcher",
            SubagentRoleOverlay {
                description: Some("custom unbounded role".to_owned()),
                ..Default::default()
            },
        )
        .expect("custom overlay valid");
    let custom = catalog.role("custom_researcher").expect("custom exists");
    assert_eq!(custom.default_max_model_turns, None);
    assert_eq!(custom.default_timeout_secs, None);
    assert_eq!(custom.max_total_tokens, None);

    // Capping `explore` to 2 turns must NOT cap `coder` when global cap is None.
    catalog
        .apply_role_overlay(
            "explore",
            SubagentRoleOverlay {
                max_model_turns: Some(2),
                ..Default::default()
            },
        )
        .expect("explore cap valid");

    let parent_env = live_env_for_test(
        fake_provider(),
        "parent-model",
        ModelRetryPolicy::disabled(),
        GenerationConfig::default(),
        Vec::new(),
        true,
    );
    let scope = ChildWorkspaceScope::workspace_root();

    let explore_task = SubagentTaskSpec::new("Explore.", None)
        .expect("valid")
        .with_role(Some("explore".to_owned()))
        .expect("valid");
    let resolved_explore = resolve_subagent_runtime(
        &catalog,
        &SubagentResolutionInput {
            parent_env: &parent_env,
            task: &explore_task,
            workspace_scope: &scope,
            max_depth: 1,
            max_model_turns_cap: None,
        },
    )
    .expect("explore resolves");
    assert_eq!(resolved_explore.max_model_turns, Some(2));
    assert_eq!(resolved_explore.timeout_secs, None);
    assert_eq!(resolved_explore.max_total_tokens, None);

    let coder_task = SubagentTaskSpec::new("Code.", None)
        .expect("valid")
        .with_role(Some("coder".to_owned()))
        .expect("valid");
    let resolved_coder = resolve_subagent_runtime(
        &catalog,
        &SubagentResolutionInput {
            parent_env: &parent_env,
            task: &coder_task,
            workspace_scope: &scope,
            max_depth: 1,
            max_model_turns_cap: None,
        },
    )
    .expect("coder resolves");
    assert_eq!(resolved_coder.max_model_turns, None);
    assert_eq!(resolved_coder.timeout_secs, None);
    assert_eq!(resolved_coder.max_total_tokens, None);

    // `(None, explicit=true)` must be impossible and cannot bypass role caps.
    let forged_task = SubagentTaskSpec::new("Attempt bypass.", None)
        .expect("valid")
        .with_max_model_turns_explicit(true)
        .with_role(Some("explore".to_owned()))
        .expect("valid");
    assert!(!forged_task.max_model_turns_is_explicit());
    let resolved_forged = resolve_subagent_runtime(
        &catalog,
        &SubagentResolutionInput {
            parent_env: &parent_env,
            task: &forged_task,
            workspace_scope: &scope,
            max_depth: 1,
            max_model_turns_cap: None,
        },
    )
    .expect("explore resolves");
    assert_eq!(resolved_forged.max_model_turns, Some(2));
}
