import Foundation
import os
import Testing
@testable import Merry

private final class ScriptedPumpSource: EventPumpSource, Sendable {
    private struct State {
        var queue: [PumpMessage]
        var submittedHookDecisions: [(String, String)] = []
        var failedHookInvocations: [(String, String)] = []
        var submitHookError: MerryError?
    }

    private let state: OSAllocatedUnfairLock<State>

    init(messages: [PumpMessage], submitHookError: MerryError? = nil) {
        self.state = OSAllocatedUnfairLock(
            initialState: State(queue: messages, submitHookError: submitHookError)
        )
    }

    func nextPumpMessage() async throws -> PumpMessage? {
        state.withLock { s in
            s.queue.isEmpty ? nil : s.queue.removeFirst()
        }
    }

    func submitPumpToolResults(batchID: String, results: [ToolResult]) async throws {}

    func submitPumpHookDecision(invocationID: String, decisionJSON: String) async throws {
        let error: MerryError? = state.withLock { s in
            s.submittedHookDecisions.append((invocationID, decisionJSON))
            return s.submitHookError
        }
        if let error {
            throw error
        }
    }

    func failPumpHookInvocation(invocationID: String, message: String) async throws {
        state.withLock { $0.failedHookInvocations.append((invocationID, message)) }
    }

    func requestPumpCancel() {}

    var failedHooks: [(String, String)] {
        state.withLock { $0.failedHookInvocations }
    }

    var submittedHooks: [(String, String)] {
        state.withLock { $0.submittedHookDecisions }
    }
}

private let sampleBeforeModelHookJSON = """
{
  "id": "hook-1",
  "request": {
    "point": "before_model_step",
    "session_id": "s-1",
    "model_turn": 1,
    "max_model_turns": 4,
    "session_usage": null,
    "generation_config": {
      "max_output_tokens": null,
      "parallel_tool_calls": "auto"
    }
  }
}
"""

@Suite("EventPump Hook Error Isolation")
struct EventPumpTests {
    @Test func throwingUserHookCallsFailHookInvocationAndContinuesStream() async throws {
        struct PolicyError: LocalizedError {
            var errorDescription: String? { "hook policy rejected" }
        }

        let source = ScriptedPumpSource(messages: [
            .hookInvocation(invocationID: "hook-1", invocationJSON: sampleBeforeModelHookJSON),
            .event(eventJSON: #"{"type":"closed"}"#),
        ])
        let hooks = Hooks(beforeModelStep: { _ in throw PolicyError() })

        var received: [RuntimeEvent] = []
        for try await event in makeEventStream(source: source, tools: ToolRegistry(), hooks: hooks) {
            received.append(event)
        }

        #expect(received == [.closed])
        #expect(source.submittedHooks.isEmpty)
        #expect(source.failedHooks.count == 1)
        #expect(source.failedHooks[0].0 == "hook-1")
        #expect(source.failedHooks[0].1 == "hook policy rejected")
    }

    @Test func submitHookDecisionFailurePropagatesWithoutCallingFailHookInvocation() async throws {
        let rejected = MerryError.diagnostic(
            MerryErrorInfo(
                code: "protocol.invalid_hook_decision",
                domain: .runtime,
                retryability: .notRetryable,
                message: "decision rejected by runtime"
            )
        )
        let source = ScriptedPumpSource(
            messages: [
                .hookInvocation(invocationID: "hook-1", invocationJSON: sampleBeforeModelHookJSON),
            ],
            submitHookError: rejected
        )
        let hooks = Hooks(beforeModelStep: { _ in .continue() })

        do {
            for try await _ in makeEventStream(source: source, tools: ToolRegistry(), hooks: hooks) {}
            Issue.record("Expected submitHookDecision error to propagate")
        } catch let error as MerryError {
            #expect(error == rejected)
        }

        #expect(source.submittedHooks.count == 1)
        #expect(source.failedHooks.isEmpty)
    }
}
