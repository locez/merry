import Foundation
internal import MerryFFI
import os

/// Async closure resolving a bearer access token for Sign in with ChatGPT
/// (`Provider.chatGPTPlan`).
///
/// `rejectedToken` is `nil` on initial/proactive fetch, or the exact access
/// token rejected with HTTP 401 on retry so callers can force-refresh or
/// deduplicate concurrent token rotations.
public typealias BearerTokenProvider = @Sendable (_ rejectedToken: String?) async throws -> String

/// Typed error a [`BearerTokenProvider`] closure may throw to explicitly
/// distinguish re-authentication failures from transient errors.
public enum BearerTokenProviderError: Error, Sendable, Equatable, Hashable, LocalizedError {
    /// Existing credentials can no longer be refreshed; the user must sign in again.
    case reauthRequired(String)
    /// Temporary network or identity-provider error; existing credentials should be preserved.
    case transient(String)

    public var errorDescription: String? {
        switch self {
        case let .reauthRequired(reason), let .transient(reason):
            return reason
        }
    }
}

internal protocol BearerTokenResponding: Sendable {
    func resolve(accessToken: String)
    func failReauth(reason: String)
    func failTransient(reason: String)
    func cancel()
}

private struct FFIBearerTokenResponderAdapter: BearerTokenResponding {
    let responder: MerryFFI.BearerTokenResponder

    func resolve(accessToken: String) {
        responder.resolve(accessToken: accessToken)
    }

    func failReauth(reason: String) {
        responder.failReauth(reason: reason)
    }

    func failTransient(reason: String) {
        responder.failTransient(reason: reason)
    }

    func cancel() {
        responder.cancel()
    }
}

internal final class BearerTokenProviderBridge: MerryFFI.HostBearerTokenProvider, Sendable {
    private enum SlotState {
        case pending
        case running(Task<Void, Never>)
        case cancelledBeforeStart
        case finished
    }

    private let provider: BearerTokenProvider
    private let slots = OSAllocatedUnfairLock<[String: SlotState]>(initialState: [:])

    internal init(provider: @escaping BearerTokenProvider) {
        self.provider = provider
    }

    internal func start(
        request: MerryFFI.HostBearerTokenRequest,
        responder: MerryFFI.BearerTokenResponder
    ) {
        startFetch(
            requestID: request.requestId,
            rejectedToken: request.rejectedToken,
            responder: FFIBearerTokenResponderAdapter(responder: responder)
        )
    }

    internal func startFetch(
        requestID: String,
        rejectedToken: String?,
        responder: any BearerTokenResponding
    ) {
        let provider = self.provider
        slots.withLock { $0[requestID] = .pending }

        let task = Task { [weak self] in
            defer {
                self?.markFinished(requestID: requestID)
            }
            if Task.isCancelled {
                responder.cancel()
                return
            }
            do {
                let token = try await provider(rejectedToken)
                if Task.isCancelled {
                    responder.cancel()
                } else {
                    responder.resolve(accessToken: token)
                }
            } catch is CancellationError {
                responder.cancel()
            } catch let error as BearerTokenProviderError {
                if Task.isCancelled {
                    responder.cancel()
                } else {
                    switch error {
                    case let .reauthRequired(reason):
                        responder.failReauth(reason: reason)
                    case let .transient(reason):
                        responder.failTransient(reason: reason)
                    }
                }
            } catch let error as MerryError {
                if Task.isCancelled {
                    responder.cancel()
                } else if error.info?.retryability == .userActionRequired {
                    responder.failReauth(reason: error.localizedDescription)
                } else {
                    responder.failTransient(reason: error.localizedDescription)
                }
            } catch {
                if Task.isCancelled {
                    responder.cancel()
                } else {
                    responder.failTransient(reason: error.localizedDescription)
                }
            }
        }

        attachTask(requestID: requestID, task: task)
    }

    internal func cancel(requestId: String) {
        let taskToCancel: Task<Void, Never>? = slots.withLock { state in
            switch state[requestId] {
            case .pending:
                state[requestId] = .cancelledBeforeStart
                return nil
            case let .running(task):
                state.removeValue(forKey: requestId)
                return task
            case .cancelledBeforeStart, .finished, .none:
                return nil
            }
        }
        taskToCancel?.cancel()
    }

    private func attachTask(requestID: String, task: Task<Void, Never>) {
        let shouldCancel: Bool = slots.withLock { state in
            switch state[requestID] {
            case .pending:
                state[requestID] = .running(task)
                return false
            case .cancelledBeforeStart:
                state.removeValue(forKey: requestID)
                return true
            case .finished, .running, .none:
                state.removeValue(forKey: requestID)
                return false
            }
        }
        if shouldCancel {
            task.cancel()
        }
    }

    private func markFinished(requestID: String) {
        slots.withLock { state in
            if case .pending = state[requestID] {
                state[requestID] = .finished
            } else {
                state.removeValue(forKey: requestID)
            }
        }
    }
}
