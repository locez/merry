import Foundation
internal import MerryFFI
import os

/// Long-lived interactive agent session bridging event streaming, queued user
/// inputs, and live runtime controls.
public final class InteractiveSession: Sendable {
    private let ffi: MerryFFI.MerryInteractiveRun
    private let tools: ToolRegistry
    private let hooks: Hooks
    private let streamStarted = OSAllocatedUnfairLock(initialState: false)

    internal init(ffi: MerryFFI.MerryInteractiveRun, tools: ToolRegistry, hooks: Hooks) {
        self.ffi = ffi
        self.tools = tools
        self.hooks = hooks
    }

    private func claimEventStream() -> Bool {
        streamStarted.withLock { started in
            if started {
                return false
            }
            started = true
            return true
        }
    }

    /// Single-consumer async stream of interactive runtime events.
    ///
    /// Automatically executes registered Swift bridge tools and lifecycle hooks.
    public var events: AsyncThrowingStream<RuntimeEvent, any Error> {
        guard claimEventStream() else {
            return AsyncThrowingStream { continuation in
                continuation.finish(
                    throwing: MerryError.diagnostic(
                        MerryErrorInfo(
                            code: "runtime.interactive_stream_already_consumed",
                            domain: .runtime,
                            retryability: .notRetryable,
                            message: "InteractiveSession.events is single-consumer and has already been started."
                        )
                    )
                )
            }
        }
        return makeEventStream(source: ffi, tools: tools, hooks: hooks)
    }

    /// Enqueues one user message into the interactive input queue.
    @discardableResult
    public func send(
        _ text: String,
        ephemeralContext: EphemeralContext? = nil
    ) async throws -> InteractiveInputItem {
        let item = try await withMappedErrorAsync {
            try await ffi.submitInput(
                text: text,
                ephemeralContext: ephemeralContext?.toFFI()
            )
        }
        return InteractiveInputItem(ffi: item)
    }

    /// Updates a pending queued input item in place before it is dispatched.
    public func updateInput(id: UInt64, text: String) async throws {
        try await withMappedErrorAsync {
            try await ffi.updateInput(inputId: id, text: text)
        }
    }

    /// Removes a pending queued input item before it is dispatched.
    public func removeInput(id: UInt64) async throws {
        try await withMappedErrorAsync {
            try await ffi.removeInput(inputId: id)
        }
    }

    /// Pauses or resumes automatic draining of queued user inputs.
    public func setPaused(_ paused: Bool) async throws {
        try await withMappedErrorAsync {
            try await ffi.setPaused(paused: paused)
        }
    }

    /// Clears all pending queued user inputs.
    public func flushQueue() async throws {
        try await withMappedErrorAsync {
            try await ffi.flush()
        }
    }

    /// Returns a snapshot of the pending input queue and pause state.
    public func queueSnapshot() async throws -> InteractiveInputSnapshot {
        let snapshot = try await withMappedErrorAsync {
            try await ffi.snapshot()
        }
        return InteractiveInputSnapshot(ffi: snapshot)
    }

    /// Interrupts the currently active turn without closing the interactive session.
    public func interrupt() async throws {
        try await withMappedErrorAsync {
            try await ffi.interrupt()
        }
    }

    /// Saves the interactive session to `path` (or the previously configured session store).
    public func saveSession(path: String? = nil) async throws {
        try await withMappedErrorAsync {
            try await ffi.saveSession(path: path)
        }
    }

    /// Saves the interactive session to a Foundation file [`URL`].
    public func saveSession(url: URL) async throws {
        try await saveSession(path: url.path(percentEncoded: false))
    }

    /// Applies a live settings update to the interactive session.
    public func updateSettings(_ update: InteractiveSettingsUpdate) async throws {
        let json = try update.toWireJSON()
        try await withMappedErrorAsync {
            try await ffi.updateSettings(settingsJson: json)
        }
    }

    /// Compacts context inside the interactive session.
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

    /// Requests cooperative cancellation synchronously without blocking.
    public func requestCancel() {
        ffi.requestCancel()
    }

    /// Closes the interactive session, draining buffered events and releasing the session permit.
    public func close() async throws {
        try await withMappedErrorAsync {
            try await ffi.close()
        }
    }
}
