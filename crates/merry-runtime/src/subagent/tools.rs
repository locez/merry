mod schema;

pub use schema::subagent_tool_specs;
use schema::subagent_tool_specs_with_roles;

use super::{
    BackgroundHandoffNotice, CANCEL_SUBAGENTS_TOOL_NAME, SEND_SUBAGENT_MESSAGE_TOOL_NAME,
    SPAWN_SUBAGENTS_TOOL_NAME, SendSubagentMessageOptions, SubagentError, SubagentManager,
    SubagentTaskSpec, WAIT_SUBAGENTS_TOOL_NAME, WaitMode,
    protocol::{
        CancelSubagentsInput, SendSubagentMessageInput, SendSubagentMessageOutcome,
        SendSubagentMessageToolOutput, SpawnSubagentTaskInput, SpawnSubagentsInput,
        SpawnSubagentsToolOutput, SpawnWaitMode, SubagentMessageDelivery, WaitSubagentsInput,
        WaitSubagentsOutput, WaitSubagentsToolOutput,
    },
    sanitize_diagnostic_message,
};
use crate::{
    RegisteredTool, ToolActionKind, ToolExecutionContext, ToolExecutionError, ToolExecutionOutcome,
    ToolExecutionResult, ToolExecutor, ToolExecutorFuture, runtime::ExternalWaitGuard,
};
use merry_core::{ErrorInfo, PendingToolCall, SubagentId};
use serde::{Serialize, de::DeserializeOwned};
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

const BACKGROUND_HANDOFF_MESSAGE: &str = "Foreground wait ended before all subagents finished. They were NOT cancelled and are still running in the background — do not spawn them again. You will be notified automatically when they complete.";

/// Returns provider-visible subagent tool specs with runtime-owned executors.
pub fn subagent_registered_tools(
    manager: SubagentManager,
) -> Result<[RegisteredTool; 4], merry_core::CoreError> {
    subagent_registered_tools_with_roles(manager, &[])
}

/// Returns provider-visible subagent tool specs advertising the enabled role
/// catalog in `spawn_subagents`'s description.
pub fn subagent_registered_tools_with_roles(
    manager: SubagentManager,
    role_summaries: &[(String, String)],
) -> Result<[RegisteredTool; 4], merry_core::CoreError> {
    let [spawn_spec, send_spec, wait_spec, cancel_spec] =
        subagent_tool_specs_with_roles(role_summaries)?;
    Ok([
        RegisteredTool::new(
            spawn_spec,
            Arc::new(SpawnSubagentsExecutor::new(manager.clone())),
            ToolActionKind::RuntimeControl,
        )
        .with_parallel_safe_execution(),
        RegisteredTool::new(
            send_spec,
            Arc::new(SendSubagentMessageExecutor::new(manager.clone())),
            ToolActionKind::RuntimeControl,
        )
        .with_parallel_safe_execution(),
        RegisteredTool::read_only(
            wait_spec,
            Arc::new(WaitSubagentsExecutor::new(manager.clone())),
        )
        .with_parallel_safe_execution(),
        RegisteredTool::new(
            cancel_spec,
            Arc::new(CancelSubagentsExecutor::new(manager)),
            ToolActionKind::RuntimeControl,
        )
        .with_parallel_safe_execution(),
    ])
}

/// Runtime-owned executor for the provider-visible `spawn_subagents` tool.
#[derive(Clone)]
struct SpawnSubagentsExecutor {
    manager: SubagentManager,
}

impl SpawnSubagentsExecutor {
    /// Creates a spawn executor backed by the shared subagent manager.
    #[must_use]
    fn new(manager: SubagentManager) -> Self {
        Self { manager }
    }
}

impl ToolExecutor for SpawnSubagentsExecutor {
    fn execute<'a>(
        &'a self,
        call: PendingToolCall,
        context: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            let input = match input_from_call::<SpawnSubagentsInput>(&call) {
                Ok(input) => input,
                Err(error) => {
                    return Ok(invalid_subagent_arguments_outcome(
                        call.name().as_str(),
                        error,
                    ));
                }
            };
            let wait_mode = input.wait.unwrap_or(SpawnWaitMode::None);
            let foreground_budget = self.manager.foreground_wait_budget();
            let mut tasks = match input
                .tasks
                .into_iter()
                .map(|task| task_spec_from_input(task, self.manager.max_model_turns()))
                .collect::<Result<Vec<_>, _>>()
            {
                Ok(tasks) => tasks,
                Err(error) => {
                    return Ok(invalid_subagent_arguments_outcome(
                        call.name().as_str(),
                        error,
                    ));
                }
            };
            if context.is_plan_mode_read_only() {
                for task in &mut tasks {
                    let requests_write_scope =
                        task.write_scope_is_explicit() && !task.write_scope().is_empty();
                    let requests_non_read_only_role = !self.manager.is_read_only_role(task.role());
                    if requests_write_scope || requests_non_read_only_role {
                        let content = serde_json::json!({
                            "error": "plan_mode_read_only",
                            "tool": call.name().as_str(),
                            "message": "Plan Mode is active: write-capable subagents are blocked. Delegate only with a read-only `role` (for example `explore`) and without a non-empty `write_scope`, or exit Plan Mode first.",
                        })
                        .to_string();
                        return Ok(ToolExecutionOutcome::failed_json(
                            content,
                            ErrorInfo::new(
                                "plan_mode_read_only",
                                "Plan Mode blocks write-capable subagent delegation",
                            )
                            .expect("static plan mode diagnostic code is valid"),
                        ));
                    }
                    *task = task
                        .clone()
                        .with_write_scope(Vec::<std::path::PathBuf>::new())
                        .map_err(infrastructure_error)?;
                }
            }
            if context.cancellation_token().is_cancelled() {
                return Err(ToolExecutionError::Cancelled);
            }
            let mut output = self
                .manager
                .spawn(tasks, None, self.manager.session_token().clone())
                .await
                .map_err(infrastructure_error)?;

            let wait_target_mode = match wait_mode {
                SpawnWaitMode::None => None,
                SpawnWaitMode::All => Some(WaitMode::All),
                SpawnWaitMode::Any => Some(WaitMode::Any),
            };
            if let Some(mode) = wait_target_mode
                && !output.spawned.is_empty()
            {
                let spawned_ids = output
                    .spawned
                    .iter()
                    .map(|view| view.agent_id.clone())
                    .collect::<Vec<_>>();
                let (wait_result, handoff_reason) = match wait_with_guard_and_steer(
                    &self.manager,
                    Some(&spawned_ids),
                    mode,
                    Some(foreground_budget),
                    &context,
                )
                .await?
                {
                    SubagentWaitOutcome::Completed(wait_output) => {
                        let reason = (wait_output.timed_out && !wait_output.terminal)
                            .then_some("foreground_budget_elapsed");
                        (wait_output, reason)
                    }
                    SubagentWaitOutcome::YieldedForSteer(wait_output) => {
                        (wait_output, Some("yielded_for_steer"))
                    }
                    SubagentWaitOutcome::Cancelled(snapshot) => (
                        WaitSubagentsOutput::with_wait_state(snapshot, false, true),
                        Some("parent_turn_interrupted"),
                    ),
                };
                if let Some(reason) = handoff_reason
                    && !wait_result.pending_agent_ids.is_empty()
                {
                    output.background_handoff = Some(BackgroundHandoffNotice {
                        handed_off_agent_ids: wait_result.pending_agent_ids.clone(),
                        reason: reason.to_owned(),
                        message: BACKGROUND_HANDOFF_MESSAGE.to_owned(),
                    });
                }
                output.wait_result = Some(wait_result);
            }

            spawn_json_output(&SpawnSubagentsToolOutput::from(output))
        })
    }
}

/// Runtime-owned executor for the provider-visible `send_subagent_message` tool.
#[derive(Clone)]
struct SendSubagentMessageExecutor {
    manager: SubagentManager,
}

impl SendSubagentMessageExecutor {
    #[must_use]
    fn new(manager: SubagentManager) -> Self {
        Self { manager }
    }
}

impl ToolExecutor for SendSubagentMessageExecutor {
    fn execute<'a>(
        &'a self,
        call: PendingToolCall,
        context: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            let input = match input_from_call::<SendSubagentMessageInput>(&call) {
                Ok(input) => input,
                Err(error) => {
                    return Ok(invalid_subagent_arguments_outcome(
                        call.name().as_str(),
                        error,
                    ));
                }
            };
            if input.message.trim().is_empty() {
                return Ok(invalid_subagent_arguments_outcome(
                    call.name().as_str(),
                    InvalidSubagentToolArguments::new("message must not be blank"),
                ));
            }
            if context.cancellation_token().is_cancelled() {
                return Err(ToolExecutionError::Cancelled);
            }

            let options = SendSubagentMessageOptions {
                delivery: input.delivery.unwrap_or(SubagentMessageDelivery::Steer),
                extra_model_turns: None,
            };
            let mut output = self
                .manager
                .send_message_with_options(&input.agent_id, input.message, options)
                .await
                .map_err(infrastructure_error)?;

            if input.wait.unwrap_or(false)
                && matches!(
                    output.outcome,
                    SendSubagentMessageOutcome::Accepted | SendSubagentMessageOutcome::Woken
                )
            {
                let ids = [input.agent_id.clone()];
                let timeout = self.manager.foreground_wait_budget();
                let wait_result = match wait_with_guard_and_steer(
                    &self.manager,
                    Some(&ids),
                    WaitMode::All,
                    Some(timeout),
                    &context,
                )
                .await?
                {
                    SubagentWaitOutcome::Completed(wait_output)
                    | SubagentWaitOutcome::YieldedForSteer(wait_output) => wait_output,
                    SubagentWaitOutcome::Cancelled(snapshot) => {
                        WaitSubagentsOutput::with_wait_state(snapshot, false, true)
                    }
                };
                if let Some(first) = wait_result.agents.first() {
                    output.status = Some(first.status.clone());
                }
                output.wait_result = Some(wait_result);
            }

            succeeded_json_output(
                SEND_SUBAGENT_MESSAGE_TOOL_NAME,
                &SendSubagentMessageToolOutput::from(output),
            )
        })
    }
}

/// Runtime-owned executor for the provider-visible `wait_subagents` tool.
#[derive(Clone)]
struct WaitSubagentsExecutor {
    manager: SubagentManager,
}

impl WaitSubagentsExecutor {
    /// Creates a wait executor backed by the shared subagent manager.
    #[must_use]
    fn new(manager: SubagentManager) -> Self {
        Self { manager }
    }
}

impl ToolExecutor for WaitSubagentsExecutor {
    fn execute<'a>(
        &'a self,
        call: PendingToolCall,
        context: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            let input = match input_from_call::<WaitSubagentsInput>(&call) {
                Ok(input) => input,
                Err(error) => {
                    return Ok(invalid_subagent_arguments_outcome(
                        call.name().as_str(),
                        error,
                    ));
                }
            };
            if input.agent_ids.as_ref().is_some_and(Vec::is_empty) {
                return Ok(invalid_subagent_arguments_outcome(
                    call.name().as_str(),
                    InvalidSubagentToolArguments::new(
                        "agent_ids must contain at least one child agent id",
                    ),
                ));
            }
            let timeout = input.timeout_secs.map(Duration::from_secs);
            let mode = input.mode.unwrap_or(WaitMode::All);
            let output = match wait_with_guard_and_steer(
                &self.manager,
                input.agent_ids.as_deref(),
                mode,
                timeout,
                &context,
            )
            .await?
            {
                SubagentWaitOutcome::Completed(output)
                | SubagentWaitOutcome::YieldedForSteer(output) => output,
                SubagentWaitOutcome::Cancelled(_) => return Err(ToolExecutionError::Cancelled),
            };

            succeeded_json_output(
                WAIT_SUBAGENTS_TOOL_NAME,
                &WaitSubagentsToolOutput::from(output),
            )
        })
    }
}

/// Runtime-owned executor for the provider-visible `cancel_subagents` tool.
#[derive(Clone)]
struct CancelSubagentsExecutor {
    manager: SubagentManager,
}

impl CancelSubagentsExecutor {
    /// Creates a cancel executor backed by the shared subagent manager.
    #[must_use]
    fn new(manager: SubagentManager) -> Self {
        Self { manager }
    }
}

impl ToolExecutor for CancelSubagentsExecutor {
    fn execute<'a>(
        &'a self,
        call: PendingToolCall,
        _context: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            let input = match input_from_call::<CancelSubagentsInput>(&call) {
                Ok(input) => input,
                Err(error) => {
                    return Ok(invalid_subagent_arguments_outcome(
                        call.name().as_str(),
                        error,
                    ));
                }
            };
            if input.agent_ids.is_empty() {
                return Ok(invalid_subagent_arguments_outcome(
                    call.name().as_str(),
                    InvalidSubagentToolArguments::new(
                        "agent_ids must contain at least one child agent id",
                    ),
                ));
            }
            let output = self
                .manager
                .cancel(&input.agent_ids)
                .await
                .map_err(infrastructure_error)?;

            succeeded_json_output(
                CANCEL_SUBAGENTS_TOOL_NAME,
                &WaitSubagentsToolOutput::from(output),
            )
        })
    }
}

enum SubagentWaitOutcome {
    Completed(WaitSubagentsOutput),
    YieldedForSteer(WaitSubagentsOutput),
    Cancelled(Vec<super::SubagentStatusView>),
}

async fn wait_with_guard_and_steer(
    manager: &SubagentManager,
    agent_ids: Option<&[SubagentId]>,
    mode: WaitMode,
    timeout: Option<Duration>,
    context: &ToolExecutionContext,
) -> Result<SubagentWaitOutcome, ToolExecutionError> {
    let _wait_guard = manager
        .owner_wait_tracker()
        .map(|tracker| ExternalWaitGuard::enter(&tracker));
    let steer_token = context.steer_notify();
    let wait = async {
        match agent_ids {
            Some(ids) => manager.wait(ids, mode, timeout).await,
            None => manager.wait_default(mode, timeout).await,
        }
    };
    tokio::select! {
        biased;
        () = context.cancellation_token().cancelled() => {
            let snapshot = snapshot_subagents(manager, agent_ids).await;
            Ok(SubagentWaitOutcome::Cancelled(snapshot))
        }
        () = wait_for_steer(steer_token), if steer_token.is_some() => {
            let snapshot = snapshot_subagents(manager, agent_ids).await;
            manager.acknowledge_waited_statuses(&snapshot).await;
            Ok(SubagentWaitOutcome::YieldedForSteer(
                WaitSubagentsOutput::with_steer_yield(snapshot),
            ))
        }
        result = wait => result
            .map(SubagentWaitOutcome::Completed)
            .map_err(infrastructure_error),
    }
}

async fn snapshot_subagents(
    manager: &SubagentManager,
    agent_ids: Option<&[SubagentId]>,
) -> Vec<super::SubagentStatusView> {
    match agent_ids {
        Some(ids) => manager.status_for(ids).await,
        None => manager.status_for_default().await,
    }
}

async fn wait_for_steer(steer_token: Option<&CancellationToken>) {
    match steer_token {
        Some(token) => token.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

fn input_from_call<T>(call: &PendingToolCall) -> Result<T, InvalidSubagentToolArguments>
where
    T: DeserializeOwned,
{
    call.arguments()
        .deserialize_as()
        .map_err(|error| InvalidSubagentToolArguments::new(format!("invalid tool input: {error}")))
}

fn task_spec_from_input(
    input: SpawnSubagentTaskInput,
    default_max_model_turns: u32,
) -> Result<SubagentTaskSpec, InvalidSubagentToolArguments> {
    let SpawnSubagentTaskInput {
        task,
        name,
        role,
        working_dir,
        write_scope,
        reasoning_effort,
    } = input;
    let reasoning_effort = reasoning_effort
        .map(|value| merry_llm::ReasoningEffort::new(&value))
        .transpose()
        .map_err(|error| InvalidSubagentToolArguments::new(error.to_string()))?;

    let mut task = SubagentTaskSpec::new(task, default_max_model_turns)
        .map_err(InvalidSubagentToolArguments::from)?
        .with_max_model_turns_explicit(false)
        .with_display_name(name)
        .with_role(role)
        .map_err(InvalidSubagentToolArguments::from)?;
    if let Some(write_scope) = write_scope {
        task = task
            .with_write_scope(write_scope)
            .map_err(InvalidSubagentToolArguments::from)?;
    }
    if let Some(working_dir) = working_dir {
        task = task
            .with_working_dir(Some(working_dir))
            .map_err(InvalidSubagentToolArguments::from)?;
    }
    Ok(task.with_reasoning_effort(reasoning_effort))
}

fn succeeded_json_output<T>(tool_name: &str, output: &T) -> ToolExecutionResult
where
    T: Serialize,
{
    let content = serde_json::to_string(output).map_err(|error| {
        ToolExecutionError::infrastructure(format!(
            "failed to serialize {tool_name} output: {error}"
        ))
    })?;
    Ok(ToolExecutionOutcome::succeeded_json(content))
}

fn spawn_json_output(output: &SpawnSubagentsToolOutput) -> ToolExecutionResult {
    let content = serde_json::to_string(output).map_err(|error| {
        ToolExecutionError::infrastructure(format!(
            "failed to serialize {SPAWN_SUBAGENTS_TOOL_NAME} output: {error}"
        ))
    })?;

    if output.spawned.is_empty() && !output.rejected.is_empty() {
        return Ok(ToolExecutionOutcome::failed_json(
            content,
            ErrorInfo::new(
                SUBAGENT_SPAWN_REJECTED_CODE,
                "all requested child agents were rejected",
            )
            .expect("static subagent diagnostic code is valid"),
        ));
    }

    Ok(ToolExecutionOutcome::succeeded_json(content))
}

fn infrastructure_error(error: impl std::fmt::Display) -> ToolExecutionError {
    ToolExecutionError::infrastructure(error.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InvalidSubagentToolArguments {
    message: String,
}

impl InvalidSubagentToolArguments {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: sanitize_diagnostic_message(message.into()),
        }
    }

    fn message(&self) -> &str {
        &self.message
    }
}

impl From<SubagentError> for InvalidSubagentToolArguments {
    fn from(error: SubagentError) -> Self {
        Self::new(error.to_string())
    }
}

const SUBAGENT_INVALID_ARGUMENTS_CODE: &str = "subagent_invalid_arguments";
const SUBAGENT_SPAWN_REJECTED_CODE: &str = "subagent_spawn_rejected";

fn invalid_subagent_arguments_outcome(
    tool_name: &str,
    error: InvalidSubagentToolArguments,
) -> ToolExecutionOutcome {
    let payload = serde_json::json!({
        "ok": false,
        "tool": tool_name,
        "error": {
            "code": SUBAGENT_INVALID_ARGUMENTS_CODE,
            "message": error.message(),
        },
        "recovery": {
            "input_contract": "Provide arguments matching the subagent tool input schema.",
            "scope_contract": "Paths must be normalized workspace-relative paths.",
        }
    });

    ToolExecutionOutcome::failed_json(
        payload.to_string(),
        ErrorInfo::new(SUBAGENT_INVALID_ARGUMENTS_CODE, error.message())
            .expect("static subagent diagnostic code is valid"),
    )
}

#[cfg(test)]
mod tests;
