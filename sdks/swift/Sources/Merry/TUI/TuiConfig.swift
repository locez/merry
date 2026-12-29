import Foundation
internal import MerryFFI

extension TuiSession {
    /// Color depth supported by the host terminal emulator.
    public enum ColorSupport: Sendable, Equatable, Hashable {
        case trueColor
        case ansi256

        internal func toFFI() -> MerryFFI.TerminalColorSupport {
            switch self {
            case .trueColor: return .trueColor
            case .ansi256: return .ansi256
            }
        }
    }

    /// Built-in interactive TUI theme presets.
    public enum Theme: Sendable, Equatable, Hashable {
        case sakura
        case terminal
        case tokyoNight
        case catppuccinMocha
        case nord
        case paperLight
        case everforest
        case starlightInk

        internal func toFFI() -> MerryFFI.TuiThemePreset {
            switch self {
            case .sakura: return .sakura
            case .terminal: return .terminal
            case .tokyoNight: return .tokyoNight
            case .catppuccinMocha: return .catppuccinMocha
            case .nord: return .nord
            case .paperLight: return .paperLight
            case .everforest: return .everforest
            case .starlightInk: return .starlightInk
            }
        }
    }

    /// Permission review mode for tool and process actions inside the interactive TUI.
    public enum PermissionMode: Sendable, Equatable, Hashable {
        case auto
        case ask
        case alwaysApprove
        case deny

        internal func toFFI() -> MerryFFI.TuiPermissionMode {
            switch self {
            case .auto: return .auto
            case .ask: return .ask
            case .alwaysApprove: return .alwaysApprove
            case .deny: return .deny
            }
        }
    }

    /// Fallback behavior when [`PermissionMode.auto`] cannot approve an action.
    public enum AutoFallback: Sendable, Equatable, Hashable {
        case ask
        case deny

        internal func toFFI() -> MerryFFI.TuiAutoFallback {
            switch self {
            case .ask: return .ask
            case .deny: return .deny
            }
        }
    }

    /// Session launch mode when starting an interactive TUI session.
    public enum LaunchMode: Sendable, Equatable, Hashable {
        case new
        case resumePicker
        case resumeSession(sessionID: String)

        internal func toFFI() -> MerryFFI.TuiLaunchMode {
            switch self {
            case .new: return .new
            case .resumePicker: return .resumePicker
            case let .resumeSession(sessionID): return .resumeSession(sessionId: sessionID)
            }
        }
    }

    /// Shell/process execution strategy for a virtual-terminal TUI session.
    public enum ProcessMode: Sendable, Equatable, Hashable {
        /// Disables shell execution (fail-closed) while keeping in-process workspace/MCP tools.
        case disabled
        /// Delegates shell execution to the caller-supplied [`ProcessRunner`].
        case hostCallback
        /// Uses Merry's native local process backend without OS sandboxing.
        case localUnrestricted
        /// Uses Merry's native local process backend with OS workspace sandboxing
        /// (fails closed when the `sandbox` feature or platform support is unavailable).
        case localSandboxed

        internal func toFFI() -> MerryFFI.TuiProcessMode {
            switch self {
            case .disabled: return .disabled
            case .hostCallback: return .hostCallback
            case .localUnrestricted: return .localUnrestricted
            case .localSandboxed: return .localSandboxed
            }
        }
    }

    /// Virtual terminal dimensions and VT protocol toggles.
    public struct Terminal: Sendable, Equatable, Hashable {
        public var cols: UInt16
        public var rows: UInt16
        public var colorSupport: ColorSupport?
        public var mouseCapture: Bool?
        public var kittyKeyboard: Bool?
        public var emitProgramStatus: Bool?
        public var inputChannelCapacity: UInt64?

        public init(
            cols: UInt16 = 80,
            rows: UInt16 = 24,
            colorSupport: ColorSupport? = nil,
            mouseCapture: Bool? = nil,
            kittyKeyboard: Bool? = nil,
            emitProgramStatus: Bool? = nil,
            inputChannelCapacity: UInt64? = nil
        ) {
            self.cols = cols
            self.rows = rows
            self.colorSupport = colorSupport
            self.mouseCapture = mouseCapture
            self.kittyKeyboard = kittyKeyboard
            self.emitProgramStatus = emitProgramStatus
            self.inputChannelCapacity = inputChannelCapacity
        }

        internal func toFFI() -> MerryFFI.VirtualTerminalOptions {
            MerryFFI.VirtualTerminalOptions(
                cols: cols,
                rows: rows,
                colorSupport: colorSupport?.toFFI(),
                mouseCapture: mouseCapture,
                kittyKeyboard: kittyKeyboard,
                emitProgramStatus: emitProgramStatus,
                inputChannelCapacity: inputChannelCapacity
            )
        }
    }

    /// Complete host-injected launch configuration for [`TuiSession`].
    public struct Configuration: Sendable, Equatable, Hashable {
        public var workspaceRoot: String
        public var stateDir: String
        public var memoryDir: String?
        public var disableDurableMemory: Bool
        public var workspaceWritable: Bool
        public var provider: Provider
        public var providerAlias: String?
        public var generation: GenerationConfig?
        public var compactionProvider: Provider?
        public var approvalReviewProvider: Provider?
        public var mcpServers: [MCPServerConfig]
        public var theme: Theme?
        public var launchMode: LaunchMode
        public var permissionMode: PermissionMode
        public var autoFallback: AutoFallback
        public var skipWorkspaceTrust: Bool
        public var processMode: ProcessMode

        public init(
            workspaceRoot: String,
            stateDir: String,
            memoryDir: String? = nil,
            disableDurableMemory: Bool = false,
            workspaceWritable: Bool = true,
            provider: Provider,
            providerAlias: String? = nil,
            generation: GenerationConfig? = nil,
            compactionProvider: Provider? = nil,
            approvalReviewProvider: Provider? = nil,
            mcpServers: [MCPServerConfig] = [],
            theme: Theme? = nil,
            launchMode: LaunchMode = .new,
            permissionMode: PermissionMode = .auto,
            autoFallback: AutoFallback = .ask,
            skipWorkspaceTrust: Bool = false,
            processMode: ProcessMode = .disabled
        ) {
            self.workspaceRoot = workspaceRoot
            self.stateDir = stateDir
            self.memoryDir = memoryDir
            self.disableDurableMemory = disableDurableMemory
            self.workspaceWritable = workspaceWritable
            self.provider = provider
            self.providerAlias = providerAlias
            self.generation = generation
            self.compactionProvider = compactionProvider
            self.approvalReviewProvider = approvalReviewProvider
            self.mcpServers = mcpServers
            self.theme = theme
            self.launchMode = launchMode
            self.permissionMode = permissionMode
            self.autoFallback = autoFallback
            self.skipWorkspaceTrust = skipWorkspaceTrust
            self.processMode = processMode
        }

        /// Creates a launch configuration from Foundation file [`URL`]s without
        /// requiring callers to extract paths manually.
        public init(
            workspaceRoot: URL,
            stateDir: URL,
            memoryDir: URL? = nil,
            disableDurableMemory: Bool = false,
            workspaceWritable: Bool = true,
            provider: Provider,
            providerAlias: String? = nil,
            generation: GenerationConfig? = nil,
            compactionProvider: Provider? = nil,
            approvalReviewProvider: Provider? = nil,
            mcpServers: [MCPServerConfig] = [],
            theme: Theme? = nil,
            launchMode: LaunchMode = .new,
            permissionMode: PermissionMode = .auto,
            autoFallback: AutoFallback = .ask,
            skipWorkspaceTrust: Bool = false,
            processMode: ProcessMode = .disabled
        ) {
            self.init(
                workspaceRoot: workspaceRoot.path(percentEncoded: false),
                stateDir: stateDir.path(percentEncoded: false),
                memoryDir: memoryDir?.path(percentEncoded: false),
                disableDurableMemory: disableDurableMemory,
                workspaceWritable: workspaceWritable,
                provider: provider,
                providerAlias: providerAlias,
                generation: generation,
                compactionProvider: compactionProvider,
                approvalReviewProvider: approvalReviewProvider,
                mcpServers: mcpServers,
                theme: theme,
                launchMode: launchMode,
                permissionMode: permissionMode,
                autoFallback: autoFallback,
                skipWorkspaceTrust: skipWorkspaceTrust,
                processMode: processMode
            )
        }

        internal func toFFI() throws -> MerryFFI.TuiSessionConfig {
            try MerryFFI.TuiSessionConfig(
                workspaceRoot: workspaceRoot,
                stateDir: stateDir,
                memoryDir: memoryDir,
                disableDurableMemory: disableDurableMemory,
                workspaceWritable: workspaceWritable,
                provider: provider.toFFI(),
                providerAlias: providerAlias,
                generation: generation?.toFFI(),
                compactionProvider: compactionProvider?.toFFI(),
                approvalReviewProvider: approvalReviewProvider?.toFFI(),
                mcpServers: mcpServers.map { $0.toFFI() },
                themePreset: theme?.toFFI(),
                launchMode: launchMode.toFFI(),
                permissionMode: permissionMode.toFFI(),
                autoFallback: autoFallback.toFFI(),
                skipWorkspaceTrust: skipWorkspaceTrust,
                processMode: processMode.toFFI()
            )
        }
    }
}
