<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/banner-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset="assets/banner-light.svg" />
  <img alt="Merry — Lightweight terminal coding agent powered by a unified Rust runtime" src="assets/banner-dark.svg" width="100%" />
</picture>

<br />

[![CI](https://img.shields.io/github/actions/workflow/status/locez/merry/reliability-gate.yml?branch=main&style=flat-square&label=CI)](https://github.com/locez/merry/actions/workflows/reliability-gate.yml)
[![Python CI](https://img.shields.io/github/actions/workflow/status/locez/merry/python-sdk.yml?branch=main&style=flat-square&label=Python%20CI)](https://github.com/locez/merry/actions/workflows/python-sdk.yml)
[![Swift CI](https://img.shields.io/github/actions/workflow/status/locez/merry/swift-xcframework.yml?branch=main&style=flat-square&label=Swift%20CI)](https://github.com/locez/merry/actions/workflows/swift-xcframework.yml)
[![Release](https://img.shields.io/github/v/release/locez/merry?style=flat-square&label=release)](https://github.com/locez/merry/releases)
[![crates.io merry-cli](https://img.shields.io/crates/v/merry-cli?style=flat-square&label=merry-cli)](https://crates.io/crates/merry-cli)
[![crates.io merry](https://img.shields.io/crates/v/merry?style=flat-square&label=merry)](https://crates.io/crates/merry)
[![PyPI merry-agent](https://img.shields.io/pypi/v/merry-agent?style=flat-square&label=merry-agent)](https://pypi.org/project/merry-agent/)
[![docs.rs](https://img.shields.io/docsrs/merry?style=flat-square)](https://docs.rs/merry)
[![License](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue?style=flat-square)](LICENSE-MIT)

<p>
  <strong>English</strong> · <a href="README.zh-CN.md">简体中文</a>
</p>

<p>
  <a href="#highlights">Highlights</a> ·
  <a href="#memory-footprint">Memory</a> ·
  <a href="#architecture">Architecture</a> ·
  <a href="#quick-start">Quick Start</a> ·
  <a href="#interactive-tui--workflows">TUI &amp; Workflows</a> ·
  <a href="#security--sandbox">Sandbox</a> ·
  <a href="#headless--ci-automation">CI</a> ·
  <a href="#sdks">SDKs</a>
</p>

</div>

https://github.com/user-attachments/assets/f7272d03-d4b8-4ae4-9ba7-547e3bc726f2

> *"Honestly, there isn't much of a why. I just wanted an agent of my own — it sounded fun, so I built one."*

What started as a personal terminal agent grew into a **runtime-first Rust architecture**: one core owns sessions, context compilation, prompt caching, tool admission, OS sandboxing, permissions, and lifecycle — driving the interactive TUI, headless CI CLI, local Web trajectory viewer, and native **Rust**, **Python**, and **Swift 6** SDKs without duplicating policy.

---

## Highlights

<table>
  <tr>
    <td width="50%" valign="top">
      <h3>Featherweight Native Core</h3>
      Single static Rust binary with no JS runtime or background daemon, idling at <strong>20.7 MiB RSS</strong> in the full interactive TUI (<a href="#memory-footprint">benchmarks</a>). Prompt-cache-first context compilation, turn-preserving auto-compaction with lazy-loaded history archives, and cross-process session locks.
    </td>
    <td width="50%" valign="top">
      <h3>Craft-Grade Streaming TUI</h3>
      Responsive centered layout with syntax-highlighted Markdown &amp; diffs, <strong>Plan Mode</strong> (<code>Alt+P</code>) &amp; <code>/plans</code> / <code>/handoff</code> session handoff, inline timeline review comments (<code>Alt+C</code>), built-in <code>/expand</code>, <code>/orchestrate</code>, <code>/code-review</code> &amp; <code>/security-review</code>, auto-expanding TodoDock &amp; elastic approval dock, responsive <code>resume</code> workbench, clipboard image paste, local <strong>Web trajectory viewer</strong> (<code>Alt+G</code>), and 7 built-in themes with layered transparency.
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <h3>Sandboxed by Default</h3>
      Confines every command with Linux <strong>Landlock + seccomp</strong> or macOS <strong>Seatbelt</strong> (network closed unless approved); Windows uses host mode with Job Object cleanup. Unified 3-state capability policy (<code>deny</code> / <code>ask</code> / <code>allow</code>), Tree-sitter Bash AST guard, AI + human review, live <code>/permissions</code> UI, and automatic <code>MERRY_*</code> secret scrubbing.
    </td>
    <td width="50%" valign="top">
      <h3>Parallel Subagents &amp; Working Dirs</h3>
      Built-in <code>explore</code>, <code>coder</code>, and <code>review</code> specialists plus custom roles (<code>.merry/roles/&lt;name&gt;.toml</code>), VCS-agnostic per-task <code>working_dir</code> scoping, independent per-role provider/model/budget overrides, and live Crew Card &amp; tabbed takeover monitoring in the <code>/tasks</code> dock.
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <h3>Multimodal Tools, Browser &amp; MCP</h3>
      Pure-Rust <code>read_file</code> (code, images, PDFs, Office docs, Jupyter notebooks) and localized <code>apply_patch</code>, sandboxed headless browser (<code>browser_tab</code>, <code>browser_network</code>) and <code>web_fetch</code> with hard SSRF defenses, streamable HTTP MCP servers, on-demand <code>SKILL.md</code> skills, and durable memory.
    </td>
    <td width="50%" valign="top">
      <h3>Multi-Provider &amp; Multi-Language</h3>
      OpenAI Responses &amp; Chat Completions, Anthropic Messages, Sign in with ChatGPT (<code>merry auth login chatgpt</code>), per-role model overrides, zero-disk <code>MERRY_*</code> CI config, and native <strong>Rust</strong>, <strong>Python</strong>, and <strong>Swift 6</strong> SDKs (including an Apple XCFramework with virtual-terminal TUI embedding for iOS, macOS, Mac Catalyst, and visionOS).
    </td>
  </tr>
</table>

---

## Memory Footprint

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/memory-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset="assets/memory-light.svg" />
  <img alt="Cold-start idle memory comparison across terminal coding agents" src="assets/memory-dark.svg" width="100%" />
</picture>

<details>
<summary>Full benchmark table (Idle RSS &amp; Peak <code>VmHWM</code>) and measurement methodology</summary>

<br />

| Agent | Version | Idle RSS | Peak RSS (`VmHWM`) | vs. Merry |
| --- | --- | ---: | ---: | ---: |
| **Merry** | `0.2.0` | **20.7 MiB** | **20.7 MiB** | **1.0×** |
| Pi | `1.10.0` | 113.6 MiB | 116.7 MiB | 5.5× |
| Grok CLI | `1.0.89` | 114.1 MiB | 114.1 MiB | 5.5× |
| Codex CLI | `0.171.0` | 125.9 MiB | 125.9 MiB | 6.1× |
| Claude Code | `2.1.330` | 126.5 MiB | 137.2 MiB | 6.1× |
| Antigravity CLI (`agy`) | `1.5.13` | 224.9 MiB | 224.9 MiB | 10.9× |
| DeepSeek Harness (server only) | `0.2.2-rc.5` | 416.5 MiB | 416.5 MiB | 20.1× |
| OpenCode CLI | `2.6.4` | 503.5 MiB | 740.7 MiB | 24.3× |
| DeepSeek Harness (server + Chrome) | `0.2.2-rc.5` | 789.9 MiB* | — | 38.2× |

<sub>Measured on Linux `x86_64` by cold-starting each agent in a 120×40 PTY inside the same repository directory with zero prompts sent, reading total process-tree `VmRSS` / `VmHWM` from `/proc` after settling (8s). Numbers vary with OS, version, plugins, and active sessions. Claude Code was measured at its initial workspace trust screen; Pi was launched with `--approve` to enter the full interactive TUI past its initial folder-trust prompt; OpenCode CLI was launched with `--standalone` so its private server is included in the process tree. DeepSeek Harness (`dsh web`) excludes the `npx` wrapper; `*` adds headless Chrome's deduplicated `PSS` (334.0 MiB across all browser processes; renderer processes alone: 178.3 MiB `PSS`) to the connected `dsh` server (455.9 MiB `VmRSS`) to avoid double-counting shared browser pages.</sub>

</details>

---

## Architecture

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/architecture-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset="assets/architecture-light.svg" />
  <img alt="Merry runtime-first architecture diagram" src="assets/architecture-dark.svg" width="100%" />
</picture>

- **Structured state over raw transcripts** — Sessions, task ledgers, tool artifacts, and compacted archives live in durable Rust contracts rather than an unbounded prompt buffer.
- **Prompt-cache-first by design** — Request prefixes and tool definitions remain frozen across a session (never mutating tool catalogs for phase, role, or permission changes), placing dynamic state strictly after the cacheable prefix.
- **Zero duplicated policy** — TUI, headless CI, and Rust / Python / Swift bindings all execute through the exact same sandbox, permission admission, retry, and compaction engine. See [AGENTS.md](AGENTS.md) for the full crate boundary map.

---

## Quick Start

Supported on **Linux** (5.13+ for Landlock), **macOS** (Seatbelt), and **Windows** (host mode with PowerShell 7 / Windows PowerShell).

### 1. Install

**Prebuilt binaries** *(recommended — no Rust or Node.js required; includes the `Alt+G` Web trajectory viewer)*:

```bash
# Linux (static musl, x86_64 / arm64) & macOS (Apple Silicon / Intel)
curl -fsSL https://github.com/locez/merry/releases/latest/download/install.sh | sh
```

```powershell
# Windows (x86_64)
irm https://github.com/locez/merry/releases/latest/download/install.ps1 | iex
```

You can also download archives directly from [GitHub Releases](https://github.com/locez/merry/releases) or install via `cargo binstall merry-cli`.

**From crates.io** *(requires Rust 1.95+)*:

```bash
cargo install --locked merry-cli
# or with the embedded local Web trajectory viewer (Alt+G), no Node.js required:
cargo install --locked merry-cli --features web
```

**Nix & Home Manager**:

```bash
nix run github:locez/merry
# or add `inputs.merry.homeManagerModules.default` in your Home Manager flake
```

<details>
<summary>Optional: build from git <code>main</code> (with or without Web viewer)</summary>

```bash
cargo install --locked --git https://github.com/locez/merry merry-cli
```

To build the local Web trajectory viewer from source, compile `web/dist/` first (requires Node.js / npm):

```bash
git clone https://github.com/locez/merry.git && cd merry
(cd web && npm ci && npm run build)
cargo install --locked --path crates/merry-cli --features web
```

</details>

### 2. Run

Launch `merry` inside any repository. On first launch, the TUI walks you through provider setup — and you can tweak providers, models, themes, permissions, or keymaps anytime via `Alt+X → Settings`:

```bash
merry                                   # interactive TUI
merry resume                            # open the responsive session workbench
merry run "fix the failing tests"       # headless coding run (inherits TUI settings)
merry cmd "find the largest Rust files" # generate a command plan without executing
merry auth login chatgpt                # sign in with ChatGPT (`chatgpt-plan`)
merry update                            # check for and install prebuilt CLI updates
merry completions fish                  # shell completions (bash, zsh, fish, powershell, elvish)
```

For file-based configuration (global instructions, subagent roles, MCP servers, skills, themes, header items, and keymaps), copy [`examples/config.toml`](examples/config.toml) to `~/.config/merry/config.toml` (Linux/macOS) or `%APPDATA%\merry\config.toml` (Windows). User-trusted global instructions can live in `~/.config/merry/AGENTS.md` or `[global].instructions` (or `programs.merry.instructions` in Home Manager) and are injected into the cacheable stable prefix across workspaces. Provider credentials stay isolated outside `config.toml` in `$XDG_DATA_HOME/merry/providers/providers.toml`.

---

## Interactive TUI & Workflows

Merry's `ratatui` interface is built for long coding sessions: streaming Markdown & syntax-highlighted diffs, clickable reply/code copy buttons, lazy-loaded archive scrollback, and **7 built-in themes** (`Sakura`, `Tokyo Night`, `Catppuccin Mocha`, `Nord`, `Paper Light`, `Everforest`, `Terminal`) with live transparency and per-slot color overrides.

### Keyboard Shortcuts

Customize bindings in `[tui.keymap]` (both `alt+` and `option+` are accepted). On macOS, `Option` chords work out of the box on the standard ABC layout; enable **"Use Option as Meta Key"** in your terminal for non-ABC layouts or dead-key chords such as `Option+U`.

| Linux / Windows | macOS | Action |
| --- | --- | --- |
| `Alt+X` | `Option+X` | Command palette & Settings (models, providers, themes, transparency) |
| `Alt+P` | `Option+P` | Toggle Plan Mode / view saved plans |
| `Alt+C` | `Option+C` | Quote timeline text and attach inline review comments |
| `Alt+T` | `Option+T` | Inspect full captured output of executed commands |
| `Alt+G` | `Option+G` | Open local Web trajectory viewer (`--features web`) |
| `Alt+U` / `Alt+R` | `Option+U` / `Option+R` | Jump to previous user input / latest assistant response |
| `Ctrl+V` | `Ctrl+V` / `⌘+V` | Paste image from clipboard |
| `Esc` | `Esc` | Interrupt active turn |

<details>
<summary>Built-in slash commands (<code>/plan</code>, <code>/handoff</code>, <code>/orchestrate</code>, <code>/code-review</code>, <code>/permissions</code>, <code>/tasks</code>, …)</summary>

<br />

| Command | Aliases | Purpose |
| --- | --- | --- |
| `/plan [prompt]` | — | Toggle read-only Plan Mode or start planning a task |
| `/plans` | — | Open the Plan Review & History view (including Approve & Handoff) |
| `/handoff [focus]` | — | Distill the current session and continue cleanly in a fresh session |
| `/expand [idea or task]` | `/prompt-expand` | Compile a rough idea into a grounded executable prompt |
| `/orchestrate [task or goal]` | — | Coordinate parallel coding & paired review slices as Tech Lead |
| `/code-review [scope]` | `/review` | Multi-angle skeptical code review (uncommitted diff or target scope) |
| `/security-review [scope]` | `/sec-review` | High-confidence security audit with false-positive filtering |
| `/permissions` | `/perms` | Inspect and revoke live session grants and saved workspace permissions |
| `/tasks` | — | Monitor background processes and parallel subagents live (Crew Card & takeover) |
| `/skills` | `/skill` | Browse and insert on-demand `SKILL.md` skills (`$skill-name`) |
| `/compact [focus]` | — | Compact conversation history into a checkpoint |
| `/resume` · `/rename <title>` · `/new` | `/clear` | Switch sessions, rename current topic, or start fresh |
| `/copy` · `/save` · `/status` · `/web` | — | Copy latest reply, save checkpoint, inspect status, open Web viewer |
| `/model` · `/reasoning [effort]` · `/tier [tier]` | `/effort`, `/thinking`, `/service-tier` | Switch model, reasoning effort, or provider service tier / fast mode |
| `/providers` · `/settings` | `/provider`, `/config` | Manage providers or open Settings |

</details>

---

## Security & Sandbox

Every process action is confined by default while Merry's own model and MCP connections remain on the host:

| Platform | Default Mode | Process & Filesystem Isolation | Network & Process Control |
| --- | --- | --- | --- |
| **Linux** (5.13+) | `--sandbox workspace` | **Landlock** allowlist (ABI V6 socket/signal scoping on 6.12+) + **seccomp** | Outbound network blocked unless approved (`io_uring` & raw sockets denied) |
| **macOS** | `--sandbox workspace` | **Seatbelt** (`/usr/bin/sandbox-exec`) with matching workspace allowlist | Outbound network blocked unless approved; private dirs stay denied |
| **Windows** | `--sandbox off` (host mode) | Permission review + `WorkspaceAccessPolicy`; `--sandbox workspace` fails closed | PowerShell (`pwsh` / `powershell.exe` / `MERRY_SHELL`) + **Job Object** tree cleanup |

- **Three-state capabilities** — `network`, `ssh_agent`, `gpg_agent`, and `dbus` each support `deny`, `ask` (default), or `allow`, and can be toggled live in `/permissions` or Settings without restarting.
- **Layered permission review** — Defaults to `--permission-mode auto` (fast AI approval reviewer first, `--auto-fallback ask|deny`), with `ask`, `always-approve`, and `deny` modes, Tree-sitter Bash AST destructive-command detection, and `Once` vs `Session` grants.
- **Credential isolation** — Provider keys live in `$XDG_DATA_HOME/merry/providers/` (excluded from sandbox & in-process file tools). `merry-process` strips all `MERRY_*` variables from every child process and denies reads of `MERRY_API_KEY_FILE`.
- **Hard SSRF defenses** — Built-in `web_fetch` and sandboxed browser tools unconditionally block cloud metadata, link-local, `file://`, and loopback DNS rebinding.

Read [SANDBOX.md](SANDBOX.md) for the complete threat model, path baseline, workspace trust rules, and host socket integrations.

---

## Headless & CI Automation

`merry run` and `merry cmd` execute on the exact same coding runtime, managed providers, and settings hierarchy (`defaults < config.toml < tui-preferences.toml < MERRY_* env < CLI flags`). Pass `--no-preferences` in CI for deterministic runs independent of local TUI preferences.

```bash
# Zero-disk-config CI run using MERRY_* environment variables
MERRY_BASE_URL="https://api.openai.com/v1" \
MERRY_API_KEY="sk-..." \
MERRY_MODEL="gpt-5.4" \
merry run --no-preferences --events-jsonl --max-turns 20 -C /path/to/repo "Fix the failing unit tests"

# Enforce structured JSON output and override provider/model from CLI
merry run --provider anthropic --model claude-sonnet-4-5 --output-schema ./schema.json "Summarize changes"
```

<details>
<summary>Supported <code>MERRY_*</code> provider environment variables</summary>

- **Common overrides**: `MERRY_MODEL`, `MERRY_REASONING_EFFORT`, `MERRY_SERVICE_TIER`, `MERRY_CONTEXT_WINDOW_TOKENS`
- **Named mode** *(selects a configured provider alias; mutually exclusive with inline vars)*: `MERRY_PROVIDER`
- **Inline mode** *(standalone ephemeral provider with zero files on disk)*: `MERRY_API_KEY` or `MERRY_API_KEY_FILE`, `MERRY_BASE_URL`, `MERRY_PROVIDER_TYPE` (`openai-compatible` | `anthropic`), `MERRY_PROVIDER_PROTOCOL` (`responses` | `chat_completions`), `MERRY_ANTHROPIC_API_VERSION`, `MERRY_ANTHROPIC_MAX_OUTPUT_TOKENS`

</details>

---

## SDKs

Build custom agents, automation pipelines, or native apps on top of the exact same Rust runtime.

### Rust ([`merry`](https://crates.io/crates/merry))

```bash
cargo add merry --features anthropic
```

```rust
use merry::{AgentBuilder, SessionId, providers::anthropic};

let provider = anthropic()
    .api_key("sk-ant-...")?
    .model_name("claude-sonnet-4-5")?
    .build()?;

let agent = AgentBuilder::new(SessionId::new("example")?)
    .provider(provider)
    .build()?;

let result = agent.run("Inspect the repository and summarize key modules.").await?;
agent.close().await?;
```

Declare typed async tools with `#[merry::tool]`, run unified long-lived sessions with `agent.start_session()` (`steer`, `queue`, live settings &amp; compaction), inject turn-scoped `EphemeralTurnContext`, choose structured output modes (`StructuredOutputConfig`), guard concurrent access with cross-process session locks, and intercept turns via `HookRegistry`. See [docs.rs/merry](https://docs.rs/merry) and [`crates/merry/src/lib.rs`](crates/merry/src/lib.rs).

### Python ([`merry-agent`](https://pypi.org/project/merry-agent/))

```bash
pip install merry-agent   # imports as `merry` (currently sdist; requires Rust 1.95+)
```

```python
from typing import Annotated
from pydantic import Field
import merry
from merry import events


@merry.tool(parallel_safe=True)
async def lookup_order(
    order_id: Annotated[str, Field(description="Order identifier.")],
) -> str:
    """Look up an order status by id."""
    return f"order {order_id}: shipped"


async with merry.Agent(
    session_id="example",
    provider=merry.Anthropic(api_key="sk-ant-...", model="claude-sonnet-4-5"),
    system_prompt="You are a concise assistant.",
    tools=[lookup_order],
) as agent:
    async with agent.stream("Check order A123.", auto_tools=True) as run:
        async for message in run:
            if isinstance(message, merry.Event) and isinstance(
                message.payload, events.AssistantMessageDeltaPayload
            ):
                print(message.payload.delta, end="")
        result = await run.result()
```

Supports `async with Agent(...)` / `Agent.resume(...)`, `@merry.tool`, context compaction, lifecycle hooks (`merry.Hooks`), `EphemeralContext`, `StructuredOutputOptions`, and unified `AgentRun` sessions via `agent.stream(...)` and `agent.start_session()` (`send`, `steer`, `queue`, `update_settings`, `compact`). See [`sdks/python/README.md`](sdks/python/README.md) and [`sdks/python/CAPABILITY_MATRIX.md`](sdks/python/CAPABILITY_MATRIX.md).

### Swift 6 ([`sdks/swift`](sdks/swift/README.md))

Idiomatic Swift 6 package wrapping Merry's UniFFI bindings (`crates/merry-uniffi`) for **iOS 17+**, **Mac Catalyst 17+**, **macOS 14+**, and **visionOS 1+**, with reproducible Apple XCFramework packaging:

```swift
import Merry

@Schemable
struct WeatherInput {
    @Guide("City name, e.g. Tokyo", .minLength(1))
    let city: String
}

struct GetWeather: MerryTool {
    let name = "get_weather"
    let description = "Get current weather for a city."
    func call(_ input: WeatherInput) async throws -> String { "22°C in \(input.city)" }
}

let result = try await Agent.withSession(
    sessionID: "demo-1",
    provider: .openAI(apiKey: apiKey, model: "gpt-4.1-mini"),
    instructions: "Be concise."
) {
    GetWeather()
} body: { agent in
    try await agent.run("What is the weather in Tokyo?")
}
```

Supports unified `AgentRun` handles across `agent.stream(...)` and `agent.startSession()` (`send`, `steer`, `queue`, `updateSettings`, `compact`), `StructuredOutputOptions`, `EphemeralContext`, `.chatGPTPlan` auth (`BearerTokenProvider`), and **`TuiSession`** to embed Merry's full interactive `ratatui` interface inside native SwiftUI/UIKit/AppKit terminal views over a virtual VT/ANSI byte stream (`AsyncStream<Data>`), with optional host-delegated `ProcessRunner` execution. See [`sdks/swift/README.md`](sdks/swift/README.md).

---

## Docs & Development

| Document | Contents |
| --- | --- |
| [`examples/config.toml`](examples/config.toml) | Annotated configuration reference (sandbox, permissions, compaction, subagents, MCP, themes, keymaps) |
| [SANDBOX.md](SANDBOX.md) | OS sandbox isolation (Landlock/seccomp, Seatbelt, Windows host mode) and permission model |
| [CONTRIBUTING.md](CONTRIBUTING.md) | Personal project philosophy, issue-first workflow, UI visual-proof requirements, and review standards |
| [AGENTS.md](AGENTS.md) | Workspace architecture, crate layer boundaries, runtime/cache contracts, and contributor gates |
| [`sdks/python/README.md`](sdks/python/README.md) | Python SDK guide, examples, and [capability matrix](sdks/python/CAPABILITY_MATRIX.md) |
| [`sdks/swift/README.md`](sdks/swift/README.md) | Swift 6 SDK guide, virtual-terminal `TuiSession`, and Apple XCFramework packaging |

Run local verification checks from the repository root:

```bash
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo build --locked -p merry-process --bin merry-sandbox-helper
cargo test --locked --workspace --features merry-cli/web
```

<sub>Note: `--all-features` and `merry-cli/web` embed `web/dist/` — run <code>(cd web &amp;&amp; npm ci &amp;&amp; npm run build)</code> first on a clean checkout.</sub>

---

## License

Dual-licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT License](LICENSE-MIT), at your option.

Unless explicitly stated otherwise, any contribution intentionally submitted for inclusion in Merry, as defined in the Apache-2.0 license, is dual-licensed as above without additional terms or conditions.
