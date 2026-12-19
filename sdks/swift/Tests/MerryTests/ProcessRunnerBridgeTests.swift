import Foundation
import os
import Testing
@testable import Merry

private enum ResponderOutcome: Sendable, Equatable {
    case completed(ProcessOutput)
    case failed(String)
    case cancelled
}

private final class RecordingResponder: ProcessExecutionResponding, Sendable {
    private struct State {
        var chunks: [(ProcessOutputStream, Data)] = []
        var outcome: ResponderOutcome?
        var continuation: CheckedContinuation<ResponderOutcome, Never>?
    }

    private let state = OSAllocatedUnfairLock(initialState: State())

    func emitOutput(stream: ProcessOutputStream, bytes: Data) {
        state.withLock { $0.chunks.append((stream, bytes)) }
    }

    func complete(output: ProcessOutput) {
        finish(.completed(output))
    }

    func fail(message: String) {
        finish(.failed(message))
    }

    func cancel() {
        finish(.cancelled)
    }

    private func finish(_ value: ResponderOutcome) {
        let cont: CheckedContinuation<ResponderOutcome, Never>? = state.withLock { s in
            guard s.outcome == nil else {
                return nil
            }
            s.outcome = value
            let waiting = s.continuation
            s.continuation = nil
            return waiting
        }
        cont?.resume(returning: value)
    }

    func waitForOutcome() async -> ResponderOutcome {
        await withCheckedContinuation { cont in
            let existing: ResponderOutcome? = state.withLock { s in
                if let outcome = s.outcome {
                    return outcome
                }
                s.continuation = cont
                return nil
            }
            if let existing {
                cont.resume(returning: existing)
            }
        }
    }

    var streamedChunks: [(ProcessOutputStream, Data)] {
        state.withLock { $0.chunks }
    }
}

@Suite("ProcessRunnerBridge Lifecycle & Cancellation")
struct ProcessRunnerBridgeTests {
    @Test func streamsOutputAndCompletesNormally() async {
        struct EchoRunner: ProcessRunner {
            func run(_ request: ProcessRequest, output: ProcessOutputPipe) async throws -> ProcessOutput {
                output.stdout("out:\(request.summary)")
                output.stderr("err")
                return .exited(0, stdout: "final")
            }
        }

        let bridge = ProcessRunnerBridge(runner: EchoRunner())
        let responder = RecordingResponder()
        let request = ProcessRequest(requestID: "req-1", summary: "echo", argv: ["echo", "hi"])

        bridge.startExecution(request: request, responder: responder)
        let outcome = await responder.waitForOutcome()

        #expect(outcome == .completed(.exited(0, stdout: "final")))
        let chunks = responder.streamedChunks
        #expect(chunks.count == 2)
        #expect(chunks[0].0 == .stdout)
        #expect(String(decoding: chunks[0].1, as: UTF8.self) == "out:echo")
        #expect(chunks[1].0 == .stderr)
        #expect(String(decoding: chunks[1].1, as: UTF8.self) == "err")
    }

    @Test func cancelCancelsInFlightRunnerAndReportsCancelled() async {
        struct HangingRunner: ProcessRunner {
            let started: AsyncStream<Void>.Continuation

            func run(_ request: ProcessRequest, output: ProcessOutputPipe) async throws -> ProcessOutput {
                started.yield()
                try await Task.sleep(for: .seconds(30))
                return .exited(0)
            }
        }

        let (stream, continuation) = AsyncStream<Void>.makeStream()
        let bridge = ProcessRunnerBridge(runner: HangingRunner(started: continuation))
        let responder = RecordingResponder()
        let request = ProcessRequest(requestID: "req-cancel", summary: "sleep", argv: ["sleep", "30"])

        bridge.startExecution(request: request, responder: responder)
        var iterator = stream.makeAsyncIterator()
        _ = await iterator.next()

        bridge.cancel(requestId: "req-cancel")
        let outcome = await responder.waitForOutcome()
        #expect(outcome == .cancelled)
    }

    @Test func thrownErrorReportsFailureToResponder() async {
        struct BoomError: LocalizedError {
            var errorDescription: String? { "ssh transport disconnected" }
        }
        struct FailingRunner: ProcessRunner {
            func run(_ request: ProcessRequest, output: ProcessOutputPipe) async throws -> ProcessOutput {
                throw BoomError()
            }
        }

        let bridge = ProcessRunnerBridge(runner: FailingRunner())
        let responder = RecordingResponder()
        let request = ProcessRequest(requestID: "req-fail", summary: "boom", argv: ["boom"])

        bridge.startExecution(request: request, responder: responder)
        let outcome = await responder.waitForOutcome()
        #expect(outcome == .failed("ssh transport disconnected"))
    }

    @Test func forwardsDefaultAndCustomExtraCommands() {
        struct DefaultRunner: ProcessRunner {
            func run(_ request: ProcessRequest, output: ProcessOutputPipe) async throws -> ProcessOutput {
                .exited(0)
            }
        }
        struct CustomCommandsRunner: ProcessRunner {
            var extraCommands: [String] { ["rg", "fd", "jq"] }

            func run(_ request: ProcessRequest, output: ProcessOutputPipe) async throws -> ProcessOutput {
                .exited(0)
            }
        }

        let defaultBridge = ProcessRunnerBridge(runner: DefaultRunner())
        #expect(defaultBridge.extraCommands().isEmpty)

        let customBridge = ProcessRunnerBridge(runner: CustomCommandsRunner())
        #expect(customBridge.extraCommands() == ["rg", "fd", "jq"])
    }
}
