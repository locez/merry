import Foundation
internal import MerryFFI
import os

/// Fluent builder for constructing or resuming a Rust-owned [`Agent`].
///
/// For most Swift call sites, prefer the direct [`Agent`] initializers,
/// [`Agent.connect(sessionID:configuration:hooks:tools:)`], or
/// [`Agent.withSession(sessionID:configuration:hooks:tools:body:)`] with `@ToolBuilder`.
/// Tool definitions are forwarded in deterministic registration order to protect
/// Prompt/KV cache prefix reuse.
public final class AgentBuilder: Sendable {
    private struct BuilderState: Sendable {
        var toolRegistry = ToolRegistry()
        var hooks = Hooks()
    }

    private let ffi: MerryFFI.MerryAgentBuilder
    private let state = OSAllocatedUnfairLock(initialState: BuilderState())

    /// Creates a new builder for `sessionID`.
    public init(sessionID: String) throws {
        self.ffi = try withMappedError {
            try MerryFFI.MerryAgentBuilder(sessionId: sessionID)
        }
    }

    /// Applies an [`AgentConfiguration`] value bundle in one call.
    @discardableResult
    public func configuration(_ config: AgentConfiguration) throws -> Self {
        try provider(config.provider)
        if let compactionProvider = config.compactionProvider {
            try self.compactionProvider(compactionProvider)
        }
        if let promptProfile = config.promptProfile {
            try self.promptProfile(promptProfile)
        }
        if let generation = config.generation {
            try generationConfig(generation)
        }
        if let workspace = config.workspace {
            try self.workspace(workspace)
        }
        if !config.mcpServers.isEmpty {
            try mcpServers(config.mcpServers)
        }
        if let sessionStorePath = config.sessionStorePath {
            try sessionStore(path: sessionStorePath)
        }
        if let sessionLock = config.sessionLock {
            try self.sessionLock(sessionLock)
        }
        if let historyRetention = config.historyRetention {
            try self.historyRetention(historyRetention)
        }
        if let maxModelTurns = config.maxModelTurns {
            try self.maxModelTurns(maxModelTurns)
        }
        if let structuredOutputRetries = config.structuredOutputRetries {
            try self.structuredOutputRetries(structuredOutputRetries)
        }
        if let contextWindowTokens = config.contextWindowTokens {
            try self.contextWindowTokens(contextWindowTokens)
        }
        if let compaction = config.compaction {
            try self.compaction(compaction)
        }
        if let eventBufferSize = config.eventBufferSize {
            try self.eventBufferSize(eventBufferSize)
        }
        return self
    }

    /// Configures the primary model provider from in-memory credentials.
    @discardableResult
    public func provider(_ provider: Provider) throws -> Self {
        try withMappedError {
            try ffi.setProvider(config: provider.toFFI())
        }
        return self
    }

    /// Configures a dedicated model provider for context compaction.
    @discardableResult
    public func compactionProvider(_ provider: Provider) throws -> Self {
        try withMappedError {
            try ffi.setCompactionProvider(config: provider.toFFI())
        }
        return self
    }

    /// Configures or clears the dynamic bearer token provider required by
    /// [`Provider.chatGPTPlan`]. May be called before or after [`provider(_:)`]
    /// or [`configuration(_:)`].
    @discardableResult
    public func bearerTokenProvider(_ provider: BearerTokenProvider?) throws -> Self {
        let bridge = provider.map(BearerTokenProviderBridge.init(provider:))
        try withMappedError {
            try ffi.setBearerTokenProvider(tokenProvider: bridge)
        }
        return self
    }

    /// Configures stable prompt instructions and commentary preferences.
    @discardableResult
    public func promptProfile(_ profile: PromptProfile) throws -> Self {
        try withMappedError {
            try ffi.setPromptProfile(profile: profile.toFFI())
        }
        return self
    }

    /// Configures provider-neutral model generation parameters.
    @discardableResult
    public func generationConfig(_ config: GenerationConfig) throws -> Self {
        try withMappedError {
            try ffi.setGenerationConfig(config: config.toFFI())
        }
        return self
    }

    /// Installs the workspace coding profile and file tools.
    @discardableResult
    public func workspace(_ workspace: WorkspaceConfig) throws -> Self {
        try withMappedError {
            try ffi.setWorkspace(workspace: workspace.toFFI())
        }
        return self
    }

    /// Registers trusted Streamable HTTP MCP servers discovered asynchronously
    /// during [`build()`] or [`resume(path:)`].
    @discardableResult
    public func mcpServers(_ servers: [MCPServerConfig]) throws -> Self {
        try withMappedError {
            try ffi.setMcpServers(servers: servers.map { $0.toFFI() })
        }
        return self
    }

    /// Registers one [`MerryTool`] in deterministic registration order.
    @discardableResult
    public func tool<T: MerryTool>(_ tool: T) throws -> Self {
        try self.tool(AnyTool(tool))
    }

    /// Registers one type-erased [`AnyTool`] in deterministic registration order.
    @discardableResult
    public func tool(_ tool: AnyTool) throws -> Self {
        let schemaJSON = try tool.validatedSchemaJSON()
        try state.withLock { current in
            var candidate = current.toolRegistry
            try candidate.register(tool)
            try withMappedError {
                try ffi.registerBridgeTool(
                    name: tool.name,
                    description: tool.description,
                    schemaJson: schemaJSON
                )
            }
            current.toolRegistry = candidate
        }
        return self
    }

    /// Registers tools declared with `@ToolBuilder` in deterministic registration order.
    @discardableResult
    public func tools(@ToolBuilder _ build: () -> [AnyTool]) throws -> Self {
        for registeredTool in build() {
            try tool(registeredTool)
        }
        return self
    }

    /// Registers all tools from a [`ToolRegistry`] in deterministic registration order.
    @discardableResult
    public func tools(_ registry: ToolRegistry) throws -> Self {
        for registeredTool in registry.tools {
            try tool(registeredTool)
        }
        return self
    }

    /// Registers a raw bridge tool schema without a Swift handler (intended for
    /// [`Agent.streamManual(task:finalOutputSchemaJSON:)`]).
    @discardableResult
    public func rawBridgeTool(name: String, description: String, schemaJSON: String) throws -> Self {
        try withMappedError {
            try ffi.registerBridgeTool(name: name, description: description, schemaJson: schemaJSON)
        }
        return self
    }

    /// Configures a file-backed session store path.
    @discardableResult
    public func sessionStore(path: String) throws -> Self {
        try withMappedError {
            try ffi.setSessionStore(path: path)
        }
        return self
    }

    /// Configures a file-backed session store from a Foundation file [`URL`].
    @discardableResult
    public func sessionStore(url: URL) throws -> Self {
        try sessionStore(path: url.path(percentEncoded: false))
    }

    /// Controls whether exclusive OS-level session locking is enabled.
    @discardableResult
    public func sessionLock(_ enabled: Bool) throws -> Self {
        try withMappedError {
            try ffi.setSessionLock(enabled: enabled)
        }
        return self
    }

    /// Configures how compacted session history is retained.
    @discardableResult
    public func historyRetention(_ retention: HistoryRetention) throws -> Self {
        try withMappedError {
            try ffi.setHistoryRetention(retention: retention.toFFI())
        }
        return self
    }

    /// Sets the maximum model turns allowed per run.
    @discardableResult
    public func maxModelTurns(_ maxModelTurns: Int) throws -> Self {
        guard maxModelTurns > 0 else {
            throw MerryError.diagnostic(
                MerryErrorInfo(
                    code: "config.invalid",
                    domain: .config,
                    retryability: .userActionRequired,
                    message: "maxModelTurns must be greater than zero."
                )
            )
        }
        try withMappedError {
            try ffi.setMaxModelTurns(maxModelTurns: UInt64(maxModelTurns))
        }
        return self
    }

    /// Sets the structured output decoder retry budget.
    @discardableResult
    public func structuredOutputRetries(_ maxRetries: Int) throws -> Self {
        guard maxRetries >= 0 else {
            throw MerryError.diagnostic(
                MerryErrorInfo(
                    code: "config.invalid",
                    domain: .config,
                    retryability: .userActionRequired,
                    message: "structuredOutputRetries must not be negative."
                )
            )
        }
        try withMappedError {
            try ffi.setStructuredOutputRetryPolicy(maxRetries: UInt64(maxRetries))
        }
        return self
    }

    /// Sets an explicit session context window override in tokens.
    @discardableResult
    public func contextWindowTokens(_ tokens: UInt64) throws -> Self {
        try withMappedError {
            try ffi.setContextWindowTokens(tokens: tokens)
        }
        return self
    }

    /// Configures automatic checkpoint compaction.
    @discardableResult
    public func compaction(_ config: CompactionConfig) throws -> Self {
        try withMappedError {
            try ffi.setCompaction(config: config.toFFI())
        }
        return self
    }

    /// Sets the bounded runtime event buffer capacity.
    @discardableResult
    public func eventBufferSize(_ size: Int) throws -> Self {
        guard size > 0 else {
            throw MerryError.diagnostic(
                MerryErrorInfo(
                    code: "config.invalid",
                    domain: .config,
                    retryability: .userActionRequired,
                    message: "eventBufferSize must be greater than zero."
                )
            )
        }
        try withMappedError {
            try ffi.setEventBufferSize(size: UInt64(size))
        }
        return self
    }

    /// Installs declarative async lifecycle hooks.
    @discardableResult
    public func hooks(_ hooks: Hooks) throws -> Self {
        try state.withLock { current in
            try withMappedError {
                try ffi.setHookSubscriptions(subscriptions: hooks.subscriptions)
            }
            current.hooks = hooks
        }
        return self
    }

    /// Returns whether `build()`, `buildSync()`, or `resume(path:)` has already consumed this builder.
    public var isConsumed: Bool {
        ffi.isConsumed()
    }

    /// Builds a new [`Agent`] synchronously without performing network IO.
    ///
    /// Fails with a config error if HTTP MCP servers are configured; use [`build()`] instead.
    public func buildSync() throws -> Agent {
        let snapshot = state.withLock { $0 }
        let agent = try withMappedError {
            try ffi.buildSync()
        }
        return Agent(ffi: agent, tools: snapshot.toolRegistry, hooks: snapshot.hooks)
    }

    /// Builds a new [`Agent`], discovering any configured HTTP MCP servers asynchronously.
    public func build() async throws -> Agent {
        let snapshot = state.withLock { $0 }
        let agent = try await withMappedErrorAsync {
            try await ffi.build()
        }
        return Agent(ffi: agent, tools: snapshot.toolRegistry, hooks: snapshot.hooks)
    }

    /// Resumes an existing session from `path` (or the configured session store).
    public func resume(path: String? = nil) async throws -> Agent {
        let snapshot = state.withLock { $0 }
        let agent = try await withMappedErrorAsync {
            try await ffi.resume(path: path)
        }
        return Agent(ffi: agent, tools: snapshot.toolRegistry, hooks: snapshot.hooks)
    }

    /// Resumes an existing session from a Foundation file [`URL`].
    public func resume(url: URL) async throws -> Agent {
        try await resume(path: url.path(percentEncoded: false))
    }
}

/// Built Rust-owned headless agent session.
public final class Agent: Sendable {
    private let ffi: MerryFFI.MerryAgent
    private let tools: ToolRegistry
    private let hooks: Hooks

    internal init(ffi: MerryFFI.MerryAgent, tools: ToolRegistry, hooks: Hooks) {
        self.ffi = ffi
        self.tools = tools
        self.hooks = hooks
    }

    private static func makeBuilder(
        sessionID: String,
        configuration: AgentConfiguration,
        bearerTokenProvider: BearerTokenProvider?,
        hooks: Hooks,
        tools: [AnyTool]
    ) throws -> AgentBuilder {
        let builder = try AgentBuilder(sessionID: sessionID).configuration(configuration)
        if let bearerTokenProvider {
            try builder.bearerTokenProvider(bearerTokenProvider)
        }
        if !hooks.isEmpty {
            try builder.hooks(hooks)
        }
        for tool in tools {
            try builder.tool(tool)
        }
        return builder
    }

    /// Creates a new [`Agent`] synchronously with declarative `@ToolBuilder` tool registration.
    ///
    /// For configurations with HTTP MCP servers, use [`Agent.connect(sessionID:configuration:bearerTokenProvider:hooks:tools:)`].
    public convenience init(
        sessionID: String,
        provider: Provider,
        instructions: String? = nil,
        promptProfile: PromptProfile? = nil,
        generation: GenerationConfig? = nil,
        workspace: WorkspaceConfig? = nil,
        sessionStorePath: String? = nil,
        sessionLock: Bool? = nil,
        historyRetention: HistoryRetention? = nil,
        maxModelTurns: Int? = nil,
        structuredOutputRetries: Int? = nil,
        contextWindowTokens: UInt64? = nil,
        compaction: CompactionConfig? = nil,
        compactionProvider: Provider? = nil,
        eventBufferSize: Int? = nil,
        bearerTokenProvider: BearerTokenProvider? = nil,
        hooks: Hooks = Hooks(),
        @ToolBuilder tools: () -> [AnyTool] = { [] }
    ) throws {
        let config = AgentConfiguration(
            provider: provider,
            instructions: instructions,
            promptProfile: promptProfile,
            generation: generation,
            workspace: workspace,
            sessionStorePath: sessionStorePath,
            sessionLock: sessionLock,
            historyRetention: historyRetention,
            maxModelTurns: maxModelTurns,
            structuredOutputRetries: structuredOutputRetries,
            contextWindowTokens: contextWindowTokens,
            compaction: compaction,
            compactionProvider: compactionProvider,
            eventBufferSize: eventBufferSize
        )
        try self.init(
            sessionID: sessionID,
            configuration: config,
            bearerTokenProvider: bearerTokenProvider,
            hooks: hooks,
            tools: tools
        )
    }

    /// Creates a new [`Agent`] synchronously from an [`AgentConfiguration`] bundle.
    public convenience init(
        sessionID: String,
        configuration: AgentConfiguration,
        bearerTokenProvider: BearerTokenProvider? = nil,
        hooks: Hooks = Hooks(),
        @ToolBuilder tools: () -> [AnyTool] = { [] }
    ) throws {
        let built = try Self.makeBuilder(
            sessionID: sessionID,
            configuration: configuration,
            bearerTokenProvider: bearerTokenProvider,
            hooks: hooks,
            tools: tools()
        ).buildSync()
        self.init(ffi: built.ffi, tools: built.tools, hooks: built.hooks)
    }

    /// Creates a new [`Agent`] asynchronously, discovering any configured HTTP MCP servers.
    public static func connect(
        sessionID: String,
        configuration: AgentConfiguration,
        bearerTokenProvider: BearerTokenProvider? = nil,
        hooks: Hooks = Hooks(),
        @ToolBuilder tools: () -> [AnyTool] = { [] }
    ) async throws -> Agent {
        try await makeBuilder(
            sessionID: sessionID,
            configuration: configuration,
            bearerTokenProvider: bearerTokenProvider,
            hooks: hooks,
            tools: tools()
        ).build()
    }

    /// Resumes an existing persisted session asynchronously.
    public static func resume(
        sessionID: String,
        from path: String? = nil,
        configuration: AgentConfiguration,
        bearerTokenProvider: BearerTokenProvider? = nil,
        hooks: Hooks = Hooks(),
        @ToolBuilder tools: () -> [AnyTool] = { [] }
    ) async throws -> Agent {
        try await makeBuilder(
            sessionID: sessionID,
            configuration: configuration,
            bearerTokenProvider: bearerTokenProvider,
            hooks: hooks,
            tools: tools()
        ).resume(path: path)
    }

    /// Resumes an existing persisted session asynchronously from a Foundation file [`URL`].
    public static func resume(
        sessionID: String,
        from url: URL,
        configuration: AgentConfiguration,
        bearerTokenProvider: BearerTokenProvider? = nil,
        hooks: Hooks = Hooks(),
        @ToolBuilder tools: () -> [AnyTool] = { [] }
    ) async throws -> Agent {
        try await resume(
            sessionID: sessionID,
            from: url.path(percentEncoded: false),
            configuration: configuration,
            bearerTokenProvider: bearerTokenProvider,
            hooks: hooks,
            tools: tools
        )
    }

    /// Runs `body` with a managed [`Agent`] and always closes the session when `body` exits.
    public static func withSession<T: Sendable>(
        sessionID: String,
        configuration: AgentConfiguration,
        bearerTokenProvider: BearerTokenProvider? = nil,
        hooks: Hooks = Hooks(),
        @ToolBuilder tools: () -> [AnyTool] = { [] },
        body: (Agent) async throws -> T
    ) async throws -> T {
        let agent: Agent
        if configuration.mcpServers.isEmpty {
            agent = try Agent(
                sessionID: sessionID,
                configuration: configuration,
                bearerTokenProvider: bearerTokenProvider,
                hooks: hooks,
                tools: tools
            )
        } else {
            agent = try await Agent.connect(
                sessionID: sessionID,
                configuration: configuration,
                bearerTokenProvider: bearerTokenProvider,
                hooks: hooks,
                tools: tools
            )
        }

        do {
            let value = try await body(agent)
            try await agent.close()
            return value
        } catch {
            // Run teardown in an uncancelled task so session locks are released even
            // when `body` threw because the caller's task was cancelled.
            await Task { try? await agent.close() }.value
            throw error
        }
    }

    /// Convenience overload of [`withSession(sessionID:configuration:bearerTokenProvider:hooks:tools:body:)`]
    /// accepting a [`Provider`] directly.
    public static func withSession<T: Sendable>(
        sessionID: String,
        provider: Provider,
        instructions: String? = nil,
        generation: GenerationConfig? = nil,
        bearerTokenProvider: BearerTokenProvider? = nil,
        hooks: Hooks = Hooks(),
        @ToolBuilder tools: () -> [AnyTool] = { [] },
        body: (Agent) async throws -> T
    ) async throws -> T {
        try await withSession(
            sessionID: sessionID,
            configuration: AgentConfiguration(
                provider: provider,
                instructions: instructions,
                generation: generation
            ),
            bearerTokenProvider: bearerTokenProvider,
            hooks: hooks,
            tools: tools,
            body: body
        )
    }

    /// Session identifier owned by this agent.
    public var sessionID: String {
        ffi.sessionId()
    }

    /// Whether this agent session has been closed.
    public var isClosed: Bool {
        ffi.isClosed()
    }

    /// Scoped handle for ingesting, listing, reading, and exporting session media.
    public var media: MediaHandle {
        MediaHandle(ffi: ffi)
    }

    /// Starts a single-task run with automatic Swift tool and hook execution.
    public func stream(
        _ task: String,
        attachments: [MediaAttachment] = [],
        finalOutputSchema: JSONSchema? = nil,
        structuredOutputOptions: StructuredOutputOptions? = nil,
        ephemeralContext: EphemeralContext? = nil
    ) throws -> AgentRun {
        let schemaJSON = try finalOutputSchema?.toJSONString()
        let run = try withMappedError {
            try ffi.stream(
                task: task,
                attachments: attachments.map { $0.toFFI() },
                finalOutputSchemaJson: schemaJSON,
                finalOutputOptions: structuredOutputOptions?.toFFI(),
                ephemeralContext: ephemeralContext?.toFFI()
            )
        }
        return AgentRun(ffi: run, tools: tools, hooks: hooks, isSession: false)
    }

    /// Executes a single task to completion, dispatching Swift tools and hooks
    /// automatically, and returns the durable [`RunResult`].
    public func run(
        _ task: String,
        attachments: [MediaAttachment] = [],
        finalOutputSchema: JSONSchema? = nil,
        structuredOutputOptions: StructuredOutputOptions? = nil,
        ephemeralContext: EphemeralContext? = nil
    ) async throws -> RunResult {
        let run = try stream(
            task,
            attachments: attachments,
            finalOutputSchema: finalOutputSchema,
            structuredOutputOptions: structuredOutputOptions,
            ephemeralContext: ephemeralContext
        )
        for try await _ in run.events {}
        return try await run.result()
    }

    /// Executes a single task and decodes its structured final output directly into `Output`.
    public func run<Output: Schemable>(
        _ task: String,
        attachments: [MediaAttachment] = [],
        returning outputType: Output.Type = Output.self,
        structuredOutputOptions: StructuredOutputOptions? = nil,
        ephemeralContext: EphemeralContext? = nil
    ) async throws -> Output {
        let result = try await run(
            task,
            attachments: attachments,
            finalOutputSchema: Output.jsonSchema,
            structuredOutputOptions: structuredOutputOptions,
            ephemeralContext: ephemeralContext
        )
        guard let record = result.finalOutputJSON else {
            throw MerryError.invalidWirePayload(
                "Run finished with status '\(result.status)' without a structured final output."
            )
        }
        return try record.decode(Output.self)
    }

    /// Starts a low-level single-task run where the caller pulls raw messages and
    /// submits tool results and hook decisions manually.
    public func streamManual(
        _ task: String,
        attachments: [MediaAttachment] = [],
        finalOutputSchema: JSONSchema? = nil,
        structuredOutputOptions: StructuredOutputOptions? = nil,
        ephemeralContext: EphemeralContext? = nil
    ) throws -> ManualAgentRun {
        let schemaJSON = try finalOutputSchema?.toJSONString()
        let run = try withMappedError {
            try ffi.stream(
                task: task,
                attachments: attachments.map { $0.toFFI() },
                finalOutputSchemaJson: schemaJSON,
                finalOutputOptions: structuredOutputOptions?.toFFI(),
                ephemeralContext: ephemeralContext?.toFFI()
            )
        }
        return ManualAgentRun(ffi: run)
    }

    /// Starts a long-lived session run supporting queued inputs, steering, and live control.
    public func startSession() throws -> AgentRun {
        let session = try withMappedError {
            try ffi.startSession()
        }
        return AgentRun(ffi: session, tools: tools, hooks: hooks, isSession: true)
    }

    /// Runs context compaction and returns the checkpoint summary when compaction ran.
    public func compact(
        focus: String? = nil,
        policy: CompactionPolicy? = nil
    ) async throws -> CompactionOutcome? {
        let policyJSON = try policy.map(encodeWireJSON)
        let info = try await withMappedErrorAsync {
            try await ffi.compact(focus: focus, policyJson: policyJSON)
        }
        return info.map(CompactionOutcome.init(ffi:))
    }

    /// Persists the current session state to its configured store.
    public func saveSession() async throws {
        try await withMappedErrorAsync {
            try await ffi.saveSession()
        }
    }

    /// Closes the agent session and releases its session lock.
    public func close() async throws {
        try await withMappedErrorAsync {
            try await ffi.close()
        }
    }
}
