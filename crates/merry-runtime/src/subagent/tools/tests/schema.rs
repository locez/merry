use super::{CapturingChildFactory, manager};
use crate::{
    SendSubagentMessageInput, SpawnSubagentsInput, ToolActionKind, WaitSubagentsInput,
    schema_contract::assert_provider_input_schema_fields_have_descriptions,
    subagent::tools::{subagent_registered_tools, subagent_tool_specs},
    subagent::{
        CANCEL_SUBAGENTS_TOOL_NAME, SEND_SUBAGENT_MESSAGE_TOOL_NAME, SPAWN_SUBAGENTS_TOOL_NAME,
        WAIT_SUBAGENTS_TOOL_NAME,
    },
};
use serde_json::{Value, json};
use std::{collections::BTreeSet, sync::Arc};

fn object_property_names(schema: &Value) -> BTreeSet<String> {
    schema
        .get("properties")
        .and_then(Value::as_object)
        .expect("schema has properties object")
        .keys()
        .cloned()
        .collect()
}

fn spawn_task_item_properties(spawn_schema: &Value) -> BTreeSet<String> {
    let tasks_items = &spawn_schema["properties"]["tasks"]["items"];
    if let Some(ref_path) = tasks_items.get("$ref").and_then(Value::as_str) {
        let def_name = ref_path
            .rsplit('/')
            .next()
            .expect("valid $ref definition name");
        let target = spawn_schema
            .get("$defs")
            .or_else(|| spawn_schema.get("definitions"))
            .and_then(|defs| defs.get(def_name))
            .expect("referenced task definition exists");
        object_property_names(target)
    } else {
        object_property_names(tasks_items)
    }
}

#[test]
fn slim_subagent_schemas_expose_only_contract_fields_and_reject_removed_fields() {
    let specs = subagent_tool_specs().expect("subagent tools build");
    for spec in &specs {
        assert_provider_input_schema_fields_have_descriptions(spec);
    }

    let spawn_schema = specs[0].input_schema().as_schema().as_value();
    let send_schema = specs[1].input_schema().as_schema().as_value();
    let wait_schema = specs[2].input_schema().as_schema().as_value();
    let cancel_schema = specs[3].input_schema().as_schema().as_value();

    assert_eq!(
        object_property_names(spawn_schema),
        BTreeSet::from(["tasks".to_owned(), "wait".to_owned()])
    );
    assert_eq!(
        spawn_task_item_properties(spawn_schema),
        BTreeSet::from([
            "name".to_owned(),
            "reasoning_effort".to_owned(),
            "role".to_owned(),
            "task".to_owned(),
            "working_dir".to_owned(),
            "write_scope".to_owned(),
        ])
    );
    assert_eq!(
        object_property_names(send_schema),
        BTreeSet::from([
            "agent_id".to_owned(),
            "delivery".to_owned(),
            "message".to_owned(),
            "wait".to_owned(),
        ])
    );
    assert_eq!(
        object_property_names(wait_schema),
        BTreeSet::from([
            "agent_ids".to_owned(),
            "mode".to_owned(),
            "timeout_secs".to_owned(),
        ])
    );
    assert_eq!(
        object_property_names(cancel_schema),
        BTreeSet::from(["agent_ids".to_owned()])
    );

    // Neither descriptions nor schemas may leak removed legacy field names.
    let removed_terms = [
        "display_name",
        "allowed_tools",
        "context_files",
        "expected_output",
        "read_scope",
        "forbidden_paths",
        "max_model_turns",
        "extra_model_turns",
        "timeout_ms",
        "max_concurrency",
        "foreground_budget_secs",
        "persistence",
        "worktree_base",
    ];
    for spec in &specs {
        let schema_str = serde_json::to_string(spec.input_schema()).expect("schema serializes");
        for term in removed_terms {
            assert!(
                !spec.description().contains(term),
                "{} description still mentions removed field {term:?}: {}",
                spec.name(),
                spec.description()
            );
            assert!(
                !schema_str.contains(term),
                "{} schema still mentions removed field {term:?}: {schema_str}",
                spec.name()
            );
        }
    }

    // Strict deny_unknown_fields deserialization rejects every removed field.
    for removed_spawn in [
        json!({ "tasks": [{ "task": "x", "display_name": "a" }] }),
        json!({ "tasks": [{ "task": "x", "allowed_tools": ["read_file"] }] }),
        json!({ "tasks": [{ "task": "x", "context_files": ["src/lib.rs"] }] }),
        json!({ "tasks": [{ "task": "x", "expected_output": "json" }] }),
        json!({ "tasks": [{ "task": "x", "read_scope": ["."] }] }),
        json!({ "tasks": [{ "task": "x", "forbidden_paths": [".git"] }] }),
        json!({ "tasks": [{ "task": "x", "max_model_turns": 5 }] }),
        json!({ "tasks": [{ "task": "x", "timeout_secs": 30 }] }),
        json!({ "tasks": [{ "task": "x", "persistence": "ephemeral" }] }),
        json!({ "tasks": [{ "task": "x" }], "max_concurrency": 1 }),
        json!({ "tasks": [{ "task": "x" }], "foreground_budget_secs": 10 }),
        json!({ "task": "x", "display_name": "a" }),
        json!({ "task": "x", "max_concurrency": 1 }),
    ] {
        assert!(
            serde_json::from_value::<SpawnSubagentsInput>(removed_spawn.clone()).is_err(),
            "spawn_subagents must reject removed field payload: {removed_spawn}"
        );
    }
    for removed_send in [
        json!({ "agent_id": "agent-1", "message": "go", "extra_model_turns": 4 }),
        json!({ "agent_id": "agent-1", "message": "go", "timeout_ms": 1000 }),
    ] {
        assert!(
            serde_json::from_value::<SendSubagentMessageInput>(removed_send.clone()).is_err(),
            "send_subagent_message must reject removed field payload: {removed_send}"
        );
    }
    assert!(
        serde_json::from_value::<WaitSubagentsInput>(json!({
            "agent_ids": ["agent-1"],
            "timeout_ms": 0
        }))
        .is_err(),
        "wait_subagents must reject timeout_ms"
    );
}

#[test]
fn wait_schema_accepts_omitted_agent_ids_and_zero_timeout_secs() {
    let specs = subagent_tool_specs().expect("subagent tools build");
    let wait_schema = specs[2].input_schema().as_schema().as_value();
    let validator = jsonschema::validator_for(wait_schema).expect("wait schema compiles");

    assert!(validator.is_valid(&json!({})));
    assert!(validator.is_valid(&json!({ "timeout_secs": 0 })));
    assert!(validator.is_valid(&json!({
        "agent_ids": ["agent-1"],
        "mode": "any",
        "timeout_secs": 0
    })));
    assert!(!validator.is_valid(&json!({ "agent_ids": [] })));
    assert!(
        specs[2]
            .description()
            .contains(crate::subagent::tools::schema::WAIT_SEMANTIC_CHECKPOINT_GUIDANCE)
    );
    assert!(specs[2].description().contains("timeout_secs"));
    assert!(specs[2].description().contains("observation deadline"));

    let cancel_validator =
        jsonschema::validator_for(specs[3].input_schema().as_schema().as_value())
            .expect("cancel schema compiles");
    assert!(!cancel_validator.is_valid(&json!({ "agent_ids": [] })));
}

#[test]
fn spawn_schema_validates_task_length_and_write_scope_paths() {
    let specs = subagent_tool_specs().expect("subagent tools build");
    let spawn_validator = jsonschema::validator_for(specs[0].input_schema().as_schema().as_value())
        .expect("spawn schema compiles");

    let valid_task = json!({
        "tasks": [{
            "task": "Review the runtime.",
            "name": "runtime-review",
            "role": "explore",
            "working_dir": "crates/merry-runtime",
            "write_scope": ["tmp/output"],
            "reasoning_effort": "low"
        }],
        "wait": "all"
    });
    if let Err(error) = spawn_validator.validate(&valid_task) {
        panic!("valid task rejected by schema: {error}");
    }

    let mut oversized_task = valid_task.clone();
    oversized_task["tasks"][0]["task"] = json!("x".repeat(16 * 1024 + 1));
    assert!(!spawn_validator.is_valid(&oversized_task));

    let mut invalid_scope = valid_task.clone();
    invalid_scope["tasks"][0]["write_scope"] = json!(["../outside"]);
    assert!(!spawn_validator.is_valid(&invalid_scope));

    for path in [".", "crates/merry-runtime", "tmp/output"] {
        let mut valid_scope = valid_task.clone();
        valid_scope["tasks"][0]["write_scope"] = json!([path]);
        assert!(
            spawn_validator.is_valid(&valid_scope),
            "write_scope must accept normal relative path {path:?}"
        );
    }

    for control in ["\u{0000}", "\n", "\u{001F}", "\u{007F}"] {
        let mut invalid_scope = valid_task.clone();
        invalid_scope["tasks"][0]["write_scope"] = json!([format!("tmp/bad{control}path")]);
        assert!(
            !spawn_validator.is_valid(&invalid_scope),
            "write_scope must reject ASCII control character {control:?}"
        );
    }
}

fn collect_patterns<'a>(value: &'a Value, patterns: &mut Vec<&'a str>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if key == "pattern"
                    && let Some(pattern) = child.as_str()
                {
                    patterns.push(pattern);
                }
                collect_patterns(child, patterns);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_patterns(item, patterns);
            }
        }
        _ => {}
    }
}

#[test]
fn subagent_schema_patterns_avoid_re2_incompatible_unicode_escapes() {
    let specs = subagent_tool_specs().expect("subagent tools build");
    let mut patterns = Vec::new();
    for spec in &specs {
        collect_patterns(spec.input_schema().as_schema().as_value(), &mut patterns);
    }
    assert!(
        !patterns.is_empty(),
        "subagent schemas should contain at least one pattern"
    );
    for pattern in patterns {
        assert!(
            !pattern.contains("\\u"),
            "subagent pattern uses \\u escape incompatible with RE2/ECMA-262 portability: {pattern:?}"
        );
    }
}

#[test]
fn subagent_tool_descriptions_explain_slimmed_contract_and_anti_micromanagement() {
    let specs = subagent_tool_specs().expect("subagent tools build");
    assert!(specs[0].description().contains("<subagent-notification>"));
    assert!(specs[0].description().contains("send_subagent_message"));
    assert!(specs[0].description().contains("explore"));
    assert!(specs[0].description().contains("coder"));
    assert!(specs[0].description().contains("review"));
    assert!(specs[0].description().contains("working_dir"));
    assert!(specs[1].description().contains("Do NOT send status checks"));
    assert!(
        specs[2]
            .description()
            .contains("semantic or terminal checkpoints")
    );
    let schema = serde_json::to_string(specs[0].input_schema()).expect("schema serializes");
    assert!(schema.contains("Empty array makes the child read-only"));
}

#[test]
fn registered_subagent_tools_are_named_with_control_policy() {
    let tools = subagent_registered_tools(manager(Arc::new(CapturingChildFactory::default())))
        .expect("registered subagent tools should build");

    assert_eq!(tools.len(), 4);
    assert_eq!(tools[0].spec().name().as_str(), SPAWN_SUBAGENTS_TOOL_NAME);
    assert_eq!(
        tools[1].spec().name().as_str(),
        SEND_SUBAGENT_MESSAGE_TOOL_NAME
    );
    assert_eq!(tools[2].spec().name().as_str(), WAIT_SUBAGENTS_TOOL_NAME);
    assert_eq!(tools[3].spec().name().as_str(), CANCEL_SUBAGENTS_TOOL_NAME);
    assert_eq!(tools[0].action_kind(), ToolActionKind::RuntimeControl);
    assert_eq!(tools[1].action_kind(), ToolActionKind::RuntimeControl);
    assert_eq!(tools[2].action_kind(), ToolActionKind::ReadOnly);
    assert_eq!(tools[3].action_kind(), ToolActionKind::RuntimeControl);
}
