use super::{ModelTurnStatus, SessionState, TranscriptItem};
use crate::{CitationCompactionInput, CitationCompactionPolicy, RuntimeError, TaskAnchor};
use merry_core::{
    ErrorInfo, PendingToolCall, PendingToolCallBatch, RuntimeJournalPayload, SessionId,
    ToolCallArguments, ToolCallBatchId, ToolCallId, ToolCallResult, ToolName, ToolOutput,
};
use serde_json::json;

mod checkpoint_refs;
mod compaction;
mod lifecycle;
mod model_tool_content;
mod persistence;
mod rolling_compaction;
mod tool_calls;
mod transcript;
mod usage;

fn session_id() -> SessionId {
    SessionId::new("session-state-test").expect("valid session id")
}

fn tool_call_id(value: &str) -> ToolCallId {
    ToolCallId::new(value).expect("valid tool call id")
}

fn pending_tool_call(id: &str) -> PendingToolCall {
    PendingToolCall::new(
        tool_call_id(id),
        ToolName::new("lookup").expect("valid tool name"),
        ToolCallArguments::try_from(json!({ "query": "value" }))
            .expect("object arguments are valid"),
    )
}

trait SessionStateTestExt {
    fn build_test_citation_compaction_input(
        &self,
        policy: CitationCompactionPolicy,
    ) -> Result<Option<CitationCompactionInput>, RuntimeError>;
    fn record_test_user_message_body(&mut self, text: &str) -> Result<(), RuntimeError>;
    fn record_test_assistant_text_output(
        &mut self,
        text: String,
    ) -> Result<merry_core::RuntimeJournalEvent, RuntimeError>;
    fn record_test_tool_call_pending(
        &mut self,
        call: PendingToolCall,
    ) -> Result<merry_core::RuntimeJournalEvent, ErrorInfo>;
    fn record_test_tool_call_batch_pending(
        &mut self,
        batch: PendingToolCallBatch,
    ) -> Result<merry_core::RuntimeJournalEvent, ErrorInfo>;
}

impl SessionStateTestExt for SessionState {
    fn build_test_citation_compaction_input(
        &self,
        policy: CitationCompactionPolicy,
    ) -> Result<Option<CitationCompactionInput>, RuntimeError> {
        self.build_citation_compaction_input(
            policy,
            policy.resolve(64_000).map_err(RuntimeError::from)?,
        )
    }

    fn record_test_user_message_body(&mut self, text: &str) -> Result<(), RuntimeError> {
        let turn_id = self.begin_model_turn()?;
        self.record_user_message_body(turn_id, text)?;
        self.close_model_response(turn_id, false)
    }

    fn record_test_assistant_text_output(
        &mut self,
        text: String,
    ) -> Result<merry_core::RuntimeJournalEvent, RuntimeError> {
        let turn_id = self.begin_model_turn()?;
        let event = self.record_assistant_text_output(turn_id, text, None)?;
        self.close_model_response(turn_id, false)?;
        Ok(event)
    }

    fn record_test_tool_call_pending(
        &mut self,
        call: PendingToolCall,
    ) -> Result<merry_core::RuntimeJournalEvent, ErrorInfo> {
        let turn_id = self.begin_model_turn().map_err(test_turn_diagnostic)?;
        let event = self.record_tool_call_pending(turn_id, call)?;
        self.close_model_response(turn_id, true)
            .map_err(test_turn_diagnostic)?;
        Ok(event)
    }

    fn record_test_tool_call_batch_pending(
        &mut self,
        batch: PendingToolCallBatch,
    ) -> Result<merry_core::RuntimeJournalEvent, ErrorInfo> {
        let turn_id = self.begin_model_turn().map_err(test_turn_diagnostic)?;
        let event = self.record_tool_call_batch_pending(turn_id, batch)?;
        self.close_model_response(turn_id, true)
            .map_err(test_turn_diagnostic)?;
        Ok(event)
    }
}

fn test_turn_diagnostic(error: RuntimeError) -> ErrorInfo {
    ErrorInfo::new("test_model_turn", &error.to_string())
        .expect("test model turn diagnostic should be valid")
}
