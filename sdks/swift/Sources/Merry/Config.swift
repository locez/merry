import Foundation
internal import MerryFFI

/// Wire protocol for OpenAI-compatible HTTP providers.
public enum OpenAIProtocol: String, Sendable, Equatable, Hashable, Codable {
    /// OpenAI Responses API (`/v1/responses`).
    case responses
    /// OpenAI Chat Completions API (`/v1/chat/completions`).
    case chatCompletions = "chat_completions"

    internal func toFFI() -> MerryFFI.OpenAiProtocolKind {
        switch self {
        case .responses: return .responses
        case .chatCompletions: return .chatCompletions
        }
    }
}

/// Outbound HTTP/SOCKS proxy routing policy for model providers and HTTP MCP servers.
public enum ProxyPolicy: Sendable, Equatable, Hashable {
    /// Respect standard process environment proxy variables (`HTTP_PROXY`, `HTTPS_PROXY`,
    /// `ALL_PROXY`, `NO_PROXY`).
    case systemEnv
    /// Ignore process environment proxy variables and connect directly.
    case disabled
    /// Route traffic through one explicit validated proxy URL (`http`, `https`,
    /// `socks5`, or `socks5h`) while ignoring process environment proxy variables.
    case explicit(url: String)

    internal func toFFI() -> MerryFFI.ProxyPolicy {
        switch self {
        case .systemEnv: return .systemEnv
        case .disabled: return .disabled
        case let .explicit(url): return .explicit(url: url)
        }
    }

    internal func toWire() -> ProxyPolicyWire {
        switch self {
        case .systemEnv:
            return ProxyPolicyWire(mode: "system_env", url: nil)
        case .disabled:
            return ProxyPolicyWire(mode: "disabled", url: nil)
        case let .explicit(url):
            return ProxyPolicyWire(mode: "explicit", url: url)
        }
    }
}

internal struct ProxyPolicyWire: Encodable {
    let mode: String
    let url: String?

    func encode(to encoder: any Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        try container.encode(mode, forKey: .mode)
        try container.encodeIfPresent(url, forKey: .url)
    }

    private enum CodingKeys: String, CodingKey {
        case mode
        case url
    }
}

/// OpenAI / ChatGPT request processing tier.
public enum OpenAIServiceTier: String, Sendable, Equatable, Hashable, Codable {
    case ultrafast, fast, priority, flex, `default`, auto, scale
}

/// Anthropic Messages API speed mode.
public enum AnthropicSpeed: String, Sendable, Equatable, Hashable, Codable {
    case fast, standard
}

/// In-memory model provider credentials and model selection.
public enum Provider: Sendable, Equatable, Hashable {
    /// OpenAI or OpenAI-compatible HTTP endpoint.
    case openAICompatible(
        apiKey: String,
        model: String,
        baseURL: String? = nil,
        protocol: OpenAIProtocol? = nil,
        contextWindowTokens: UInt64? = nil,
        serviceTier: OpenAIServiceTier? = nil,
        proxyPolicy: ProxyPolicy? = nil,
        headers: [String: String]? = nil,
        extraBody: JSONObject? = nil,
        filesAPIEnabled: Bool? = nil
    )

    /// Anthropic Messages API endpoint.
    case anthropic(
        apiKey: String,
        model: String,
        baseURL: String? = nil,
        contextWindowTokens: UInt64? = nil,
        speed: AnthropicSpeed? = nil,
        proxyPolicy: ProxyPolicy? = nil,
        headers: [String: String]? = nil,
        extraBody: JSONObject? = nil,
        filesAPIEnabled: Bool? = nil
    )

    /// Sign in with ChatGPT (SIWC) plan-usage endpoint backed by a host
    /// [`BearerTokenProvider`] passed at session or agent construction time.
    case chatGPTPlan(
        model: String,
        baseURL: String? = nil,
        contextWindowTokens: UInt64? = nil,
        serviceTier: OpenAIServiceTier? = nil,
        proxyPolicy: ProxyPolicy? = nil,
        filesAPIEnabled: Bool? = nil
    )

    /// Google Gemini GenerateContent and Files API endpoint.
    case gemini(
        apiKey: String,
        model: String,
        baseURL: String? = nil,
        thinkingBudget: UInt32? = nil,
        contextWindowTokens: UInt64? = nil,
        proxyPolicy: ProxyPolicy? = nil,
        headers: [String: String]? = nil,
        extraBody: JSONObject? = nil,
        filesAPIEnabled: Bool? = nil
    )

    /// Shorthand for OpenAI's hosted API endpoint.
    public static func openAI(
        apiKey: String,
        model: String,
        protocol: OpenAIProtocol? = nil,
        contextWindowTokens: UInt64? = nil,
        serviceTier: OpenAIServiceTier? = nil,
        proxyPolicy: ProxyPolicy? = nil,
        headers: [String: String]? = nil,
        extraBody: JSONObject? = nil,
        filesAPIEnabled: Bool? = nil
    ) -> Provider {
        .openAICompatible(
            apiKey: apiKey,
            model: model,
            baseURL: nil,
            protocol: `protocol`,
            contextWindowTokens: contextWindowTokens,
            serviceTier: serviceTier,
            proxyPolicy: proxyPolicy,
            headers: headers,
            extraBody: extraBody,
            filesAPIEnabled: filesAPIEnabled
        )
    }

    internal func toFFI() throws -> MerryFFI.ProviderConfig {
        switch self {
        case let .openAICompatible(k, m, u, p, cw, tier, proxy, hdrs, extra, files):
            return .openAiCompatible(apiKey: k, model: m, baseUrl: u, protocol: p?.toFFI(), contextWindowTokens: cw, serviceTier: tier?.rawValue, proxyPolicy: proxy?.toFFI(), headers: hdrs, extraBodyJson: try extra.map(encodeWireJSON), filesApiEnabled: files)
        case let .anthropic(k, m, u, cw, sp, proxy, hdrs, extra, files):
            return .anthropic(apiKey: k, model: m, baseUrl: u, contextWindowTokens: cw, speed: sp?.rawValue, proxyPolicy: proxy?.toFFI(), headers: hdrs, extraBodyJson: try extra.map(encodeWireJSON), filesApiEnabled: files)
        case let .chatGPTPlan(m, u, cw, tier, proxy, files):
            return .chatGptPlan(model: m, baseUrl: u, contextWindowTokens: cw, serviceTier: tier?.rawValue, proxyPolicy: proxy?.toFFI(), filesApiEnabled: files)
        case let .gemini(k, m, u, tb, cw, proxy, hdrs, extra, files):
            return .gemini(apiKey: k, model: m, baseUrl: u, thinkingBudget: tb, contextWindowTokens: cw, proxyPolicy: proxy?.toFFI(), headers: hdrs, extraBodyJson: try extra.map(encodeWireJSON), filesApiEnabled: files)
        }
    }

    internal func toWire() throws -> ProviderWire {
        switch self {
        case let .openAICompatible(k, m, u, p, cw, tier, proxy, hdrs, extra, files):
            return ProviderWire(kind: "openai_compatible", apiKey: k, model: m, baseURL: u, protocol: p?.rawValue, thinkingBudget: nil, contextWindowTokens: cw, serviceTier: tier?.rawValue, speed: nil, proxyPolicy: proxy?.toWire(), headers: hdrs, extraBody: extra, filesAPIEnabled: files)
        case let .anthropic(k, m, u, cw, sp, proxy, hdrs, extra, files):
            return ProviderWire(kind: "anthropic", apiKey: k, model: m, baseURL: u, protocol: nil, thinkingBudget: nil, contextWindowTokens: cw, serviceTier: nil, speed: sp?.rawValue, proxyPolicy: proxy?.toWire(), headers: hdrs, extraBody: extra, filesAPIEnabled: files)
        case let .gemini(k, m, u, tb, cw, proxy, hdrs, extra, files):
            return ProviderWire(kind: "gemini", apiKey: k, model: m, baseURL: u, protocol: nil, thinkingBudget: tb, contextWindowTokens: cw, serviceTier: nil, speed: nil, proxyPolicy: proxy?.toWire(), headers: hdrs, extraBody: extra, filesAPIEnabled: files)
        case .chatGPTPlan:
            throw MerryError.diagnostic(
                MerryErrorInfo(
                    code: "config.unsupported_wire_provider",
                    domain: .config,
                    retryability: .userActionRequired,
                    message: "Provider.chatGPTPlan cannot be serialized into InteractiveSettingsUpdate JSON because it requires a live bearerTokenProvider callback."
                )
            )
        }
    }
}

internal struct ProviderWire: Encodable {
    let kind: String
    let apiKey: String
    let model: String
    let baseURL: String?
    let `protocol`: String?
    let thinkingBudget: UInt32?
    let contextWindowTokens: UInt64?
    let serviceTier: String?
    let speed: String?
    let proxyPolicy: ProxyPolicyWire?
    let headers: [String: String]?
    let extraBody: JSONObject?
    let filesAPIEnabled: Bool?

    private enum CodingKeys: String, CodingKey {
        case kind
        case apiKey = "api_key"
        case model
        case baseURL = "base_url"
        case `protocol`
        case thinkingBudget = "thinking_budget"
        case contextWindowTokens = "context_window_tokens"
        case serviceTier = "service_tier"
        case speed
        case proxyPolicy = "proxy_policy"
        case headers
        case extraBody = "extra_body"
        case filesAPIEnabled = "files_api_enabled"
    }

    func encode(to encoder: any Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        try container.encode(kind, forKey: .kind)
        try container.encode(apiKey, forKey: .apiKey)
        try container.encode(model, forKey: .model)
        try container.encodeIfPresent(baseURL, forKey: .baseURL)
        try container.encodeIfPresent(`protocol`, forKey: .`protocol`)
        try container.encodeIfPresent(thinkingBudget, forKey: .thinkingBudget)
        try container.encodeIfPresent(contextWindowTokens, forKey: .contextWindowTokens)
        try container.encodeIfPresent(serviceTier, forKey: .serviceTier)
        try container.encodeIfPresent(speed, forKey: .speed)
        try container.encodeIfPresent(proxyPolicy, forKey: .proxyPolicy)
        try container.encodeIfPresent(headers, forKey: .headers)
        try container.encodeIfPresent(extraBody, forKey: .extraBody)
        try container.encodeIfPresent(filesAPIEnabled, forKey: .filesAPIEnabled)
    }
}

/// Provider-neutral parallel tool-calling policy.
public enum ParallelToolCalls: String, Sendable, Equatable, Hashable, Codable {
    case auto
    case enabled
    case disabled

    internal func toFFI() -> MerryFFI.ParallelToolCallsMode {
        switch self {
        case .auto: return .auto
        case .enabled: return .enabled
        case .disabled: return .disabled
        }
    }
}

/// Provider-neutral model generation controls.
public struct GenerationConfig: Sendable, Equatable, Hashable, Codable {
    public var maxOutputTokens: UInt64?
    public var parallelToolCalls: ParallelToolCalls
    public var reasoningEffort: String?

    public init(
        maxOutputTokens: UInt64? = nil,
        parallelToolCalls: ParallelToolCalls = .auto,
        reasoningEffort: String? = nil
    ) {
        self.maxOutputTokens = maxOutputTokens
        self.parallelToolCalls = parallelToolCalls
        self.reasoningEffort = reasoningEffort
    }

    private enum CodingKeys: String, CodingKey {
        case maxOutputTokens = "max_output_tokens"
        case parallelToolCalls = "parallel_tool_calls"
        case reasoningEffort = "reasoning_effort"
    }

    public init(from decoder: any Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.maxOutputTokens = try container.decodeIfPresent(UInt64.self, forKey: .maxOutputTokens)
        self.parallelToolCalls =
            try container.decodeIfPresent(ParallelToolCalls.self, forKey: .parallelToolCalls) ?? .auto
        self.reasoningEffort = try container.decodeIfPresent(String.self, forKey: .reasoningEffort)
    }

    public func encode(to encoder: any Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        try container.encode(maxOutputTokens, forKey: .maxOutputTokens)
        try container.encode(parallelToolCalls, forKey: .parallelToolCalls)
        try container.encodeIfPresent(reasoningEffort, forKey: .reasoningEffort)
    }

    internal func toFFI() -> MerryFFI.GenerationConfigRecord {
        MerryFFI.GenerationConfigRecord(
            maxOutputTokens: maxOutputTokens,
            parallelToolCalls: parallelToolCalls.toFFI(),
            reasoningEffort: reasoningEffort
        )
    }
}

/// One tagged prompt block (used in stable session prefixes and ephemeral turn context).
public struct PromptBlock: Sendable, Equatable, Hashable, Codable {
    public var tag: String
    public var text: String

    public init(tag: String, text: String) {
        self.tag = tag
        self.text = text
    }

    internal func toFFI() -> MerryFFI.PromptBlockRecord {
        MerryFFI.PromptBlockRecord(tag: tag, text: text)
    }
}

/// Controls how long turn-level ephemeral prompt blocks remain active.
public enum EphemeralContextScope: String, Sendable, Equatable, Hashable, Codable {
    case firstStep = "first_step"
    case allSteps = "all_steps"

    internal func toFFI() -> MerryFFI.EphemeralContextScopeRecord {
        switch self {
        case .firstStep: return .firstStep
        case .allSteps: return .allSteps
        }
    }
}

/// Turn-level non-persisted prompt blocks appended after the cacheable prefix.
public struct EphemeralContext: Sendable, Equatable, Hashable, Codable {
    public var blocks: [PromptBlock]
    public var scope: EphemeralContextScope

    public init(
        blocks: [PromptBlock] = [],
        scope: EphemeralContextScope = .firstStep
    ) {
        self.blocks = blocks
        self.scope = scope
    }

    internal func toFFI() -> MerryFFI.EphemeralTurnContextRecord {
        MerryFFI.EphemeralTurnContextRecord(
            blocks: blocks.map { $0.toFFI() },
            scope: scope.toFFI()
        )
    }
}

/// Controls whether model reasoning/thinking is treated as user-facing output or private.
public enum ReasoningVisibility: String, Sendable, Equatable, Hashable, Codable {
    case userFacing = "user_facing"
    case `private` = "private"

    internal func toFFI() -> MerryFFI.ReasoningVisibilityKind {
        switch self {
        case .userFacing: return .userFacing
        case .private: return .private
        }
    }
}

/// Stable prompt instructions and commentary preferences.
public struct PromptProfile: Sendable, Equatable, Hashable {
    public var baseInstructions: String?
    public var progressCommentary: Bool?
    public var progressCommentaryInstructions: String?
    public var stableBlocks: [PromptBlock]
    public var reasoningVisibility: ReasoningVisibility

    public init(
        baseInstructions: String? = nil,
        progressCommentary: Bool? = nil,
        progressCommentaryInstructions: String? = nil,
        stableBlocks: [PromptBlock] = [],
        reasoningVisibility: ReasoningVisibility = .userFacing
    ) {
        self.baseInstructions = baseInstructions
        self.progressCommentary = progressCommentary
        self.progressCommentaryInstructions = progressCommentaryInstructions
        self.stableBlocks = stableBlocks
        self.reasoningVisibility = reasoningVisibility
    }

    internal func toFFI() -> MerryFFI.PromptProfileRecord {
        MerryFFI.PromptProfileRecord(
            baseInstructions: baseInstructions,
            progressCommentary: progressCommentary,
            progressCommentaryInstructions: progressCommentaryInstructions,
            stableBlocks: stableBlocks.map { $0.toFFI() },
            reasoningVisibility: reasoningVisibility.toFFI()
        )
    }
}

/// Resource limits applied to workspace read/write/patch tools.
public struct WorkspaceLimits: Sendable, Equatable, Hashable {
    public var maxReadBytes: UInt64?
    public var maxReadLines: UInt64?
    public var maxWriteBytes: UInt64?
    public var maxPatchBytes: UInt64?

    public init(
        maxReadBytes: UInt64? = nil,
        maxReadLines: UInt64? = nil,
        maxWriteBytes: UInt64? = nil,
        maxPatchBytes: UInt64? = nil
    ) {
        self.maxReadBytes = maxReadBytes
        self.maxReadLines = maxReadLines
        self.maxWriteBytes = maxWriteBytes
        self.maxPatchBytes = maxPatchBytes
    }

    internal func toFFI() -> MerryFFI.WorkspaceLimitsRecord {
        MerryFFI.WorkspaceLimitsRecord(
            maxReadBytes: maxReadBytes,
            maxReadLines: maxReadLines,
            maxWriteBytes: maxWriteBytes,
            maxPatchBytes: maxPatchBytes
        )
    }
}

/// Workspace tool profile configuration.
public struct WorkspaceConfig: Sendable, Equatable, Hashable {
    public var root: String
    public var readonlyResourceRoots: [String]
    public var enablePatch: Bool
    public var patchWriteScope: [String]?
    public var forbiddenPaths: [String]
    public var limits: WorkspaceLimits?

    public init(
        root: String,
        readonlyResourceRoots: [String] = [],
        enablePatch: Bool = false,
        patchWriteScope: [String]? = nil,
        forbiddenPaths: [String] = [],
        limits: WorkspaceLimits? = nil
    ) {
        self.root = root
        self.readonlyResourceRoots = readonlyResourceRoots
        self.enablePatch = enablePatch
        self.patchWriteScope = patchWriteScope
        self.forbiddenPaths = forbiddenPaths
        self.limits = limits
    }

    /// Creates a workspace tool configuration from Foundation file [`URL`]s.
    public init(
        root: URL,
        readonlyResourceRoots: [URL] = [],
        enablePatch: Bool = false,
        patchWriteScope: [String]? = nil,
        forbiddenPaths: [String] = [],
        limits: WorkspaceLimits? = nil
    ) {
        self.init(
            root: root.path(percentEncoded: false),
            readonlyResourceRoots: readonlyResourceRoots.map { $0.path(percentEncoded: false) },
            enablePatch: enablePatch,
            patchWriteScope: patchWriteScope,
            forbiddenPaths: forbiddenPaths,
            limits: limits
        )
    }

    internal func toFFI() -> MerryFFI.WorkspaceConfigRecord {
        MerryFFI.WorkspaceConfigRecord(
            root: root,
            readonlyResourceRoots: readonlyResourceRoots,
            enablePatch: enablePatch,
            patchWriteScope: patchWriteScope,
            forbiddenPaths: forbiddenPaths,
            limits: limits?.toFFI()
        )
    }
}

/// Compacted session history retention strategy.
public enum HistoryRetention: Sendable, Equatable, Hashable {
    case archive(
        maxSegments: UInt64? = nil,
        maxBytes: UInt64? = nil,
        exportMarkdown: Bool? = nil
    )
    case contextOnly

    internal func toFFI() -> MerryFFI.HistoryRetentionRecord {
        switch self {
        case let .archive(maxSegments, maxBytes, exportMarkdown):
            return MerryFFI.HistoryRetentionRecord(
                mode: .archive,
                maxSegments: maxSegments,
                maxBytes: maxBytes,
                exportMarkdown: exportMarkdown
            )
        case .contextOnly:
            return MerryFFI.HistoryRetentionRecord(
                mode: .contextOnly,
                maxSegments: nil,
                maxBytes: nil,
                exportMarkdown: nil
            )
        }
    }
}

/// Custom compaction prompt overrides.
public struct CompactionPrompt: Sendable, Equatable, Hashable, Codable {
    public var instructions: String?
    public var userContext: String?

    public init(instructions: String? = nil, userContext: String? = nil) {
        self.instructions = instructions
        self.userContext = userContext
    }

    private enum CodingKeys: String, CodingKey {
        case instructions
        case userContext = "user_context"
    }

    internal func toFFI() -> MerryFFI.CompactionPromptRecord {
        MerryFFI.CompactionPromptRecord(instructions: instructions, userContext: userContext)
    }
}

/// Override policy passed to explicit `compact(focus:policy:)` calls.
public struct CompactionPolicy: Sendable, Equatable, Hashable, Codable {
    public var retainedModelTurns: Int?
    public var targetOutputTokens: UInt64?
    public var maxAcceptedOutputBytes: Int?
    public var oneShotRetainedToolExchanges: Int?

    public init(
        retainedModelTurns: Int? = nil,
        targetOutputTokens: UInt64? = nil,
        maxAcceptedOutputBytes: Int? = nil,
        oneShotRetainedToolExchanges: Int? = nil
    ) {
        self.retainedModelTurns = retainedModelTurns
        self.targetOutputTokens = targetOutputTokens
        self.maxAcceptedOutputBytes = maxAcceptedOutputBytes
        self.oneShotRetainedToolExchanges = oneShotRetainedToolExchanges
    }

    private enum CodingKeys: String, CodingKey {
        case retainedModelTurns = "retained_model_turns"
        case targetOutputTokens = "target_output_tokens"
        case maxAcceptedOutputBytes = "max_accepted_output_bytes"
        case oneShotRetainedToolExchanges = "one_shot_retained_tool_exchanges"
    }
}

/// Automatic checkpoint compaction configuration.
public struct CompactionConfig: Sendable, Equatable, Hashable, Codable {
    public var enabled: Bool
    public var reasoningEffort: String?
    public var retainedModelTurns: UInt64?
    public var targetOutputTokens: UInt64?
    public var maxAcceptedOutputBytes: UInt64?
    public var oneShotRetainedToolExchanges: UInt64?
    public var triggerThresholdPercent: UInt8?
    public var prompt: CompactionPrompt?

    public init(
        enabled: Bool = true,
        reasoningEffort: String? = nil,
        retainedModelTurns: UInt64? = nil,
        targetOutputTokens: UInt64? = nil,
        maxAcceptedOutputBytes: UInt64? = nil,
        oneShotRetainedToolExchanges: UInt64? = nil,
        triggerThresholdPercent: UInt8? = nil,
        prompt: CompactionPrompt? = nil
    ) {
        self.enabled = enabled
        self.reasoningEffort = reasoningEffort
        self.retainedModelTurns = retainedModelTurns
        self.targetOutputTokens = targetOutputTokens
        self.maxAcceptedOutputBytes = maxAcceptedOutputBytes
        self.oneShotRetainedToolExchanges = oneShotRetainedToolExchanges
        self.triggerThresholdPercent = triggerThresholdPercent
        self.prompt = prompt
    }

    private enum CodingKeys: String, CodingKey {
        case enabled
        case reasoningEffort = "reasoning_effort"
        case retainedModelTurns = "retained_model_turns"
        case targetOutputTokens = "target_output_tokens"
        case maxAcceptedOutputBytes = "max_accepted_output_bytes"
        case oneShotRetainedToolExchanges = "one_shot_retained_tool_exchanges"
        case triggerThresholdPercent = "trigger_threshold_percent"
        case prompt
    }

    internal func toFFI() -> MerryFFI.CompactionConfigRecord {
        MerryFFI.CompactionConfigRecord(
            enabled: enabled,
            reasoningEffort: reasoningEffort,
            retainedModelTurns: retainedModelTurns,
            targetOutputTokens: targetOutputTokens,
            maxAcceptedOutputBytes: maxAcceptedOutputBytes,
            oneShotRetainedToolExchanges: oneShotRetainedToolExchanges,
            triggerThresholdPercent: triggerThresholdPercent,
            prompt: prompt?.toFFI()
        )
    }
}

/// Trusted Streamable HTTP MCP server definition.
public struct MCPServerConfig: Sendable, Equatable, Hashable {
    public var id: String
    public var url: String
    public var headers: [(name: String, value: String)]
    public var tools: [String]?
    public var proxyPolicy: ProxyPolicy?

    public init(
        id: String,
        url: String,
        headers: [(name: String, value: String)] = [],
        tools: [String]? = nil,
        proxyPolicy: ProxyPolicy? = nil
    ) {
        self.id = id
        self.url = url
        self.headers = headers
        self.tools = tools
        self.proxyPolicy = proxyPolicy
    }

    public static func == (lhs: MCPServerConfig, rhs: MCPServerConfig) -> Bool {
        lhs.id == rhs.id
            && lhs.url == rhs.url
            && lhs.tools == rhs.tools
            && lhs.proxyPolicy == rhs.proxyPolicy
            && lhs.headers.count == rhs.headers.count
            && zip(lhs.headers, rhs.headers).allSatisfy { $0.name == $1.name && $0.value == $1.value }
    }

    public func hash(into hasher: inout Hasher) {
        hasher.combine(id)
        hasher.combine(url)
        hasher.combine(tools)
        hasher.combine(proxyPolicy)
        for header in headers {
            hasher.combine(header.name)
            hasher.combine(header.value)
        }
    }

    internal func toFFI() -> MerryFFI.McpServerConfigRecord {
        MerryFFI.McpServerConfigRecord(
            id: id,
            url: url,
            headers: headers.map { MerryFFI.McpHeaderRecord(name: $0.name, value: $0.value) },
            tools: tools,
            proxyPolicy: proxyPolicy?.toFFI()
        )
    }
}

/// Value-type configuration bundle for constructing or resuming an [`Agent`].
public struct AgentConfiguration: Sendable, Equatable, Hashable {
    public var provider: Provider
    public var compactionProvider: Provider?
    public var promptProfile: PromptProfile?
    public var generation: GenerationConfig?
    public var workspace: WorkspaceConfig?
    public var mcpServers: [MCPServerConfig]
    public var sessionStorePath: String?
    public var sessionLock: Bool?
    public var historyRetention: HistoryRetention?
    public var maxModelTurns: Int?
    public var structuredOutputRetries: Int?
    public var contextWindowTokens: UInt64?
    public var compaction: CompactionConfig?
    public var eventBufferSize: Int?

    public init(
        provider: Provider,
        instructions: String? = nil,
        promptProfile: PromptProfile? = nil,
        generation: GenerationConfig? = nil,
        workspace: WorkspaceConfig? = nil,
        mcpServers: [MCPServerConfig] = [],
        sessionStorePath: String? = nil,
        sessionLock: Bool? = nil,
        historyRetention: HistoryRetention? = nil,
        maxModelTurns: Int? = nil,
        structuredOutputRetries: Int? = nil,
        contextWindowTokens: UInt64? = nil,
        compaction: CompactionConfig? = nil,
        compactionProvider: Provider? = nil,
        eventBufferSize: Int? = nil
    ) {
        self.provider = provider
        self.compactionProvider = compactionProvider
        if var profile = promptProfile {
            if let instructions, profile.baseInstructions == nil {
                profile.baseInstructions = instructions
            }
            self.promptProfile = profile
        } else if let instructions {
            self.promptProfile = PromptProfile(baseInstructions: instructions)
        } else {
            self.promptProfile = nil
        }
        self.generation = generation
        self.workspace = workspace
        self.mcpServers = mcpServers
        self.sessionStorePath = sessionStorePath
        self.sessionLock = sessionLock
        self.historyRetention = historyRetention
        self.maxModelTurns = maxModelTurns
        self.structuredOutputRetries = structuredOutputRetries
        self.contextWindowTokens = contextWindowTokens
        self.compaction = compaction
        self.eventBufferSize = eventBufferSize
    }
}

/// Tri-state update distinguishing an omitted field, an explicit clear (`null`),
/// and a replacement value for live interactive settings patches.
public enum OptionalUpdate<Value: Sendable & Equatable & Hashable>: Sendable, Equatable, Hashable {
    case unchanged
    case clear
    case set(Value)
}

/// Live settings patch applied to an active [`AgentRun`].
public struct InteractiveSettingsUpdate: Sendable, Equatable, Hashable {
    public var contextWindowTokens: OptionalUpdate<UInt64>
    public var generation: GenerationConfig?
    public var compaction: CompactionConfig?
    public var compactionProvider: OptionalUpdate<Provider>
    public var maxParallelToolCalls: Int?

    public init(
        contextWindowTokens: OptionalUpdate<UInt64> = .unchanged,
        generation: GenerationConfig? = nil,
        compaction: CompactionConfig? = nil,
        compactionProvider: OptionalUpdate<Provider> = .unchanged,
        maxParallelToolCalls: Int? = nil
    ) {
        self.contextWindowTokens = contextWindowTokens
        self.generation = generation
        self.compaction = compaction
        self.compactionProvider = compactionProvider
        self.maxParallelToolCalls = maxParallelToolCalls
    }

    internal func toWireJSON() throws -> String {
        try encodeWireJSON(InteractiveSettingsUpdateWire(update: self))
    }
}

private struct InteractiveSettingsUpdateWire: Encodable {
    let update: InteractiveSettingsUpdate

    private enum CodingKeys: String, CodingKey {
        case contextWindowTokens = "context_window_tokens"
        case generation
        case compaction
        case compactionProvider = "compaction_provider"
        case maxParallelToolCalls = "max_parallel_tool_calls"
    }

    func encode(to encoder: any Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        switch update.contextWindowTokens {
        case .unchanged:
            break
        case .clear:
            try container.encodeNil(forKey: .contextWindowTokens)
        case let .set(tokens):
            try container.encode(tokens, forKey: .contextWindowTokens)
        }
        try container.encodeIfPresent(update.generation, forKey: .generation)
        try container.encodeIfPresent(update.compaction, forKey: .compaction)
        switch update.compactionProvider {
        case .unchanged:
            break
        case .clear:
            try container.encodeNil(forKey: .compactionProvider)
        case let .set(provider):
            try container.encode(try provider.toWire(), forKey: .compactionProvider)
        }
        try container.encodeIfPresent(update.maxParallelToolCalls, forKey: .maxParallelToolCalls)
    }
}
