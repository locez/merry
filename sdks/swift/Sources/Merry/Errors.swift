import Foundation
internal import MerryFFI

/// Provider-neutral SDK error domain matching `merry_core::MerryErrorDomain`.
public enum MerryErrorDomain: String, Sendable, Equatable, Hashable, Codable {
    case config
    case provider
    case runtime
    case tool
    case policy
    case context
    case compaction
    case sandbox
    case `internal`

    internal init(ffi: MerryFFI.MerryErrorDomainKind) {
        switch ffi {
        case .config: self = .config
        case .provider: self = .provider
        case .runtime: self = .runtime
        case .tool: self = .tool
        case .policy: self = .policy
        case .context: self = .context
        case .compaction: self = .compaction
        case .sandbox: self = .sandbox
        case .`internal`: self = .`internal`
        }
    }
}

/// Provider-neutral retry guidance matching `merry_core::MerryRetryability`.
public enum MerryRetryability: String, Sendable, Equatable, Hashable, Codable {
    case retryable
    case notRetryable = "not_retryable"
    case userActionRequired = "user_action_required"
    case cancelled
    case unknown

    internal init(ffi: MerryFFI.MerryRetryabilityKind) {
        switch ffi {
        case .retryable: self = .retryable
        case .notRetryable: self = .notRetryable
        case .userActionRequired: self = .userActionRequired
        case .cancelled: self = .cancelled
        case .unknown: self = .unknown
        }
    }
}

/// Structured diagnostic metadata returned across the Merry FFI boundary.
public struct MerryErrorInfo: Sendable, Equatable, Hashable {
    public let code: String
    public let domain: MerryErrorDomain
    public let retryability: MerryRetryability
    public let message: String
    public let hint: String?
    public let context: [String: String]

    public init(
        code: String,
        domain: MerryErrorDomain,
        retryability: MerryRetryability,
        message: String,
        hint: String? = nil,
        context: [String: String] = [:]
    ) {
        self.code = code
        self.domain = domain
        self.retryability = retryability
        self.message = message
        self.hint = hint
        self.context = context
    }
}

/// Typed errors thrown by the Merry Swift SDK.
public enum MerryError: Error, Sendable, Equatable, Hashable, LocalizedError {
    /// Structured Merry diagnostic raised by configuration, provider, runtime, or FFI validation.
    case diagnostic(MerryErrorInfo)
    /// Session store lock is currently held by another process or session handle.
    case sessionLocked(sessionID: String?, info: MerryErrorInfo)
    /// Virtual terminal session has shut down or been dropped.
    case terminalClosed
    /// Virtual terminal bounded input queue is currently full.
    case terminalQueueFull
    /// Wire payload returned from Rust could not be decoded into the expected Swift type.
    case invalidWirePayload(String)

    public var errorDescription: String? {
        switch self {
        case let .diagnostic(info):
            if let hint = info.hint, !hint.isEmpty {
                return "[\(info.code)] \(info.message) (hint: \(hint))"
            }
            return "[\(info.code)] \(info.message)"
        case let .sessionLocked(sessionID, info):
            if let sessionID {
                return "Session '\(sessionID)' is locked: \(info.message)"
            }
            return "Session is locked: \(info.message)"
        case .terminalClosed:
            return "Virtual terminal session is closed."
        case .terminalQueueFull:
            return "Virtual terminal input queue is full."
        case let .invalidWirePayload(detail):
            return "Invalid Merry wire payload: \(detail)"
        }
    }

    /// Returns the structured diagnostic info when available.
    public var info: MerryErrorInfo? {
        switch self {
        case let .diagnostic(info), let .sessionLocked(_, info):
            return info
        case .terminalClosed, .terminalQueueFull, .invalidWirePayload:
            return nil
        }
    }
}

internal func mapFFIError(_ error: any Error) -> MerryError {
    if let merryError = error as? MerryError {
        return merryError
    }
    guard let ffiError = error as? MerryFFI.MerryFfiError else {
        return .diagnostic(
            MerryErrorInfo(
                code: "swift.unexpected_error",
                domain: .`internal`,
                retryability: .unknown,
                message: String(describing: error)
            )
        )
    }
    switch ffiError {
    case let .Diagnostic(code, domain, retryability, message, hint, contextJson):
        let context = parseErrorContext(contextJson)
        let info = MerryErrorInfo(
            code: code,
            domain: MerryErrorDomain(ffi: domain),
            retryability: MerryRetryability(ffi: retryability),
            message: message,
            hint: hint,
            context: context
        )
        if code == "runtime.session_locked" {
            return .sessionLocked(sessionID: context["session_id"], info: info)
        }
        return .diagnostic(info)
    case .TerminalClosed:
        return .terminalClosed
    case .TerminalQueueFull:
        return .terminalQueueFull
    }
}

internal func parseErrorContext(_ json: String?) -> [String: String] {
    guard let json, let data = json.data(using: .utf8) else {
        return [:]
    }
    return (try? JSONDecoder().decode([String: String].self, from: data)) ?? [:]
}

internal func withMappedError<T>(_ body: () throws -> T) throws -> T {
    do {
        return try body()
    } catch {
        throw mapFFIError(error)
    }
}

internal func withMappedErrorAsync<T>(_ body: () async throws -> T) async throws -> T {
    do {
        return try await body()
    } catch {
        throw mapFFIError(error)
    }
}
