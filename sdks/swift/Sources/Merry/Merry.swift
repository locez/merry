import Foundation
internal import MerryFFI

/// Top-level runtime diagnostics and version helpers for the Merry Swift SDK.
public enum MerryRuntime {
    /// Returns the crate version of the linked `merry-uniffi` runtime.
    public static var version: String {
        MerryFFI.version()
    }

    /// Installs or clears the global structured log sink receiving Rust `tracing` events.
    ///
    /// Pass `nil` for `handler` to disable log forwarding. The handler is invoked
    /// synchronously from Rust worker threads and must stay non-blocking.
    public static func installLogSink(
        level: LogLevel = .info,
        handler: (@Sendable (LogRecord) -> Void)?
    ) {
        let bridge = handler.map(HostLogSinkBridge.init(handler:))
        MerryFFI.installLogSink(level: level.toFFI(), sink: bridge)
    }
}

/// Severity level for forwarded Merry Rust diagnostics.
public enum LogLevel: String, Sendable, Equatable, Hashable, Codable {
    case error
    case warn
    case info
    case debug
    case trace

    internal init(ffi: MerryFFI.LogLevel) {
        switch ffi {
        case .error: self = .error
        case .warn: self = .warn
        case .info: self = .info
        case .debug: self = .debug
        case .trace: self = .trace
        }
    }

    internal func toFFI() -> MerryFFI.LogLevel {
        switch self {
        case .error: return .error
        case .warn: return .warn
        case .info: return .info
        case .debug: return .debug
        case .trace: return .trace
        }
    }
}

/// Structured diagnostic log event forwarded from the Rust runtime.
public struct LogRecord: Sendable, Equatable, Hashable {
    public let level: LogLevel
    public let target: String
    public let message: String

    public init(level: LogLevel, target: String, message: String) {
        self.level = level
        self.target = target
        self.message = message
    }

    internal init(ffi: MerryFFI.LogRecord) {
        self.level = LogLevel(ffi: ffi.level)
        self.target = ffi.target
        self.message = ffi.message
    }
}

private final class HostLogSinkBridge: MerryFFI.HostLogSink, Sendable {
    private let handler: @Sendable (LogRecord) -> Void

    init(handler: @escaping @Sendable (LogRecord) -> Void) {
        self.handler = handler
    }

    func onLog(record: MerryFFI.LogRecord) {
        handler(LogRecord(ffi: record))
    }
}
