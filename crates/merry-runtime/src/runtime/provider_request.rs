use crate::{
    CheckpointDecision, ContextBudget, ContextCompiler, GlobalInstructions, ProjectRules,
    PromptProfile, ResolvedContextWindow, RuntimeError, SessionContextSnapshot, SkillCatalog,
    TaskAnchor,
    context::{DEFAULT_EFFECTIVE_CONTEXT_WINDOW_PERCENT, resolve_model_context_window},
    decide_checkpoint,
    session::{SessionState, TranscriptItemSnapshot},
    step::{
        DynamicContextSlots, ResolvedStepMedia, StablePrefixParts, StepInput,
        StepModelRequestParts, compile_step_model_request,
    },
    token_estimate::{
        ReasoningTokenAccounting, TokenEstimateScale, estimate_model_input_tokens,
        estimate_text_tokens,
    },
};
use merry_core::{CompactionUsageWindow, ErrorInfo, UsageContextWindow};
use merry_llm::{GenerationConfig, ModelError, ModelName};
use std::sync::Arc;

use super::diagnostic_from_text;

const DEFAULT_OUTPUT_RESERVE_WINDOW_DIVISOR: u64 = 20;
const DEFAULT_OUTPUT_RESERVE_MIN_TOKENS: u64 = 3_200;
const DEFAULT_OUTPUT_RESERVE_MAX_TOKENS: u64 = 8_192;

pub(super) fn trace_provider_request(
    session_id: &str,
    provider_name: &str,
    request: &merry_llm::ModelRequest,
    continuation_count: usize,
    request_budget: Option<&RequestContextBudget>,
) {
    if let Some(request_budget) = request_budget {
        tracing::debug!(
            event = "runtime.provider.request",
            session_id,
            provider_name,
            model = request.model().as_str(),
            message_count = request.messages().len(),
            tool_count = request.tools().len(),
            continuation_count,
            stable_prefix_message_count = request.stable_prefix_message_count(),
            tool_profile_hash = request.tool_profile_hash().as_str(),
            stable_prefix_hash = request.stable_prefix_hash().as_str(),
            dynamic_context_hash = request.dynamic_context_hash().as_str(),
            context_window_tokens = request_budget.window.tokens(),
            context_window_source = request_budget.window.source().as_str(),
            dynamic_body_estimated_tokens = request_budget.dynamic_body_estimated_tokens,
            body_budget_tokens = request_budget.budget.body_budget_tokens(),
            compact_at_tokens = request_budget.budget.compact_at_tokens(),
            checkpoint_decision = request_budget.decision.as_str(),
            max_output_tokens = request.generation().max_output_tokens(),
            allow_parallel_tool_calls = request.generation().allow_parallel_tool_calls(),
            "runtime provider request metadata"
        );
    } else {
        tracing::debug!(
            event = "runtime.provider.request",
            session_id,
            provider_name,
            model = request.model().as_str(),
            message_count = request.messages().len(),
            tool_count = request.tools().len(),
            continuation_count,
            stable_prefix_message_count = request.stable_prefix_message_count(),
            tool_profile_hash = request.tool_profile_hash().as_str(),
            stable_prefix_hash = request.stable_prefix_hash().as_str(),
            dynamic_context_hash = request.dynamic_context_hash().as_str(),
            max_output_tokens = request.generation().max_output_tokens(),
            allow_parallel_tool_calls = request.generation().allow_parallel_tool_calls(),
            "runtime provider request metadata"
        );
    }
}

pub(super) fn trace_provider_request_budget_unavailable(
    session_id: &str,
    provider_name: &str,
    request: &merry_llm::ModelRequest,
    error: &crate::ContextError,
) {
    tracing::debug!(
        event = "runtime.provider.request.context_budget_unavailable",
        session_id,
        provider_name,
        model = request.model().as_str(),
        diagnostic_code = "context_budget",
        diagnostic_message = error.to_string(),
        "runtime provider request context budget unavailable"
    );
}

#[derive(Debug)]
pub(super) struct StepRequestInputs {
    snapshot: SessionContextSnapshot,
    skill_catalog: Option<SkillCatalog>,
    global_instructions: Option<GlobalInstructions>,
    project_rules: Option<ProjectRules>,
    task_anchor: Option<TaskAnchor>,
    plan_control: Option<String>,
    pub(super) transcript: Vec<TranscriptItemSnapshot>,
    memory_context: Option<Arc<str>>,
}

impl StepRequestInputs {
    pub(super) fn from_session(
        session: &SessionState,
        transcript: Vec<TranscriptItemSnapshot>,
        workspace_writable: bool,
    ) -> Self {
        Self {
            snapshot: session.context_snapshot(),
            skill_catalog: session.skill_catalog(),
            global_instructions: session.global_instructions(),
            project_rules: session.project_rules(),
            task_anchor: session.task_anchor(),
            plan_control: session.dynamic_plan_and_todo_context(workspace_writable),
            transcript,
            memory_context: None,
        }
    }

    pub(super) fn with_memory_context(mut self, memory_context: Option<Arc<str>>) -> Self {
        self.memory_context = memory_context;
        self
    }

    fn stable_prefix_parts<'a>(
        &'a self,
        prompt_profile: &'a PromptProfile,
        progress_commentary: bool,
    ) -> StablePrefixParts<'a> {
        StablePrefixParts {
            prompt_profile,
            progress_commentary,
            skill_catalog: self.skill_catalog.as_ref(),
            global_instructions: self.global_instructions.as_ref(),
            project_rules: self.project_rules.as_ref(),
        }
    }

    fn dynamic_slots<'a>(&'a self, context: &'a crate::CompiledContext) -> DynamicContextSlots<'a> {
        DynamicContextSlots {
            memory_context: self.memory_context.as_deref(),
            task_anchor: self.task_anchor.as_ref(),
            plan_control: self.plan_control.as_deref(),
            context,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum StepRequestCompileError {
    #[error("context compile error: {source}")]
    Context {
        #[from]
        source: crate::ContextError,
    },

    #[error("model request error: {source}")]
    Model {
        #[from]
        source: ModelError,
    },
}

pub(super) fn step_request_inputs_from_session(
    session: &SessionState,
    workspace_writable: bool,
) -> Result<StepRequestInputs, RuntimeError> {
    let transcript = session.provider_transcript_snapshot();
    Ok(StepRequestInputs::from_session(
        session,
        transcript,
        workspace_writable,
    ))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn compile_step_request_from_inputs(
    input: &StepInput,
    model: &ModelName,
    inputs: &StepRequestInputs,
    tool_specs: Vec<merry_core::ToolSpec>,
    generation_config: GenerationConfig,
    models: &super::state::ModelContextState,
    response_format: Option<merry_llm::ModelResponseFormat>,
    resolved_media: Option<&ResolvedStepMedia>,
) -> Result<merry_llm::ModelRequest, StepRequestCompileError> {
    let compiled_context = ContextCompiler::new().compile(&inputs.snapshot)?;
    compile_step_model_request(StepModelRequestParts {
        input,
        model,
        stable_prefix: inputs
            .stable_prefix_parts(&models.prompt_profile, models.progress_commentary),
        dynamic_slots: inputs.dynamic_slots(&compiled_context),
        transcript: &inputs.transcript,
        tool_specs,
        generation_config,
        response_format,
        resolved_media,
    })
    .map_err(StepRequestCompileError::from)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CompactionFixedDynamicTokens {
    pub(super) replacement: u64,
    pub(super) archive_only: u64,
}

pub(super) struct FixedDynamicTokenInput<'a> {
    pub(super) input: &'a StepInput,
    pub(super) model: &'a ModelName,
    pub(super) inputs: &'a StepRequestInputs,
    pub(super) tool_specs: Vec<merry_core::ToolSpec>,
    pub(super) generation_config: GenerationConfig,
    pub(super) prompt_profile: &'a PromptProfile,
    pub(super) progress_commentary: bool,
    pub(super) resolved_media: Option<&'a ResolvedStepMedia>,
}

pub(super) fn estimate_compaction_fixed_dynamic_tokens(
    params: FixedDynamicTokenInput<'_>,
) -> Result<CompactionFixedDynamicTokens, StepRequestCompileError> {
    let FixedDynamicTokenInput {
        input,
        model,
        inputs,
        tool_specs,
        generation_config,
        prompt_profile,
        progress_commentary,
        resolved_media,
    } = params;
    let replacement_context =
        ContextCompiler::new().compile_without_compacted_checkpoint(&inputs.snapshot)?;
    let replacement_request = compile_step_model_request(StepModelRequestParts {
        input,
        model,
        stable_prefix: inputs.stable_prefix_parts(prompt_profile, progress_commentary),
        dynamic_slots: inputs.dynamic_slots(&replacement_context),
        transcript: &[],
        tool_specs: tool_specs.clone(),
        generation_config: generation_config.clone(),
        response_format: None,
        resolved_media,
    })?;
    let archive_only_context = ContextCompiler::new().compile(&inputs.snapshot)?;
    let archive_only_request = compile_step_model_request(StepModelRequestParts {
        input,
        model,
        stable_prefix: inputs.stable_prefix_parts(prompt_profile, progress_commentary),
        dynamic_slots: inputs.dynamic_slots(&archive_only_context),
        transcript: &[],
        tool_specs,
        generation_config,
        response_format: None,
        resolved_media,
    })?;

    Ok(CompactionFixedDynamicTokens {
        replacement: estimate_model_input_tokens(
            replacement_request.dynamic_input(),
            ReasoningTokenAccounting::Exclude,
        ),
        archive_only: estimate_model_input_tokens(
            archive_only_request.dynamic_input(),
            ReasoningTokenAccounting::Exclude,
        ),
    })
}

pub(super) fn step_request_compile_diagnostic(error: &StepRequestCompileError) -> ErrorInfo {
    match error {
        StepRequestCompileError::Context { .. } => {
            diagnostic_from_text("context_compile", error.to_string())
        }
        StepRequestCompileError::Model { .. } => {
            diagnostic_from_text("model_request", error.to_string())
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct RequestContextBudget {
    pub(super) window: ResolvedContextWindow,
    pub(super) budget: ContextBudget,
    pub(super) dynamic_body_estimated_tokens: u64,
    pub(super) token_estimate_scale: TokenEstimateScale,
    pub(super) reasoning_tokens: ReasoningTokenAccounting,
    pub(super) decision: CheckpointDecision,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StepUsageContextSnapshot {
    pub(super) context: Option<UsageContextWindow>,
    pub(super) compaction: Option<CompactionUsageWindow>,
}

impl StepUsageContextSnapshot {
    pub(super) const fn unavailable() -> Self {
        Self {
            context: None,
            compaction: None,
        }
    }
}

pub(super) fn step_usage_context_snapshot(
    request_budget: Option<&RequestContextBudget>,
    auto_compaction_enabled: bool,
) -> StepUsageContextSnapshot {
    let Some(request_budget) = request_budget else {
        return StepUsageContextSnapshot::unavailable();
    };

    StepUsageContextSnapshot {
        context: Some(UsageContextWindow {
            resolved_model_window_tokens: request_budget.window.tokens(),
            effective_window_tokens: request_budget.budget.effective_window_tokens(),
            source: request_budget.window.source(),
        }),
        compaction: Some(CompactionUsageWindow {
            auto_compaction_enabled,
            dynamic_body_estimated_tokens: request_budget.dynamic_body_estimated_tokens,
            body_budget_tokens: request_budget.budget.body_budget_tokens(),
            compact_at_tokens: request_budget.budget.compact_at_tokens(),
        }),
    }
}

pub(super) fn estimate_first_step_ephemeral_tokens(input: &StepInput) -> u64 {
    input
        .first_step_ephemeral_blocks()
        .iter()
        .map(|block| estimate_text_tokens(&block.render()))
        .sum()
}

#[cfg(test)]
pub(super) fn request_context_budget(
    capabilities: &merry_llm::ModelCapabilities,
    request: &merry_llm::ModelRequest,
    context_window_override: Option<u64>,
    token_estimate_scale: TokenEstimateScale,
) -> Result<RequestContextBudget, crate::ContextError> {
    request_context_budget_with_threshold(
        capabilities,
        request,
        context_window_override,
        None,
        token_estimate_scale,
        crate::AUTO_COMPACT_THRESHOLD_PERCENT,
        0,
    )
}

pub(super) fn request_context_budget_with_threshold(
    capabilities: &merry_llm::ModelCapabilities,
    request: &merry_llm::ModelRequest,
    context_window_override: Option<u64>,
    catalog_hint: Option<crate::CatalogContextWindowHint>,
    token_estimate_scale: TokenEstimateScale,
    compaction_threshold_percent: u8,
    first_step_ephemeral_tokens: u64,
) -> Result<RequestContextBudget, crate::ContextError> {
    let window = resolve_model_context_window(
        context_window_override,
        capabilities.max_input_tokens(),
        catalog_hint,
        request.model().as_str(),
    )?;
    let output_reserve_tokens = request
        .generation()
        .max_output_tokens()
        .or_else(|| capabilities.max_output_tokens())
        .unwrap_or_else(|| default_output_reserve_tokens(window.tokens()));
    let reasoning_tokens = ReasoningTokenAccounting::from_capabilities(capabilities);
    let stable_prefix_estimated_tokens =
        estimate_model_input_tokens(request.stable_prefix_input(), reasoning_tokens)
            .saturating_add(crate::token_estimate::estimate_request_contract_tokens(
                request,
            ));
    let budget = ContextBudget::from_window_with_compaction_threshold(
        window.tokens(),
        DEFAULT_EFFECTIVE_CONTEXT_WINDOW_PERCENT,
        token_estimate_scale.estimate(stable_prefix_estimated_tokens),
        output_reserve_tokens,
        compaction_threshold_percent,
    )?;
    let raw_dynamic_tokens = estimate_model_input_tokens(request.dynamic_input(), reasoning_tokens);
    let dynamic_body_estimated_tokens = token_estimate_scale.estimate(raw_dynamic_tokens);
    let persistent_dynamic_tokens = token_estimate_scale
        .estimate(raw_dynamic_tokens.saturating_sub(first_step_ephemeral_tokens));
    let decision = if dynamic_body_estimated_tokens >= budget.body_budget_tokens() {
        CheckpointDecision::Compact
    } else {
        decide_checkpoint(persistent_dynamic_tokens, budget)
    };

    Ok(RequestContextBudget {
        window,
        budget,
        dynamic_body_estimated_tokens,
        token_estimate_scale,
        reasoning_tokens,
        decision,
    })
}

fn default_output_reserve_tokens(window_tokens: u64) -> u64 {
    (window_tokens / DEFAULT_OUTPUT_RESERVE_WINDOW_DIVISOR).clamp(
        DEFAULT_OUTPUT_RESERVE_MIN_TOKENS,
        DEFAULT_OUTPUT_RESERVE_MAX_TOKENS,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CompactedCheckpoint, session::SessionState};
    use merry_core::SessionId;

    #[test]
    fn compaction_fixed_estimates_keep_checkpoint_only_for_archive_only() {
        let mut session = SessionState::new(
            SessionId::new("fixed-compaction-estimates").expect("valid session id"),
        );
        let input = StepInput::user_text("current input").expect("valid step input");
        let model = ModelName::new("test/model").expect("valid model name");

        let estimate = |inputs: &StepRequestInputs| {
            estimate_compaction_fixed_dynamic_tokens(FixedDynamicTokenInput {
                input: &input,
                model: &model,
                inputs,
                tool_specs: Vec::new(),
                generation_config: GenerationConfig::default(),
                prompt_profile: &PromptProfile::default(),
                progress_commentary: false,
                resolved_media: None,
            })
        };

        let without_checkpoint = StepRequestInputs::from_session(&session, Vec::new(), true);
        let baseline = estimate(&without_checkpoint).expect("baseline estimate builds");
        assert_eq!(baseline.replacement, baseline.archive_only);

        session.set_compacted_checkpoint(
            CompactedCheckpoint::new("checkpoint body ".repeat(200)).expect("valid checkpoint"),
        );
        let with_checkpoint = StepRequestInputs::from_session(&session, Vec::new(), true);
        let checkpoint_estimates = estimate(&with_checkpoint).expect("checkpoint estimates build");
        assert_eq!(checkpoint_estimates.replacement, baseline.replacement);
        assert!(checkpoint_estimates.archive_only > baseline.archive_only);

        let turn_id = session.begin_model_turn().expect("history turn begins");
        session
            .record_user_message_body(turn_id, &"history ballast ".repeat(1_000))
            .expect("history records");
        session
            .close_model_response(turn_id, false)
            .expect("history turn completes");
        let with_history =
            StepRequestInputs::from_session(&session, session.provider_transcript_snapshot(), true);
        let history_estimates = estimate(&with_history).expect("history estimates build");
        assert_eq!(history_estimates, checkpoint_estimates);
    }

    #[test]
    fn memory_context_increases_the_dynamic_compaction_estimate() {
        let session =
            SessionState::new(SessionId::new("memory-context-estimate").expect("valid session id"));
        let input = StepInput::user_text("current input").expect("valid step input");
        let model = ModelName::new("test/model").expect("valid model name");
        let estimate = |inputs: &StepRequestInputs| {
            estimate_compaction_fixed_dynamic_tokens(FixedDynamicTokenInput {
                input: &input,
                model: &model,
                inputs,
                tool_specs: Vec::new(),
                generation_config: GenerationConfig::default(),
                prompt_profile: &PromptProfile::default(),
                progress_commentary: false,
                resolved_media: None,
            })
        };
        let without = StepRequestInputs::from_session(&session, Vec::new(), true);
        let baseline = estimate(&without).expect("baseline estimate builds");
        let with_memory = without
            .with_memory_context(Some(Arc::<str>::from("workspace memory index ".repeat(80))));
        let raised = estimate(&with_memory).expect("memory estimate builds");

        assert!(raised.replacement > baseline.replacement);
        assert!(raised.archive_only > baseline.archive_only);
    }
}
