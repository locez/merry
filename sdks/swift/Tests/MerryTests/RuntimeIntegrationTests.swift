import Foundation
import os
import Testing
@testable import Merry

private struct PingTool: MerryTool {
    let name = "ping"
    let description = "Returns pong."

    func call(_ input: EmptyInput) async throws -> String {
        "pong"
    }
}

private final class OutputWaiter: Sendable {
    private struct State {
        var buffer = Data()
        var waiters: [(needle: String, continuation: CheckedContinuation<Bool, Never>)] = []
    }

    private let state = OSAllocatedUnfairLock(initialState: State())

    func append(_ bytes: Data) {
        let satisfied: [CheckedContinuation<Bool, Never>] = state.withLock { s in
            s.buffer.append(bytes)
            let current = String(decoding: s.buffer, as: UTF8.self)
            var ready: [CheckedContinuation<Bool, Never>] = []
            var remaining: [(needle: String, continuation: CheckedContinuation<Bool, Never>)] = []
            for entry in s.waiters {
                if current.contains(entry.needle) {
                    ready.append(entry.continuation)
                } else {
                    remaining.append(entry)
                }
            }
            s.waiters = remaining
            return ready
        }
        for continuation in satisfied {
            continuation.resume(returning: true)
        }
    }

    var text: String {
        state.withLock { String(decoding: $0.buffer, as: UTF8.self) }
    }

    func waitUntilContains(_ needle: String, timeout: Duration = .seconds(5)) async -> Bool {
        if state.withLock({ String(decoding: $0.buffer, as: UTF8.self).contains(needle) }) {
            return true
        }

        return await withTaskGroup(of: Bool.self, returning: Bool.self) { group in
            group.addTask {
                await withCheckedContinuation { continuation in
                    let immediate: Bool = self.state.withLock { s in
                        if String(decoding: s.buffer, as: UTF8.self).contains(needle) {
                            return true
                        }
                        s.waiters.append((needle: needle, continuation: continuation))
                        return false
                    }
                    if immediate {
                        continuation.resume(returning: true)
                    }
                }
            }
            group.addTask {
                try? await Task.sleep(for: timeout)
                self.cancelWaiters()
                return false
            }
            let first = await group.next() ?? false
            group.cancelAll()
            return first
        }
    }

    private func cancelWaiters() {
        let pending = state.withLock { s -> [(needle: String, continuation: CheckedContinuation<Bool, Never>)] in
            let current = s.waiters
            s.waiters.removeAll()
            return current
        }
        for entry in pending {
            entry.continuation.resume(returning: false)
        }
    }
}

private actor AsyncSignal {
    private var signaled = false
    private var waiters: [CheckedContinuation<Void, Never>] = []

    func signal() {
        guard !signaled else { return }
        signaled = true
        let pending = waiters
        waiters.removeAll()
        for waiter in pending {
            waiter.resume()
        }
    }

    func wait() async {
        if signaled { return }
        await withCheckedContinuation { continuation in
            waiters.append(continuation)
        }
    }
}

@Suite("Rust FFI Runtime & TUI Integration")
struct RuntimeIntegrationTests {
    @Test func versionReturnsNonEmptySemver() {
        let version = MerryRuntime.version
        #expect(!version.isEmpty)
        #expect(version.contains("."))
    }

    @Test func builderValidationMapsStructuredFfiErrors() throws {
        do {
            _ = try AgentBuilder(sessionID: "")
            Issue.record("Expected invalid session ID error")
        } catch let MerryError.diagnostic(info) {
            #expect(info.domain == .config)
        }

        let builder = try AgentBuilder(sessionID: "swift-missing-provider")
        do {
            _ = try builder.buildSync()
            Issue.record("Expected missing provider error")
        } catch let MerryError.diagnostic(info) {
            #expect(info.domain == .config)
        }
    }

    @Test func directAgentInitAndWithSessionWithToolBuilder() async throws {
        let sessionID = try await Agent.withSession(
            sessionID: "swift-headless-smoke",
            provider: .openAICompatible(
                apiKey: "test-key",
                model: "gpt-4.1-mini",
                baseURL: "http://127.0.0.1:1/v1",
                protocol: .chatCompletions
            ),
            instructions: "Be concise.",
            hooks: Hooks(
                beforeToolCall: .only("ping") { _ in .allow }
            )
        ) {
            PingTool()
        } body: { agent in
            #expect(!agent.isClosed)
            return agent.sessionID
        }

        #expect(sessionID == "swift-headless-smoke")
    }

    @Test func agentRunEventsRejectsSecondConsumer() async throws {
        try await Agent.withSession(
            sessionID: "swift-single-consumer",
            provider: .openAICompatible(
                apiKey: "test-key",
                model: "gpt-4.1-mini",
                baseURL: "http://127.0.0.1:1/v1",
                protocol: .chatCompletions
            )
        ) { agent in
            let run = try agent.stream("hello")
            let first = run.events
            let second = run.events

            do {
                for try await _ in second {}
                Issue.record("Expected second AgentRun.events consumer to throw")
            } catch let MerryError.diagnostic(info) {
                #expect(info.code == "runtime.run_stream_already_consumed")
                #expect(info.domain == .runtime)
            }

            withExtendedLifetime(first) {}
            _ = try await run.cancel()
        }
    }

    @Test func startSessionReturnsUnifiedAgentRunWithQueueAndClose() async throws {
        let hookEntered = AsyncSignal()
        let hookRelease = AsyncSignal()
        try await Agent.withSession(
            sessionID: "swift-unified-session-run",
            provider: .openAICompatible(
                apiKey: "test-key",
                model: "gpt-4.1-mini",
                baseURL: "http://127.0.0.1:1/v1",
                protocol: .chatCompletions
            ),
            hooks: Hooks(
                beforeModelStep: { _ in
                    await hookEntered.signal()
                    await hookRelease.wait()
                    return .stopTurn(reason: "queue check done", finalOutput: nil)
                }
            )
        ) { agent in
            let session: AgentRun = try agent.startSession()
            let eventStream = session.events
            let eventPump = Task {
                defer { Task { await hookEntered.signal() } }
                for try await _ in eventStream {}
            }
            defer {
                Task { await hookRelease.signal() }
                eventPump.cancel()
            }

            do {
                _ = try await session.result()
                Issue.record("Expected session.result() to fail fast")
            } catch let MerryError.diagnostic(info) {
                #expect(info.code == "runtime.session_run_unsupported_operation")
                #expect(info.domain == .runtime)
            }
            do {
                _ = try await session.cancel()
                Issue.record("Expected session.cancel() to fail fast")
            } catch let MerryError.diagnostic(info) {
                #expect(info.code == "runtime.session_run_unsupported_operation")
                #expect(info.domain == .runtime)
            }

            // Hold an active turn open at the beforeModelStep hook boundary so queued follow-up
            // inputs remain pending while exercising pause/snapshot/remove semantics.
            try await session.send("active turn")
            await hookEntered.wait()

            let item = try await session.queue("queued message")
            #expect(item.text == "queued message")
            try await session.setPaused(true)
            let snapshot = try await session.queueSnapshot()
            #expect(snapshot.paused)
            #expect(snapshot.items.count == 1)
            #expect(snapshot.items.first?.text == "queued message")
            try await session.removeInput(id: item.id)
            let afterRemove = try await session.queueSnapshot()
            #expect(!afterRemove.paused)
            #expect(afterRemove.items.isEmpty)

            await hookRelease.signal()
            try await session.close()
            _ = try? await eventPump.value
        }
    }

    @Test func tuiHostCallbackRequiresProcessRunner() throws {
        let tempDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("merry-swift-tui-invalid-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tempDir) }

        let config = TuiSession.Configuration(
            workspaceRoot: tempDir,
            stateDir: tempDir.appendingPathComponent("state"),
            provider: .openAICompatible(
                apiKey: "test-key",
                model: "gpt-4.1-mini",
                baseURL: "http://127.0.0.1:1/v1",
                protocol: .chatCompletions
            ),
            skipWorkspaceTrust: true,
            processMode: .hostCallback
        )

        do {
            _ = try TuiSession(configuration: config, processRunner: nil) { _ in }
            Issue.record("Expected hostCallback missing processRunner error")
        } catch let MerryError.diagnostic(info) {
            #expect(info.domain == .config)
        }
    }

    @Test func tuiSessionSpawnsStreamsOutputAndShutsDownCleanly() async throws {
        let tempDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("merry-swift-tui-smoke-\(UUID().uuidString)")
        let workspaceDir = tempDir.appendingPathComponent("workspace")
        let stateDir = tempDir.appendingPathComponent("state")
        try FileManager.default.createDirectory(at: workspaceDir, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: stateDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tempDir) }

        let waiter = OutputWaiter()
        let config = TuiSession.Configuration(
            workspaceRoot: workspaceDir.path,
            stateDir: stateDir.path,
            disableDurableMemory: true,
            provider: .openAICompatible(
                apiKey: "test-key",
                model: "gpt-4.1-mini",
                baseURL: "http://127.0.0.1:1/v1",
                protocol: .chatCompletions
            ),
            theme: .sakura,
            skipWorkspaceTrust: true,
            processMode: .disabled
        )

        let session = try TuiSession(
            configuration: config,
            terminal: TuiSession.Terminal(cols: 80, rows: 24),
            onOutput: { [waiter] chunk in
                waiter.append(chunk)
            }
        )

        let enteredAltScreen = await waiter.waitUntilContains("\u{001B}[?1049h")
        #expect(enteredAltScreen, "Expected alternate screen enter escape")

        session.resize(cols: 100, rows: 30)
        session.shutdown()
        #expect(session.isShutdown)
        try await session.wait()

        let rendered = waiter.text
        #expect(rendered.contains("\u{001B}[?1049l"), "Expected alternate screen leave escape")
    }

    @Test func tuiSessionStartStreamsOutputOverAsyncStreamAndFinishesOnWait() async throws {
        let tempDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("merry-swift-tui-stream-\(UUID().uuidString)")
        let workspaceDir = tempDir.appendingPathComponent("workspace")
        let stateDir = tempDir.appendingPathComponent("state")
        try FileManager.default.createDirectory(at: workspaceDir, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: stateDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tempDir) }

        let (session, output) = try TuiSession.start(
            configuration: .init(
                workspaceRoot: workspaceDir,
                stateDir: stateDir,
                disableDurableMemory: true,
                provider: .openAICompatible(
                    apiKey: "test-key",
                    model: "gpt-4.1-mini",
                    baseURL: "http://127.0.0.1:1/v1",
                    protocol: .chatCompletions
                ),
                theme: .sakura,
                skipWorkspaceTrust: true,
                processMode: .disabled
            ),
            terminal: .init(cols: 80, rows: 24)
        )

        let collector = Task<String, Never> {
            var accumulated = ""
            for await chunk in output {
                accumulated += String(decoding: chunk, as: UTF8.self)
            }
            return accumulated
        }

        try session.sendInput([0x68, 0x69])
        session.resize(cols: 96, rows: 28)
        session.shutdown()
        try await session.wait()

        let rendered = await collector.value
        #expect(rendered.contains("\u{001B}[?1049h"), "Expected alternate screen enter escape")
        #expect(rendered.contains("\u{001B}[?1049l"), "Expected alternate screen leave escape")
    }
}
