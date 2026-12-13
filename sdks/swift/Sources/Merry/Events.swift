import Foundation

/// Provider-neutral SDK runtime event emitted during a run or interactive session.
///
/// Unrecognized future event types decode cleanly into `.unknown(type:rawJSON:)`
/// so newer Rust runtimes remain forward-compatible with older Swift clients.
public enum RuntimeEvent: Sendable, Equatable, Codable {
    case sessionStarted(source: EventSource)
    case stepStarted(source: EventSource)
    case stepCompleted(source: EventSource)
    case compactionStarted(source: EventSource)
    case compactionCompleted(
        checkpointID: String,
        coveredHistoryItemCount: Int,
        source: EventSource
    )
    case usageUpdated(usage: SessionUsage, source: EventSource)
    case modelOutputRateUpdated(rate: ModelOutputRate?, source: EventSource)
    case assistantMessage(text: String, source: EventSource)
    case assistantMessageDelta(delta: String, source: EventSource)
    case reasoningDelta(delta: String, source: EventSource)
    case toolCallStarted(call: RuntimeToolCall, source: EventSource)
    case toolCallBatchStarted(batch: RuntimeToolCallBatch, source: EventSource)
    case toolCallFinished(result: RuntimeToolResult, output: ToolOutput?, source: EventSource)
    case toolCallOutputDelta(
        callID: String,
        stream: ToolOutputStream,
        delta: String,
        source: EventSource
    )
    case finalOutputRecorded(callID: String?, json: String, source: EventSource)
    case modelRetryAttemptStarted(attempt: Int, maxAttempts: Int, source: EventSource)
    case modelRetryScheduled(
        attempt: Int,
        nextAttempt: Int,
        maxAttempts: Int,
        delayMs: UInt64,
        errorKind: String,
        source: EventSource
    )
    case modelRetryExhausted(
        attemptsRun: Int,
        maxAttempts: Int,
        errorKind: String,
        source: EventSource
    )
    case skillUsed(
        skillName: String,
        skillMdPath: String,
        toolCallID: String,
        source: EventSource
    )
    case subagentSpawned(
        agentID: String,
        taskID: String,
        taskAnchor: String,
        displayName: String?,
        role: String?,
        source: EventSource
    )
    case subagentStarted(agentID: String, taskID: String, source: EventSource)
    case subagentStatusChanged(
        agentID: String,
        taskID: String,
        status: SubagentStatus,
        source: EventSource
    )
    case subagentCompleted(
        agentID: String,
        taskID: String,
        summary: String,
        outputPaths: [String],
        changedPaths: [String],
        usage: ModelUsage?,
        source: EventSource
    )
    case subagentFailed(
        agentID: String,
        taskID: String,
        diagnostic: EventDiagnostic,
        source: EventSource
    )
    case subagentCancelled(
        agentID: String,
        taskID: String,
        diagnostic: EventDiagnostic,
        source: EventSource
    )
    case planModeChanged(mode: PlanModeState, source: EventSource)
    case planSaved(plan: PlanDocument, source: EventSource)
    case planApprovalRequested(plan: PlanDocument, source: EventSource)
    case planReviewed(planID: String, decision: PlanReviewDecision, source: EventSource)
    case todoListUpdated(items: [TodoItem], source: EventSource)
    case runFailed(diagnostic: EventDiagnostic, source: EventSource)
    case runCancelled(diagnostic: EventDiagnostic, source: EventSource)
    case interactiveRunStateChanged(state: InteractiveRunState)
    case queuedInputAccepted(inputs: [QueuedInput])
    case queuedInputsChanged(inputs: InteractiveInputSnapshot)
    case closed
    case unknown(type: String, rawJSON: String)

    /// Returns whether this event is a live progress delta excluded from durable run results.
    public var isTransient: Bool {
        switch self {
        case .modelOutputRateUpdated, .assistantMessageDelta, .reasoningDelta, .toolCallOutputDelta:
            return true
        default:
            return false
        }
    }

    private enum CodingKeys: String, CodingKey {
        case type
        case source
        case checkpointID = "checkpoint_id"
        case coveredHistoryItemCount = "covered_history_item_count"
        case usage
        case rate
        case text
        case delta
        case call
        case batch
        case result
        case output
        case callID = "call_id"
        case stream
        case json
        case attempt
        case nextAttempt = "next_attempt"
        case maxAttempts = "max_attempts"
        case attemptsRun = "attempts_run"
        case delayMs = "delay_ms"
        case errorKind = "error_kind"
        case skillName = "skill_name"
        case skillMdPath = "skill_md_path"
        case toolCallID = "tool_call_id"
        case agentID = "agent_id"
        case taskID = "task_id"
        case taskAnchor = "task_anchor"
        case displayName = "display_name"
        case role
        case status
        case summary
        case outputPaths = "output_paths"
        case changedPaths = "changed_paths"
        case diagnostic
        case mode
        case plan
        case planID = "plan_id"
        case decision
        case items
        case state
        case inputs
    }

    public init(from decoder: any Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let type = try container.decode(String.self, forKey: .type)
        switch type {
        case "session_started":
            self = .sessionStarted(source: try container.decode(EventSource.self, forKey: .source))
        case "step_started":
            self = .stepStarted(source: try container.decode(EventSource.self, forKey: .source))
        case "step_completed":
            self = .stepCompleted(source: try container.decode(EventSource.self, forKey: .source))
        case "compaction_started":
            self = .compactionStarted(
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "compaction_completed":
            self = .compactionCompleted(
                checkpointID: try container.decode(String.self, forKey: .checkpointID),
                coveredHistoryItemCount: try container.decode(
                    Int.self,
                    forKey: .coveredHistoryItemCount
                ),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "usage_updated":
            self = .usageUpdated(
                usage: try container.decode(SessionUsage.self, forKey: .usage),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "model_output_rate_updated":
            self = .modelOutputRateUpdated(
                rate: try container.decodeIfPresent(ModelOutputRate.self, forKey: .rate),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "assistant_message":
            self = .assistantMessage(
                text: try container.decode(String.self, forKey: .text),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "assistant_message_delta":
            self = .assistantMessageDelta(
                delta: try container.decode(String.self, forKey: .delta),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "reasoning_delta":
            self = .reasoningDelta(
                delta: try container.decode(String.self, forKey: .delta),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "tool_call_started":
            self = .toolCallStarted(
                call: try container.decode(RuntimeToolCall.self, forKey: .call),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "tool_call_batch_started":
            self = .toolCallBatchStarted(
                batch: try container.decode(RuntimeToolCallBatch.self, forKey: .batch),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "tool_call_finished":
            self = .toolCallFinished(
                result: try container.decode(RuntimeToolResult.self, forKey: .result),
                output: try container.decodeIfPresent(ToolOutput.self, forKey: .output),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "tool_call_output_delta":
            self = .toolCallOutputDelta(
                callID: try container.decode(String.self, forKey: .callID),
                stream: try container.decode(ToolOutputStream.self, forKey: .stream),
                delta: try container.decode(String.self, forKey: .delta),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "final_output_recorded":
            self = .finalOutputRecorded(
                callID: try container.decodeIfPresent(String.self, forKey: .callID),
                json: try container.decode(String.self, forKey: .json),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "model_retry_attempt_started":
            self = .modelRetryAttemptStarted(
                attempt: try container.decode(Int.self, forKey: .attempt),
                maxAttempts: try container.decode(Int.self, forKey: .maxAttempts),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "model_retry_scheduled":
            self = .modelRetryScheduled(
                attempt: try container.decode(Int.self, forKey: .attempt),
                nextAttempt: try container.decode(Int.self, forKey: .nextAttempt),
                maxAttempts: try container.decode(Int.self, forKey: .maxAttempts),
                delayMs: try container.decode(UInt64.self, forKey: .delayMs),
                errorKind: try container.decode(String.self, forKey: .errorKind),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "model_retry_exhausted":
            self = .modelRetryExhausted(
                attemptsRun: try container.decode(Int.self, forKey: .attemptsRun),
                maxAttempts: try container.decode(Int.self, forKey: .maxAttempts),
                errorKind: try container.decode(String.self, forKey: .errorKind),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "skill_used":
            self = .skillUsed(
                skillName: try container.decode(String.self, forKey: .skillName),
                skillMdPath: try container.decode(String.self, forKey: .skillMdPath),
                toolCallID: try container.decode(String.self, forKey: .toolCallID),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "subagent_spawned":
            self = .subagentSpawned(
                agentID: try container.decode(String.self, forKey: .agentID),
                taskID: try container.decode(String.self, forKey: .taskID),
                taskAnchor: try container.decode(String.self, forKey: .taskAnchor),
                displayName: try container.decodeIfPresent(String.self, forKey: .displayName),
                role: try container.decodeIfPresent(String.self, forKey: .role),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "subagent_started":
            self = .subagentStarted(
                agentID: try container.decode(String.self, forKey: .agentID),
                taskID: try container.decode(String.self, forKey: .taskID),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "subagent_status_changed":
            self = .subagentStatusChanged(
                agentID: try container.decode(String.self, forKey: .agentID),
                taskID: try container.decode(String.self, forKey: .taskID),
                status: try container.decode(SubagentStatus.self, forKey: .status),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "subagent_completed":
            self = .subagentCompleted(
                agentID: try container.decode(String.self, forKey: .agentID),
                taskID: try container.decode(String.self, forKey: .taskID),
                summary: try container.decode(String.self, forKey: .summary),
                outputPaths: try container.decode([String].self, forKey: .outputPaths),
                changedPaths: try container.decode([String].self, forKey: .changedPaths),
                usage: try container.decodeIfPresent(ModelUsage.self, forKey: .usage),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "subagent_failed":
            self = .subagentFailed(
                agentID: try container.decode(String.self, forKey: .agentID),
                taskID: try container.decode(String.self, forKey: .taskID),
                diagnostic: try container.decode(EventDiagnostic.self, forKey: .diagnostic),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "subagent_cancelled":
            self = .subagentCancelled(
                agentID: try container.decode(String.self, forKey: .agentID),
                taskID: try container.decode(String.self, forKey: .taskID),
                diagnostic: try container.decode(EventDiagnostic.self, forKey: .diagnostic),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "plan_mode_changed":
            self = .planModeChanged(
                mode: try container.decode(PlanModeState.self, forKey: .mode),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "plan_saved":
            self = .planSaved(
                plan: try container.decode(PlanDocument.self, forKey: .plan),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "plan_approval_requested":
            self = .planApprovalRequested(
                plan: try container.decode(PlanDocument.self, forKey: .plan),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "plan_reviewed":
            self = .planReviewed(
                planID: try container.decode(String.self, forKey: .planID),
                decision: try container.decode(PlanReviewDecision.self, forKey: .decision),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "todo_list_updated":
            self = .todoListUpdated(
                items: try container.decode([TodoItem].self, forKey: .items),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "run_failed":
            self = .runFailed(
                diagnostic: try container.decode(EventDiagnostic.self, forKey: .diagnostic),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "run_cancelled":
            self = .runCancelled(
                diagnostic: try container.decode(EventDiagnostic.self, forKey: .diagnostic),
                source: try container.decode(EventSource.self, forKey: .source)
            )
        case "interactive_run_state_changed":
            self = .interactiveRunStateChanged(
                state: try container.decode(InteractiveRunState.self, forKey: .state)
            )
        case "queued_input_accepted":
            self = .queuedInputAccepted(
                inputs: try container.decode([QueuedInput].self, forKey: .inputs)
            )
        case "queued_inputs_changed":
            self = .queuedInputsChanged(
                inputs: try container.decode(InteractiveInputSnapshot.self, forKey: .inputs)
            )
        case "closed":
            self = .closed
        default:
            let rawValue = try JSONValue(from: decoder)
            let rawJSON = (try? rawValue.toJSONString()) ?? "{}"
            self = .unknown(type: type, rawJSON: rawJSON)
        }
    }

    public func encode(to encoder: any Encoder) throws {
        if case let .unknown(type, rawJSON) = self {
            if let value = try? JSONValue.fromJSONString(rawJSON), case .object = value {
                try value.encode(to: encoder)
                return
            }
            var container = encoder.container(keyedBy: CodingKeys.self)
            try container.encode(type, forKey: .type)
            return
        }

        var container = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case let .sessionStarted(source):
            try container.encode("session_started", forKey: .type)
            try container.encode(source, forKey: .source)
        case let .stepStarted(source):
            try container.encode("step_started", forKey: .type)
            try container.encode(source, forKey: .source)
        case let .stepCompleted(source):
            try container.encode("step_completed", forKey: .type)
            try container.encode(source, forKey: .source)
        case let .compactionStarted(source):
            try container.encode("compaction_started", forKey: .type)
            try container.encode(source, forKey: .source)
        case let .compactionCompleted(checkpointID, coveredHistoryItemCount, source):
            try container.encode("compaction_completed", forKey: .type)
            try container.encode(checkpointID, forKey: .checkpointID)
            try container.encode(coveredHistoryItemCount, forKey: .coveredHistoryItemCount)
            try container.encode(source, forKey: .source)
        case let .usageUpdated(usage, source):
            try container.encode("usage_updated", forKey: .type)
            try container.encode(usage, forKey: .usage)
            try container.encode(source, forKey: .source)
        case let .modelOutputRateUpdated(rate, source):
            try container.encode("model_output_rate_updated", forKey: .type)
            try container.encode(rate, forKey: .rate)
            try container.encode(source, forKey: .source)
        case let .assistantMessage(text, source):
            try container.encode("assistant_message", forKey: .type)
            try container.encode(text, forKey: .text)
            try container.encode(source, forKey: .source)
        case let .assistantMessageDelta(delta, source):
            try container.encode("assistant_message_delta", forKey: .type)
            try container.encode(delta, forKey: .delta)
            try container.encode(source, forKey: .source)
        case let .reasoningDelta(delta, source):
            try container.encode("reasoning_delta", forKey: .type)
            try container.encode(delta, forKey: .delta)
            try container.encode(source, forKey: .source)
        case let .toolCallStarted(call, source):
            try container.encode("tool_call_started", forKey: .type)
            try container.encode(call, forKey: .call)
            try container.encode(source, forKey: .source)
        case let .toolCallBatchStarted(batch, source):
            try container.encode("tool_call_batch_started", forKey: .type)
            try container.encode(batch, forKey: .batch)
            try container.encode(source, forKey: .source)
        case let .toolCallFinished(result, output, source):
            try container.encode("tool_call_finished", forKey: .type)
            try container.encode(result, forKey: .result)
            try container.encode(output, forKey: .output)
            try container.encode(source, forKey: .source)
        case let .toolCallOutputDelta(callID, stream, delta, source):
            try container.encode("tool_call_output_delta", forKey: .type)
            try container.encode(callID, forKey: .callID)
            try container.encode(stream, forKey: .stream)
            try container.encode(delta, forKey: .delta)
            try container.encode(source, forKey: .source)
        case let .finalOutputRecorded(callID, json, source):
            try container.encode("final_output_recorded", forKey: .type)
            try container.encodeIfPresent(callID, forKey: .callID)
            try container.encode(json, forKey: .json)
            try container.encode(source, forKey: .source)
        case let .modelRetryAttemptStarted(attempt, maxAttempts, source):
            try container.encode("model_retry_attempt_started", forKey: .type)
            try container.encode(attempt, forKey: .attempt)
            try container.encode(maxAttempts, forKey: .maxAttempts)
            try container.encode(source, forKey: .source)
        case let .modelRetryScheduled(attempt, nextAttempt, maxAttempts, delayMs, errorKind, source):
            try container.encode("model_retry_scheduled", forKey: .type)
            try container.encode(attempt, forKey: .attempt)
            try container.encode(nextAttempt, forKey: .nextAttempt)
            try container.encode(maxAttempts, forKey: .maxAttempts)
            try container.encode(delayMs, forKey: .delayMs)
            try container.encode(errorKind, forKey: .errorKind)
            try container.encode(source, forKey: .source)
        case let .modelRetryExhausted(attemptsRun, maxAttempts, errorKind, source):
            try container.encode("model_retry_exhausted", forKey: .type)
            try container.encode(attemptsRun, forKey: .attemptsRun)
            try container.encode(maxAttempts, forKey: .maxAttempts)
            try container.encode(errorKind, forKey: .errorKind)
            try container.encode(source, forKey: .source)
        case let .skillUsed(skillName, skillMdPath, toolCallID, source):
            try container.encode("skill_used", forKey: .type)
            try container.encode(skillName, forKey: .skillName)
            try container.encode(skillMdPath, forKey: .skillMdPath)
            try container.encode(toolCallID, forKey: .toolCallID)
            try container.encode(source, forKey: .source)
        case let .subagentSpawned(agentID, taskID, taskAnchor, displayName, role, source):
            try container.encode("subagent_spawned", forKey: .type)
            try container.encode(agentID, forKey: .agentID)
            try container.encode(taskID, forKey: .taskID)
            try container.encode(taskAnchor, forKey: .taskAnchor)
            try container.encodeIfPresent(displayName, forKey: .displayName)
            try container.encodeIfPresent(role, forKey: .role)
            try container.encode(source, forKey: .source)
        case let .subagentStarted(agentID, taskID, source):
            try container.encode("subagent_started", forKey: .type)
            try container.encode(agentID, forKey: .agentID)
            try container.encode(taskID, forKey: .taskID)
            try container.encode(source, forKey: .source)
        case let .subagentStatusChanged(agentID, taskID, status, source):
            try container.encode("subagent_status_changed", forKey: .type)
            try container.encode(agentID, forKey: .agentID)
            try container.encode(taskID, forKey: .taskID)
            try container.encode(status, forKey: .status)
            try container.encode(source, forKey: .source)
        case let .subagentCompleted(
            agentID, taskID, summary, outputPaths, changedPaths, usage, source
        ):
            try container.encode("subagent_completed", forKey: .type)
            try container.encode(agentID, forKey: .agentID)
            try container.encode(taskID, forKey: .taskID)
            try container.encode(summary, forKey: .summary)
            try container.encode(outputPaths, forKey: .outputPaths)
            try container.encode(changedPaths, forKey: .changedPaths)
            try container.encodeIfPresent(usage, forKey: .usage)
            try container.encode(source, forKey: .source)
        case let .subagentFailed(agentID, taskID, diagnostic, source):
            try container.encode("subagent_failed", forKey: .type)
            try container.encode(agentID, forKey: .agentID)
            try container.encode(taskID, forKey: .taskID)
            try container.encode(diagnostic, forKey: .diagnostic)
            try container.encode(source, forKey: .source)
        case let .subagentCancelled(agentID, taskID, diagnostic, source):
            try container.encode("subagent_cancelled", forKey: .type)
            try container.encode(agentID, forKey: .agentID)
            try container.encode(taskID, forKey: .taskID)
            try container.encode(diagnostic, forKey: .diagnostic)
            try container.encode(source, forKey: .source)
        case let .planModeChanged(mode, source):
            try container.encode("plan_mode_changed", forKey: .type)
            try container.encode(mode, forKey: .mode)
            try container.encode(source, forKey: .source)
        case let .planSaved(plan, source):
            try container.encode("plan_saved", forKey: .type)
            try container.encode(plan, forKey: .plan)
            try container.encode(source, forKey: .source)
        case let .planApprovalRequested(plan, source):
            try container.encode("plan_approval_requested", forKey: .type)
            try container.encode(plan, forKey: .plan)
            try container.encode(source, forKey: .source)
        case let .planReviewed(planID, decision, source):
            try container.encode("plan_reviewed", forKey: .type)
            try container.encode(planID, forKey: .planID)
            try container.encode(decision, forKey: .decision)
            try container.encode(source, forKey: .source)
        case let .todoListUpdated(items, source):
            try container.encode("todo_list_updated", forKey: .type)
            try container.encode(items, forKey: .items)
            try container.encode(source, forKey: .source)
        case let .runFailed(diagnostic, source):
            try container.encode("run_failed", forKey: .type)
            try container.encode(diagnostic, forKey: .diagnostic)
            try container.encode(source, forKey: .source)
        case let .runCancelled(diagnostic, source):
            try container.encode("run_cancelled", forKey: .type)
            try container.encode(diagnostic, forKey: .diagnostic)
            try container.encode(source, forKey: .source)
        case let .interactiveRunStateChanged(state):
            try container.encode("interactive_run_state_changed", forKey: .type)
            try container.encode(state, forKey: .state)
        case let .queuedInputAccepted(inputs):
            try container.encode("queued_input_accepted", forKey: .type)
            try container.encode(inputs, forKey: .inputs)
        case let .queuedInputsChanged(inputs):
            try container.encode("queued_inputs_changed", forKey: .type)
            try container.encode(inputs, forKey: .inputs)
        case .closed:
            try container.encode("closed", forKey: .type)
        case .unknown:
            break
        }
    }
}
