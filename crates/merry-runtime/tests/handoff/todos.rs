//! Regression tests verifying `/handoff` carries `TodoListState` cleanly into
//! the distillation prompt and omits empty checklists without noise.

use super::{
    HandoffHarness, RecordingProvider, run_one_text_step, runtime_builder,
    sample_distilled_markdown, text_response, tool_call_output, tool_response, wait_for_waiting,
};
use merry_core::TodoStatus;
use merry_llm::{ModelInputItem, ModelMessageRole};
use serde_json::json;
use std::sync::Arc;
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

fn last_request_user_prompt(provider: &RecordingProvider) -> String {
    let requests = provider.recorded_requests();
    let last = requests.last().expect("at least one recorded request");
    last.input()
        .iter()
        .find_map(|item| match item {
            ModelInputItem::Message(message) if message.role() == ModelMessageRole::User => {
                Some(message.content().as_text().to_owned())
            }
            _ => None,
        })
        .expect("handoff request contains user digest message")
}

#[tokio::test(flavor = "current_thread")]
async fn distill_handoff_includes_non_empty_todos_across_statuses_and_remains_read_only() {
    let workspace = tempdir().expect("workspace");
    let provider = Arc::new(RecordingProvider::new(
        "handoff-todos-provider",
        vec![
            tool_response(vec![tool_call_output(
                "call-todo-1",
                "update_todos",
                json!({
                    "merge": false,
                    "todos": [
                        { "id": "t1", "content": "Wire activity reducer", "status": "completed" },
                        { "id": "t2", "content": "Carry todos into handoff", "status": "in_progress" },
                        { "id": "t3", "content": "Add CLI progress lines", "status": "pending" },
                        { "id": "t4", "content": "Deferred timing tab", "status": "cancelled" }
                    ]
                }),
            )]),
            text_response("Checklist updated."),
            text_response(&sample_distilled_markdown("Todos Preserved")),
            // Second distillation after marking all items completed must still include them.
            tool_response(vec![tool_call_output(
                "call-todo-2",
                "update_todos",
                json!({
                    "merge": true,
                    "todos": [
                        { "id": "t2", "status": "completed" },
                        { "id": "t3", "status": "completed" }
                    ]
                }),
            )]),
            text_response("All items finished."),
            text_response(&sample_distilled_markdown("All Todos Completed")),
        ],
    ));
    let runtime = runtime_builder("session-handoff-todos", provider.clone(), workspace.path())
        .build()
        .expect("runtime builds");
    let mut harness = HandoffHarness::start(runtime.clone(), provider.clone(), None);

    harness
        .input
        .submit("Track the Slice 2a checklist.")
        .await
        .expect("submit turn 1");
    wait_for_waiting(&mut harness.events).await;

    let todos_before = runtime.todo_items().await;
    assert_eq!(todos_before.len(), 4);

    let outcome = runtime
        .distill_handoff(None, CancellationToken::new())
        .await
        .expect("distill succeeds");
    assert_eq!(outcome.title, "Todos Preserved");

    let distill_prompt = last_request_user_prompt(&provider);
    assert!(
        distill_prompt.contains("## Execution Checklist (Todos)\n"),
        "handoff digest must include checklist section: {distill_prompt}"
    );
    assert!(distill_prompt.contains("- [completed] t1: Wire activity reducer"));
    assert!(distill_prompt.contains("- [in_progress] t2: Carry todos into handoff"));
    assert!(distill_prompt.contains("- [pending] t3: Add CLI progress lines"));
    assert!(distill_prompt.contains("- [cancelled] t4: Deferred timing tab"));
    assert_eq!(
        runtime.todo_items().await,
        todos_before,
        "handoff distillation must remain read-only for todos"
    );

    // Complete remaining open items so dynamic_prompt_context() becomes None,
    // then verify /handoff still preserves the completed checklist state.
    harness
        .input
        .submit("Finish remaining checklist items.")
        .await
        .expect("submit turn 2");
    wait_for_waiting(&mut harness.events).await;
    assert!(
        runtime
            .todo_items()
            .await
            .iter()
            .all(|item| matches!(item.status, TodoStatus::Completed | TodoStatus::Cancelled))
    );

    let completed_outcome = runtime
        .distill_handoff(None, CancellationToken::new())
        .await
        .expect("second distill succeeds");
    assert_eq!(completed_outcome.title, "All Todos Completed");
    let completed_prompt = last_request_user_prompt(&provider);
    assert!(completed_prompt.contains("## Execution Checklist (Todos)\n"));
    assert!(completed_prompt.contains("- [completed] t2: Carry todos into handoff"));
    assert!(completed_prompt.contains("- [completed] t3: Add CLI progress lines"));

    harness.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn distill_handoff_omits_todo_section_when_empty_or_cleared() {
    let workspace = tempdir().expect("workspace");
    let provider = Arc::new(RecordingProvider::new(
        "handoff-empty-todos",
        vec![
            text_response("Explored the module without creating todos."),
            text_response(&sample_distilled_markdown("No Todos")),
            tool_response(vec![tool_call_output(
                "call-todo-seed",
                "update_todos",
                json!({
                    "merge": false,
                    "todos": [{ "id": "1", "content": "Temp task", "status": "pending" }]
                }),
            )]),
            text_response("Seeded."),
            tool_response(vec![tool_call_output(
                "call-todo-clear",
                "update_todos",
                json!({ "merge": false, "todos": [] }),
            )]),
            text_response("Cleared."),
            text_response(&sample_distilled_markdown("Cleared Todos")),
        ],
    ));
    let runtime = runtime_builder(
        "session-handoff-empty-todos",
        provider.clone(),
        workspace.path(),
    )
    .build()
    .expect("runtime builds");

    run_one_text_step(&runtime, "Inspect src/lib.rs.").await;
    assert!(runtime.todo_items().await.is_empty());

    let first = runtime
        .distill_handoff(None, CancellationToken::new())
        .await
        .expect("distill without todos succeeds");
    assert_eq!(first.title, "No Todos");
    let first_prompt = last_request_user_prompt(&provider);
    assert!(
        !first_prompt.contains("## Execution Checklist (Todos)"),
        "empty todo list must not inject a checklist section into the digest: {first_prompt}"
    );
    assert!(!first_prompt.contains("No tasks currently tracked"));

    // Seed then clear todos via update_todos(merge: false, todos: []) and re-check.
    let mut harness = HandoffHarness::start(runtime.clone(), provider.clone(), None);
    harness.input.submit("Add temp task.").await.expect("seed");
    wait_for_waiting(&mut harness.events).await;
    assert_eq!(runtime.todo_items().await.len(), 1);

    harness
        .input
        .submit("Clear checklist.")
        .await
        .expect("clear");
    wait_for_waiting(&mut harness.events).await;
    assert!(runtime.todo_items().await.is_empty());

    let cleared = runtime
        .distill_handoff(None, CancellationToken::new())
        .await
        .expect("distill after clearing todos succeeds");
    assert_eq!(cleared.title, "Cleared Todos");
    let cleared_prompt = last_request_user_prompt(&provider);
    assert!(
        !cleared_prompt.contains("## Execution Checklist (Todos)"),
        "cleared todo list must not leave a checklist section in the digest: {cleared_prompt}"
    );

    harness.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn distill_handoff_preserves_todos_in_head_when_long_digest_is_middle_clipped() {
    let workspace = tempdir().expect("workspace");
    let provider = Arc::new(RecordingProvider::new(
        "handoff-clipped-todos",
        vec![
            tool_response(vec![tool_call_output(
                "call-todo-clip",
                "update_todos",
                json!({
                    "merge": false,
                    "todos": [
                        { "id": "keep-1", "content": "Must survive clipping", "status": "in_progress" }
                    ]
                }),
            )]),
            text_response(&"x".repeat(130_000)),
            text_response(&sample_distilled_markdown("Clipped Todos")),
        ],
    ));
    let runtime = runtime_builder(
        "session-handoff-clipped",
        provider.clone(),
        workspace.path(),
    )
    .build()
    .expect("runtime builds");
    let mut harness = HandoffHarness::start(runtime.clone(), provider.clone(), None);

    harness.input.submit("Record task.").await.expect("submit");
    wait_for_waiting(&mut harness.events).await;
    assert_eq!(runtime.todo_items().await.len(), 1);

    let outcome = runtime
        .distill_handoff(None, CancellationToken::new())
        .await
        .expect("distill succeeds");
    assert_eq!(outcome.title, "Clipped Todos");
    let distill_prompt = last_request_user_prompt(&provider);
    assert!(distill_prompt.contains("middle bytes omitted"));
    assert!(
        distill_prompt.contains("- [in_progress] keep-1: Must survive clipping"),
        "checklist must stay in preserved head under middle clipping: {distill_prompt}"
    );

    harness.close().await;
}
