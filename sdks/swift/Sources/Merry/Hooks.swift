import Foundation
internal import MerryFFI

/// Lifecycle boundary where a Merry hook can intercept execution.
public enum HookPoint: String, Sendable, Equatable, Hashable, Codable {
    case beforeModelStep = "before_model_step"
    case afterModelStep = "after_model_step"
    case beforeToolCall = "before_tool_call"
    case afterToolCall = "after_tool_call"
}

/// Filter selecting which tool calls trigger a tool-level hook point.
public enum ToolHookFilter: Sendable, Equatable, Hashable {
    case none
    case all
    case only([String])

    internal func toFFI() -> MerryFFI.ToolHookFilterRecord {
        switch self {
        case .none:
            return .none
        case .all:
            return .all
        case let .only(tools):
            return .only(tools: tools)
        }
    }
}

/// Pairs a [`ToolHookFilter`] with its async handler so filter and handler stay coupled.
public struct ToolHookRule<Context: Sendable, Decision: Sendable>: Sendable {
    public let filter: ToolHookFilter
    public let handler: @Sendable (Context) async throws -> Decision

    public init(
        filter: ToolHookFilter = .all,
        handler: @escaping @Sendable (Context) async throws -> Decision
    ) {
        self.filter = filter
        self.handler = handler
    }

    /// Triggers for every tool call.
    public static func all(
        _ handler: @escaping @Sendable (Context) async throws -> Decision
    ) -> Self {
        Self(filter: .all, handler: handler)
    }

    /// Triggers only for the named tools.
    public static func only(
        _ tools: String...,
        handler: @escaping @Sendable (Context) async throws -> Decision
    ) -> Self {
        Self(filter: .only(tools), handler: handler)
    }

    /// Triggers only for the named tools.
    public static func only(
        _ tools: [String],
        handler: @escaping @Sendable (Context) async throws -> Decision
    ) -> Self {
        Self(filter: .only(tools), handler: handler)
    }
}

/// Read-only context supplied to a `before_model_step` hook.
public struct BeforeModelStepContext: Sendable, Equatable, Hashable, Codable {
    public let sessionID: String
    public let modelTurn: Int
    public let maxModelTurns: Int
    public let sessionUsage: SessionUsage?
    public let generationConfig: GenerationConfig

    private enum CodingKeys: String, CodingKey {
        case sessionID = "session_id"
        case modelTurn = "model_turn"
        case maxModelTurns = "max_model_turns"
        case sessionUsage = "session_usage"
        case generationConfig = "generation_config"
    }

    public init(from decoder: any Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.sessionID = try container.decode(String.self, forKey: .sessionID)
        self.modelTurn = try container.decode(Int.self, forKey: .modelTurn)
        // Rust uses `usize::MAX` when a session turn budget has no finite turn cap,
        // which exceeds signed `Int.max` on 64-bit Apple platforms.
        let rawMaxTurns = try container.decode(UInt64.self, forKey: .maxModelTurns)
        self.maxModelTurns = Int(clamping: rawMaxTurns)
        self.sessionUsage = try container.decodeIfPresent(SessionUsage.self, forKey: .sessionUsage)
        self.generationConfig = try container.decode(
            GenerationConfig.self,
            forKey: .generationConfig
        )
    }
}

/// Decision returned by a `before_model_step` hook.
public enum BeforeModelDecision: Sendable, Equatable, Hashable {
    case `continue`(
        generationOverride: GenerationConfig? = nil,
        dynamicSteeringNote: String? = nil,
        forceCompact: Bool = false,
        ephemeralBlocks: [PromptBlock] = [],
        compactionUserContext: String? = nil
    )
    case stopTurn(reason: String, finalOutput: String? = nil)
}

/// Read-only context supplied to an `after_model_step` hook.
public struct AfterModelStepContext: Sendable, Equatable, Hashable, Codable {
    public let sessionID: String
    public let modelTurn: Int
    public let maxModelTurns: Int
    public let assistantText: String?
    public let pendingToolNames: [String]
    public let isFinalTurn: Bool
    public let sessionUsage: SessionUsage?

    private enum CodingKeys: String, CodingKey {
        case sessionID = "session_id"
        case modelTurn = "model_turn"
        case maxModelTurns = "max_model_turns"
        case assistantText = "assistant_text"
        case pendingToolNames = "pending_tool_names"
        case isFinalTurn = "is_final_turn"
        case sessionUsage = "session_usage"
    }

    public init(from decoder: any Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.sessionID = try container.decode(String.self, forKey: .sessionID)
        self.modelTurn = try container.decode(Int.self, forKey: .modelTurn)
        let rawMaxTurns = try container.decode(UInt64.self, forKey: .maxModelTurns)
        self.maxModelTurns = Int(clamping: rawMaxTurns)
        self.assistantText = try container.decodeIfPresent(String.self, forKey: .assistantText)
        self.pendingToolNames = try container.decode([String].self, forKey: .pendingToolNames)
        self.isFinalTurn = try container.decode(Bool.self, forKey: .isFinalTurn)
        self.sessionUsage = try container.decodeIfPresent(SessionUsage.self, forKey: .sessionUsage)
    }
}

/// Decision returned by an `after_model_step` hook.
public enum AfterModelDecision: Sendable, Equatable, Hashable {
    case accept
    case continueWithInput(text: String)
    case stopTurn(reason: String, finalOutput: String? = nil)
}

/// Read-only context supplied to a `before_tool_call` hook.
public struct BeforeToolCallContext: Sendable, Equatable, Hashable, Codable {
    public let sessionID: String
    public let modelTurn: Int
    public let callID: String
    public let toolName: String
    public let arguments: JSONObject
    public let isBridgeTool: Bool

    private enum CodingKeys: String, CodingKey {
        case sessionID = "session_id"
        case modelTurn = "model_turn"
        case callID = "call_id"
        case toolName = "tool_name"
        case arguments
        case isBridgeTool = "is_bridge_tool"
    }
}

/// Decision returned by a `before_tool_call` hook.
public enum BeforeToolDecision: Sendable, Equatable, Hashable {
    case allow
    case modifyInput(arguments: JSONObject)
    case deny(message: String)
    case shortCircuit(output: ToolOutput)
    case stopTurn(reason: String, finalOutput: String? = nil)
}

/// Read-only context supplied to an `after_tool_call` hook.
public struct AfterToolCallContext: Sendable, Equatable, Hashable, Codable {
    public let sessionID: String
    public let modelTurn: Int
    public let callID: String
    public let toolName: String
    public let arguments: JSONObject
    public let status: ToolCallResultStatus
    public let output: ToolOutput
    public let diagnostic: EventDiagnostic?
    public let isBridgeTool: Bool

    private enum CodingKeys: String, CodingKey {
        case sessionID = "session_id"
        case modelTurn = "model_turn"
        case callID = "call_id"
        case toolName = "tool_name"
        case arguments
        case status
        case output
        case diagnostic
        case isBridgeTool = "is_bridge_tool"
    }
}

/// Decision returned by an `after_tool_call` hook.
public enum AfterToolDecision: Sendable, Equatable, Hashable {
    case `continue`
    case modifyOutput(output: ToolOutput)
    case stopTurn(reason: String, finalOutput: String? = nil)
}

/// Typed hook request delivered from Rust when subscribed.
public enum HookRequest: Sendable, Equatable, Hashable, Decodable {
    case beforeModelStep(BeforeModelStepContext)
    case afterModelStep(AfterModelStepContext)
    case beforeToolCall(BeforeToolCallContext)
    case afterToolCall(AfterToolCallContext)

    private enum PointKey: String, CodingKey {
        case point
    }

    public init(from decoder: any Decoder) throws {
        let container = try decoder.container(keyedBy: PointKey.self)
        let point = try container.decode(HookPoint.self, forKey: .point)
        switch point {
        case .beforeModelStep:
            self = .beforeModelStep(try BeforeModelStepContext(from: decoder))
        case .afterModelStep:
            self = .afterModelStep(try AfterModelStepContext(from: decoder))
        case .beforeToolCall:
            self = .beforeToolCall(try BeforeToolCallContext(from: decoder))
        case .afterToolCall:
            self = .afterToolCall(try AfterToolCallContext(from: decoder))
        }
    }

    public var point: HookPoint {
        switch self {
        case .beforeModelStep: return .beforeModelStep
        case .afterModelStep: return .afterModelStep
        case .beforeToolCall: return .beforeToolCall
        case .afterToolCall: return .afterToolCall
        }
    }
}

/// Pending host-bridged hook invocation awaiting a [`HookDecision`].
public struct HookInvocation: Sendable, Equatable, Hashable, Decodable {
    public let id: String
    public let request: HookRequest
}

/// Typed hook decision serialized back to Rust's `merry::HookDecision`.
public enum HookDecision: Sendable, Equatable, Hashable, Encodable {
    case beforeModelStep(BeforeModelDecision)
    case afterModelStep(AfterModelDecision)
    case beforeToolCall(BeforeToolDecision)
    case afterToolCall(AfterToolDecision)

    private enum CodingKeys: String, CodingKey {
        case point
        case action
        case generationOverride = "generation_override"
        case dynamicSteeringNote = "dynamic_steering_note"
        case forceCompact = "force_compact"
        case ephemeralBlocks = "ephemeral_blocks"
        case compactionUserContext = "compaction_user_context"
        case reason
        case finalOutput = "final_output"
        case text
        case arguments
        case message
        case output
    }

    public func encode(to encoder: any Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case let .beforeModelStep(decision):
            try container.encode(HookPoint.beforeModelStep, forKey: .point)
            switch decision {
            case let .continue(
                generationOverride,
                dynamicSteeringNote,
                forceCompact,
                ephemeralBlocks,
                compactionUserContext
            ):
                try container.encode("continue", forKey: .action)
                try container.encode(generationOverride, forKey: .generationOverride)
                try container.encode(dynamicSteeringNote, forKey: .dynamicSteeringNote)
                try container.encode(forceCompact, forKey: .forceCompact)
                try container.encode(ephemeralBlocks, forKey: .ephemeralBlocks)
                try container.encode(compactionUserContext, forKey: .compactionUserContext)
            case let .stopTurn(reason, finalOutput):
                try container.encode("stop_turn", forKey: .action)
                try container.encode(reason, forKey: .reason)
                try container.encode(finalOutput, forKey: .finalOutput)
            }
        case let .afterModelStep(decision):
            try container.encode(HookPoint.afterModelStep, forKey: .point)
            switch decision {
            case .accept:
                try container.encode("accept", forKey: .action)
            case let .continueWithInput(text):
                try container.encode("continue_with_input", forKey: .action)
                try container.encode(text, forKey: .text)
            case let .stopTurn(reason, finalOutput):
                try container.encode("stop_turn", forKey: .action)
                try container.encode(reason, forKey: .reason)
                try container.encode(finalOutput, forKey: .finalOutput)
            }
        case let .beforeToolCall(decision):
            try container.encode(HookPoint.beforeToolCall, forKey: .point)
            switch decision {
            case .allow:
                try container.encode("allow", forKey: .action)
            case let .modifyInput(arguments):
                try container.encode("modify_input", forKey: .action)
                try container.encode(arguments, forKey: .arguments)
            case let .deny(message):
                try container.encode("deny", forKey: .action)
                try container.encode(message, forKey: .message)
            case let .shortCircuit(output):
                try container.encode("short_circuit", forKey: .action)
                try container.encode(output, forKey: .output)
            case let .stopTurn(reason, finalOutput):
                try container.encode("stop_turn", forKey: .action)
                try container.encode(reason, forKey: .reason)
                try container.encode(finalOutput, forKey: .finalOutput)
            }
        case let .afterToolCall(decision):
            try container.encode(HookPoint.afterToolCall, forKey: .point)
            switch decision {
            case .continue:
                try container.encode("continue", forKey: .action)
            case let .modifyOutput(output):
                try container.encode("modify_output", forKey: .action)
                try container.encode(output, forKey: .output)
            case let .stopTurn(reason, finalOutput):
                try container.encode("stop_turn", forKey: .action)
                try container.encode(reason, forKey: .reason)
                try container.encode(finalOutput, forKey: .finalOutput)
            }
        }
    }

    /// Serializes this decision into the JSON payload expected by Rust.
    public func toWireJSON() throws -> String {
        try encodeWireJSON(self)
    }
}

/// Declarative collection of async lifecycle hooks registered on an [`Agent`].
///
/// Unsubscribed hook points add zero FFI traffic because Rust only pauses for
/// points explicitly declared in the subscription record.
///
/// ```swift
/// let hooks = Hooks(
///     beforeModelStep: { ctx in .continue() },
///     beforeToolCall: .only("delete_file") { _ in
///         .deny(message: "Read-only mode")
///     }
/// )
/// ```
public struct Hooks: Sendable {
    public typealias BeforeModelHandler =
        @Sendable (BeforeModelStepContext) async throws -> BeforeModelDecision
    public typealias AfterModelHandler =
        @Sendable (AfterModelStepContext) async throws -> AfterModelDecision
    public typealias BeforeToolRule = ToolHookRule<BeforeToolCallContext, BeforeToolDecision>
    public typealias AfterToolRule = ToolHookRule<AfterToolCallContext, AfterToolDecision>

    public var beforeModelStep: BeforeModelHandler?
    public var afterModelStep: AfterModelHandler?
    public var beforeToolCall: BeforeToolRule?
    public var afterToolCall: AfterToolRule?

    public init(
        beforeModelStep: BeforeModelHandler? = nil,
        afterModelStep: AfterModelHandler? = nil,
        beforeToolCall: BeforeToolRule? = nil,
        afterToolCall: AfterToolRule? = nil
    ) {
        self.beforeModelStep = beforeModelStep
        self.afterModelStep = afterModelStep
        self.beforeToolCall = beforeToolCall
        self.afterToolCall = afterToolCall
    }

    /// Returns whether no hook handlers are installed.
    public var isEmpty: Bool {
        beforeModelStep == nil
            && afterModelStep == nil
            && beforeToolCall == nil
            && afterToolCall == nil
    }

    internal var subscriptions: MerryFFI.HookSubscriptionsRecord {
        MerryFFI.HookSubscriptionsRecord(
            beforeModelStep: beforeModelStep != nil,
            afterModelStep: afterModelStep != nil,
            beforeToolCall: beforeToolCall?.filter.toFFI() ?? .none,
            afterToolCall: afterToolCall?.filter.toFFI() ?? .none
        )
    }

    internal func evaluate(_ invocation: HookInvocation) async throws -> HookDecision {
        switch invocation.request {
        case let .beforeModelStep(context):
            guard let handler = beforeModelStep else {
                return .beforeModelStep(.continue())
            }
            return .beforeModelStep(try await handler(context))
        case let .afterModelStep(context):
            guard let handler = afterModelStep else {
                return .afterModelStep(.accept)
            }
            return .afterModelStep(try await handler(context))
        case let .beforeToolCall(context):
            guard let rule = beforeToolCall else {
                return .beforeToolCall(.allow)
            }
            return .beforeToolCall(try await rule.handler(context))
        case let .afterToolCall(context):
            guard let rule = afterToolCall else {
                return .afterToolCall(.continue)
            }
            return .afterToolCall(try await rule.handler(context))
        }
    }
}
