//! Runtime step inputs, execution context, and provider request compilation.
//!
//! Public step types are provider-neutral. Request compilation is internal
//! glue from structured runtime state into `merry-llm` model requests; provider
//! crates render those normalized requests into wire formats.

pub use crate::user_input::StepInput;
use crate::{
    CompiledContext, FinalOutputContract, GlobalInstructions, ProjectRules, PromptProfile,
    ReasoningVisibility, SkillCatalog, StoredMediaRef, TaskAnchor,
    final_output::ResolvedFinalOutputContract, media::ResolvedMediaItem,
    prompt::render_prompt_block, session::TranscriptItemSnapshot,
};
use merry_core::{PendingToolCall, ToolCallResult, ToolCallResultStatus, ToolOutput, ToolSpec};
use merry_llm::{
    GenerationConfig, ModelContent, ModelContentPart, ModelInputItem, ModelMedia, ModelMessage,
    ModelMessageRole, ModelName, ModelReasoning, ModelRequest, ModelResponseFormat, ModelToolCall,
    ModelToolCallId, ModelToolResult, ModelToolResultContent, ToolArguments,
};
use std::collections::HashMap;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Default)]
pub(crate) struct ResolvedStepMedia {
    pub(crate) transcript: HashMap<usize, ResolvedMediaItem>,
    pub(crate) current_messages: Vec<(String, ResolvedMediaItem)>,
}

/// Context shared with runtime step producers.
///
/// The context carries cancellation and provider-neutral generation controls
/// for one step. It does not carry provider conversation state.
#[derive(Debug, Clone)]
pub struct StepContext {
    cancellation_token: CancellationToken,
    generation_config: GenerationConfig,
    final_output_contract: Option<FinalOutputContract>,
    resolved_final_output: Option<ResolvedFinalOutputContract>,
    compaction_user_context: Option<String>,
}

impl StepContext {
    /// Creates a step context with the provided cancellation token.
    #[must_use]
    pub fn new(cancellation_token: CancellationToken) -> Self {
        Self {
            cancellation_token,
            generation_config: GenerationConfig::default(),
            final_output_contract: None,
            resolved_final_output: None,
            compaction_user_context: None,
        }
    }

    /// Returns the cancellation token for this step.
    ///
    /// Runtime producers check this token at cancellation checkpoints. Dropping
    /// the returned [`crate::RuntimeJournalEventStream`] also cancels the step token.
    #[must_use]
    pub fn cancellation_token(&self) -> &CancellationToken {
        &self.cancellation_token
    }

    /// Sets provider-neutral generation controls for this step.
    ///
    /// Controls are normalized Merry model settings, not provider request
    /// fields.
    #[must_use]
    pub fn with_generation_config(mut self, generation_config: GenerationConfig) -> Self {
        self.generation_config = generation_config;
        self
    }

    /// Adds a runtime-owned final-output contract to this step.
    #[must_use]
    pub fn with_final_output_contract(mut self, contract: FinalOutputContract) -> Self {
        self.final_output_contract = Some(contract);
        self.resolved_final_output = None;
        self
    }

    #[must_use]
    pub(crate) fn with_resolved_final_output(
        mut self,
        resolved: ResolvedFinalOutputContract,
    ) -> Self {
        self.final_output_contract = None;
        self.resolved_final_output = Some(resolved);
        self
    }

    /// Attaches dynamic compaction focus context for automatic compaction during this step.
    #[must_use]
    pub(crate) fn with_compaction_user_context(mut self, user_context: Option<String>) -> Self {
        self.compaction_user_context = user_context;
        self
    }

    /// Returns provider-neutral generation controls for this step.
    #[must_use]
    pub fn generation_config(&self) -> &GenerationConfig {
        &self.generation_config
    }

    pub(crate) fn into_parts(
        self,
    ) -> (
        CancellationToken,
        GenerationConfig,
        Option<FinalOutputContract>,
        Option<ResolvedFinalOutputContract>,
        Option<String>,
    ) {
        (
            self.cancellation_token,
            self.generation_config,
            self.final_output_contract,
            self.resolved_final_output,
            self.compaction_user_context,
        )
    }
}

impl Default for StepContext {
    fn default() -> Self {
        Self {
            cancellation_token: CancellationToken::new(),
            generation_config: GenerationConfig::default(),
            final_output_contract: None,
            resolved_final_output: None,
            compaction_user_context: None,
        }
    }
}

/// Ordered dynamic context slots compiled around the session transcript.
///
/// Session-stable slots (`memory_context`, `checkpoint`, `task_anchor`) sit
/// immediately after the immutable prefix and before `transcript`.
/// Turn-volatile slots (`plan_control`, `compiled_context`) sit after
/// `transcript` and before the current user input so todo updates, plan
/// reminders, and context summary updates do not invalidate the cached
/// multi-turn transcript prefix.
pub(crate) struct DynamicContextSlots<'a> {
    pub(crate) memory_context: Option<&'a str>,
    pub(crate) task_anchor: Option<&'a TaskAnchor>,
    pub(crate) plan_control: Option<&'a str>,
    pub(crate) context: &'a CompiledContext,
}

pub(crate) struct StepModelRequestParts<'a> {
    pub(crate) input: &'a StepInput,
    pub(crate) model: &'a ModelName,
    pub(crate) stable_prefix: StablePrefixParts<'a>,
    pub(crate) dynamic_slots: DynamicContextSlots<'a>,
    pub(crate) transcript: &'a [TranscriptItemSnapshot],
    pub(crate) tool_specs: Vec<ToolSpec>,
    pub(crate) generation_config: GenerationConfig,
    pub(crate) response_format: Option<ModelResponseFormat>,
    pub(crate) resolved_media: Option<&'a ResolvedStepMedia>,
}

/// Stable prompt material every request for one session starts with.
///
/// The agent loop and model-backed compaction share this prefix byte for byte so
/// a provider can serve the compaction request from the same cached prefix as
/// the session's normal requests. Compaction therefore appends its directive
/// and payload after the prefix instead of replacing it with a second system
/// prompt.
pub(crate) struct StablePrefixParts<'a> {
    pub(crate) prompt_profile: &'a PromptProfile,
    pub(crate) progress_commentary: bool,
    pub(crate) skill_catalog: Option<&'a SkillCatalog>,
    pub(crate) global_instructions: Option<&'a GlobalInstructions>,
    pub(crate) project_rules: Option<&'a ProjectRules>,
}

/// Compiles the ordered stable prefix items for one session.
///
/// The order is part of the provider-visible cache contract: base runtime
/// instructions, optional progress commentary instructions, profile stable
/// blocks, available skill metadata, global instructions, project rules, then
/// the reasoning-language rule. Callers that append further items must not
/// rewrite or reorder these messages. The language rule stays last so later
/// English policy text does not reopen another thinking language.
pub(crate) fn compile_stable_prefix_items(
    parts: StablePrefixParts<'_>,
) -> Result<Vec<ModelInputItem>, merry_llm::ModelError> {
    let StablePrefixParts {
        prompt_profile,
        progress_commentary,
        skill_catalog,
        global_instructions,
        project_rules,
    } = parts;
    let include_reasoning_language =
        prompt_profile.reasoning_visibility() == ReasoningVisibility::UserFacing;
    let mut items = Vec::with_capacity(
        1 + usize::from(progress_commentary)
            + prompt_profile.stable_blocks().len()
            + usize::from(skill_catalog.is_some())
            + usize::from(global_instructions.is_some())
            + usize::from(project_rules.is_some())
            + usize::from(include_reasoning_language),
    );

    items.push(ModelInputItem::Message(ModelMessage::new(
        ModelMessageRole::System,
        ModelContent::text(prompt_profile.base_instructions())?,
    )?));

    if progress_commentary {
        items.push(ModelInputItem::Message(ModelMessage::new(
            ModelMessageRole::System,
            ModelContent::text(prompt_profile.progress_commentary_instructions())?,
        )?));
    }

    for block in prompt_profile.stable_blocks() {
        let block_text = block.render();
        items.push(ModelInputItem::Message(ModelMessage::new(
            ModelMessageRole::System,
            ModelContent::text(&block_text)?,
        )?));
    }

    if let Some(skill_metadata_text) =
        skill_catalog.and_then(SkillCatalog::to_stable_prefix_message_text)
    {
        let skill_metadata_text = render_prompt_block("merry_skill_catalog", &skill_metadata_text);
        items.push(ModelInputItem::Message(ModelMessage::new(
            ModelMessageRole::System,
            ModelContent::text(&skill_metadata_text)?,
        )?));
    }

    if let Some(global_instructions) = global_instructions {
        let global_instructions_text = global_instructions.to_stable_prefix_message_text();
        let global_instructions_text =
            render_prompt_block("merry_global_instructions", &global_instructions_text);
        items.push(ModelInputItem::Message(ModelMessage::new(
            ModelMessageRole::System,
            ModelContent::text(&global_instructions_text)?,
        )?));
    }

    if let Some(project_rules) = project_rules {
        let project_rules_text = project_rules.to_stable_prefix_message_text();
        let project_rules_text = render_prompt_block("merry_project_rules", &project_rules_text);
        items.push(ModelInputItem::Message(ModelMessage::new(
            ModelMessageRole::System,
            ModelContent::text(&project_rules_text)?,
        )?));
    }

    if include_reasoning_language {
        items.push(ModelInputItem::Message(ModelMessage::new(
            ModelMessageRole::System,
            ModelContent::text(crate::prompt::REASONING_LANGUAGE_INSTRUCTIONS)?,
        )?));
    }

    Ok(items)
}

fn append_leading_dynamic_slots(
    messages: &mut Vec<ModelInputItem>,
    slots: &DynamicContextSlots<'_>,
) -> Result<(), merry_llm::ModelError> {
    let checkpoint_snapshot = slots.context.checkpoint_snapshot();
    messages.reserve(
        usize::from(slots.memory_context.is_some())
            + usize::from(!checkpoint_snapshot.is_empty())
            + usize::from(slots.task_anchor.is_some()),
    );

    if let Some(memory_context) = slots.memory_context.filter(|text| !text.is_empty()) {
        let memory_text = render_prompt_block("merry_memory_context", memory_context);
        messages.push(ModelInputItem::Message(ModelMessage::new(
            ModelMessageRole::System,
            ModelContent::text(&memory_text)?,
        )?));
    }

    if !checkpoint_snapshot.is_empty() {
        let checkpoint_text = render_prompt_block("merry_checkpoint", &checkpoint_snapshot);
        messages.push(ModelInputItem::Message(ModelMessage::new(
            ModelMessageRole::System,
            ModelContent::text(&checkpoint_text)?,
        )?));
    }

    if let Some(task_anchor) = slots.task_anchor {
        let task_anchor_text = task_anchor.to_dynamic_control_message_text();
        let task_anchor_text = render_prompt_block("merry_task_anchor", &task_anchor_text);
        messages.push(ModelInputItem::Message(ModelMessage::new(
            ModelMessageRole::System,
            ModelContent::text(&task_anchor_text)?,
        )?));
    }

    Ok(())
}

fn append_turn_volatile_slots(
    messages: &mut Vec<ModelInputItem>,
    slots: &DynamicContextSlots<'_>,
    input: &StepInput,
) -> Result<(), merry_llm::ModelError> {
    let context_body_snapshot = slots.context.body_snapshot();
    let ephemeral_blocks = input.resolved_ephemeral_blocks();
    messages.reserve(
        usize::from(slots.plan_control.is_some())
            + usize::from(!context_body_snapshot.is_empty())
            + input.loop_control_texts().len()
            + input.dynamic_steering_notes().len()
            + ephemeral_blocks.len(),
    );

    if let Some(plan_control) = slots.plan_control {
        messages.push(ModelInputItem::Message(ModelMessage::new(
            ModelMessageRole::User,
            ModelContent::text(plan_control)?,
        )?));
    }

    if !context_body_snapshot.is_empty() {
        let context_text = render_prompt_block("merry_compiled_context", &context_body_snapshot);
        messages.push(ModelInputItem::Message(ModelMessage::new(
            ModelMessageRole::User,
            ModelContent::text(&context_text)?,
        )?));
    }

    for text in input.loop_control_texts() {
        let block = render_prompt_block("merry_loop_control", text);
        messages.push(ModelInputItem::Message(ModelMessage::new(
            ModelMessageRole::User,
            ModelContent::text(&block)?,
        )?));
    }

    for note in input.dynamic_steering_notes() {
        let block = render_prompt_block("merry_steering_note", note);
        messages.push(ModelInputItem::Message(ModelMessage::new(
            ModelMessageRole::User,
            ModelContent::text(&block)?,
        )?));
    }

    for block in &ephemeral_blocks {
        let rendered = block.render();
        messages.push(ModelInputItem::Message(ModelMessage::new(
            ModelMessageRole::User,
            ModelContent::text(&rendered)?,
        )?));
    }

    Ok(())
}

pub(crate) fn compile_step_model_request(
    parts: StepModelRequestParts<'_>,
) -> Result<ModelRequest, merry_llm::ModelError> {
    let StepModelRequestParts {
        input,
        model,
        stable_prefix,
        dynamic_slots,
        transcript,
        tool_specs,
        generation_config,
        response_format,
        resolved_media,
    } = parts;

    // Keep provider prompt projection allowlisted and strictly 5-segment cache-ordered:
    // 1. immutable session stable prefix (`0..stable_prefix_message_count`, System)
    // 2. session/checkpoint-scoped leading dynamic slots (`..leading_system_item_count`, System)
    // 3. prior ordered transcript (preserved byte-identical across turns)
    // 4. persistent current user input (`..turn_volatile_start`, User)
    // 5. trailing turn-volatile slots (`turn_volatile_start..`, XML-tagged User)
    let mut messages = compile_stable_prefix_items(stable_prefix)?;
    let stable_prefix_message_count = messages.len();
    append_leading_dynamic_slots(&mut messages, &dynamic_slots)?;
    let leading_system_item_count = messages.len();
    let persistent_user_messages = input.user_messages_for_history();
    messages.reserve(transcript.len() + persistent_user_messages.len());

    for (idx, item) in transcript.iter().enumerate() {
        let resolved = resolved_media.and_then(|rm| rm.transcript.get(&idx));
        messages.push(model_input_from_transcript_snapshot(item, resolved)?);
    }

    if let Some(rm) = resolved_media {
        for (text, resolved) in &rm.current_messages {
            let full_text = append_notes(text, &resolved.notes);
            messages.push(ModelInputItem::Message(ModelMessage::new(
                ModelMessageRole::User,
                ModelContent::user_with_media(&full_text, resolved.media.clone())?,
            )?));
        }
    } else {
        for message in persistent_user_messages {
            messages.push(ModelInputItem::Message(ModelMessage::new(
                ModelMessageRole::User,
                message.model_content()?,
            )?));
        }
    }

    let turn_volatile_start = messages.len();
    append_turn_volatile_slots(&mut messages, &dynamic_slots, input)?;

    ModelRequest::new_with_input_and_stable_prefix_and_response_format(
        model.clone(),
        messages,
        tool_specs,
        generation_config,
        stable_prefix_message_count,
        response_format,
    )?
    .with_segment_boundaries(leading_system_item_count, turn_volatile_start)
}

fn append_notes(text: &str, notes: &[String]) -> String {
    std::iter::once(text)
        .chain(notes.iter().map(String::as_str))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn sync_model_media(items: &[StoredMediaRef]) -> Result<Vec<ModelMedia>, merry_llm::ModelError> {
    items
        .iter()
        .map(|m| {
            let src = if let Some(b) = &m.inline_bytes {
                merry_llm::ModelMediaSource::InlineBytes {
                    bytes: std::sync::Arc::clone(b),
                }
            } else if let Some(url) = &m.remote_url {
                merry_llm::ModelMediaSource::RemoteUrl { url: url.clone() }
            } else {
                return Err(merry_llm::ModelError::invalid_request(
                    "stored media requires async resolution",
                ));
            };
            ModelMedia::from_summary(&m.summary, src)
        })
        .collect()
}

fn model_input_from_transcript_snapshot(
    snapshot: &TranscriptItemSnapshot,
    resolved: Option<&ResolvedMediaItem>,
) -> Result<ModelInputItem, merry_llm::ModelError> {
    match snapshot {
        TranscriptItemSnapshot::UserMessage { text, media, .. }
        | TranscriptItemSnapshot::AssistantText { text, media } => {
            let role = if matches!(snapshot, TranscriptItemSnapshot::UserMessage { .. }) {
                ModelMessageRole::User
            } else {
                ModelMessageRole::Assistant
            };
            let (full_text, model_media) = match resolved {
                Some(item) => (append_notes(text, &item.notes), item.media.clone()),
                None => (text.clone(), sync_model_media(media)?),
            };
            let content = if role == ModelMessageRole::User {
                ModelContent::user_with_media(&full_text, model_media)?
            } else if model_media.is_empty() {
                ModelContent::text(&full_text)?
            } else {
                let tail = (!full_text.trim().is_empty())
                    .then_some(ModelContentPart::Text { text: full_text });
                let parts = model_media
                    .into_iter()
                    .map(|media| ModelContentPart::Media { media })
                    .chain(tail)
                    .collect();
                ModelContent::from_parts(parts)?
            };
            Ok(ModelInputItem::Message(ModelMessage::new(role, content)?))
        }
        TranscriptItemSnapshot::AssistantReasoning {
            text,
            replay_blocks,
        } => Ok(ModelInputItem::Reasoning(
            ModelReasoning::with_replay_blocks(text, replay_blocks.clone())?,
        )),
        TranscriptItemSnapshot::ToolCall { call } => Ok(ModelInputItem::ToolCall(
            model_tool_call_from_pending(call)?,
        )),
        TranscriptItemSnapshot::ToolResult {
            call_id,
            result,
            output,
            media,
        } => {
            debug_assert_eq!(call_id, result.call_id());
            Ok(ModelInputItem::ToolResult(model_tool_result_from_result(
                result, output, media, resolved,
            )?))
        }
    }
}

fn model_tool_call_from_pending(
    call: &PendingToolCall,
) -> Result<ModelToolCall, merry_llm::ModelError> {
    Ok(ModelToolCall::new(
        ModelToolCallId::new(call.id().as_str())?,
        call.name().clone(),
        ToolArguments::new(call.arguments().as_object().clone()),
    ))
}

fn model_tool_result_from_result(
    result: &ToolCallResult,
    output: &ToolOutput,
    media: &[StoredMediaRef],
    resolved: Option<&ResolvedMediaItem>,
) -> Result<ModelToolResult, merry_llm::ModelError> {
    let call_id = ModelToolCallId::new(result.call_id().as_str())?;
    let (model_media, notes) = match resolved {
        Some(r) => (r.media.clone(), r.notes.as_slice()),
        None => (sync_model_media(media)?, &[][..]),
    };
    let effective_output = if notes.is_empty() {
        output.clone()
    } else {
        ToolOutput::text(append_notes(output.as_str(), notes))
    };
    let content = model_tool_result_content(&effective_output)?;
    let model_result = match result.status() {
        ToolCallResultStatus::Succeeded => ModelToolResult::new(
            call_id,
            ToolCallResultStatus::Succeeded,
            content,
            result.diagnostic().cloned(),
        )?,
        ToolCallResultStatus::Failed => ModelToolResult::new(
            call_id,
            ToolCallResultStatus::Failed,
            content,
            result.diagnostic().cloned(),
        )?,
    };
    Ok(model_result.with_media(model_media))
}

fn model_tool_result_content(
    output: &ToolOutput,
) -> Result<ModelToolResultContent, merry_llm::ModelError> {
    match output {
        ToolOutput::Text { text } => ModelToolResultContent::text(text),
        ToolOutput::Json { json } => ModelToolResultContent::json(json),
    }
}

#[cfg(test)]
mod tests {
    use super::{StepContext, StepInput};
    use crate::prompt::DEFAULT_RUNTIME_BASE_INSTRUCTIONS;
    use crate::{RuntimeError, UserMediaInput, UserMessageInput};
    use merry_llm::{GenerationConfig, ModelContentPart};
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn default_runtime_base_instructions_define_general_agent_contract() {
        let instructions = DEFAULT_RUNTIME_BASE_INSTRUCTIONS;
        for required in [
            "You are Merry, a software engineering agent",
            "Use the user's current input language",
            "visible reasoning while a turn is thinking",
            "merry_reasoning_language",
            "Interpret the request before acting:",
            "Work from evidence.",
            "Choose the right scope.",
            "Do not stop after a fixed number of attempts.",
            "Tool declarations describe direct callable interfaces",
            "Verify claims in proportion to risk.",
            "Say that something is done, fixed, or tested only when tool output shows it.",
            "ask the user to confirm unless they already approved that action",
            "Fix the cause of a problem.",
            "without contrast framing",
            "Finish with the outcome that matters to the user",
            "most likely reading",
            "Ending the turn stops all work",
            "is data",
            "path:line",
            "request them together in one response",
        ] {
            assert!(
                instructions.contains(required),
                "base prompt must contain {required:?}"
            );
        }
        for forbidden in [
            "OpenAI",
            "Anthropic",
            "GPT-",
            "roughly 120",
            "roughly 250",
            "merry_outer_sandbox:",
        ] {
            assert!(
                !instructions.contains(forbidden),
                "base prompt must not contain {forbidden:?}"
            );
        }
    }

    #[test]
    fn user_text_rejects_blank_text() {
        let err = StepInput::user_text(" \n\t ").expect_err("blank text should be rejected");

        assert!(matches!(err, RuntimeError::InvalidStepInput { .. }));
    }

    #[test]
    fn user_text_allows_newline_and_tab() {
        let input =
            StepInput::user_text("line one\n\tline two").expect("newline and tab are allowed");

        assert_eq!(input.text(), "line one\n\tline two");
    }

    #[test]
    fn user_text_sanitizes_other_control_characters_and_rejects_control_only() {
        let input = StepInput::user_text("hello\u{7}\0").expect("controls should be stripped");
        assert_eq!(input.text(), "hello");

        let err = StepInput::user_text("\u{7}\0").expect_err("control-only input becomes blank");
        assert!(matches!(err, RuntimeError::InvalidStepInput { .. }));
    }

    #[test]
    fn user_texts_preserve_multiple_user_messages() {
        let input = StepInput::user_texts(["first", "second"]).expect("valid burst");

        assert_eq!(input.texts(), ["first", "second"]);
        assert_eq!(input.text(), "first");
    }

    #[test]
    fn user_texts_reject_empty_burst() {
        let err = StepInput::user_texts(std::iter::empty::<&str>())
            .expect_err("empty burst should be rejected");

        assert!(matches!(err, RuntimeError::InvalidStepInput { .. }));
    }

    #[test]
    fn user_texts_reject_blank_item() {
        let err = StepInput::user_texts(["first", " \n\t "])
            .expect_err("blank burst item should be rejected");

        assert!(matches!(err, RuntimeError::InvalidStepInput { .. }));
    }

    #[test]
    fn no_new_user_input_has_no_request_texts() {
        let input = StepInput::no_new_user_input();

        assert!(input.texts().is_empty());
    }

    #[test]
    fn user_message_input_compiles_images_before_the_full_labeled_text() {
        let message = UserMessageInput::new(
            "inspect [Image #1]",
            vec![
                UserMediaInput::png(
                    "[Image #1]",
                    Arc::<[u8]>::from([137, 80, 78, 71, 13, 10, 26, 10]),
                    2,
                    3,
                )
                .expect("valid image"),
            ],
        )
        .expect("valid message");

        let content = message.model_content().expect("content should compile");
        assert_eq!(content.parts().len(), 4);
        assert!(matches!(
            &content.parts()[0],
            ModelContentPart::Text { text } if text == "<image name=[Image #1]>"
        ));
        assert!(matches!(
            &content.parts()[1],
            ModelContentPart::Media { media } if media.label == "[Image #1]"
        ));
        assert!(matches!(
            &content.parts()[2],
            ModelContentPart::Text { text } if text == "</image>"
        ));
        assert!(matches!(
            &content.parts()[3],
            ModelContentPart::Text { text } if text == "inspect [Image #1]"
        ));
    }

    #[test]
    fn step_context_uses_default_generation_config() {
        let context = StepContext::new(CancellationToken::new());

        assert_eq!(context.generation_config(), &GenerationConfig::default());
    }

    #[test]
    fn step_context_allows_step_scoped_generation_config_override() {
        let generation_config =
            GenerationConfig::new(Some(16), false).expect("valid generation config");
        let context =
            StepContext::new(CancellationToken::new()).with_generation_config(generation_config);

        assert_eq!(context.generation_config().max_output_tokens(), Some(16));
        assert!(!context.generation_config().allow_parallel_tool_calls());
    }

    #[test]
    fn compile_stable_prefix_items_respects_reasoning_visibility() {
        use super::{StablePrefixParts, compile_stable_prefix_items};
        use crate::{PromptProfile, ReasoningVisibility};
        use merry_llm::ModelInputItem;

        let extract_texts = |profile: &PromptProfile| -> Vec<String> {
            compile_stable_prefix_items(StablePrefixParts {
                prompt_profile: profile,
                progress_commentary: false,
                skill_catalog: None,
                global_instructions: None,
                project_rules: None,
            })
            .expect("stable prefix should compile")
            .into_iter()
            .map(|item| match item {
                ModelInputItem::Message(msg) => msg.content().as_text().to_owned(),
                other => panic!("expected system message, got {other:?}"),
            })
            .collect()
        };

        let user_facing = PromptProfile::default();
        let first = extract_texts(&user_facing);
        let second = extract_texts(&user_facing);
        assert_eq!(
            first, second,
            "default stable prefix must remain byte-identical"
        );
        assert_eq!(first.len(), 2);
        assert_eq!(first[0], DEFAULT_RUNTIME_BASE_INSTRUCTIONS);
        assert_eq!(first[1], crate::prompt::REASONING_LANGUAGE_INSTRUCTIONS);

        let private =
            PromptProfile::default().with_reasoning_visibility(ReasoningVisibility::Private);
        let private_texts = extract_texts(&private);
        assert_eq!(private_texts.len(), 1);
        assert!(
            private_texts
                .iter()
                .all(|text| !text.contains("merry_reasoning_language"))
        );

        let subagent = PromptProfile::for_subagent(&[]);
        let subagent_texts = extract_texts(&subagent);
        assert_eq!(subagent_texts.len(), 1);
        assert!(
            subagent_texts
                .iter()
                .all(|text| !text.contains("merry_reasoning_language"))
        );
    }
}
