use crate::{
    CompactedCheckpoint, ContextError, GlobalInstructionSection, GlobalInstructions,
    MAX_GLOBAL_INSTRUCTIONS_BYTES, ProjectRules, TaskAnchor,
};

#[test]
fn project_rules_validate_fields_and_hash_text() {
    let rules =
        ProjectRules::new("AGENTS.md", "Use project rules.\n").expect("valid project rules");

    assert_eq!(rules.source_path(), "AGENTS.md");
    assert_eq!(rules.text(), "Use project rules.\n");
    assert!(rules.content_hash().starts_with("fnv1a64:"));
    assert!(
        rules
            .to_stable_prefix_message_text()
            .contains("project-rules-source:AGENTS.md")
    );
    assert!(matches!(
        ProjectRules::new("", "Use project rules."),
        Err(ContextError::BlankField {
            field: "project rules source path"
        })
    ));
    assert!(matches!(
        ProjectRules::new("AGENTS\u{7}.md", "Use project rules."),
        Err(ContextError::InvalidControlCharacter {
            field: "project rules source path"
        })
    ));
    let sanitized = ProjectRules::new("AGENTS.md", "good\u{7}\r\nrules\0")
        .expect("project rules body should sanitize control characters");
    assert_eq!(sanitized.text(), "good\nrules");
    assert!(matches!(
        ProjectRules::new("AGENTS.md", "\u{7}\0"),
        Err(ContextError::BlankField {
            field: "project rules text"
        })
    ));
}

#[test]
fn global_instructions_validate_sections_size_cap_and_rendering() {
    let max_body = "x".repeat(MAX_GLOBAL_INSTRUCTIONS_BYTES);
    let over_body = format!("{max_body}x");
    for (src, body, expected) in [
        (
            "  ",
            "body",
            ContextError::BlankField {
                field: "global instructions source",
            },
        ),
        (
            "AGENTS\n.md",
            "body",
            ContextError::InvalidControlCharacter {
                field: "global instructions source",
            },
        ),
        (
            "AGENTS.md",
            "\u{7}\0  ",
            ContextError::BlankField {
                field: "global instructions text",
            },
        ),
        (
            "AGENTS.md",
            over_body.as_str(),
            ContextError::PayloadTooLarge {
                field: "global instructions text",
                max_bytes: MAX_GLOBAL_INSTRUCTIONS_BYTES,
            },
        ),
    ] {
        assert_eq!(GlobalInstructionSection::new(src, body), Err(expected));
    }
    assert_eq!(
        GlobalInstructions::new(Vec::new()),
        Err(ContextError::BlankField {
            field: "global instructions"
        })
    );
    assert_eq!(
        GlobalInstructions::single("AGENTS.md", &max_body)
            .unwrap()
            .total_bytes(),
        MAX_GLOBAL_INSTRUCTIONS_BYTES
    );

    let half_plus = "a".repeat(MAX_GLOBAL_INSTRUCTIONS_BYTES / 2 + 1);
    assert_eq!(
        GlobalInstructions::new(vec![
            GlobalInstructionSection::new("AGENTS.md", &half_plus).unwrap(),
            GlobalInstructionSection::new("config.toml", &half_plus).unwrap(),
        ]),
        Err(ContextError::PayloadTooLarge {
            field: "global instructions",
            max_bytes: MAX_GLOBAL_INSTRUCTIONS_BYTES
        })
    );

    let file_s = GlobalInstructionSection::new("AGENTS.md", "Use Nix.\r\nNo secrets.\0").unwrap();
    let toml_s = GlobalInstructionSection::new("config.toml", "Be concise.").unwrap();
    assert_eq!(file_s.text(), "Use Nix.\nNo secrets.");
    let combined = GlobalInstructions::new(vec![file_s, toml_s]).unwrap();
    assert!(combined.content_hash().starts_with("fnv1a64:"));
    let rendered = combined.to_stable_prefix_message_text();
    assert!(
        rendered
            .find("global-instructions-source:AGENTS.md")
            .unwrap()
            < rendered
                .find("global-instructions-source:config.toml")
                .unwrap()
    );
    assert!(
        rendered.contains("merry_project_rules")
            && rendered.contains("Use Nix.\nNo secrets.")
            && rendered.contains("Be concise.")
    );
}

#[test]
fn task_anchor_validates_objective_and_renders_dynamic_control_text() {
    let anchor =
        TaskAnchor::new("Fix the status text fixture.").expect("valid task anchor objective");

    assert_eq!(anchor.objective(), "Fix the status text fixture.");
    assert_eq!(
        anchor.to_dynamic_control_message_text(),
        "task-anchor:\nFix the status text fixture."
    );
    assert!(matches!(
        TaskAnchor::new("  "),
        Err(ContextError::BlankField {
            field: "task anchor objective"
        })
    ));
    let sanitized = TaskAnchor::new("clean\u{7}\r\ntask\0")
        .expect("task anchor should sanitize control characters");
    assert_eq!(sanitized.objective(), "clean\ntask");
    assert!(matches!(
        TaskAnchor::new("\u{7}\0"),
        Err(ContextError::BlankField {
            field: "task anchor objective"
        })
    ));
}

#[test]
fn compacted_checkpoint_validates_text() {
    let checkpoint =
        CompactedCheckpoint::new("Checkpoint text.").expect("valid compacted checkpoint");

    assert_eq!(checkpoint.text(), "Checkpoint text.");
    assert!(matches!(
        CompactedCheckpoint::new("  "),
        Err(ContextError::BlankField {
            field: "compacted checkpoint text"
        })
    ));
    let sanitized = CompactedCheckpoint::new("clean\u{7}\r\ntext\0")
        .expect("checkpoint should sanitize control characters");
    assert_eq!(sanitized.text(), "clean\ntext");
    assert!(matches!(
        CompactedCheckpoint::new("\u{7}\0"),
        Err(ContextError::BlankField {
            field: "compacted checkpoint text"
        })
    ));
}
