import Foundation
import os
import Testing
@testable import Merry

private enum TokenResponderOutcome: Sendable, Equatable {
    case resolved(String)
    case failedReauth(String)
    case failedTransient(String)
    case cancelled
}

private final class RecordingTokenResponder: BearerTokenResponding, Sendable {
    private struct State {
        var outcome: TokenResponderOutcome?
        var continuation: CheckedContinuation<TokenResponderOutcome, Never>?
    }

    private let state = OSAllocatedUnfairLock(initialState: State())

    func resolve(accessToken: String) {
        finish(.resolved(accessToken))
    }

    func failReauth(reason: String) {
        finish(.failedReauth(reason))
    }

    func failTransient(reason: String) {
        finish(.failedTransient(reason))
    }

    func cancel() {
        finish(.cancelled)
    }

    private func finish(_ value: TokenResponderOutcome) {
        let cont: CheckedContinuation<TokenResponderOutcome, Never>? = state.withLock { s in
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

    func waitForOutcome() async -> TokenResponderOutcome {
        await withCheckedContinuation { cont in
            let existing: TokenResponderOutcome? = state.withLock { s in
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
}

@Suite("BearerTokenProviderBridge & ChatGPT Plan Value Semantics")
struct BearerTokenProviderBridgeTests {
    @Test func resolvesInitialAndRetryTokensWithExactRejectedToken() async {
        let bridge = BearerTokenProviderBridge { rejectedToken in
            if let rejectedToken {
                return "refreshed-after-\(rejectedToken)"
            }
            return "initial-token"
        }

        let initialResponder = RecordingTokenResponder()
        bridge.startFetch(requestID: "req-1", rejectedToken: nil, responder: initialResponder)
        #expect(await initialResponder.waitForOutcome() == .resolved("initial-token"))

        let retryResponder = RecordingTokenResponder()
        bridge.startFetch(requestID: "req-2", rejectedToken: "initial-token", responder: retryResponder)
        #expect(await retryResponder.waitForOutcome() == .resolved("refreshed-after-initial-token"))
    }

    @Test func cancelCancelsInFlightFetchAndReportsCancelled() async {
        let (stream, continuation) = AsyncStream<Void>.makeStream()
        let bridge = BearerTokenProviderBridge { _ in
            continuation.yield()
            try await Task.sleep(for: .seconds(30))
            return "unreachable"
        }

        let responder = RecordingTokenResponder()
        bridge.startFetch(requestID: "req-cancel", rejectedToken: nil, responder: responder)

        var iterator = stream.makeAsyncIterator()
        _ = await iterator.next()

        bridge.cancel(requestId: "req-cancel")
        #expect(await responder.waitForOutcome() == .cancelled)
    }

    @Test func mapsReauthAndTransientErrorsDistinctly() async {
        let reauthBridge = BearerTokenProviderBridge { _ in
            throw BearerTokenProviderError.reauthRequired("refresh token expired")
        }
        let reauthResponder = RecordingTokenResponder()
        reauthBridge.startFetch(requestID: "req-reauth", rejectedToken: "tok-1", responder: reauthResponder)
        #expect(await reauthResponder.waitForOutcome() == .failedReauth("refresh token expired"))

        let transientBridge = BearerTokenProviderBridge { _ in
            throw BearerTokenProviderError.transient("network offline")
        }
        let transientResponder = RecordingTokenResponder()
        transientBridge.startFetch(requestID: "req-transient", rejectedToken: nil, responder: transientResponder)
        #expect(await transientResponder.waitForOutcome() == .failedTransient("network offline"))
    }

    @Test func chatGPTPlanProviderRemainsPureValueTypeAndIsRejectedInWireJSON() {
        let a = Provider.chatGPTPlan(model: "gpt-5.4", proxyPolicy: .disabled)
        let b = Provider.chatGPTPlan(model: "gpt-5.4", proxyPolicy: .disabled)
        #expect(a == b)
        #expect(Set([a, b]).count == 1)

        let update = InteractiveSettingsUpdate(compactionProvider: .set(a))
        #expect(throws: MerryError.self) {
            _ = try update.toWireJSON()
        }
    }
}
