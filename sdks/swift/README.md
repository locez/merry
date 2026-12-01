# Merry Swift SDK

Idiomatic Swift 6 package wrapping Merry's UniFFI bindings (`crates/merry-uniffi`) for iOS 17+, macOS 14+, and visionOS 1+.

It exposes two host-configured product modes while keeping all runtime state, ledger persistence, compaction, tool admission, retry policy, and background process supervision in Rust:

- **Headless Agent SDK (`Agent`, `MerryTool`, `@Schemable`, `@Guide`, `@ToolBuilder`, `Hooks`, `InteractiveSession`)**: Structured `RuntimeEvent` streaming over `AsyncThrowingStream`, compile-time JSON Schema synthesis via Swift Macros (plus a zero-macro `JSONSchema` DSL), deterministic tool ordering, typed structured outputs, async lifecycle hooks, queued interactive inputs, compaction, and session persistence.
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

### Structured Final Outputs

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
    returning: ReviewSummary.self
)
```

### Interactive TUI over a Virtual Terminal

```swift
import Merry

struct MyProcessRunner: ProcessRunner {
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

On macOS with Xcode and Rust Apple targets installed (`aarch64-apple-ios`, `aarch64-apple-ios-sim`, `x86_64-apple-ios`, `aarch64-apple-darwin`, `x86_64-apple-darwin`):

```bash
bash sdks/swift/scripts/build-xcframework.sh
```

Then test `Package.swift` against the packaged binary target:

```bash
cd sdks/swift
MERRY_FFI_XCFRAMEWORK_PATH=build/MerryFFI.xcframework swift test
```
