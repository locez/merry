# Merry Swift SDK

Idiomatic Swift 6 package wrapping Merry's UniFFI bindings (`crates/merry-uniffi`) for iOS 17+, Mac Catalyst 17+, macOS 14+, and visionOS 1+.

It exposes two host-configured product modes while keeping all runtime state, ledger persistence, compaction, tool admission, retry policy, and background process supervision in Rust:

- **Headless Agent SDK (`Agent`, `AgentRun`, `MerryTool`, `@Schemable`, `@Guide`, `@ToolBuilder`, `Hooks`)**: Structured `RuntimeEvent` streaming over `AsyncThrowingStream`, compile-time JSON Schema synthesis via Swift Macros (plus a zero-macro `JSONSchema` DSL), deterministic tool ordering, typed structured outputs, async lifecycle hooks, long-lived session queueing and steering, compaction, and session persistence.
- **Interactive TUI (`TuiSession`, `TuiSession.Configuration`, `ProcessRunner`)**: Virtual-terminal VT/ANSI byte-stream I/O (`sendInput`, `resize`, `shutdown`, `wait`, OSC 52 / OSC 7501) for attaching Merry's `ratatui` interface to native terminal views, with optional host-delegated process execution (`ProcessRunner`) supervised in Rust.

## Quick Start

### Headless Agent with `@Schemable`, `MerryTool`, and `@ToolBuilder`

```swift
import Merry

@Schemable
struct WeatherInput {
    @Guide("City name, e.g. Tokyo", .minLength(1))
    let city: String

    @Guide("Temperature unit")
    let unit: Unit?

    @Schemable
    enum Unit: String {
        case celsius, fahrenheit
    }
}

struct GetWeather: MerryTool {
    let name = "get_weather"
    let description = "Get current weather for a city."

    func call(_ input: WeatherInput) async throws -> String {
        "22°C in \(input.city)"
    }
}

let result = try await Agent.withSession(
    sessionID: "demo-1",
    provider: .openAI(apiKey: apiKey, model: "gpt-4.1-mini"),
    instructions: "Be concise.",
    hooks: Hooks(
        beforeToolCall: .only("get_weather") { _ in .allow }
    )
) {
    GetWeather()
} body: { agent in
    let run = try agent.stream("What is the weather in Tokyo?")
    for try await event in run.events {
        if case let .assistantMessageDelta(delta, _) = event {
            print(delta, terminator: "")
        }
    }
    return try await run.result()
}
```

### Structured Final Outputs & Ephemeral Context

Pass `structuredOutputOptions` to select the transport mode (`.tool` default, `.auto`, `.nativeSchema`, or `.jsonObject`) and optional turn-scoped `ephemeralContext` blocks appended after the cacheable prompt prefix (never persisted to the session journal):

```swift
@Schemable("Code review summary")
struct ReviewSummary {
    @Guide("Short verdict")
    let verdict: String

    @Guide("Actionable findings", .maxItems(5))
    let findings: [String]
}

let summary: ReviewSummary = try await agent.run(
    "Summarize the diff",
    returning: ReviewSummary.self,
    structuredOutputOptions: StructuredOutputOptions(mode: .auto, strict: true),
    ephemeralContext: EphemeralContext(
        blocks: [PromptBlock(tag: "branch", text: "Current branch: main")],
        scope: .firstStep
    )
)
```

### Unified Long-Lived Sessions (`AgentRun`)

`agent.stream(...)` and `agent.startSession()` return the same unified `AgentRun` type with event streaming, queued user inputs, mid-turn steering (`steer`), follow-up queueing (`queue`), interrupts, hot settings updates, and manual compaction:

```swift
let session: AgentRun = try agent.startSession()
let consumer = Task {
    for try await event in session.events {
        switch event {
        case let .agentRunStateChanged(state):
            _ = state // .waitingForInput, .runningModel, .runningTool, .interrupting, .closed
        case let .assistantMessage(text, _):
            print(text)
        default:
            break
        }
    }
}

try await session.updateSettings(
    InteractiveSettingsUpdate(contextWindowTokens: .set(128_000))
)
try await session.send(
    "Review the latest commit.",
    ephemeralContext: EphemeralContext(
        blocks: [PromptBlock(tag: "editor", text: "Open file: Sources/App.swift")]
    )
)
try await session.steer("Focus on concurrency safety.")
try await session.queue("Then propose a minimal test.")
try await session.close()
try await consumer.value
```

### Multimodal Media (`MediaAttachment` & `agent.media`)

Pass images, PDFs, audio, or video via `attachments` on `agent.run(...)`, `agent.stream(...)`, or `AgentRun` (`send`, `steer`, `queue`), or return them from tools with `ToolOutput.text(..., media: [...])`. Manage session-scoped artifacts through `agent.media`:

```swift
let pdf = try await agent.media.ingest(.file(pdfURL))
let result = try await agent.run(
    "Summarize the attached diagram and specification.",
    attachments: [
        .file(diagramURL),
        pdf.artifactRef.map { .artifact($0) } ?? .file(pdfURL),
    ]
)
let stored = await agent.media.list()
```

### Providers, Extensions & ChatGPT Plan Auth

Supports `.openAI` / `.openAICompatible`, `.anthropic`, `.gemini`, and Sign in with ChatGPT (`.chatGPTPlan` with a `BearerTokenProvider` closure), along with per-provider options (`OpenAIServiceTier`, `AnthropicSpeed`, `thinkingBudget`, `filesAPIEnabled`), explicit `ProxyPolicy`, and custom `headers` / `extraBody`:

```swift
let geminiProvider: Provider = .gemini(
    apiKey: geminiKey,
    model: "gemini-2.5-pro",
    thinkingBudget: 4096,
    filesAPIEnabled: true
)

let result = try await Agent.withSession(
    sessionID: "chatgpt-plan-demo",
    provider: .chatGPTPlan(
        model: "gpt-5.4",
        serviceTier: .priority,
        proxyPolicy: .systemEnv
    ),
    bearerTokenProvider: { rejectedToken in
        try await authStore.validAccessToken(forceRefreshIfEqualTo: rejectedToken)
    }
) { agent in
    try await agent.run("Summarize the workspace.")
}
```

### Interactive TUI over a Virtual Terminal

```swift
import Merry

struct MyProcessRunner: ProcessRunner {
    // Optional: advertise host-side builtin/virtual commands outside PATH.
    var extraCommands: [String] { ["my-host-cmd"] }

    func run(_ request: ProcessRequest, output: ProcessOutputPipe) async throws -> ProcessOutput {
        output.stdout("running \(request.summary)\n")
        try Task.checkCancellation()
        return .exited(0)
    }
}

let (session, output) = try TuiSession.start(
    configuration: .init(
        workspaceRoot: workspaceURL,
        stateDir: stateURL,
        provider: .openAI(apiKey: apiKey, model: "gpt-4.1-mini"),
        theme: .sakura,
        processMode: .hostCallback
    ),
    terminal: .init(cols: 120, rows: 36, colorSupport: .trueColor),
    processRunner: MyProcessRunner()
)

let renderTask = Task { @MainActor in
    for await bytes in output {
        terminalView.feed(bytes)
    }
}

try session.sendInput("hello\r")
try session.sendInput([0x1B, 0x5B, 0x41]) // Up arrow raw VT bytes
session.resize(cols: 140, rows: 42)
session.shutdown()
try await session.wait()
await renderTask.value
```

> **Output delivery & lifecycle note**: `TuiSession.start(...)` buffers rendered frames into an `AsyncStream<Data>` before entering the virtual terminal and finishes automatically when `try await session.wait()` returns—making it directly compatible with `@MainActor` SwiftUI/UIKit views. For thread-safe native terminal engines that parse VT bytes directly off the main thread with zero task-scheduling overhead, use `TuiSession(..., onOutput: { bytes in ... })` (capturing UI owners weakly) and still call `session.shutdown()` followed by `try await session.wait()` during teardown.

## Local Development

1. Build `merry-uniffi` and regenerate bindings:

   ```bash
   bash sdks/swift/scripts/generate-bindings.sh
   ```

2. Run Swift SDK & Macro tests against the local Rust library (macOS):

   ```bash
   cd sdks/swift
   swift test
   ```

   Override the native library directory with `MERRY_FFI_LIB_DIR` (defaults to `../../target/debug`).

## Packaging an Apple XCFramework

### Default Apple SDK Build (Tier 2, stable Rust)

On macOS with Xcode 16+ and Rust Tier 2 Apple targets (`aarch64-apple-ios`, `aarch64-apple-ios-sim`, `x86_64-apple-ios`, `aarch64-apple-darwin`, `x86_64-apple-darwin`):

```bash
bash sdks/swift/scripts/build-xcframework.sh
```

This builds and audits `ios-arm64` (iOS 17.0+), `ios-arm64_x86_64-simulator` (iOS 17.0+), and `macos-arm64_x86_64` (macOS 14.0+). Then test `Package.swift` against the packaged binary target:

```bash
cd sdks/swift
MERRY_FFI_XCFRAMEWORK_PATH=build/MerryFFI.xcframework swift test
```

### RootShell Distribution Preset (iOS 18 + Mac Catalyst + visionOS 26)

On macOS with Xcode 26+ (including the visionOS SDK) and Rust nightly with `rust-src` (`rustup toolchain install nightly --component rust-src`, required for Tier 3 Mac Catalyst and visionOS targets via `-Z build-std`):

```bash
bash sdks/swift/scripts/build-xcframework.sh --preset rootshell
```

This builds and audits the 5 Apple app slices expected by RootShell:

- `ios-arm64` (iOS 18.0+)
- `ios-arm64-simulator` (iOS Simulator arm64, 18.0+; set `MERRY_IOS_SIM_UNIVERSAL=1` for universal simulator)
- `ios-arm64_x86_64-maccatalyst` (Mac Catalyst universal, 18.0+)
- `xros-arm64` (visionOS device, 26.0+)
- `xros-arm64-simulator` (visionOS Simulator, 26.0+)

To also include a universal macOS slice when running `swift test` against the RootShell-preset XCFramework:

```bash
MERRY_XCFRAMEWORK_SLICES="ios,ios-sim,maccatalyst,visionos,visionos-sim,macos" \
  bash sdks/swift/scripts/build-xcframework.sh --preset rootshell
```

Both presets automatically invoke `sdks/swift/scripts/audit-xcframework.sh` to verify `Info.plist`, slice architectures, Mach-O `minos` deployment targets, exported UniFFI symbols, system `libsqlite3` symbol hygiene, absence of leaked build-machine paths, C/Swift module imports, and a real per-architecture `clang` staticlib link against Apple system frameworks.
