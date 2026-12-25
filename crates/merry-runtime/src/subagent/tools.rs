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
    slot_pool::{LentTreeSlotPermit, TreeSlotYieldGuard},
};
use crate::{
    RegisteredTool, ToolActionKind, ToolExecutionContext, ToolExecutionError, ToolExecutionOutcome,
    ToolExecutionResult, ToolExecutor, ToolExecutorFuture,
    runtime::{ExternalWaitGuard, ExternalWaitTracker},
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

enum SubagentToolFailure {
    InvalidArgs(InvalidSubagentToolArguments),
    Exec(ToolExecutionError),
}

impl From<InvalidSubagentToolArguments> for SubagentToolFailure {
    fn from(error: InvalidSubagentToolArguments) -> Self {
        Self::InvalidArgs(error)
    }
}

impl From<ToolExecutionError> for SubagentToolFailure {
    fn from(error: ToolExecutionError) -> Self {
        Self::Exec(error)
    }
}

fn map_tool_failure(
    tool_name: &str,
    result: Result<ToolExecutionOutcome, SubagentToolFailure>,
) -> ToolExecutionResult {
    match result {
        Ok(outcome) => Ok(outcome),
        Err(SubagentToolFailure::InvalidArgs(error)) => {
            Ok(invalid_subagent_arguments_outcome(tool_name, error))
        }
        Err(SubagentToolFailure::Exec(error)) => Err(error),
    }
}

macro_rules! define_subagent_tool_executor {
    ($name:ident, $handler:ident) => {
        #[derive(Clone)]
        struct $name(SubagentManager);

        impl $name {
            #[must_use]
            fn new(manager: SubagentManager) -> Self {
                Self(manager)
            }
        }

        impl ToolExecutor for $name {
            fn execute<'a>(
                &'a self,
                call: PendingToolCall,
                context: ToolExecutionContext,
            ) -> ToolExecutorFuture<'a> {
                Box::pin(async move {
                    let tool_name = call.name().as_str().to_owned();
                    map_tool_failure(&tool_name, $handler(&self.0, &call, context).await)
                })
            }
        }
    };
}

define_subagent_tool_executor!(SpawnSubagentsExecutor, execute_spawn);
define_subagent_tool_executor!(SendSubagentMessageExecutor, execute_send_message);
define_subagent_tool_executor!(WaitSubagentsExecutor, execute_wait);
define_subagent_tool_executor!(CancelSubagentsExecutor, execute_cancel);

async fn execute_spawn(
    manager: &SubagentManager,
    call: &PendingToolCall,
    context: ToolExecutionContext,
) -> Result<ToolExecutionOutcome, SubagentToolFailure> {
    let input = input_from_call::<SpawnSubagentsInput>(call)?;
    let wait_mode = input.wait.unwrap_or(SpawnWaitMode::None);
    let foreground_budget = manager.foreground_wait_budget();
    let mut tasks = input
        .tasks
        .into_iter()
        .map(task_spec_from_input)
        .collect::<Result<Vec<_>, _>>()?;
    if context.is_plan_mode_read_only() {
        for task in &mut tasks {
            if !manager.is_read_only_role(task.role()) {
                let content = serde_json::json!({
                    "error": "plan_mode_read_only",
                    "tool": call.name().as_str(),
                    "message": "Plan Mode is active: write-capable subagents are blocked. Delegate only with a read-only `role` (for example `explore`), or exit Plan Mode first.",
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
            *task = task.clone().with_writable(false);
        }
    }
    if context.cancellation_token().is_cancelled() {
        return Err(ToolExecutionError::Cancelled.into());
    }
    let wait_target_mode = match wait_mode {
        SpawnWaitMode::None => None,
        SpawnWaitMode::All => Some(WaitMode::All),
        SpawnWaitMode::Any => Some(WaitMode::Any),
    };
    let wait_tracker = manager.owner_wait_tracker();
    let (mut parent_yield_guard, lent_permit) =
        match (wait_target_mode.is_some(), manager.owner_slot_controller()) {
            (true, Some(ctrl)) => {
                let (guard, permit) = ctrl.begin_yield_or_lend();
                (Some(guard), permit)
            }
            _ => (None, None),
        };
    let (mut output, unused_lent_permit) = match manager
        .spawn_with_lent_permit(tasks, None, manager.session_token().clone(), lent_permit)
        .await
        .map_err(infrastructure_error)
    {
        Ok(res) => res,
        Err(err) => {
            finish_parent_yield(
                parent_yield_guard.take(),
                None,
                false,
                &context,
                wait_tracker.as_ref(),
            )
            .await?;
            return Err(err.into());
        }
    };

    if let Some(mode) = wait_target_mode
        && !output.spawned.is_empty()
    {
        drop(unused_lent_permit);
        let spawned_ids = output
            .spawned
            .iter()
            .map(|view| view.agent_id.clone())
            .collect::<Vec<_>>();
        let wait_outcome = match wait_with_guard_and_steer(
            manager,
            Some(&spawned_ids),
            mode,
            Some(foreground_budget),
            &context,
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(err) => {
                finish_parent_yield(
                    parent_yield_guard.take(),
                    None,
                    false,
                    &context,
                    wait_tracker.as_ref(),
                )
                .await?;
                return Err(err.into());
            }
        };
        let (wait_result, handoff_reason, was_cancelled) = match wait_outcome {
            SubagentWaitOutcome::Completed(wait_output) => {
                let reason = (wait_output.timed_out && !wait_output.terminal)
                    .then_some("foreground_budget_elapsed");
                (wait_output, reason, false)
            }
            SubagentWaitOutcome::YieldedForSteer(wait_output) => {
                (wait_output, Some("yielded_for_steer"), false)
            }
            SubagentWaitOutcome::Cancelled(snapshot) => (
                WaitSubagentsOutput::with_wait_state(snapshot, false, true),
                Some("parent_turn_interrupted"),
                true,
            ),
        };
        finish_parent_yield(
            parent_yield_guard.take(),
            None,
            was_cancelled,
            &context,
            wait_tracker.as_ref(),
        )
        .await?;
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
    } else {
        finish_parent_yield(
            parent_yield_guard.take(),
            unused_lent_permit,
            false,
            &context,
            wait_tracker.as_ref(),
        )
        .await?;
    }

    let tool_output = SpawnSubagentsToolOutput::from(output);
    let content = serialize_json_output(SPAWN_SUBAGENTS_TOOL_NAME, &tool_output)?;
    if tool_output.spawned.is_empty() && !tool_output.rejected.is_empty() {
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

async fn execute_send_message(
    manager: &SubagentManager,
    call: &PendingToolCall,
    context: ToolExecutionContext,
) -> Result<ToolExecutionOutcome, SubagentToolFailure> {
    let input = input_from_call::<SendSubagentMessageInput>(call)?;
    if input.message.trim().is_empty() {
        return Err(InvalidSubagentToolArguments::new("message must not be blank").into());
    }
    if context.cancellation_token().is_cancelled() {
        return Err(ToolExecutionError::Cancelled.into());
    }

    let options = SendSubagentMessageOptions {
        delivery: input.delivery.unwrap_or(SubagentMessageDelivery::Steer),
        extra_model_turns: None,
    };
    let wait_requested = input.wait.unwrap_or(false);
    let wait_tracker = manager.owner_wait_tracker();
    let (mut parent_yield_guard, lent_permit) =
        match (wait_requested, manager.owner_slot_controller()) {
            (true, Some(ctrl)) => {
                let (guard, permit) = ctrl.begin_yield_or_lend();
                (Some(guard), permit)
            }
            _ => (None, None),
        };
    let (mut output, unused_lent_permit) = match manager
        .send_message_with_options_and_lent_permit(
            &input.agent_id,
            input.message,
            options,
            lent_permit,
        )
        .await
        .map_err(infrastructure_error)
    {
        Ok(res) => res,
        Err(err) => {
            finish_parent_yield(
                parent_yield_guard.take(),
                None,
                false,
                &context,
                wait_tracker.as_ref(),
            )
            .await?;
            return Err(err.into());
        }
    };

    if wait_requested
        && matches!(
            output.outcome,
            SendSubagentMessageOutcome::Accepted | SendSubagentMessageOutcome::Woken
        )
    {
        drop(unused_lent_permit);
        let ids = [input.agent_id.clone()];
        let timeout = manager.foreground_wait_budget();
        let wait_outcome = match wait_with_guard_and_steer(
            manager,
            Some(&ids),
            WaitMode::All,
            Some(timeout),
            &context,
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(err) => {
                finish_parent_yield(
                    parent_yield_guard.take(),
                    None,
                    false,
                    &context,
                    wait_tracker.as_ref(),
                )
                .await?;
                return Err(err.into());
            }
        };
        let (wait_result, was_cancelled) = match wait_outcome {
            SubagentWaitOutcome::Completed(wait_output)
            | SubagentWaitOutcome::YieldedForSteer(wait_output) => (wait_output, false),
            SubagentWaitOutcome::Cancelled(snapshot) => (
                WaitSubagentsOutput::with_wait_state(snapshot, false, true),
                true,
            ),
        };
        finish_parent_yield(
            parent_yield_guard.take(),
            None,
            was_cancelled,
            &context,
            wait_tracker.as_ref(),
        )
        .await?;
        if let Some(first) = wait_result.agents.first() {
            output.status = Some(first.status.clone());
        }
        output.wait_result = Some(wait_result);
    } else {
        finish_parent_yield(
            parent_yield_guard.take(),
            unused_lent_permit,
            false,
            &context,
            wait_tracker.as_ref(),
        )
        .await?;
    }

    Ok(succeeded_json_output(
        SEND_SUBAGENT_MESSAGE_TOOL_NAME,
        &SendSubagentMessageToolOutput::from(output),
    )?)
}

async fn execute_wait(
    manager: &SubagentManager,
    call: &PendingToolCall,
    context: ToolExecutionContext,
) -> Result<ToolExecutionOutcome, SubagentToolFailure> {
    let input = input_from_call::<WaitSubagentsInput>(call)?;
    if input.agent_ids.as_ref().is_some_and(Vec::is_empty) {
        return Err(InvalidSubagentToolArguments::new(
            "agent_ids must contain at least one child agent id",
        )
        .into());
    }
    if input.include_settled == Some(true) {
        if context.cancellation_token().is_cancelled() {
            return Err(ToolExecutionError::Cancelled.into());
        }
        let mut agents = manager.snapshot_tree().await;
        if let Some(selected) = input.agent_ids.as_deref() {
            agents.retain(|agent| selected.contains(&agent.agent_id));
        }
        let terminal = agents
            .iter()
            .all(super::SubagentStatusView::is_tree_terminal);
        let output = WaitSubagentsOutput::with_wait_state(agents, terminal, false);
        return Ok(succeeded_json_output(
            WAIT_SUBAGENTS_TOOL_NAME,
            &WaitSubagentsToolOutput::from(output),
        )?);
    }
    let timeout = input.timeout_secs.map(Duration::from_secs);
    let mode = input.mode.unwrap_or(WaitMode::All);
    let output = match wait_with_guard_and_steer(
        manager,
        input.agent_ids.as_deref(),
        mode,
        timeout,
        &context,
    )
    .await?
    {
        SubagentWaitOutcome::Completed(output) | SubagentWaitOutcome::YieldedForSteer(output) => {
            output
        }
        SubagentWaitOutcome::Cancelled(_) => return Err(ToolExecutionError::Cancelled.into()),
    };

    Ok(succeeded_json_output(
        WAIT_SUBAGENTS_TOOL_NAME,
        &WaitSubagentsToolOutput::from(output),
    )?)
}

async fn execute_cancel(
    manager: &SubagentManager,
    call: &PendingToolCall,
    _context: ToolExecutionContext,
) -> Result<ToolExecutionOutcome, SubagentToolFailure> {
    let input = input_from_call::<CancelSubagentsInput>(call)?;
    if input.agent_ids.is_empty() {
        return Err(InvalidSubagentToolArguments::new(
            "agent_ids must contain at least one child agent id",
        )
        .into());
    }
    let output = manager
        .cancel(&input.agent_ids)
        .await
        .map_err(infrastructure_error)?;

    Ok(succeeded_json_output(
        CANCEL_SUBAGENTS_TOOL_NAME,
        &WaitSubagentsToolOutput::from(output),
    )?)
}

async fn finish_parent_yield(
    guard: Option<TreeSlotYieldGuard>,
    unused_lent: Option<LentTreeSlotPermit>,
    was_cancelled: bool,
    context: &ToolExecutionContext,
    wait_tracker: Option<&Arc<ExternalWaitTracker>>,
) -> Result<(), ToolExecutionError> {
    let Some(guard) = guard else {
        drop(unused_lent);
        return Ok(());
    };
    if was_cancelled || context.cancellation_token().is_cancelled() {
        drop(unused_lent);
        guard.finish_without_reacquire();
        return Ok(());
    }
    if let Some(lent) = unused_lent {
        guard.restore_lent_permit(lent);
        return Ok(());
    }
    if !guard
        .finish_and_reacquire(context.cancellation_token(), wait_tracker)
        .await
    {
        return Err(ToolExecutionError::Cancelled);
    }
    Ok(())
}

pub(super) enum SubagentWaitOutcome {
    Completed(WaitSubagentsOutput),
    YieldedForSteer(WaitSubagentsOutput),
    Cancelled(Vec<super::SubagentStatusView>),
}

pub(super) async fn wait_with_guard_and_steer(
    manager: &SubagentManager,
    agent_ids: Option<&[SubagentId]>,
    mode: WaitMode,
    timeout: Option<Duration>,
    context: &ToolExecutionContext,
) -> Result<SubagentWaitOutcome, ToolExecutionError> {
    let wait_tracker = manager.owner_wait_tracker();
    let _wait_guard = wait_tracker.as_ref().map(ExternalWaitGuard::enter);
    let slot_yield = manager
        .owner_slot_controller()
        .map(|ctrl| ctrl.begin_yield());
    let steer_token = context.steer_notify();
    let wait = async {
        match agent_ids {
            Some(ids) => manager.wait(ids, mode, timeout).await,
            None => manager.wait_default(mode, timeout).await,
        }
    };
    let outcome = tokio::select! {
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
    };
    match outcome {
        Ok(SubagentWaitOutcome::Cancelled(snapshot)) => {
            if let Some(guard) = slot_yield {
                guard.finish_without_reacquire();
            }
            Ok(SubagentWaitOutcome::Cancelled(snapshot))
        }
        Ok(other) => {
            if let Some(guard) = slot_yield
                && !guard
                    .finish_and_reacquire(context.cancellation_token(), wait_tracker.as_ref())
                    .await
            {
                let snapshot = snapshot_subagents(manager, agent_ids).await;
                return Ok(SubagentWaitOutcome::Cancelled(snapshot));
            }
            Ok(other)
        }
        Err(err) => {
            if let Some(guard) = slot_yield {
                if context.cancellation_token().is_cancelled() {
                    guard.finish_without_reacquire();
                } else if !guard
                    .finish_and_reacquire(context.cancellation_token(), wait_tracker.as_ref())
                    .await
                {
                    return Err(ToolExecutionError::Cancelled);
                }
            }
            Err(err)
        }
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
) -> Result<SubagentTaskSpec, InvalidSubagentToolArguments> {
    let SpawnSubagentTaskInput {
        task,
        name,
        role,
        working_dir,
        reasoning_effort,
    } = input;
    let reasoning_effort = reasoning_effort
        .map(|value| merry_llm::ReasoningEffort::new(&value))
        .transpose()
        .map_err(|error| InvalidSubagentToolArguments::new(error.to_string()))?;

    let mut task = SubagentTaskSpec::new(task, None)
        .map_err(InvalidSubagentToolArguments::from)?
        .with_display_name(name)
        .with_role(role)
        .map_err(InvalidSubagentToolArguments::from)?;
    if let Some(working_dir) = working_dir {
        task = task
            .with_working_dir(Some(working_dir))
            .map_err(InvalidSubagentToolArguments::from)?;
    }
    Ok(task.with_reasoning_effort(reasoning_effort))
}

fn serialize_json_output<T: Serialize>(
    tool_name: &str,
    output: &T,
) -> Result<String, ToolExecutionError> {
    serde_json::to_string(output).map_err(|error| {
        ToolExecutionError::infrastructure(format!(
            "failed to serialize {tool_name} output: {error}"
        ))
    })
}

fn succeeded_json_output<T: Serialize>(tool_name: &str, output: &T) -> ToolExecutionResult {
    Ok(ToolExecutionOutcome::succeeded_json(serialize_json_output(
        tool_name, output,
    )?))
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
