//! Unified runtime-owned [`Agent`] kernel for interactive sessions and bounded turns.

mod actor;
mod bridge_tools;
mod clock;
mod commands;
mod config;
mod handles;
mod helpers;
mod hooks;
mod loop_guard;
mod outcome;
mod output;
mod queue;
mod run;
mod settings;
mod step;
mod tools;
mod turn;

pub use self::config::{
    AgentLoopBlockedReason, AgentLoopConfig, AgentLoopConfigError, AgentLoopStatus,
    AgentRunMessage, DEFAULT_AGENT_LOOP_MAX_MODEL_TURNS, QueuedInputId,
    StructuredOutputRetryPolicy,
};
pub use self::handles::{AgentControl, AgentInput, AgentInputItem, AgentInputSnapshot};
pub use self::queue::InputDelivery;
pub use self::run::AgentEventStream;
pub use self::settings::{
    AgentModelSelection, AgentProcessExecutionUpdate, AgentSettingsUpdate, AgentSubagentSettings,
};
pub use self::turn::{AgentError, AgentTurnResult, InterruptReason, TurnBudget, TurnRequest};

use self::{
    actor::{AgentActor, AgentActorInput, IdleMode},
    config::{DEFAULT_DOOM_LOOP_ABORT_THRESHOLD, DEFAULT_DOOM_LOOP_NUDGE_THRESHOLD},
    hooks::ActiveHandoffs,
    run::AgentEventStreamParts,
    settings::apply_settings_to_runtime,
};
use crate::{
    CitationCompactionPolicy, CompactionOutcome, FinalOutputContract, HookDecision,
    HookInvocationId, IntoSessionStore, Runtime, RuntimeError, StepContext, ToolExecutionOutcome,
};
use merry_core::{RuntimeEvent, SessionId, ToolCallBatchId, ToolCallId};
use merry_llm::GenerationConfig;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;

/// Policy governing host-bridged tool and hook invocations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BridgePolicy {
    /// Yield host-bridged tool batches and hook invocations on the run stream.
    #[default]
    HostDriven,
    /// Block the turn cleanly if a bridge tool call is requested (default for `run_turn`).
    BlockOnBridge,
    /// Fail closed immediately when a bridge tool or subscribed bridge hook is encountered.
    FailClosed,
}

/// Policy governing tool executor infrastructure failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolFailurePolicy {
    /// Record executor infrastructure failures as failed tool results so the model can recover.
    #[default]
    RecoverAsToolResult,
    /// Abort the run with an [`AgentError::Runtime`] after settling pending calls cleanly.
    AbortOnInfrastructure,
}

/// Capability and boundary policies for an [`Agent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AgentCapabilities {
    /// Policy for host-bridged tools and hooks.
    pub bridge_policy: BridgePolicy,
    /// Policy for tool executor infrastructure failures.
    pub tool_failure_policy: ToolFailurePolicy,
}

/// Configuration for [`Agent`].
#[derive(Debug, Clone, PartialEq)]
pub struct AgentConfig {
    /// Default turn budget applied to session turns and `TurnRequest`s without an override.
    pub default_budget: TurnBudget,
    /// Boundary capabilities (bridge and tool-failure policies).
    pub capabilities: AgentCapabilities,
    /// Optional structured final-output contract.
    pub final_output_contract: Option<FinalOutputContract>,
    /// Retry policy for structured final-output validation/decoding failures.
    pub structured_output_retry_policy: StructuredOutputRetryPolicy,
    /// Consecutive failing tool-call threshold before injecting a loop-control nudge.
    pub doom_loop_nudge_threshold: Option<u32>,
    /// Consecutive failing tool-call threshold before aborting with `doom_loop_detected`.
    pub doom_loop_abort_threshold: Option<u32>,
    /// Maximum bounded continuations on `FinishReason::Length` (`0` disables).
    pub max_length_continuations: u32,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            default_budget: TurnBudget::default()
                .with_max_model_turns(DEFAULT_AGENT_LOOP_MAX_MODEL_TURNS),
            capabilities: AgentCapabilities::default(),
            final_output_contract: None,
            structured_output_retry_policy: StructuredOutputRetryPolicy::default(),
            doom_loop_nudge_threshold: Some(DEFAULT_DOOM_LOOP_NUDGE_THRESHOLD),
            doom_loop_abort_threshold: Some(DEFAULT_DOOM_LOOP_ABORT_THRESHOLD),
            max_length_continuations: config::DEFAULT_MAX_LENGTH_CONTINUATIONS,
        }
    }
}

impl AgentConfig {
    /// Builds an [`AgentConfig`] from a bounded [`AgentLoopConfig`].
    #[must_use]
    pub fn from_loop_config(config: AgentLoopConfig) -> Self {
        let mut agent_config = Self::default()
            .with_budget(TurnBudget::default().with_max_model_turns(config.max_model_turns()))
            .with_structured_output_retry_policy(config.structured_output_retry_policy());
        agent_config.doom_loop_nudge_threshold = config.doom_loop_nudge_threshold();
        agent_config.doom_loop_abort_threshold = config.doom_loop_abort_threshold();
        agent_config.max_length_continuations = config.max_length_continuations();
        if let Some(contract) = config.final_output_contract().cloned() {
            agent_config = agent_config.with_final_output_contract(contract);
        }
        agent_config
    }

    /// Overrides the default [`TurnBudget`].
    #[must_use]
    pub fn with_budget(mut self, budget: TurnBudget) -> Self {
        self.default_budget = budget;
        self
    }

    /// Overrides the [`BridgePolicy`].
    #[must_use]
    pub const fn with_bridge_policy(mut self, bridge_policy: BridgePolicy) -> Self {
        self.capabilities.bridge_policy = bridge_policy;
        self
    }

    /// Overrides the [`ToolFailurePolicy`].
    #[must_use]
    pub const fn with_tool_failure_policy(
        mut self,
        tool_failure_policy: ToolFailurePolicy,
    ) -> Self {
        self.capabilities.tool_failure_policy = tool_failure_policy;
        self
    }

    /// Attaches a structured [`FinalOutputContract`].
    #[must_use]
    pub fn with_final_output_contract(mut self, contract: FinalOutputContract) -> Self {
        self.final_output_contract = Some(contract);
        self
    }

    /// Sets the retry policy for structured final-output validation failures.
    #[must_use]
    pub const fn with_structured_output_retry_policy(
        mut self,
        policy: StructuredOutputRetryPolicy,
    ) -> Self {
        self.structured_output_retry_policy = policy;
        self
    }
}

/// Unified runtime-backed agent supporting interactive sessions (`start_session`),
/// streaming bounded turns (`start_turn`), and direct turn execution (`run_turn`).
#[derive(Clone)]
pub struct Agent {
    runtime: Runtime,
    config: AgentConfig,
}

impl Agent {
    /// Creates a new [`Agent`] bound to the given session [`Runtime`].
    #[must_use]
    pub fn new(runtime: Runtime, config: AgentConfig) -> Self {
        Self { runtime, config }
    }

    /// Borrows the underlying session [`Runtime`].
    #[must_use]
    pub fn runtime(&self) -> &Runtime {
        &self.runtime
    }

    /// Returns the session identifier owned by this agent.
    #[must_use]
    pub fn session_id(&self) -> &SessionId {
        self.runtime.session_id()
    }

    /// Returns the scoped session media handle (`ingest`, `list`, `read_bytes`, `export`).
    #[must_use]
    pub fn media(&self) -> crate::MediaHandle {
        self.runtime.media()
    }

    /// Borrows the agent's immutable loop configuration.
    #[must_use]
    pub fn config(&self) -> &AgentConfig {
        &self.config
    }

    /// Applies live runtime settings while the agent is idle.
    pub async fn apply_settings(&self, update: AgentSettingsUpdate) -> Result<(), AgentError> {
        let _permit = self
            .runtime
            .acquire_active_step_permit()
            .map_err(AgentError::from_permit_error)?;
        apply_settings_to_runtime(&self.runtime, None, update).await
    }

    /// Runs context compaction while the agent is idle.
    pub async fn compact(
        &self,
        focus: Option<String>,
        policy: Option<CitationCompactionPolicy>,
    ) -> Result<Option<CompactionOutcome>, AgentError> {
        self.runtime
            .compact_context(
                policy,
                focus,
                StepContext::new(tokio_util::sync::CancellationToken::new()),
            )
            .await
            .map_err(AgentError::from_permit_error)
    }

    /// Persists the current resume-safe session state to the configured store while idle.
    pub async fn save(&self) -> Result<(), AgentError> {
        self.runtime
            .save_session()
            .await
            .map_err(AgentError::from_permit_error)
    }

    /// Persists the current resume-safe session state to an explicit store while idle.
    pub async fn save_to(&self, store: impl IntoSessionStore) -> Result<(), AgentError> {
        self.runtime
            .save_session_to(store)
            .await
            .map_err(AgentError::from_permit_error)
    }

    /// Closes the underlying session runtime.
    pub async fn close(&self) -> Result<(), RuntimeError> {
        self.runtime.close().await
    }

    /// Starts a long-lived interactive session run (`WaitForInput`).
    ///
    /// Closing this run does not close the runtime trajectory, allowing a subsequent
    /// `start_session` or `start_turn` on the same [`Agent`].
    pub fn start_session(&self, context: StepContext) -> Result<AgentRun, AgentError> {
        self.spawn_run(context, self.config.clone(), IdleMode::WaitForInput)
    }

    /// Starts a bounded streaming turn (`ExitAfterTurn`) supporting steering and `AfterTurn` queues.
    pub fn start_turn(&self, request: TurnRequest) -> Result<AgentRun, AgentError> {
        self.spawn_turn(request, self.config.clone())
    }

    /// Runs one bounded turn to completion without a host stream consumer.
    ///
    /// Automatically enforces [`BridgePolicy::BlockOnBridge`] when configured with
    /// [`BridgePolicy::HostDriven`] so bridge tool calls never deadlock without a consumer.
    pub async fn run_turn(&self, request: TurnRequest) -> Result<AgentTurnResult, AgentError> {
        let mut config = self.config.clone();
        if config.capabilities.bridge_policy == BridgePolicy::HostDriven {
            config.capabilities.bridge_policy = BridgePolicy::BlockOnBridge;
        }
        let mut run = self.spawn_turn(request, config)?;
        run.result().await
    }

    fn spawn_turn(
        &self,
        request: TurnRequest,
        config: AgentConfig,
    ) -> Result<AgentRun, AgentError> {
        let initial_budget = request
            .budget
            .unwrap_or_else(|| config.default_budget.clone());
        self.spawn_run(
            request.context,
            config,
            IdleMode::ExitAfterTurn {
                initial_input: Box::new(request.input),
                initial_budget,
            },
        )
    }

    fn spawn_run(
        &self,
        context: StepContext,
        mut config: AgentConfig,
        idle_mode: IdleMode,
    ) -> Result<AgentRun, AgentError> {
        let (parent_token, context_gen_config, context_contract, _, _) = context.into_parts();
        if context_contract.is_some() && config.final_output_contract.is_some() {
            return Err(AgentError::Config {
                source: AgentLoopConfigError::FinalOutputContractConfiguredTwice,
            });
        }
        if let Some(contract) = context_contract {
            config.final_output_contract = Some(contract);
        }
        let resolved_final_output = self
            .runtime
            .resolve_final_output_contract(config.final_output_contract.as_ref())?;
        let loop_permit = self
            .runtime
            .acquire_active_step_permit()
            .map_err(AgentError::from_permit_error)?;

        let generation_config = if context_gen_config != GenerationConfig::default() {
            context_gen_config
        } else {
            self.runtime.live_generation_config()
        };

        let loop_token = parent_token.child_token();
        let (message_sender, message_receiver) = mpsc::channel(32);
        let (rate_sender, rate_receiver) = watch::channel(None);
        let (command_sender, command_receiver) = mpsc::channel(32);
        let (bridge_sender, bridge_receiver) = mpsc::channel(4);
        let (hook_sender, hook_receiver) = mpsc::channel(4);
        let active_handoffs = ActiveHandoffs::new();
        let bridge_watch = active_handoffs.subscribe_bridge();
        let hook_watch = active_handoffs.subscribe_hook();
        let is_session_mode = matches!(idle_mode, IdleMode::WaitForInput);

        let actor = AgentActor::new(AgentActorInput {
            runtime: self.runtime.clone(),
            config,
            resolved_final_output,
            generation_config,
            loop_token: loop_token.clone(),
            loop_permit,
            is_session_mode,
            command_receiver,
            subagent_event_receiver: self.runtime.subscribe_subagent_events(),
            subagent_usage_receiver: self.runtime.subscribe_subagent_usage(),
            subagent_completion_notify: self.runtime.subagent_completion_notify(),
            message_sender,
            rate_sender,
            bridge_receiver,
            hook_receiver,
            active_handoffs,
        });
        let producer_handle = tokio::spawn(async move { actor.run(idle_mode).await });

        let stream = AgentEventStream::new(AgentEventStreamParts {
            messages: ReceiverStream::new(message_receiver),
            rate_updates: rate_receiver,
            loop_token,
            producer_handle,
            bridge_sender,
            bridge_watch,
            hook_sender,
            hook_watch,
        });
        Ok(AgentRun {
            stream,
            input: AgentInput::new(command_sender.clone()),
            control: AgentControl::new(command_sender),
        })
    }
}

/// Handle to one active [`Agent`] run (either interactive session or bounded turn).
pub struct AgentRun {
    stream: AgentEventStream,
    input: AgentInput,
    control: AgentControl,
}

impl AgentRun {
    /// Splits this run into independent event stream, input, and control handles.
    #[must_use]
    pub fn split(self) -> (AgentEventStream, AgentInput, AgentControl) {
        (self.stream, self.input, self.control)
    }

    /// Returns a cloned input handle for submitting, steering, or queueing inputs.
    #[must_use]
    pub fn input(&self) -> AgentInput {
        self.input.clone()
    }

    /// Returns a cloned control handle for interrupting, cancelling, or tuning the run.
    #[must_use]
    pub fn control(&self) -> AgentControl {
        self.control.clone()
    }

    /// Returns the next ordered event, host tool batch, or bridged hook invocation.
    pub async fn next_message(&mut self) -> Result<Option<AgentRunMessage>, AgentError> {
        self.stream.next_message().await
    }

    /// Returns the next runtime event, rejecting unexpected host tool or hook handoffs.
    pub async fn next_event(&mut self) -> Result<Option<RuntimeEvent>, AgentError> {
        self.stream.next_event().await
    }

    /// Requests cooperative cancellation without awaiting producer shutdown.
    pub fn request_cancel(&self) {
        self.stream.request_cancel();
    }

    /// Submits outcomes for the active host-bridged tool batch.
    pub async fn submit_bridge_tool_outcomes(
        &mut self,
        batch_id: &ToolCallBatchId,
        outcomes: Vec<(ToolCallId, ToolExecutionOutcome)>,
    ) -> Result<(), AgentError> {
        self.stream
            .submit_bridge_tool_outcomes(batch_id, outcomes)
            .await
    }

    /// Submits a typed decision for the active host-bridged hook invocation.
    pub async fn submit_hook_decision(
        &mut self,
        invocation_id: &HookInvocationId,
        decision: HookDecision,
    ) -> Result<(), AgentError> {
        self.stream
            .submit_hook_decision(invocation_id, decision)
            .await
    }

    /// Reports a fail-closed host hook error for the active hook invocation.
    pub async fn fail_hook_invocation(
        &mut self,
        invocation_id: &HookInvocationId,
        message: String,
    ) -> Result<(), AgentError> {
        self.stream
            .fail_hook_invocation(invocation_id, message)
            .await
    }

    /// Drains remaining events and returns the terminal [`AgentTurnResult`] for a bounded turn.
    pub async fn result(&mut self) -> Result<AgentTurnResult, AgentError> {
        self.stream.result().await
    }

    /// Cancels the run, draining and waiting gracefully up to `grace` before aborting.
    pub async fn cancel_and_wait_with_grace(&mut self, grace: Duration) {
        self.stream.cancel_and_wait_with_grace(grace).await;
    }

    /// Cancels the run, drains remaining messages, and returns the terminal [`AgentTurnResult`].
    pub async fn cancel_and_result(&mut self) -> Result<AgentTurnResult, AgentError> {
        self.stream.cancel_and_result().await
    }
}
