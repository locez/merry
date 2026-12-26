import Foundation
internal import MerryFFI
import os

/// Validated process action forwarded from Merry's TUI runtime to a host [`ProcessRunner`].
public struct ProcessRequest: Sendable, Equatable, Hashable {
    public let requestID: String
    public let summary: String
    public let argv: [String]
    public let cwd: String?
    public let stdinText: String?
    public let stdoutLimitBytes: UInt64
    public let stderrLimitBytes: UInt64
    public let displayName: String?

    public init(
        requestID: String,
        summary: String,
        argv: [String],
        cwd: String? = nil,
        stdinText: String? = nil,
        stdoutLimitBytes: UInt64 = 65_536,
        stderrLimitBytes: UInt64 = 65_536,
        displayName: String? = nil
    ) {
        self.requestID = requestID
        self.summary = summary
        self.argv = argv
        self.cwd = cwd
        self.stdinText = stdinText
        self.stdoutLimitBytes = stdoutLimitBytes
        self.stderrLimitBytes = stderrLimitBytes
        self.displayName = displayName
    }

    internal init(ffi: MerryFFI.HostProcessRequest) {
        self.requestID = ffi.requestId
        self.summary = ffi.summary
        self.argv = ffi.argv
        self.cwd = ffi.cwd
        self.stdinText = ffi.stdinText
        self.stdoutLimitBytes = ffi.stdoutLimitBytes
        self.stderrLimitBytes = ffi.stderrLimitBytes
        self.displayName = ffi.displayName
    }
}

/// Output pipe identifier for live process output streaming.
public enum ProcessOutputStream: Sendable, Equatable, Hashable {
    case stdout
    case stderr

    internal func toFFI() -> MerryFFI.HostProcessOutputStream {
        switch self {
        case .stdout: return .stdout
        case .stderr: return .stderr
        }
    }
}

/// Ergonomic live-output channel passed into [`ProcessRunner.run(_:output:)`].
public struct ProcessOutputPipe: Sendable {
    private let emit: @Sendable (ProcessOutputStream, Data) -> Void

    internal init(emit: @escaping @Sendable (ProcessOutputStream, Data) -> Void) {
        self.emit = emit
    }

    /// Streams raw stdout bytes to the TUI and Rust's bounded capture buffer.
    public func stdout(_ bytes: Data) {
        emit(.stdout, bytes)
    }

    /// Streams UTF-8 stdout text to the TUI and Rust's bounded capture buffer.
    public func stdout(_ text: String) {
        emit(.stdout, Data(text.utf8))
    }

    /// Streams raw stderr bytes to the TUI and Rust's bounded capture buffer.
    public func stderr(_ bytes: Data) {
        emit(.stderr, bytes)
    }

    /// Streams UTF-8 stderr text to the TUI and Rust's bounded capture buffer.
    public func stderr(_ text: String) {
        emit(.stderr, Data(text.utf8))
    }
}

/// Terminal completion status reported by a host [`ProcessRunner`].
///
/// Hosts never need to implement background process management: Rust owns settle
/// windows, foreground timeout handoff-to-background, bounded capture, and
/// `/tasks` inspection/stop supervision automatically.
public enum ProcessTerminalStatus: Sendable, Equatable, Hashable {
    case exited(code: Int32)
    case cancelled
    case failedToStart
    case domainFailed

    internal func toFFI() -> MerryFFI.HostProcessTerminalStatus {
        switch self {
        case let .exited(code): return .exited(code: code)
        case .cancelled: return .cancelled
        case .failedToStart: return .failedToStart
        case .domainFailed: return .domainFailed
        }
    }
}

/// Terminal output reported by a host [`ProcessRunner`].
///
/// Streamed capture is monotonic: if any bytes were already streamed for a
/// stream through [`ProcessOutputPipe`], Rust retains the streamed capture and
/// only merges `stdoutTruncated` / `stderrTruncated`. Non-empty `stdout` or
/// `stderr` buffers are ingested only when nothing was previously streamed for
/// that stream.
public struct ProcessOutput: Sendable, Equatable, Hashable {
    public var status: ProcessTerminalStatus
    public var stdout: Data
    public var stdoutTruncated: Bool
    public var stderr: Data
    public var stderrTruncated: Bool

    public init(
        status: ProcessTerminalStatus,
        stdout: Data = Data(),
        stdoutTruncated: Bool = false,
        stderr: Data = Data(),
        stderrTruncated: Bool = false
    ) {
        self.status = status
        self.stdout = stdout
        self.stdoutTruncated = stdoutTruncated
        self.stderr = stderr
        self.stderrTruncated = stderrTruncated
    }

    /// Shorthand for a completed process returning exit `code` and optional raw output buffers.
    public static func exited(
        _ code: Int32,
        stdout: Data = Data(),
        stderr: Data = Data()
    ) -> ProcessOutput {
        ProcessOutput(status: .exited(code: code), stdout: stdout, stderr: stderr)
    }

    /// Shorthand for a completed process returning exit `code` and UTF-8 output strings.
    public static func exited(
        _ code: Int32,
        stdout: String,
        stderr: String = ""
    ) -> ProcessOutput {
        ProcessOutput(
            status: .exited(code: code),
            stdout: Data(stdout.utf8),
            stderr: Data(stderr.utf8)
        )
    }

    /// Shorthand for a cooperatively cancelled process.
    public static var cancelled: ProcessOutput {
        ProcessOutput(status: .cancelled)
    }

    /// Shorthand for a process that failed to start.
    public static var failedToStart: ProcessOutput {
        ProcessOutput(status: .failedToStart)
    }

    /// Shorthand for a domain-level process execution failure.
    public static var domainFailed: ProcessOutput {
        ProcessOutput(status: .domainFailed)
    }

    internal func toFFI() -> MerryFFI.HostProcessOutput {
        MerryFFI.HostProcessOutput(
            status: status.toFFI(),
            stdout: stdout,
            stdoutTruncated: stdoutTruncated,
            stderr: stderr,
            stderrTruncated: stderrTruncated
        )
    }
}

/// Host-supplied process runner invoked when [`TuiSession.ProcessMode.hostCallback`] is selected.
///
/// Implementations only execute foreground-style async commands and respect Swift
/// `Task` cancellation (for example forwarding to an SSH exec channel, XPC helper,
/// or local `Foundation.Process`). Rust owns background retention, settle windows,
/// timeout handoff, bounded capture, and `/tasks` cancellation.
public protocol ProcessRunner: Sendable {
    func run(_ request: ProcessRequest, output: ProcessOutputPipe) async throws -> ProcessOutput

    /// Optional command names directly invocable through this runner outside
    /// the filesystem `PATH` (for example in-process host shell builtins or
    /// virtual commands).
    ///
    /// Queried synchronously during session profile composition: return
    /// promptly without blocking. The list is advisory (not an allowlist) and
    /// should remain stable for the lifetime of this runner to preserve prompt
    /// cache reuse.
    var extraCommands: [String] { get }
}

public extension ProcessRunner {
    var extraCommands: [String] { [] }
}

internal protocol ProcessExecutionResponding: Sendable {
    func emitOutput(stream: ProcessOutputStream, bytes: Data)
    func complete(output: ProcessOutput)
    func fail(message: String)
    func cancel()
}

private struct FFIProcessResponderAdapter: ProcessExecutionResponding {
    let responder: MerryFFI.ProcessExecutionResponder

    func emitOutput(stream: ProcessOutputStream, bytes: Data) {
        responder.emitOutput(stream: stream.toFFI(), bytes: bytes)
    }

    func complete(output: ProcessOutput) {
        responder.complete(output: output.toFFI())
    }

    func fail(message: String) {
        responder.fail(message: message)
    }

    func cancel() {
        responder.cancel()
    }
}

internal final class ProcessRunnerBridge: MerryFFI.HostProcessRunner, Sendable {
    private enum SlotState {
        case pending
        case running(Task<Void, Never>)
        case cancelledBeforeStart
        case finished
    }

    private let runner: any ProcessRunner
    private let slots = OSAllocatedUnfairLock<[String: SlotState]>(initialState: [:])

    internal init(runner: any ProcessRunner) {
        self.runner = runner
    }

    internal func start(
        request: MerryFFI.HostProcessRequest,
        responder: MerryFFI.ProcessExecutionResponder
    ) {
        startExecution(
            request: ProcessRequest(ffi: request),
            responder: FFIProcessResponderAdapter(responder: responder)
        )
    }

    internal func startExecution(
        request swiftRequest: ProcessRequest,
        responder: any ProcessExecutionResponding
    ) {
        let requestID = swiftRequest.requestID
        let runner = self.runner
        let pipe = ProcessOutputPipe { stream, bytes in
            responder.emitOutput(stream: stream, bytes: bytes)
        }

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
                let output = try await runner.run(swiftRequest, output: pipe)
                if Task.isCancelled {
                    responder.cancel()
                } else {
                    responder.complete(output: output)
                }
            } catch is CancellationError {
                responder.cancel()
            } catch {
                if Task.isCancelled {
                    responder.cancel()
                } else {
                    responder.fail(message: error.localizedDescription)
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

    internal func extraCommands() -> [String] {
        runner.extraCommands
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
