import Foundation
internal import MerryFFI
import os

internal enum PumpMessage: Sendable {
    case event(eventJSON: String)
    case toolInvocations(batchID: String, invocations: [ToolCall])
    case hookInvocation(invocationID: String, invocationJSON: String)

    internal init(ffi: MerryFFI.AgentRunMessage) {
        switch ffi {
        case let .event(eventJSON):
            self = .event(eventJSON: eventJSON)
        case let .toolInvocations(batchID, invocations):
            self = .toolInvocations(batchID: batchID, invocations: invocations.map(ToolCall.init(ffi:)))
        case let .hookInvocation(invocationID, _, invocationJSON):
            self = .hookInvocation(invocationID: invocationID, invocationJSON: invocationJSON)
        }
    }
}

internal protocol EventPumpSource: Sendable {
    func nextPumpMessage() async throws -> PumpMessage?
    func submitPumpToolResults(batchID: String, results: [ToolResult]) async throws
    func submitPumpHookDecision(invocationID: String, decisionJSON: String) async throws
    func failPumpHookInvocation(invocationID: String, message: String) async throws
    func requestPumpCancel()
}

extension MerryFFI.MerryAgentRun: EventPumpSource {
    internal func nextPumpMessage() async throws -> PumpMessage? {
        try await nextMessage().map(PumpMessage.init(ffi:))
    }

    internal func submitPumpToolResults(batchID: String, results: [ToolResult]) async throws {
        _ = try await submitToolResults(batchId: batchID, results: results.map { $0.toFFI() })
    }

    internal func submitPumpHookDecision(invocationID: String, decisionJSON: String) async throws {
        try await submitHookDecision(invocationId: invocationID, decisionJson: decisionJSON)
    }

    internal func failPumpHookInvocation(invocationID: String, message: String) async throws {
        try await failHookInvocation(invocationId: invocationID, message: message)
    }

    internal func requestPumpCancel() {
        requestCancel()
    }
}

internal func makeEventStream<Source: EventPumpSource>(
    source: Source,
    tools: ToolRegistry,
    hooks: Hooks
) -> AsyncThrowingStream<RuntimeEvent, any Error> {
    AsyncThrowingStream { continuation in
        let driver = Task {
            await withTaskCancellationHandler {
                do {
                    while !Task.isCancelled {
                        guard let message = try await withMappedErrorAsync({
                            try await source.nextPumpMessage()
                        }) else {
                            break
                        }
                        switch message {
                        case let .event(eventJSON):
                            let event = try decodeWireJSON(RuntimeEvent.self, from: eventJSON)
                            continuation.yield(event)
                        case let .toolInvocations(batchID, invocations):
                            let batch = ToolCallBatch(batchID: batchID, invocations: invocations)
                            let results = await tools.execute(batch: batch)
                            try await withMappedErrorAsync {
                                try await source.submitPumpToolResults(
                                    batchID: batchID,
                                    results: results
                                )
                            }
                        case let .hookInvocation(invocationID, invocationJSON):
                            let invocation = try decodeWireJSON(
                                HookInvocation.self,
                                from: invocationJSON
                            )
                            let decisionJSON: String
                            do {
                                let decision = try await hooks.evaluate(invocation)
                                decisionJSON = try decision.toWireJSON()
                            } catch {
                                try await withMappedErrorAsync {
                                    try await source.failPumpHookInvocation(
                                        invocationID: invocationID,
                                        message: error.localizedDescription
                                    )
                                }
                                continue
                            }
                            try await withMappedErrorAsync {
                                try await source.submitPumpHookDecision(
                                    invocationID: invocationID,
                                    decisionJSON: decisionJSON
                                )
                            }
                        }
                    }
                    continuation.finish()
                } catch {
                    continuation.finish(throwing: mapFFIError(error))
                }
            } onCancel: {
                source.requestPumpCancel()
            }
        }

        continuation.onTermination = { termination in
            if case .cancelled = termination {
                source.requestPumpCancel()
            }
            driver.cancel()
        }
    }
}

/// Unified agent run handle for single-task streams and long-lived sessions,
/// with automatic host-tool and lifecycle-hook dispatch, queued user inputs,
/// steering, and live runtime controls.
public final class AgentRun: Sendable {
    private let ffi: MerryFFI.MerryAgentRun
    private let tools: ToolRegistry
    private let hooks: Hooks
    private let isSession: Bool
    private let streamStarted = OSAllocatedUnfairLock(initialState: false)

    internal init(
        ffi: MerryFFI.MerryAgentRun,
        tools: ToolRegistry,
        hooks: Hooks,
        isSession: Bool = false
    ) {
        self.ffi = ffi
        self.tools = tools
        self.hooks = hooks
        self.isSession = isSession
    }

    private func ensureBoundedRun(_ operation: String) throws {
        guard !isSession else {
            throw MerryError.diagnostic(
                MerryErrorInfo(
                    code: "runtime.session_run_unsupported_operation",
                    domain: .runtime,
                    retryability: .notRetryable,
                    message: "\(operation)() is only available on single-turn runs from Agent.stream(); use close() or interrupt() on long-lived sessions from Agent.startSession()."
                )
            )
        }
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

    /// Single-consumer async stream of runtime events.
    ///
    /// Cancelling the consuming Swift `Task` or exiting iteration early automatically
    /// calls `requestCancel()` on the Rust run handle.
    public var events: AsyncThrowingStream<RuntimeEvent, any Error> {
        guard claimEventStream() else {
            return AsyncThrowingStream { continuation in
                continuation.finish(
                    throwing: MerryError.diagnostic(
                        MerryErrorInfo(
                            code: "runtime.run_stream_already_consumed",
                            domain: .runtime,
                            retryability: .notRetryable,
                            message: "AgentRun.events is single-consumer and has already been started."
                        )
                    )
                )
            }
        }
        return makeEventStream(source: ffi, tools: tools, hooks: hooks)
    }

    /// Requests cooperative cancellation synchronously without blocking.
    public func requestCancel() {
        ffi.requestCancel()
    }

    /// Returns the durable terminal [`RunResult`] after a bounded run finishes.
    public func result() async throws -> RunResult {
        try ensureBoundedRun("result")
        let json = try await withMappedErrorAsync {
            try await ffi.result()
        }
        return try decodeWireJSON(RunResult.self, from: json)
    }

    /// Cancels a bounded run cooperatively and returns its durable terminal [`RunResult`].
    public func cancel() async throws -> RunResult {
        try ensureBoundedRun("cancel")
        let json = try await withMappedErrorAsync {
            try await ffi.cancel()
        }
        return try decodeWireJSON(RunResult.self, from: json)
    }

    /// Enqueues one user message into the run's input queue.
    @discardableResult
    public func send(
        _ text: String,
        attachments: [MediaAttachment] = [],
        ephemeralContext: EphemeralContext? = nil
    ) async throws -> InteractiveInputItem {
        let item = try await withMappedErrorAsync {
            try await ffi.submitInput(
                text: text,
                attachments: attachments.map { $0.toFFI() },
                ephemeralContext: ephemeralContext?.toFFI()
            )
        }
        return InteractiveInputItem(ffi: item)
    }

    /// Submits a steering message injected at the next safe step boundary.
    @discardableResult
    public func steer(
        _ text: String,
        attachments: [MediaAttachment] = []
    ) async throws -> InteractiveInputItem {
        let item = try await withMappedErrorAsync {
            try await ffi.steerInput(
                text: text,
                attachments: attachments.map { $0.toFFI() }
            )
        }
        return InteractiveInputItem(ffi: item)
    }

    /// Queues a follow-up message to run after the active turn completes.
    @discardableResult
    public func queue(
        _ text: String,
        attachments: [MediaAttachment] = []
    ) async throws -> InteractiveInputItem {
        let item = try await withMappedErrorAsync {
            try await ffi.queueInput(
                text: text,
                attachments: attachments.map { $0.toFFI() }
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

    /// Clears pause state and dispatches pending queued user inputs when idle.
    public func flushQueue() async throws {
        try await withMappedErrorAsync {
            try await ffi.flush()
        }
    }

    /// Returns a snapshot of the pending input queue and pause state.
    public func queueSnapshot() async throws -> InteractiveInputSnapshot {
        let snapshot = try await withMappedErrorAsync {
            try await ffi.inputSnapshot()
        }
        return InteractiveInputSnapshot(ffi: snapshot)
    }

    /// Interrupts the currently active turn without closing a session run.
    public func interrupt() async throws {
        try await withMappedErrorAsync {
            try await ffi.interrupt()
        }
    }

    /// Saves the session to `path` (or the previously configured session store).
    public func saveSession(path: String? = nil) async throws {
        try await withMappedErrorAsync {
            try await ffi.saveSession(path: path)
        }
    }

    /// Saves the session to a Foundation file [`URL`].
    public func saveSession(url: URL) async throws {
        try await saveSession(path: url.path(percentEncoded: false))
    }

    /// Applies a live settings update at the next model-request boundary.
    public func updateSettings(_ update: InteractiveSettingsUpdate) async throws {
        let json = try update.toWireJSON()
        try await withMappedErrorAsync {
            try await ffi.updateSettings(settingsJson: json)
        }
    }

    /// Compacts context inside the run at an idle boundary.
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

    /// Closes the run, draining buffered events and releasing the session permit.
    public func close() async throws {
        try await withMappedErrorAsync {
            try await ffi.close()
        }
    }
}

/// Low-level message emitted by [`ManualAgentRun.nextMessage()`].
public enum ManualRunMessage: Sendable, Equatable {
    case event(RuntimeEvent)
    case toolInvocations(ToolCallBatch)
    case hookInvocation(HookInvocation)
}

/// Low-level single-task run handle exposing explicit pull-based handoff for
/// runtime events, tool batches, and hook invocations.
public final class ManualAgentRun: Sendable {
    private let ffi: MerryFFI.MerryAgentRun

    internal init(ffi: MerryFFI.MerryAgentRun) {
        self.ffi = ffi
    }

    /// Pulls the next runtime event, host-tool batch, or subscribed hook invocation.
    public func nextMessage() async throws -> ManualRunMessage? {
        guard let message = try await withMappedErrorAsync({
            try await ffi.nextMessage()
        }) else {
            return nil
        }
        switch message {
        case let .event(eventJSON):
            return .event(try decodeWireJSON(RuntimeEvent.self, from: eventJSON))
        case let .toolInvocations(batchID, invocations):
            return .toolInvocations(
                ToolCallBatch(
                    batchID: batchID,
                    invocations: invocations.map(ToolCall.init(ffi:))
                )
            )
        case let .hookInvocation(_, _, invocationJSON):
            return .hookInvocation(try decodeWireJSON(HookInvocation.self, from: invocationJSON))
        }
    }

    /// Submits the ordered result set for an active tool invocation batch.
    public func submitToolResults(
        batchID: String,
        results: [ToolResult]
    ) async throws -> ToolSubmission {
        let status = try await withMappedErrorAsync {
            try await ffi.submitToolResults(
                batchId: batchID,
                results: results.map { $0.toFFI() }
            )
        }
        return ToolSubmission(ffi: status)
    }

    /// Submits a typed [`HookDecision`] for an active hook invocation.
    public func submitHookDecision(invocationID: String, decision: HookDecision) async throws {
        let decisionJSON = try decision.toWireJSON()
        try await withMappedErrorAsync {
            try await ffi.submitHookDecision(invocationId: invocationID, decisionJson: decisionJSON)
        }
    }

    /// Reports a fail-closed host hook error for an active hook invocation.
    public func failHookInvocation(invocationID: String, message: String) async throws {
        try await withMappedErrorAsync {
            try await ffi.failHookInvocation(invocationId: invocationID, message: message)
        }
    }

    /// Requests cooperative cancellation synchronously without blocking.
    public func requestCancel() {
        ffi.requestCancel()
    }

    /// Returns the durable terminal [`RunResult`].
    public func result() async throws -> RunResult {
        let json = try await withMappedErrorAsync {
            try await ffi.result()
        }
        return try decodeWireJSON(RunResult.self, from: json)
    }

    /// Cancels the run and waits for its durable terminal [`RunResult`].
    public func cancel() async throws -> RunResult {
        let json = try await withMappedErrorAsync {
            try await ffi.cancel()
        }
        return try decodeWireJSON(RunResult.self, from: json)
    }
}
