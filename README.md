<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/banner-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset="assets/banner-light.svg" />
  <img alt="Merry — Lightweight terminal coding agent powered by a unified Rust runtime" src="assets/banner-dark.svg" width="100%" />
</picture>

<br />

[![Release](https://img.shields.io/github/v/release/locez/merry?style=flat-square&label=release)](https://github.com/locez/merry/releases)
[![crates.io merry-cli](https://img.shields.io/crates/v/merry-cli?style=flat-square&label=merry-cli)](https://crates.io/crates/merry-cli)
[![crates.io merry](https://img.shields.io/crates/v/merry?style=flat-square&label=merry)](https://crates.io/crates/merry)
[![PyPI merry-agent](https://img.shields.io/pypi/v/merry-agent?style=flat-square&label=merry-agent)](https://pypi.org/project/merry-agent/)
[![docs.rs](https://img.shields.io/docsrs/merry?style=flat-square)](https://docs.rs/merry)
[![License](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue?style=flat-square)](LICENSE-MIT)
<br />
[![CI](https://img.shields.io/github/actions/workflow/status/locez/merry/reliability-gate.yml?branch=main&style=flat-square&label=CI)](https://github.com/locez/merry/actions/workflows/reliability-gate.yml)
[![Python CI](https://img.shields.io/github/actions/workflow/status/locez/merry/python-sdk.yml?branch=main&style=flat-square&label=Python%20CI)](https://github.com/locez/merry/actions/workflows/python-sdk.yml)
[![Swift CI](https://img.shields.io/github/actions/workflow/status/locez/merry/swift-xcframework.yml?branch=main&style=flat-square&label=Swift%20CI)](https://github.com/locez/merry/actions/workflows/swift-xcframework.yml)

<p>
  <strong>English</strong> · <a href="README.zh-CN.md">简体中文</a>
</p>

<p>
  <a href="#why-merry">Why Merry</a> ·
  <a href="#quick-start">Quick Start</a> ·
  <a href="#interactive-tui">TUI</a> ·
  <a href="#security--sandbox">Sandbox</a> ·
  <a href="#performance--architecture">Performance</a> ·
  <a href="#automation--ci">CI</a> ·
  <a href="#sdks">SDKs</a>
</p>

</div>

https://github.com/user-attachments/assets/f7272d03-d4b8-4ae4-9ba7-547e3bc726f2

> *"Honestly, there isn't much of a why. I just wanted an agent of my own — it sounded fun, so I built one."*

**Merry** is a terminal coding agent written in Rust. One standalone binary (~27 MiB idle RAM) handles interactive terminal sessions, CI scripts, a local Web trace viewer, and native **Rust**, **Python**, and **Swift 6** SDKs — working with **OpenAI**, **Anthropic**, **Google Gemini**, and **ChatGPT** logins.

---

## Why Merry

- **⚡ One 26.8 MiB binary, plus native SDKs**
  No Node.js runtime and no background daemon. The terminal app, CI runs, and native Rust, Python, and Swift 6 SDKs all share the exact same Rust core — and the Swift SDK even includes a virtual-terminal `TuiSession` to embed the full Merry TUI inside native iOS, macOS, and visionOS apps.

- **🛡️ Real OS sandbox on by default + AI permission review**
  Stop choosing between clicking "Allow" fifty times and `--dangerously-skip-permissions`. Linux **Landlock + seccomp** and macOS **Seatbelt** sandbox every command by default (network off, API keys unreachable). Bash AST checks and a lightweight AI reviewer auto-approve safe actions and only interrupt you when something is genuinely risky — notes you add when approving go straight to the model, and you can toggle sandbox or network access live in `/permissions`.

- **🌸 Multi-level subagents (`/swarm`) + local Web trace viewer (`Alt+G`)**
  Subagents can spawn their own child subagents (`explore`, `coder`, `review`, or custom roles) with separate models and write scopes. Jump into any running subagent live from `/tasks`, or hit `Alt+G` to inspect full prompts, diffs, subagent trees, and agent-to-agent messages in your browser — completely local, no external server.

- **🎀 Comfortable for long coding sessions**
  Sketch a plan first in **Plan Mode** (`Alt+P`), then use `/handoff` to carry key conclusions into a fresh session instead of dragging a huge, muddy thread. Highlight any output on the timeline to attach inline review notes (`Alt+C`), and steer or edit queued messages while the agent is still working.

- **🖼️ Native multimodal, switch models anytime**
  Move freely between **OpenAI**, **Anthropic**, **Google Gemini**, and **ChatGPT** (`chatgpt-plan`). Paste or drag-and-drop images, PDFs, audio, and video straight into the terminal — with built-in Rust PDF rendering, provider Files APIs, model-generated media support, a sandboxed browser, `SKILL.md`, and HTTP MCP.

---

## Quick Start

Supports **Linux** (5.13+ for Landlock), **macOS** (Seatbelt), and **Windows** (host mode with PowerShell).

### Install

**Prebuilt binaries** *(recommended — no Rust or Node.js required; includes the `Alt+G` Web viewer)*:

```bash
# Linux (static musl, x86_64 / arm64) & macOS (Apple Silicon / Intel)
curl -fsSL https://github.com/locez/merry/releases/latest/download/install.sh | sh
```

```powershell
# Windows (x86_64)
irm https://github.com/locez/merry/releases/latest/download/install.ps1 | iex
```

**Other options**:

```bash
cargo binstall merry-cli                        # prebuilt via cargo-binstall
cargo install --locked merry-cli --features web # build from crates.io (Rust 1.95+, no Node.js needed)
nix run github:locez/merry                      # Nix flake (Home Manager module included)
```

<details>
<summary>Build from git <code>main</code> (with or without Web viewer)</summary>

```bash
cargo install --locked --git https://github.com/locez/merry merry-cli

# Or include the local Web viewer (requires Node.js 22+):
git clone https://github.com/locez/merry.git && cd merry
(cd web && npm ci && npm run build)
cargo install --locked --path crates/merry-cli --features web
```

</details>

### Run

Start `merry` inside any repository. First launch walks you through provider setup, and you can change providers, models, themes, permissions, or keymaps anytime in `Alt+X → Settings`:

```bash
merry                                   # interactive TUI
merry resume                            # browse and resume past sessions
merry run "fix the failing tests"       # single-shot CLI run (great for scripts & CI)
merry cmd "find the largest Rust files" # generate a command plan without running it
merry auth login chatgpt                # sign in with ChatGPT (`chatgpt-plan`)
merry mcp add context7 https://...      # manage HTTP MCP servers
merry update                            # self-update prebuilt binary
```

- **Optional config file**: Copy [`examples/config.toml`](examples/config.toml) to `~/.config/merry/config.toml` (Linux/macOS) or `%APPDATA%\merry\config.toml` (Windows).
- **Global rules & credentials**: Put cross-repo instructions in `~/.config/merry/AGENTS.md` (or `[global].instructions`). API keys stay isolated outside `config.toml` in `$XDG_DATA_HOME/merry/providers/providers.toml`.

---

## Interactive TUI

Streaming Markdown and syntax-highlighted diffs, clickable copy buttons, lazy-loaded scrollback, and **8 built-in themes** (`Sakura`, `Tokyo Night`, `Catppuccin Mocha`, `Nord`, `Paper Light`, `Everforest`, `Starlight Ink`, `Terminal`) with live transparency.

Press `Alt+G` anytime to open the built-in local **Web viewer** for full prompts, diffs, subagent trees, and inter-agent messages.

### Shortcuts

Customize bindings in `[tui.keymap]` (`alt+` and `option+` both work). On macOS, enable **"Use Option as Meta Key"** in your terminal if you use a non-ABC layout or dead-key chords such as `Option+U`.

| Linux / Windows | macOS | Action |
| --- | --- | --- |
| `Alt+X` | `Option+X` | Command palette & Settings |
| `Alt+P` | `Option+P` | Toggle Plan Mode / view saved plans |
| `Alt+C` | `Option+C` | Quote timeline lines and add inline review comments |
| `Alt+T` | `Option+T` | Inspect full captured command output |
| `Alt+G` | `Option+G` | Open local Web viewer (`--features web`) |
| `Alt+U` / `Alt+R` | `Option+U` / `Option+R` | Jump to previous user message / latest reply |
| `Alt+Up` | `Option+Up` | Edit, reorder, or clear queued messages |
| `Ctrl+V` / drag-drop | `Ctrl+V` / `⌘+V` / drag-drop | Attach images, PDFs, audio, or video |
| `!` *(at prompt start)* | `!` *(at prompt start)* | Run a quick local shell command (`Tab` completes paths) and attach output |
| `Esc` | `Esc` | Interrupt the active turn |

<details>
<summary>Built-in slash commands (<code>/plan</code>, <code>/handoff</code>, <code>/swarm</code>, <code>/code-review</code>, <code>/tasks</code>, <code>/permissions</code>, …)</summary>

<br />

| Command | Aliases | Purpose |
| --- | --- | --- |
| `/plan [prompt]` · `/plans` | — | Toggle read-only Plan Mode, or review saved plans and Approve & Handoff |
| `/handoff [focus]` | — | Carry key conclusions into a clean fresh session |
| `/expand [idea]` | `/prompt-expand` | Turn a rough idea into a repo-grounded prompt |
| `/orchestrate [goal]` | `/swarm` | Coordinate multi-agent coding and review slices |
| `/code-review [scope]` | `/review` | Multi-angle code review |
| `/security-review [scope]` | `/sec-review` | High-confidence security audit |
| `/tasks` | — | Watch background command logs and jump into running subagents |
| `/permissions` | `/perms` | Inspect or toggle live session grants and workspace permissions |
| `/skills` | `/skill` | Browse and insert on-demand `SKILL.md` skills (`$skill-name`) |
| `/compact [focus]` | — | Compact conversation history into a checkpoint |
| `/resume` · `/rename <title>` · `/new` | `/clear` | Switch sessions, rename, or start fresh |
| `/model` · `/reasoning` · `/tier` | `/effort`, `/thinking`, `/service-tier` | Switch model, reasoning effort, or service tier / fast mode |
| `/providers` · `/settings` · `/tips` | `/provider`, `/config` | Manage providers, open Settings, or toggle TUI tips |
| `/copy` · `/save` · `/status` · `/web` | — | Copy latest reply, save checkpoint, check status, open Web viewer |

</details>

---

## Security & Sandbox

Shell commands run confined by default, while Merry's own model and MCP connections stay on the host:

| Platform | Default Mode | Isolation | Network & Process Cleanup |
| --- | --- | --- | --- |
| **Linux** (5.13+) | `--sandbox workspace` | **Landlock** allowlist + **seccomp** | Outbound network blocked until approved |
| **macOS** | `--sandbox workspace` | **Seatbelt** workspace allowlist | Outbound network blocked; private dirs denied |
| **Windows** | `--sandbox off` (host mode) | Permission review & workspace policy | PowerShell + **Job Object** process-tree cleanup |

- **Smart permissions** — Defaults to `--permission-mode auto` (Bash AST checks + lightweight AI reviewer; also supports `ask`, `always-approve`, and `deny`). Notes you enter when approving are forwarded to the model, and `sandbox`, `network`, `ssh_agent`, `gpg_agent`, and `dbus` toggle live in `/permissions`.
- **Isolated credentials** — Provider keys live outside your workspace and sandbox; child processes never inherit `MERRY_*` environment variables.
- **SSRF & worktree safety** — Built-in `web_fetch`, sandboxed browser tools, and MCP block cloud metadata / private-network SSRF and isolate untrusted external output; linked `git worktree` checkouts work out of the box.

See [SANDBOX.md](SANDBOX.md) for the full threat model, allowed paths, and workspace trust rules.

---

## Performance & Architecture

### Memory Footprint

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
| **Merry** | `0.2.0` | **26.8 MiB** | **26.8 MiB** | **1.0×** |
| Pi | `1.10.0` | 113.6 MiB | 116.7 MiB | 4.2× |
| Grok CLI | `1.0.89` | 114.1 MiB | 114.1 MiB | 4.3× |
| Codex CLI | `0.171.0` | 125.9 MiB | 125.9 MiB | 4.7× |
| Claude Code | `2.1.330` | 126.5 MiB | 137.2 MiB | 4.7× |
| Antigravity CLI (`agy`) | `1.5.13` | 224.9 MiB | 224.9 MiB | 8.4× |
| DeepSeek Harness (server only) | `0.2.2-rc.5` | 416.5 MiB | 416.5 MiB | 15.5× |
| OpenCode CLI | `2.6.4` | 503.5 MiB | 740.7 MiB | 18.8× |
| DeepSeek Harness (server + Chrome) | `0.2.2-rc.5` | 789.9 MiB* | — | 29.5× |

<sub>Measured on Linux `x86_64` by cold-starting each agent in a 120×40 PTY inside the same repository directory with zero prompts sent, reading total process-tree `VmRSS` / `VmHWM` from `/proc` after settling (8s). Numbers vary with OS, version, plugins, and active sessions. Claude Code was measured at its initial workspace trust screen; Pi was launched with `--approve` to enter the full interactive TUI past its initial folder-trust prompt; OpenCode CLI was launched with `--standalone` so its private server is included in the process tree. DeepSeek Harness (`dsh web`) excludes the `npx` wrapper; `*` adds headless Chrome's deduplicated `PSS` (334.0 MiB across all browser processes; renderer processes alone: 178.3 MiB `PSS`) to the connected `dsh` server (455.9 MiB `VmRSS`) to avoid double-counting shared browser pages.</sub>

</details>

### Architecture

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/architecture-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset="assets/architecture-light.svg" />
  <img alt="Merry runtime-first architecture diagram" src="assets/architecture-dark.svg" width="100%" />
</picture>

- **Local session persistence** — History, task progress, attachments, and compacted archives are saved locally so you can stop and `merry resume` anytime.
- **Prompt-cache friendly** — System instructions and tool definitions stay stable throughout a session so provider caches hit more often, cutting latency and token cost.
- **Recovery on long runs** — Automatically continues when output hits token limits, compacts and retries on context overflow, breaks out of repeated-error loops, and preserves native thinking/reasoning state across OpenAI, Anthropic, and Gemini (see [AGENTS.md](AGENTS.md)).

---

## Automation & CI

`merry run` and `merry cmd` run on the same engine. Pass `--no-preferences` in CI to ignore local TUI settings, and configure models directly via environment variables without writing any config file:

```bash
# Run in CI with environment variables only — no config file needed
MERRY_BASE_URL="https://api.openai.com/v1" \
MERRY_API_KEY="sk-..." \
MERRY_MODEL="gpt-5.4" \
merry run --no-preferences --events-jsonl --max-turns 20 -C /path/to/repo "Fix the failing unit tests"

# Enforce structured JSON output with any configured provider (openai, anthropic, gemini, …)
merry run --provider gemini --model gemini-2.5-pro --output-schema ./schema.json "Summarize changes"
```

<details>
<summary>Supported <code>MERRY_*</code> environment variables</summary>

- **Overrides**: `MERRY_MODEL`, `MERRY_REASONING_EFFORT`, `MERRY_SERVICE_TIER`, `MERRY_CONTEXT_WINDOW_TOKENS`
- **Select a configured provider** *(mutually exclusive with env-only vars)*: `MERRY_PROVIDER`
- **Env-only provider** *(no config file needed)*: `MERRY_API_KEY` (or `MERRY_API_KEY_FILE`, plus `GEMINI_API_KEY` fallback when `MERRY_PROVIDER_TYPE=gemini`), `MERRY_BASE_URL`, `MERRY_PROVIDER_TYPE` (`openai-compatible` | `anthropic` | `gemini`), `MERRY_PROVIDER_PROTOCOL` (`responses` | `chat_completions`), `MERRY_ANTHROPIC_API_VERSION`, `MERRY_ANTHROPIC_MAX_OUTPUT_TOKENS`

</details>

---

## SDKs

Build custom agents, automation pipelines, or native apps on top of the exact same Rust core — with OpenAI, Anthropic, and Google Gemini support plus multimodal attachments across every binding.

| SDK | Install | Highlights | Guide |
| --- | --- | --- | --- |
| **Rust** ([`merry`](https://crates.io/crates/merry)) | `cargo add merry --features anthropic,gemini` | `#[merry::tool]` macro, streaming & long-lived sessions, multimodal attachments, lifecycle hooks, custom session stores | [docs.rs/merry](https://docs.rs/merry) |
| **Python** ([`merry-agent`](https://pypi.org/project/merry-agent/)) | `pip install merry-agent` *(sdist, Rust 1.95+)* | Async-first, `@merry.tool` with Pydantic schemas, multimodal attachments, lifecycle hooks, custom async session stores | [`sdks/python/README.md`](sdks/python/README.md) |
| **Swift 6** ([`Merry`](sdks/swift/README.md)) | SwiftPM / Apple XCFramework | iOS 17+ / macOS 14+ / visionOS 1+, `@Schemable` macros, multimodal attachments, embeddable virtual-terminal `TuiSession` | [`sdks/swift/README.md`](sdks/swift/README.md) |

<details>
<summary><strong>Rust quick example</strong></summary>

```rust
use merry::{AgentBuilder, SessionId, providers::gemini};

let provider = gemini()
    .api_key("...")?
    .model_name("gemini-2.5-pro")?
    .build()?;

let agent = AgentBuilder::new(SessionId::new("example")?)
    .provider(provider)
    .build()?;

let result = agent.run("Inspect the repository and summarize key modules.").await?;
agent.close().await?;
```

Supports `#[merry::tool]`, long-lived sessions (`start_session` with `steer`/`queue`), multimodal `TaskInput` & `agent.media`, `StructuredOutputConfig`, `EphemeralTurnContext`, `HookRegistry`, and pluggable `SessionStore`. See [`crates/merry/src/lib.rs`](crates/merry/src/lib.rs).

</details>

<details>
<summary><strong>Python quick example</strong></summary>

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
    tools=[lookup_order],
) as agent:
    async with agent.stream("Check order A123.", auto_tools=True) as run:
        async for msg in run:
            if isinstance(msg, merry.Event) and isinstance(
                msg.payload, events.AssistantMessageDeltaPayload
            ):
                print(msg.payload.delta, end="")
        result = await run.result()
```

Supports `OpenAICompatible`, `Anthropic`, and `Gemini` providers, `MediaInput` attachments & `agent.media`, `Agent.resume(...)`, `merry.Hooks`, `StructuredOutputOptions`, and custom async `SessionStore`. See [`sdks/python/README.md`](sdks/python/README.md) and [`CAPABILITY_MATRIX.md`](sdks/python/CAPABILITY_MATRIX.md).

</details>

<details>
<summary><strong>Swift 6 quick example</strong></summary>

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

Supports `.openAI`, `.anthropic`, `.gemini`, and `.chatGPTPlan` providers, multimodal `MediaAttachment` & `agent.media`, unified `AgentRun` sessions, and **`TuiSession`** to embed Merry's full interactive TUI in SwiftUI/UIKit/AppKit apps. See [`sdks/swift/README.md`](sdks/swift/README.md).

</details>

---

## Docs & Development

| Document | Contents |
| --- | --- |
| [`examples/config.toml`](examples/config.toml) | Annotated configuration reference (providers, sandbox, permissions, subagents, MCP, themes, keymaps) |
| [SANDBOX.md](SANDBOX.md) | OS sandbox threat model, allowed paths, and permission rules |
| [CONTRIBUTING.md](CONTRIBUTING.md) | Project philosophy, issue-first workflow, and review standards |
| [AGENTS.md](AGENTS.md) | Codebase layout, crate boundaries, and local test commands |
| [`sdks/python/README.md`](sdks/python/README.md) · [`sdks/swift/README.md`](sdks/swift/README.md) | Python and Swift 6 SDK guides |

Run local verification from the repository root *(on a clean checkout, build Web assets first with `(cd web && npm ci && npm run build)`)*:

```bash
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo build --locked -p merry-process --bin merry-sandbox-helper
cargo test --locked --workspace --features merry-cli/web
```

---

## License

Dual-licensed under either [Apache License, Version 2.0](LICENSE-APACHE) or [MIT License](LICENSE-MIT), at your option.

Unless explicitly stated otherwise, any contribution intentionally submitted for inclusion in Merry, as defined in the Apache-2.0 license, is dual-licensed as above without additional terms or conditions.
