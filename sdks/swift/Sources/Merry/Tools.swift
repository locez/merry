import Foundation
internal import MerryFFI

/// Content returned by a host-executed Swift tool.
public enum ToolContent: Sendable, Equatable, Hashable {
    case text(String)
    case json(String)

    /// Encodes an `Encodable` value into a `.json` tool content payload.
    public static func encodable<T: Encodable>(_ value: T) throws -> ToolContent {
        .json(try encodeWireJSON(value))
    }

    internal func toFFI() -> MerryFFI.ToolInvocationContentRecord {
        switch self {
        case let .text(text):
            return .text(text: text)
        case let .json(json):
            return .json(json: json)
        }
    }
}

/// Multimodal response returned by a host-executed Swift tool, pairing
/// [`ToolContent`] with optional model-visible media and session artifact references.
public struct ToolResponse: Sendable, Equatable, Hashable {
    public let content: ToolContent
    public let media: [MediaAttachment]
    public let artifacts: [MediaArtifactRef]

    public init(_ content: ToolContent, media: [MediaAttachment] = [], artifacts: [MediaArtifactRef] = []) {
        self.content = content; self.media = media; self.artifacts = artifacts
    }

    public static func text(_ text: String, media: [MediaAttachment] = [], artifacts: [MediaArtifactRef] = []) -> Self {
        Self(.text(text), media: media, artifacts: artifacts)
    }

    public static func json(_ json: String, media: [MediaAttachment] = [], artifacts: [MediaArtifactRef] = []) -> Self {
        Self(.json(json), media: media, artifacts: artifacts)
    }

    public static func encodable<T: Encodable>(
        _ value: T, media: [MediaAttachment] = [], artifacts: [MediaArtifactRef] = []
    ) throws -> Self {
        Self(try .encodable(value), media: media, artifacts: artifacts)
    }
}

/// Structured domain error that a host tool can throw to return a specific error code
/// and optional payload back to the model.
public struct ToolDomainError: Error, Sendable, Equatable, Hashable, LocalizedError {
    public let code: String
    public let message: String
    public let content: ToolContent?
    public let media: [MediaAttachment]
    public let artifacts: [MediaArtifactRef]

    public init(
        code: String, message: String, content: ToolContent? = nil,
        media: [MediaAttachment] = [], artifacts: [MediaArtifactRef] = []
    ) {
        self.code = code; self.message = message; self.content = content
        self.media = media; self.artifacts = artifacts
    }

    public var errorDescription: String? {
        "[\(code)] \(message)"
    }
}

/// One pending host-executed tool call requested by the model.
public struct ToolCall: Sendable, Equatable, Hashable {
    public let callID: String
    public let toolName: String
    public let argumentsJSON: String

    public init(callID: String, toolName: String, argumentsJSON: String) {
        self.callID = callID
        self.toolName = toolName
        self.argumentsJSON = argumentsJSON
    }

    internal init(ffi: MerryFFI.ToolInvocationItem) {
        self.callID = ffi.callId
        self.toolName = ffi.toolName
        self.argumentsJSON = ffi.argumentsJson
    }

    /// Decodes the raw arguments JSON into a dynamic [`JSONObject`].
    public func arguments() throws -> JSONObject {
        try decodeJSONObject(argumentsJSON)
    }

    /// Decodes the raw arguments JSON into a typed `Decodable` input struct.
    public func decodeArguments<T: Decodable>(_ type: T.Type = T.self) throws -> T {
        try decodeWireJSON(type, from: argumentsJSON)
    }
}

/// Ordered batch of pending host-executed tool calls produced by one model turn.
public struct ToolCallBatch: Sendable, Equatable, Hashable {
    public let batchID: String
    public let invocations: [ToolCall]

    public init(batchID: String, invocations: [ToolCall]) {
        self.batchID = batchID
        self.invocations = invocations
    }
}

/// Result of one host-executed tool call submitted back to Rust.
public enum ToolResult: Sendable, Equatable, Hashable {
    case succeeded(callID: String, content: ToolContent, media: [MediaAttachment] = [], artifacts: [MediaArtifactRef] = [])
    case failed(callID: String, content: ToolContent, errorCode: String, errorMessage: String, media: [MediaAttachment] = [], artifacts: [MediaArtifactRef] = [])

    internal func toFFI() -> MerryFFI.ToolInvocationResultItem {
        switch self {
        case let .succeeded(callID, content, media, artifacts):
            return .succeeded(callId: callID, content: content.toFFI(), media: media.map { $0.toFFI() }, artifacts: artifacts.map(\.artifactID))
        case let .failed(callID, content, errorCode, errorMessage, media, artifacts):
            return .failed(callId: callID, content: content.toFFI(), errorCode: errorCode, errorMessage: errorMessage, media: media.map { $0.toFFI() }, artifacts: artifacts.map(\.artifactID))
        }
    }
}

/// Idiomatic Swift protocol for host-executed Merry tools.
///
/// Pair `Input` with `@Schemable` (or a manual [`JSONSchema`] conformance) and
/// return `String`, [`ToolContent`], [`ToolOutput`], or any `Encodable & Sendable`
/// value directly from [`call(_:)`]:
///
/// ```swift
/// struct GetWeather: MerryTool {
///     let name = "get_weather"
///     let description = "Get current weather for a city."
///
///     @Schemable
///     struct Input {
///         @Guide("City name, e.g. Tokyo")
///         let city: String
///     }
///
///     func call(_ input: Input) async throws -> String {
///         "22°C in \(input.city)"
///     }
/// }
/// ```
public protocol MerryTool: Sendable {
    associatedtype Input: Schemable = EmptyInput
    associatedtype Output: Sendable

    /// Provider-portable tool name.
    var name: String { get }

    /// Human-readable description shown to the model.
    var description: String { get }

    /// Executes the tool for a validated typed `input`.
    func call(_ input: Input) async throws -> Output

    /// Converts `Output` into a [`ToolContent`] payload (synthesized automatically
    /// for `String`, [`ToolContent`], [`ToolOutput`], [`ToolResponse`], and any `Encodable` type).
    func encodeOutput(_ output: Output) throws -> ToolContent

    /// Converts `Output` into a [`ToolResponse`] carrying optional media and artifact refs.
    func encodeResponse(_ output: Output) throws -> ToolResponse
}

extension MerryTool {
    public func encodeResponse(_ output: Output) throws -> ToolResponse {
        ToolResponse(try encodeOutput(output))
    }
}

extension MerryTool where Output: Encodable {
    public func encodeOutput(_ output: Output) throws -> ToolContent {
        try .encodable(output)
    }
}

extension MerryTool where Output == String {
    public func encodeOutput(_ output: String) -> ToolContent {
        .text(output)
    }
}

extension MerryTool where Output == ToolContent {
    public func encodeOutput(_ output: ToolContent) -> ToolContent {
        output
    }
}

extension MerryTool where Output == ToolOutput {
    public func encodeOutput(_ output: ToolOutput) -> ToolContent {
        switch output {
        case let .text(text): return .text(text)
        case let .json(json): return .json(json)
        }
    }
}

extension MerryTool where Output == ToolResponse {
    public func encodeOutput(_ output: ToolResponse) -> ToolContent {
        output.content
    }

    public func encodeResponse(_ output: ToolResponse) -> ToolResponse {
        output
    }
}

/// Type-erased host-executed bridge tool definition and async handler.
public struct AnyTool: Sendable {
    public let name: String
    public let description: String
    public let inputSchemaJSON: String
    private let schemaValidationError: MerryError?
    private let handler: @Sendable (ToolCall) async throws -> ToolResponse

    /// Type-erases any [`MerryTool`] using its [`Schemable`] `Input.jsonSchema`.
    ///
    /// If `T.Input.jsonSchema` cannot be serialized to valid JSON (for example due to
    /// a non-finite floating-point bound), the error is preserved and raised when the
    /// tool is registered in [`ToolRegistry`] or [`AgentBuilder`] rather than silently
    /// substituting an empty schema.
    public init<T: MerryTool>(_ tool: T) {
        self.name = tool.name
        self.description = tool.description
        do {
            self.inputSchemaJSON = try T.Input.jsonSchema.toJSONString()
            self.schemaValidationError = nil
        } catch {
            self.inputSchemaJSON = ""
            self.schemaValidationError = MerryError.diagnostic(
                MerryErrorInfo(
                    code: "config.invalid_tool_schema",
                    domain: .config,
                    retryability: .userActionRequired,
                    message: "Failed to serialize JSON schema for tool '\(tool.name)': \(error)"
                )
            )
        }
        self.handler = { call in
            let input: T.Input
            do {
                input = try call.decodeArguments(T.Input.self)
            } catch {
                throw ToolDomainError(
                    code: "tool.invalid_arguments",
                    message: "Invalid arguments for tool '\(tool.name)': \(error)"
                )
            }
            let output = try await tool.call(input)
            return try tool.encodeResponse(output)
        }
    }

    private init(name: String, description: String, inputSchemaJSON: String, handler: @escaping @Sendable (ToolCall) async throws -> ToolResponse) {
        self.name = name; self.description = description; self.inputSchemaJSON = inputSchemaJSON
        self.schemaValidationError = nil; self.handler = handler
    }

    /// Creates a host tool using a type-safe [`JSONSchema`].
    public init(name: String, description: String, schema: JSONSchema = .object([]), execute: @escaping @Sendable (ToolCall) async throws -> ToolContent) throws {
        self.init(name: name, description: description, inputSchemaJSON: try schema.toJSONString(), handler: { ToolResponse(try await execute($0)) })
    }

    /// Creates a host tool using a raw JSON Schema string.
    public init(name: String, description: String, inputSchemaJSON: String, execute: @escaping @Sendable (ToolCall) async throws -> ToolContent) {
        self.init(name: name, description: description, inputSchemaJSON: inputSchemaJSON, handler: { ToolResponse(try await execute($0)) })
    }

    /// Creates a multimodal host tool returning [`ToolResponse`] using a [`JSONSchema`].
    public static func multimodal(name: String, description: String, schema: JSONSchema = .object([]), execute: @escaping @Sendable (ToolCall) async throws -> ToolResponse) throws -> AnyTool {
        AnyTool(name: name, description: description, inputSchemaJSON: try schema.toJSONString(), handler: execute)
    }

    /// Creates a multimodal host tool returning [`ToolResponse`] using a raw JSON Schema string.
    public static func multimodal(name: String, description: String, inputSchemaJSON: String, execute: @escaping @Sendable (ToolCall) async throws -> ToolResponse) -> AnyTool {
        AnyTool(name: name, description: description, inputSchemaJSON: inputSchemaJSON, handler: execute)
    }

    internal func validatedSchemaJSON() throws -> String {
        if let schemaValidationError {
            throw schemaValidationError
        }
        return inputSchemaJSON
    }

    /// Executes this tool for a single pending [`ToolCall`] and returns its text/JSON content.
    public func execute(_ call: ToolCall) async throws -> ToolContent {
        try await handler(call).content
    }

    /// Executes this tool for a single pending [`ToolCall`] and returns its full [`ToolResponse`].
    public func executeResponse(_ call: ToolCall) async throws -> ToolResponse {
        try await handler(call)
    }
}

/// Result builder for declaratively registering Swift tools in deterministic order
/// (preserving Prompt/KV cache prefix stability across turns).
@resultBuilder
public enum ToolBuilder {
    public static func buildBlock(_ components: [AnyTool]...) -> [AnyTool] {
        components.flatMap { $0 }
    }

    public static func buildExpression<T: MerryTool>(_ tool: T) -> [AnyTool] {
        [AnyTool(tool)]
    }

    public static func buildExpression(_ tool: AnyTool) -> [AnyTool] {
        [tool]
    }

    public static func buildExpression(_ tools: [AnyTool]) -> [AnyTool] {
        tools
    }

    public static func buildExpression(_ registry: ToolRegistry) -> [AnyTool] {
        registry.tools
    }

    public static func buildOptional(_ component: [AnyTool]?) -> [AnyTool] {
        component ?? []
    }

    public static func buildEither(first component: [AnyTool]) -> [AnyTool] {
        component
    }

    public static func buildEither(second component: [AnyTool]) -> [AnyTool] {
        component
    }

    public static func buildArray(_ components: [[AnyTool]]) -> [AnyTool] {
        components.flatMap { $0 }
    }
}

/// Deterministic ordered collection of host-executed Swift tools.
///
/// Preserves exact registration order (never Swift `Dictionary` iteration order)
/// so provider-visible tool declarations remain prefix-stable for Prompt/KV cache reuse.
public struct ToolRegistry: Sendable {
    private var orderedTools: [AnyTool] = []
    private var indexByName: [String: Int] = [:]

    public init() {}

    /// Creates a registry from a declarative [`ToolBuilder`] block.
    public init(@ToolBuilder _ build: () -> [AnyTool]) throws {
        for tool in build() {
            try register(tool)
        }
    }

    /// Registers a [`MerryTool`], preserving insertion order and rejecting duplicate names.
    public mutating func register<T: MerryTool>(_ tool: T) throws {
        try register(AnyTool(tool))
    }

    /// Registers an [`AnyTool`], preserving insertion order and rejecting duplicate names.
    public mutating func register(_ tool: AnyTool) throws {
        _ = try tool.validatedSchemaJSON()
        if indexByName[tool.name] != nil {
            throw MerryError.diagnostic(
                MerryErrorInfo(
                    code: "config.duplicate_tool",
                    domain: .config,
                    retryability: .userActionRequired,
                    message: "Bridge tool '\(tool.name)' is already registered."
                )
            )
        }
        indexByName[tool.name] = orderedTools.count
        orderedTools.append(tool)
    }

    /// Returns all registered tools in deterministic registration order.
    public var tools: [AnyTool] {
        orderedTools
    }

    /// Returns whether no tools have been registered.
    public var isEmpty: Bool {
        orderedTools.isEmpty
    }

    /// Looks up a tool by name.
    public func tool(named name: String) -> AnyTool? {
        guard let index = indexByName[name] else { return nil }
        return orderedTools[index]
    }

    /// Executes every invocation in `batch` concurrently while returning results
    /// in the exact model-requested invocation order.
    public func execute(batch: ToolCallBatch) async -> [ToolResult] {
        if batch.invocations.isEmpty {
            return []
        }
        let invocations = batch.invocations
        return await withTaskGroup(of: (Int, ToolResult).self, returning: [ToolResult].self) { group in
            for (index, call) in invocations.enumerated() {
                let registered = tool(named: call.toolName)
                group.addTask {
                    let result = await Self.executeOne(call: call, tool: registered)
                    return (index, result)
                }
            }

            var ordered = Array<ToolResult?>(repeating: nil, count: invocations.count)
            for await (index, result) in group {
                ordered[index] = result
            }
            return ordered.compactMap { $0 }
        }
    }

    private static func executeOne(call: ToolCall, tool: AnyTool?) async -> ToolResult {
        guard let tool else {
            let message = "No Swift bridge tool registered with name '\(call.toolName)'."
            return .failed(
                callID: call.callID,
                content: .text(message),
                errorCode: "tool.not_registered",
                errorMessage: message
            )
        }
        do {
            let response = try await tool.executeResponse(call)
            return .succeeded(
                callID: call.callID,
                content: response.content,
                media: response.media,
                artifacts: response.artifacts
            )
        } catch let domainError as ToolDomainError {
            return .failed(
                callID: call.callID,
                content: domainError.content ?? .text(domainError.message),
                errorCode: domainError.code,
                errorMessage: domainError.message,
                media: domainError.media,
                artifacts: domainError.artifacts
            )
        } catch {
            let message = error.localizedDescription
            return .failed(
                callID: call.callID,
                content: .text(message),
                errorCode: "tool.execution_failed",
                errorMessage: message
            )
        }
    }
}
