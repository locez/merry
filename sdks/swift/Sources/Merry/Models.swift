import Foundation
internal import MerryFFI

/// Pointer from a runtime event back to the journal position that produced it.
public struct EventSource: Sendable, Equatable, Hashable, Codable {
    public let sessionID: String
    public let sequence: UInt64

    public init(sessionID: String, sequence: UInt64) {
        self.sessionID = sessionID
        self.sequence = sequence
    }

    private enum CodingKeys: String, CodingKey {
        case sessionID = "session_id"
        case sequence
    }
}

/// Serializable runtime diagnostic carried by events and terminal run results.
public struct EventDiagnostic: Sendable, Equatable, Hashable, Codable {
    public let code: String
    public let message: String

    public init(code: String, message: String) {
        self.code = code
        self.message = message
    }
}

/// Token usage reported by a model provider for one response.
public struct ModelUsage: Sendable, Equatable, Hashable, Codable {
    public let inputTokens: UInt64
    public let cachedInputTokens: UInt64?
    public let cacheCreationInputTokens: UInt64?
    public let outputTokens: UInt64
    public let reasoningOutputTokens: UInt64?
    public let totalTokens: UInt64

    public init(
        inputTokens: UInt64,
        cachedInputTokens: UInt64? = nil,
        cacheCreationInputTokens: UInt64? = nil,
        outputTokens: UInt64,
        reasoningOutputTokens: UInt64? = nil,
        totalTokens: UInt64
    ) {
        self.inputTokens = inputTokens
        self.cachedInputTokens = cachedInputTokens
        self.cacheCreationInputTokens = cacheCreationInputTokens
        self.outputTokens = outputTokens
        self.reasoningOutputTokens = reasoningOutputTokens
        self.totalTokens = totalTokens
    }

    private enum CodingKeys: String, CodingKey {
        case inputTokens = "input_tokens"
        case cachedInputTokens = "cached_input_tokens"
        case cacheCreationInputTokens = "cache_creation_input_tokens"
        case outputTokens = "output_tokens"
        case reasoningOutputTokens = "reasoning_output_tokens"
        case totalTokens = "total_tokens"
    }
}

/// Source used to resolve a model's context window.
public enum ContextWindowSource: String, Sendable, Equatable, Hashable, Codable {
    case explicitConfig = "explicit_config"
    case providerCapabilities = "provider_capabilities"
    case bundledCatalog = "bundled_catalog"
    case fallback
}

/// Context window snapshot used by the most recent model request.
public struct UsageContextWindow: Sendable, Equatable, Hashable, Codable {
    public let resolvedModelWindowTokens: UInt64
    public let effectiveWindowTokens: UInt64
    public let source: ContextWindowSource

    private enum CodingKeys: String, CodingKey {
        case resolvedModelWindowTokens = "resolved_model_window_tokens"
        case effectiveWindowTokens = "effective_window_tokens"
        case source
    }
}

/// Compaction budget snapshot used by the most recent model request.
public struct CompactionUsageWindow: Sendable, Equatable, Hashable, Codable {
    public let autoCompactionEnabled: Bool
    public let dynamicBodyEstimatedTokens: UInt64
    public let bodyBudgetTokens: UInt64
    public let compactAtTokens: UInt64

    private enum CodingKeys: String, CodingKey {
        case autoCompactionEnabled = "auto_compaction_enabled"
        case dynamicBodyEstimatedTokens = "dynamic_body_estimated_tokens"
        case bodyBudgetTokens = "body_budget_tokens"
        case compactAtTokens = "compact_at_tokens"
    }
}

/// Runtime-owned usage snapshot for one session.
public struct SessionUsage: Sendable, Equatable, Hashable, Codable {
    public let total: ModelUsage
    public let last: ModelUsage
    public let context: UsageContextWindow?
    public let compaction: CompactionUsageWindow?
    public let subagentTotal: ModelUsage?

    private enum CodingKeys: String, CodingKey {
        case total
        case last
        case context
        case compaction
        case subagentTotal = "subagent_total"
    }
}

/// Source of the token count in a [`ModelOutputRate`] observation.
public enum OutputTokenSource: String, Sendable, Equatable, Hashable, Codable {
    case estimated
    case providerUsage = "provider_usage"
}

/// Limitations of the client-observed receive window.
public enum OutputTimingQuality: String, Sendable, Equatable, Hashable, Codable {
    case receiveWindow = "receive_window"
    case partialOutput = "partial_output"
    case consumerLimited = "consumer_limited"
}

/// One output-rate observation with separate token and timing provenance.
public struct ModelOutputRate: Sendable, Equatable, Hashable, Codable {
    public let outputTokens: UInt64
    public let elapsedNanos: UInt64
    public let tokenSource: OutputTokenSource
    public let timingQuality: OutputTimingQuality

    private enum CodingKeys: String, CodingKey {
        case outputTokens = "output_tokens"
        case elapsedNanos = "elapsed_nanos"
        case tokenSource = "token_source"
        case timingQuality = "timing_quality"
    }

    /// Observed client receive throughput in tokens per second, or `nil` for zero duration.
    public var tokensPerSecond: Double? {
        guard elapsedNanos > 0 else { return nil }
        return Double(outputTokens) / (Double(elapsedNanos) / 1_000_000_000.0)
    }

    /// Whether token estimation or limited timing requires approximate presentation.
    public var isEstimated: Bool {
        tokenSource == .estimated || timingQuality != .receiveWindow
    }
}

/// Output pipe carrying a live `tool_call_output_delta` chunk.
public enum ToolOutputStream: String, Sendable, Equatable, Hashable, Codable {
    case stdout
    case stderr
}

/// Provider-neutral tool output payload (UTF-8 text or serialized JSON).
public enum ToolOutput: Sendable, Equatable, Hashable, Codable {
    case text(String)
    case json(String)

    private enum CodingKeys: String, CodingKey {
        case kind
        case text
        case json
    }

    public init(from decoder: any Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let kind = try container.decode(String.self, forKey: .kind)
        switch kind {
        case "text":
            self = .text(try container.decode(String.self, forKey: .text))
        case "json":
            self = .json(try container.decode(String.self, forKey: .json))
        default:
            throw DecodingError.dataCorruptedError(
                forKey: .kind,
                in: container,
                debugDescription: "Unknown ToolOutput kind: \(kind)"
            )
        }
    }

    public func encode(to encoder: any Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case let .text(text):
            try container.encode("text", forKey: .kind)
            try container.encode(text, forKey: .text)
        case let .json(json):
            try container.encode("json", forKey: .kind)
            try container.encode(json, forKey: .json)
        }
    }

    /// Borrows the underlying text or JSON string payload.
    public var rawString: String {
        switch self {
        case let .text(text): return text
        case let .json(json): return json
        }
    }
}

/// Provider-neutral pending tool call emitted inside runtime events.
public struct RuntimeToolCall: Sendable, Equatable, Hashable, Codable {
    public let id: String
    public let name: String
    public let arguments: JSONObject
}

/// Ordered pending tool calls emitted inside `tool_call_batch_started`.
public struct RuntimeToolCallBatch: Sendable, Equatable, Hashable, Codable {
    public let id: String
    public let calls: [RuntimeToolCall]
}

/// Result status for a resolved tool call.
public enum ToolCallResultStatus: String, Sendable, Equatable, Hashable, Codable {
    case succeeded
    case failed
}

/// Durable result record emitted inside `tool_call_finished`.
public struct RuntimeToolResult: Sendable, Equatable, Hashable, Codable {
    public let callID: String
    public let status: ToolCallResultStatus
    public let diagnostic: EventDiagnostic?

    private enum CodingKeys: String, CodingKey {
        case callID = "call_id"
        case status
        case diagnostic
    }
}

/// Compact lifecycle status for managed subagents.
public enum SubagentStatus: String, Sendable, Equatable, Hashable, Codable {
    case queued
    case running
    case completed
    case failed
    case cancelled
    case blocked
}

/// Session-scoped lifecycle state of Plan Mode.
public enum PlanModeState: String, Sendable, Equatable, Hashable, Codable {
    case inactive
    case pending
    case active
    case exitPending = "exit_pending"
}

/// Lifecycle status of one Markdown plan document inside a session.
public enum PlanDocumentStatus: String, Sendable, Equatable, Hashable, Codable {
    case draft
    case awaitingApproval = "awaiting_approval"
    case approved
    case abandoned
}

/// Bounded metadata for one Markdown plan document.
public struct PlanDocumentSummary: Sendable, Equatable, Hashable, Codable {
    public let id: String
    public let title: String
    public let fileName: String
    public let workspacePath: String?
    public let status: PlanDocumentStatus
    public let revision: UInt32
    public let createdAtMs: UInt64
    public let updatedAtMs: UInt64

    public init(
        id: String,
        title: String,
        fileName: String,
        workspacePath: String? = nil,
        status: PlanDocumentStatus,
        revision: UInt32,
        createdAtMs: UInt64,
        updatedAtMs: UInt64
    ) {
        self.id = id
        self.title = title
        self.fileName = fileName
        self.workspacePath = workspacePath
        self.status = status
        self.revision = revision
        self.createdAtMs = createdAtMs
        self.updatedAtMs = updatedAtMs
    }

    private enum CodingKeys: String, CodingKey {
        case id
        case title
        case fileName = "file_name"
        case workspacePath = "workspace_path"
        case status
        case revision
        case createdAtMs = "created_at_ms"
        case updatedAtMs = "updated_at_ms"
    }
}

/// Complete Markdown plan document combining durable metadata and content.
public struct PlanDocument: Sendable, Equatable, Hashable, Codable {
    public let summary: PlanDocumentSummary
    public let content: String
}

/// User decision submitted from a Plan review boundary.
public enum PlanReviewDecision: Sendable, Equatable, Hashable, Codable {
    case approved(note: String?, handoff: Bool = false)
    case changesRequested(feedback: String)
    case abandoned

    private enum CodingKeys: String, CodingKey {
        case type
        case note
        case handoff
        case feedback
    }

    public init(from decoder: any Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let type = try container.decode(String.self, forKey: .type)
        switch type {
        case "approved":
            self = .approved(
                note: try container.decodeIfPresent(String.self, forKey: .note),
                handoff: try container.decodeIfPresent(Bool.self, forKey: .handoff) ?? false
            )
        case "changes_requested":
            self = .changesRequested(feedback: try container.decode(String.self, forKey: .feedback))
        case "abandoned":
            self = .abandoned
        default:
            throw DecodingError.dataCorruptedError(
                forKey: .type,
                in: container,
                debugDescription: "Unknown PlanReviewDecision type: \(type)"
            )
        }
    }

    public func encode(to encoder: any Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case let .approved(note, handoff):
            try container.encode("approved", forKey: .type)
            try container.encodeIfPresent(note, forKey: .note)
            if handoff {
                try container.encode(true, forKey: .handoff)
            }
        case let .changesRequested(feedback):
            try container.encode("changes_requested", forKey: .type)
            try container.encode(feedback, forKey: .feedback)
        case .abandoned:
            try container.encode("abandoned", forKey: .type)
        }
    }
}

/// Progress status of one session execution checklist item.
public enum TodoStatus: String, Sendable, Equatable, Hashable, Codable {
    case pending
    case inProgress = "in_progress"
    case completed
    case cancelled
}

/// One model-authored execution checklist item.
public struct TodoItem: Sendable, Equatable, Hashable, Codable {
    public let id: String
    public let content: String
    public let status: TodoStatus
}

/// Public agent run driver state.
public enum AgentRunState: String, Sendable, Equatable, Hashable, Codable {
    case waitingForInput = "waiting_for_input"
    case runningModel = "running_model"
    case runningTool = "running_tool"
    case interrupting
    case closed
}

/// Queued interactive input item returned by `send(_:)`.
public struct InteractiveInputItem: Sendable, Equatable, Hashable {
    public let id: UInt64
    public let text: String

    internal init(ffi: MerryFFI.InteractiveInputItemInfo) {
        self.id = ffi.id
        self.text = ffi.text
    }
}

/// Positioned entry in an interactive input queue snapshot or event.
public struct QueuedInput: Sendable, Equatable, Hashable, Codable {
    public let id: UInt64
    public let text: String
    public let position: Int

    internal init(ffi: MerryFFI.QueuedInputInfo) {
        self.id = ffi.id
        self.text = ffi.text
        self.position = Int(clamping: ffi.position)
    }
}

/// Snapshot of an interactive session's pending input queue.
public struct InteractiveInputSnapshot: Sendable, Equatable, Hashable, Codable {
    public let items: [QueuedInput]
    public let paused: Bool

    internal init(ffi: MerryFFI.InteractiveInputSnapshotInfo) {
        self.items = ffi.items.map(QueuedInput.init(ffi:))
        self.paused = ffi.paused
    }
}

/// Summary returned after context compaction writes a checkpoint.
public struct CompactionOutcome: Sendable, Equatable, Hashable {
    public let checkpointID: String
    public let coveredModelTurnCount: Int
    public let coveredHistoryItemCount: Int
    public let retainedHistoryItemCount: Int

    internal init(ffi: MerryFFI.CompactionOutcomeInfo) {
        self.checkpointID = ffi.checkpointId
        self.coveredModelTurnCount = Int(clamping: ffi.coveredModelTurnCount)
        self.coveredHistoryItemCount = Int(clamping: ffi.coveredHistoryItemCount)
        self.retainedHistoryItemCount = Int(clamping: ffi.retainedHistoryItemCount)
    }
}

/// Outcome returned after submitting a host-executed tool invocation batch.
public enum ToolSubmission: Sendable, Equatable, Hashable {
    case accepted
    case rejectedAndRecorded

    internal init(ffi: MerryFFI.ToolSubmissionStatus) {
        switch ffi {
        case .accepted: self = .accepted
        case .rejectedAndRecorded: self = .rejectedAndRecorded
        }
    }
}

/// Transport strategy for structured final output.
public enum StructuredOutputMode: String, Sendable, Equatable, Hashable, Codable {
    case auto = "auto"
    case tool = "tool"
    case nativeSchema = "native_schema"
    case jsonObject = "json_object"

    func toFFI() -> MerryFFI.StructuredOutputModeKind {
        switch self {
        case .auto: return .auto
        case .tool: return .tool
        case .nativeSchema: return .nativeSchema
        case .jsonObject: return .jsonObject
        }
    }
}

/// Explicit transport, strictness, and fence options for structured final output.
public struct StructuredOutputOptions: Sendable, Equatable, Hashable, Codable {
    public let mode: StructuredOutputMode
    public let strict: Bool
    public let lenientFence: Bool

    public init(
        mode: StructuredOutputMode = .tool,
        strict: Bool = true,
        lenientFence: Bool = false
    ) {
        self.mode = mode
        self.strict = strict
        self.lenientFence = lenientFence
    }

    private enum CodingKeys: String, CodingKey {
        case mode
        case strict
        case lenientFence = "lenient_fence"
    }

    func toFFI() -> MerryFFI.StructuredOutputOptionsRecord {
        MerryFFI.StructuredOutputOptionsRecord(
            mode: mode.toFFI(),
            strict: strict,
            lenientFence: lenientFence
        )
    }
}

/// Structured terminal output recorded through a final-output contract.
public struct FinalOutputRecord: Sendable, Equatable, Hashable, Codable {
    public let callID: String?
    public let json: String

    private enum CodingKeys: String, CodingKey {
        case callID = "call_id"
        case json
    }

    /// Decodes the recorded final output JSON into a typed `Decodable` value.
    public func decode<T: Decodable>(_ type: T.Type = T.self) throws -> T {
        try decodeWireJSON(type, from: json)
    }
}

/// Reason why a run stopped in a blocked state.
public enum BlockedReason: Sendable, Equatable, Hashable, Codable {
    case maxModelTurnsReached(maxModelTurns: Int)
    case stepCompletedWithPendingToolCall(pendingCount: Int)
    case stepEndedWithoutTerminalEvent
    case finalOutputToolNotCalled
    case bridgeToolCallRequested(callID: String, toolName: String)
    case activeTimeout(timeoutSecs: UInt64, elapsedWallSecs: UInt64)
    case waitTimeout(wallTimeoutSecs: UInt64)
    case tokenBudgetExceeded(usedTokens: UInt64, maxTotalTokens: UInt64)
    case interrupted(reason: String)
    case unknown(kind: String)

    private enum CodingKeys: String, CodingKey {
        case kind
        case maxModelTurns = "max_model_turns"
        case pendingCount = "pending_count"
        case callID = "call_id"
        case toolName = "tool_name"
        case timeoutSecs = "timeout_secs"
        case elapsedWallSecs = "elapsed_wall_secs"
        case wallTimeoutSecs = "wall_timeout_secs"
        case usedTokens = "used_tokens"
        case maxTotalTokens = "max_total_tokens"
        case reason
    }

    public init(from decoder: any Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let kind = try container.decode(String.self, forKey: .kind)
        switch kind {
        case "max_model_turns_reached":
            self = .maxModelTurnsReached(
                maxModelTurns: try container.decode(Int.self, forKey: .maxModelTurns)
            )
        case "step_completed_with_pending_tool_call":
            self = .stepCompletedWithPendingToolCall(
                pendingCount: try container.decode(Int.self, forKey: .pendingCount)
            )
        case "step_ended_without_terminal_event":
            self = .stepEndedWithoutTerminalEvent
        case "final_output_tool_not_called":
            self = .finalOutputToolNotCalled
        case "bridge_tool_call_requested":
            self = .bridgeToolCallRequested(
                callID: try container.decode(String.self, forKey: .callID),
                toolName: try container.decode(String.self, forKey: .toolName)
            )
        case "active_timeout":
            self = .activeTimeout(
                timeoutSecs: try container.decode(UInt64.self, forKey: .timeoutSecs),
                elapsedWallSecs: try container.decode(UInt64.self, forKey: .elapsedWallSecs)
            )
        case "wait_timeout":
            self = .waitTimeout(
                wallTimeoutSecs: try container.decode(UInt64.self, forKey: .wallTimeoutSecs)
            )
        case "token_budget_exceeded":
            self = .tokenBudgetExceeded(
                usedTokens: try container.decode(UInt64.self, forKey: .usedTokens),
                maxTotalTokens: try container.decode(UInt64.self, forKey: .maxTotalTokens)
            )
        case "interrupted":
            self = .interrupted(
                reason: try container.decode(String.self, forKey: .reason)
            )
        default:
            self = .unknown(kind: kind)
        }
    }

    public func encode(to encoder: any Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case let .maxModelTurnsReached(maxModelTurns):
            try container.encode("max_model_turns_reached", forKey: .kind)
            try container.encode(maxModelTurns, forKey: .maxModelTurns)
        case let .stepCompletedWithPendingToolCall(pendingCount):
            try container.encode("step_completed_with_pending_tool_call", forKey: .kind)
            try container.encode(pendingCount, forKey: .pendingCount)
        case .stepEndedWithoutTerminalEvent:
            try container.encode("step_ended_without_terminal_event", forKey: .kind)
        case .finalOutputToolNotCalled:
            try container.encode("final_output_tool_not_called", forKey: .kind)
        case let .bridgeToolCallRequested(callID, toolName):
            try container.encode("bridge_tool_call_requested", forKey: .kind)
            try container.encode(callID, forKey: .callID)
            try container.encode(toolName, forKey: .toolName)
        case let .activeTimeout(timeoutSecs, elapsedWallSecs):
            try container.encode("active_timeout", forKey: .kind)
            try container.encode(timeoutSecs, forKey: .timeoutSecs)
            try container.encode(elapsedWallSecs, forKey: .elapsedWallSecs)
        case let .waitTimeout(wallTimeoutSecs):
            try container.encode("wait_timeout", forKey: .kind)
            try container.encode(wallTimeoutSecs, forKey: .wallTimeoutSecs)
        case let .tokenBudgetExceeded(usedTokens, maxTotalTokens):
            try container.encode("token_budget_exceeded", forKey: .kind)
            try container.encode(usedTokens, forKey: .usedTokens)
            try container.encode(maxTotalTokens, forKey: .maxTotalTokens)
        case let .interrupted(reason):
            try container.encode("interrupted", forKey: .kind)
            try container.encode(reason, forKey: .reason)
        case let .unknown(kind):
            try container.encode(kind, forKey: .kind)
        }
    }
}

/// Terminal status of an agent run.
public enum RunStatus: Sendable, Equatable, Hashable, Codable {
    case completed
    case failed(diagnostic: EventDiagnostic)
    case cancelled(diagnostic: EventDiagnostic)
    case blocked(reason: BlockedReason)
    case stoppedByHook(hookPoint: HookPoint, reason: String)

    private enum CodingKeys: String, CodingKey {
        case kind
        case diagnostic
        case reason
        case hookPoint = "hook_point"
    }

    public init(from decoder: any Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let kind = try container.decode(String.self, forKey: .kind)
        switch kind {
        case "completed":
            self = .completed
        case "failed":
            self = .failed(diagnostic: try container.decode(EventDiagnostic.self, forKey: .diagnostic))
        case "cancelled":
            self = .cancelled(
                diagnostic: try container.decode(EventDiagnostic.self, forKey: .diagnostic)
            )
        case "blocked":
            self = .blocked(reason: try container.decode(BlockedReason.self, forKey: .reason))
        case "stopped_by_hook":
            self = .stoppedByHook(
                hookPoint: try container.decode(HookPoint.self, forKey: .hookPoint),
                reason: try container.decode(String.self, forKey: .reason)
            )
        default:
            throw DecodingError.dataCorruptedError(
                forKey: .kind,
                in: container,
                debugDescription: "Unknown RunStatus kind: \(kind)"
            )
        }
    }

    public func encode(to encoder: any Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .completed:
            try container.encode("completed", forKey: .kind)
        case let .failed(diagnostic):
            try container.encode("failed", forKey: .kind)
            try container.encode(diagnostic, forKey: .diagnostic)
        case let .cancelled(diagnostic):
            try container.encode("cancelled", forKey: .kind)
            try container.encode(diagnostic, forKey: .diagnostic)
        case let .blocked(reason):
            try container.encode("blocked", forKey: .kind)
            try container.encode(reason, forKey: .reason)
        case let .stoppedByHook(hookPoint, reason):
            try container.encode("stopped_by_hook", forKey: .kind)
            try container.encode(hookPoint, forKey: .hookPoint)
            try container.encode(reason, forKey: .reason)
        }
    }
}

/// Durable terminal result returned when a single-task run finishes or is cancelled.
public struct RunResult: Sendable, Equatable, Codable {
    public let status: RunStatus
    public let events: [RuntimeEvent]
    public let modelTurnsRun: Int
    public let finalOutput: String?
    public let finalOutputJSON: FinalOutputRecord?
    public let sessionUsage: SessionUsage?

    private enum CodingKeys: String, CodingKey {
        case status
        case events
        case modelTurnsRun = "model_turns_run"
        case finalOutput = "final_output"
        case finalOutputJSON = "final_output_json"
        case sessionUsage = "session_usage"
    }
}
