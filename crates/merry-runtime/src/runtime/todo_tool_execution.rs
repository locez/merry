//! Intrinsic execution for the checklist (`update_todos`) tool.

use crate::{
    RuntimeError,
    todo::{TodoError, UpdateTodosInput},
};
use merry_core::{PendingToolCall, RuntimeJournalEvent, RuntimeJournalPayload};

use super::{
    RuntimeInner,
    plan_tool_execution::{decode_input, submit_tool_failure, submit_tool_success},
};

pub(super) async fn execute_update_todos(
    inner: &RuntimeInner,
    pending: &PendingToolCall,
) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
    let input = match decode_input::<UpdateTodosInput>(pending) {
        Ok(input) => input,
        Err(message) => {
            return submit_tool_failure(inner, pending, "todo_input_invalid", &message).await;
        }
    };

    let (summary, count, event) = {
        let mut session = inner.session.lock().await;
        let summary = match session.todo_list_mut().apply(input) {
            Ok(summary) => summary,
            Err(error) => {
                drop(session);
                return submit_tool_failure(
                    inner,
                    pending,
                    todo_error_code(&error),
                    &error.to_string(),
                )
                .await;
            }
        };
        let items = session.todo_list().items().to_vec();
        let count = items.len();
        let event = session.record_event(RuntimeJournalPayload::TodoListUpdated { items });
        (summary, count, event)
    };

    let output = serde_json::json!({
        "ok": true,
        "count": count,
        "summary": summary,
    });

    submit_tool_success(inner, pending, output, vec![event]).await
}

fn todo_error_code(error: &TodoError) -> &'static str {
    match error {
        TodoError::DuplicateId { .. } => "todo_duplicate_id",
        TodoError::InvalidId { .. } => "todo_invalid_id",
        TodoError::ContentTooLong { .. } => "todo_content_too_long",
        TodoError::TooManyItems { .. } => "todo_limit_exceeded",
    }
}
