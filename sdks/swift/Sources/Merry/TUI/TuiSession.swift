import Foundation
internal import MerryFFI

/// Running interactive Merry TUI session attached to a virtual VT/ANSI byte stream.
///
/// The `onOutput` callback is retained by Rust for the lifetime of the session
/// and invoked synchronously whenever the TUI flushes rendered bytes (including
/// OSC 52 clipboard and OSC 7501 status sequences). Capture the owner weakly
/// (`[weak self]`) inside `onOutput` and always call [`shutdown()`] followed by
/// `try await wait()` during teardown so the alternate screen and OSC 7501 state
/// flush cleanly before releasing the session.
public final class TuiSession: Sendable {
    private let ffi: MerryFFI.MerryTuiSession

    /// Validates `configuration`, enters a virtual terminal, and starts the interactive TUI.
    ///
    /// - Parameters:
    ///   - configuration: Explicit workspace, state, provider, theme, permission, and process config.
    ///   - terminal: Initial virtual terminal geometry and VT protocol toggles.
    ///   - processRunner: Host process runner required when `configuration.processMode == .hostCallback`.
    ///   - onOutput: Non-blocking sink receiving flushed ANSI/VT byte chunks.
    public init(
        configuration: Configuration,
        terminal: Terminal = Terminal(),
        processRunner: (any ProcessRunner)? = nil,
        onOutput: @escaping @Sendable (Data) -> Void
    ) throws {
        let outputSink = TuiOutputSinkBridge(handler: onOutput)
        let runnerBridge = processRunner.map(ProcessRunnerBridge.init(runner:))
        self.ffi = try withMappedError {
            try MerryFFI.MerryTuiSession.spawn(
                config: configuration.toFFI(),
                terminal: terminal.toFFI(),
                outputSink: outputSink,
                processRunner: runnerBridge
            )
        }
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
