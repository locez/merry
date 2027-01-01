use super::{ModelTurnId, SessionState};
use crate::{RuntimeError, StoredMediaRef};
use merry_core::{
    RuntimeJournalEvent, RuntimeJournalPayload, ToolCallId, ToolOutput, ToolOutputPreview,
};

impl SessionState {
    pub(crate) fn record_assistant_media_events(
        &mut self,
        media: Vec<StoredMediaRef>,
        events: &mut Vec<RuntimeJournalEvent>,
    ) {
        for stored in media {
            let payload = RuntimeJournalPayload::AssistantMediaProduced {
                media: stored.summary,
            };
            events.push(self.record_event(payload));
        }
    }

    pub(crate) fn record_assistant_output(
        &mut self,
        turn_id: ModelTurnId,
        text: Option<String>,
        media: Vec<StoredMediaRef>,
        reasoning: Option<String>,
        replay_blocks: Vec<merry_llm::ReasoningReplayBlock>,
    ) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
        let mut transcript = self.transcript.clone();
        if reasoning.is_some() || !replay_blocks.is_empty() {
            let text = reasoning.as_deref().unwrap_or_default().into();
            transcript.push_assistant_reasoning(turn_id, text, replay_blocks)?;
        }
        transcript.push_assistant_text(
            turn_id,
            text.as_deref().unwrap_or_default().into(),
            media.clone(),
        )?;
        self.transcript = transcript;
        let mut events = Vec::with_capacity(media.len() + usize::from(text.is_some()));
        self.record_assistant_media_events(media, &mut events);
        if let Some(text) = text {
            events.push(self.record_event(RuntimeJournalPayload::AssistantOutputRecorded { text }));
        }
        Ok(events)
    }

    #[cfg(test)]
    pub(crate) fn record_assistant_text_output(
        &mut self,
        turn_id: ModelTurnId,
        text: String,
        reasoning: Option<String>,
    ) -> Result<RuntimeJournalEvent, RuntimeError> {
        self.record_assistant_output(turn_id, Some(text), Vec::new(), reasoning, Vec::new())
            .map(|mut events| events.pop().expect("text output produces one event"))
    }

    pub(crate) fn read_tool_output(&self, call_id: &ToolCallId) -> Option<ToolOutput> {
        self.transcript
            .tool_result_payload(call_id)
            .map(|payload| payload.full().clone())
    }

    pub(crate) fn read_tool_output_preview(
        &self,
        call_id: &ToolCallId,
        max_bytes: usize,
    ) -> Option<ToolOutputPreview> {
        self.transcript
            .tool_result_payload(call_id)
            .map(|payload| payload.full().bounded_preview(max_bytes))
    }

    /// Model-facing preview for the trajectory. The full body stays in the transcript.
    pub(crate) fn read_model_tool_preview(
        &self,
        call_id: &ToolCallId,
        max_bytes: usize,
    ) -> Option<ToolOutputPreview> {
        self.transcript
            .tool_result_payload(call_id)
            .map(|payload| payload.model_or_full().bounded_preview(max_bytes))
    }
}
