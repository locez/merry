import Foundation
internal import MerryFFI

/// Running interactive Merry TUI session attached to a virtual VT/ANSI byte stream.
///
/// Choose between two output delivery models:
/// - [`TuiSession.start(configuration:terminal:processRunner:bufferingPolicy:)`]
///   delivers rendered ANSI/VT chunks through an [`AsyncStream<Data>`] that
///   inherits the consumer's actor isolation (ideal for `@MainActor` SwiftUI /
///   UIKit views) without manual `[weak self]` captures.
/// - [`init(configuration:terminal:processRunner:onOutput:)`] invokes a
///   synchronous `@Sendable` callback directly from Rust's render flush path
///   with zero task-scheduling overhead (ideal for thread-safe native terminal
///   emulators).
///
/// Always call [`shutdown()`] followed by `try await wait()` during teardown so
/// the alternate screen and OSC 7501 status sequences flush cleanly.
public final class TuiSession: Sendable {
    private let ffi: MerryFFI.MerryTuiSession
    private let finishOutput: (@Sendable () -> Void)?

    /// Validates `configuration`, enters a virtual terminal, and starts the interactive TUI.
    ///
    /// - Parameters:
    ///   - configuration: Explicit workspace, state, provider, theme, permission, and process config.
    ///   - terminal: Initial virtual terminal geometry and VT protocol toggles.
    ///   - processRunner: Host process runner required when `configuration.processMode == .hostCallback`.
    ///   - bearerTokenProvider: Dynamic bearer token provider required when any provider uses `Provider.chatGPTPlan`.
    ///   - onOutput: Non-blocking sink receiving flushed ANSI/VT byte chunks.
    public convenience init(
        configuration: Configuration,
        terminal: Terminal = Terminal(),
        processRunner: (any ProcessRunner)? = nil,
        bearerTokenProvider: BearerTokenProvider? = nil,
        onOutput: @escaping @Sendable (Data) -> Void
    ) throws {
        try self.init(
            configuration: configuration,
            terminal: terminal,
            processRunner: processRunner,
            bearerTokenProvider: bearerTokenProvider,
            onOutput: onOutput,
            finishOutput: nil
        )
    }

    private init(
        configuration: Configuration,
        terminal: Terminal,
        processRunner: (any ProcessRunner)?,
        bearerTokenProvider: BearerTokenProvider?,
        onOutput: @escaping @Sendable (Data) -> Void,
        finishOutput: (@Sendable () -> Void)?
    ) throws {
        let outputSink = TuiOutputSinkBridge(handler: onOutput)
        let runnerBridge = processRunner.map(ProcessRunnerBridge.init(runner:))
        let tokenBridge = bearerTokenProvider.map(BearerTokenProviderBridge.init(provider:))
        self.finishOutput = finishOutput
        self.ffi = try withMappedError {
            try MerryFFI.MerryTuiSession.spawn(
                config: configuration.toFFI(),
                terminal: terminal.toFFI(),
                outputSink: outputSink,
                processRunner: runnerBridge,
                tokenProvider: tokenBridge
            )
        }
    }

    deinit {
        finishOutput?()
    }

    /// Starts an interactive TUI session delivering flushed VT/ANSI byte chunks
    /// through an [`AsyncStream<Data>`].
    ///
    /// The stream continuation is allocated before entering the virtual
    /// terminal, so initial alternate-screen and layout frames are preserved
    /// even before the caller starts iterating `output`. The stream finishes
    /// automatically when [`wait()`] completes.
    public static func start(
        configuration: Configuration,
        terminal: Terminal = Terminal(),
        processRunner: (any ProcessRunner)? = nil,
        bearerTokenProvider: BearerTokenProvider? = nil,
        bufferingPolicy: AsyncStream<Data>.Continuation.BufferingPolicy = .unbounded
    ) throws -> (session: TuiSession, output: AsyncStream<Data>) {
        let (stream, continuation) = AsyncStream<Data>.makeStream(bufferingPolicy: bufferingPolicy)
        let session = try TuiSession(
            configuration: configuration,
            terminal: terminal,
            processRunner: processRunner,
            bearerTokenProvider: bearerTokenProvider,
            onOutput: { chunk in
                continuation.yield(chunk)
            },
            finishOutput: {
                continuation.finish()
            }
        )
        return (session, stream)
    }

    /// Feeds raw VT/ANSI keyboard, mouse, or paste bytes into the TUI without blocking.
    ///
    /// Throws [`MerryError.terminalQueueFull`] under sustained backpressure or
    /// [`MerryError.terminalClosed`] after teardown.
    public func sendInput(_ bytes: Data) throws {
        try withMappedError {
            try ffi.sendInput(bytes: bytes)
        }
    }

    /// Convenience helper forwarding a raw byte array to [`sendInput(_:)`].
    public func sendInput(_ bytes: [UInt8]) throws {
        try sendInput(Data(bytes))
    }

    /// Convenience helper encoding a UTF-8 string and forwarding it to [`sendInput(_:)`].
    public func sendInput(_ text: String) throws {
        try sendInput(Data(text.utf8))
    }

    /// Updates virtual terminal dimensions (`cols`, `rows`) and delivers a resize event.
    public func resize(cols: UInt16, rows: UInt16) {
        ffi.resize(cols: cols, rows: rows)
    }

    /// Requests graceful shutdown without blocking. Idempotent and safe from UI threads.
    public func shutdown() {
        ffi.shutdown()
    }

    /// Returns whether graceful shutdown has been requested.
    public var isShutdown: Bool {
        ffi.isShutdown()
    }

    /// Awaits full TUI teardown (including OSC 7501 `state=clear` and alt-screen exit).
    ///
    /// Safe to call repeatedly or concurrently; cancelling a `wait()` task does not
    /// tear down or drop the underlying session.
    public func wait() async throws {
        defer { finishOutput?() }
        try await withMappedErrorAsync {
            try await ffi.wait()
        }
    }
}

private final class TuiOutputSinkBridge: MerryFFI.TuiOutputSink, Sendable {
    private let handler: @Sendable (Data) -> Void

    init(handler: @escaping @Sendable (Data) -> Void) {
        self.handler = handler
    }

    func onOutput(bytes: Data) {
        handler(bytes)
    }
}
