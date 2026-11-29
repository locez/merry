<div align="center">

# Merry

**基于统一 Rust 运行时的轻量级终端编程 Agent。**

[English](README.md) · **简体中文**

</div>

https://github.com/user-attachments/assets/f7272d03-d4b8-4ae4-9ba7-547e3bc726f2

<div align="center">

[![CI](https://img.shields.io/github/actions/workflow/status/locez/merry/reliability-gate.yml?branch=main&label=CI)](https://github.com/locez/merry/actions/workflows/reliability-gate.yml)
[![Python CI](https://img.shields.io/github/actions/workflow/status/locez/merry/python-sdk.yml?branch=main&label=Python%20CI)](https://github.com/locez/merry/actions/workflows/python-sdk.yml)
[![Release](https://img.shields.io/github/v/release/locez/merry?label=release)](https://github.com/locez/merry/releases)
[![crates.io merry-cli](https://img.shields.io/crates/v/merry-cli?label=merry-cli)](https://crates.io/crates/merry-cli)
[![crates.io merry](https://img.shields.io/crates/v/merry?label=merry)](https://crates.io/crates/merry)
[![PyPI merry-agent](https://img.shields.io/pypi/v/merry-agent?label=merry-agent)](https://pypi.org/project/merry-agent/)
[![docs.rs](https://img.shields.io/docsrs/merry)](https://docs.rs/merry)

CLI · 交互式 TUI · Rust SDK · Python SDK

[特性](#特性) · [内存占用](#内存占用) · [快速开始](#快速开始) · [无头与 CI 自动化](#无头与-ci-自动化) · [快捷键](#tui-快捷键) · [沙箱](SANDBOX.md) · [SDK](#sdks) · [配置示例](examples/config.toml)

</div>

## 为什么做 Merry

说实话，并没有什么特别宏大的理由。只是想拥有一个属于自己的 Agent——听起来很有趣，于是就写了。

## 特性

由同一个 Rust 运行时统一负责会话、工具准入、上下文编译、权限审查与生命周期，同时驱动交互式 TUI、无头 CLI、Rust crate 与 Python SDK。

- **极致轻量** — 单个原生 Rust 二进制，不依赖 JS 运行时或后台守护进程，完整交互式 TUI 空闲内存仅约 27 MiB RSS（[横向对比](#内存占用)）。
- **流式 TUI** — Markdown 与语法高亮 Diff、Plan 模式（`Alt+P`）、行内评审批注（`Alt+C`）、`/copy` 与回复锚点跳转、剪贴板图片粘贴，以及多套内置主题（`Sakura`、`Tokyo Night`、`Catppuccin Mocha`、`Nord`、`Paper Light`、`Everforest`、`ANSI`）与可选透明背景。
- **并行子代理（Subagents）** — 内置 `explore`、`coder`、`review` 角色并支持自定义角色、Git worktree 隔离以及 `Tasks` 面板实时观测。
- **默认沙箱隔离** — 在 Linux 通过 Landlock + seccomp、在 macOS 通过 Seatbelt 约束所有进程操作，结合工作区信任机制、`MERRY_*` 环境变量隔离及 AI/人工权限审查（Windows 默认使用主机模式，配合权限审查与 Job Object 进程树清理）。
- **结构化运行时** — 自动保留轮次的上下文压缩、跨进程会话锁、按需加载 `SKILL.md` 技能、持久化记忆、HTTP MCP 服务与可恢复会话。
- **多模型提供商** — 支持 OpenAI Responses / Chat Completions 与 Anthropic Messages、按角色覆写模型，以及面向 CI 的零配置文件 `MERRY_*` 环境变量配置。

## 内存占用

同一台机器上主流终端编程 Agent 的冷启动空闲内存对比：

| Agent | 版本 | 空闲 RSS | 峰值 RSS (`VmHWM`) | 相对 Merry |
| --- | --- | ---: | ---: | ---: |
| **Merry** | `0.1.0` | **26.5 MiB** | **26.5 MiB** | **1.0×** |
| Grok CLI | `1.0.89` | 114.1 MiB | 114.1 MiB | 4.3× |
| Codex CLI | `0.171.0` | 125.9 MiB | 125.9 MiB | 4.8× |
| Claude Code | `2.1.330` | 126.5 MiB | 137.2 MiB | 4.8× |
| Antigravity CLI (`agy`) | `1.5.13` | 224.9 MiB | 224.9 MiB | 8.5× |
| OpenCode CLI | `2.3.0` | 514.6 MiB | 703.7 MiB | 19.4× |
| DeepSeek Harness（仅服务端） | `0.2.2-rc.5` | 416.5 MiB | 416.5 MiB | 15.7× |
| DeepSeek Harness（服务端 + Chrome） | `0.2.2-rc.5` | 789.9 MiB* | — | 29.8× |

<sub>测试环境为 Linux `x86_64`：在同一仓库目录、120×40 PTY 中冷启动各 Agent 且不发送任何提示词，静置 8 秒后从 `/proc` 统计整个进程树的 `VmRSS` / `VmHWM`。实际数值会随操作系统、版本、插件与活跃会话而变化。Claude Code 测得于初始工作区信任界面。DeepSeek Harness（`dsh web`）排除了 `npx` 包装进程；`*` 为连接中的 `dsh` 服务端（455.9 MiB `VmRSS`）加上无头 Chrome 去重后的 `PSS`（浏览器全部进程共 334.0 MiB，其中渲染进程 178.3 MiB `PSS`），避免重复计算共享内存页。</sub>

## 快速开始

支持 Linux（5.13+ 启用 Landlock）、macOS（Seatbelt）与 Windows（主机模式，使用 PowerShell 7 / Windows PowerShell）。

### 预编译二进制（无需 Rust 或 Node.js，内置 `Alt+G` Web 轨迹查看器）

```bash
# Linux (静态 musl, x86_64 / arm64) & macOS (Apple Silicon / Intel)
curl -fsSL https://github.com/locez/merry/releases/latest/download/install.sh | sh
```

```powershell
# Windows (x86_64)
irm https://github.com/locez/merry/releases/latest/download/install.ps1 | iex
```

也可以直接前往 [GitHub Releases](https://github.com/locez/merry/releases) 下载，或使用 `cargo binstall merry-cli`。

### 从 crates.io 安装（需要 Rust 1.95+）

```bash
cargo install --locked merry-cli
# 或启用本地 Web 轨迹查看器（Alt+G），无需 Node.js：
cargo install --locked merry-cli --features web
```

### Nix 与 Home Manager

```bash
nix run github:locez/merry
# 或在 Home Manager flake 中引入 `inputs.merry.homeManagerModules.default`
```

在任意项目目录直接运行 `merry` —— 首次启动时 TUI 会引导完成模型提供商配置，之后随时可通过 `Alt+X → Settings` 调整：

```bash
merry                                   # 启动交互式 TUI
merry resume                            # 选择并恢复历史会话
merry run "修复失败的单元测试"           # 无头执行编程任务（默认继承 TUI 设置）
merry cmd "查找体积最大的 Rust 文件"     # 仅生成命令计划而不自动执行
merry completions fish                  # 输出 Shell 补全脚本（bash, zsh, fish, powershell, elvish）
```

如需使用文件配置（自定义提供商、子代理角色、MCP 服务、技能目录、主题与快捷键），可将 [`examples/config.toml`](examples/config.toml) 复制到 `~/.config/merry/config.toml`（Linux/macOS）或 `%APPDATA%\merry\config.toml`（Windows）。

<details>
<summary>可选：从 git <code>main</code> 分支安装</summary>

```bash
cargo install --locked --git https://github.com/locez/merry merry-cli
```

从源码构建包含本地 Web 轨迹查看器的版本时，需先构建 `web/dist/`（需要 Node.js / npm）：

```bash
git clone https://github.com/locez/merry.git && cd merry
(cd web && npm ci && npm run build)
cargo install --locked --path crates/merry-cli --features web
```

</details>

## 无头与 CI 自动化

`merry run` 与 `merry cmd` 共享 Merry 编程运行时、托管提供商与持久化偏好（优先级：`defaults < config.toml < tui-preferences.toml < MERRY_* 环境变量 < CLI 参数`）。在 CI 环境中可传入 `--no-preferences` 忽略本机 TUI 偏好。

```bash
# 零磁盘配置，直接通过 MERRY_* 环境变量在 CI 中运行
MERRY_BASE_URL="https://api.openai.com/v1" \
MERRY_API_KEY="sk-..." \
MERRY_MODEL="gpt-5.4" \
merry run --no-preferences --events-jsonl --max-turns 20 -C /path/to/repo "修复失败的单元测试"

# 强制结构化 JSON 输出，并通过 CLI 覆盖提供商与模型
merry run --provider anthropic --model claude-sonnet-4-5 --output-schema ./schema.json "生成本次变更摘要"
```

所有 `MERRY_*` 环境变量都会由 `merry-process` 自动从子进程环境中剥离（且 `MERRY_API_KEY_FILE` 会自动加入禁止读取路径策略），确保模型凭据不会泄露给工作区命令或工具。

<details>
<summary>支持的 <code>MERRY_*</code> 提供商环境变量</summary>

- **通用覆盖**：`MERRY_MODEL`、`MERRY_REASONING_EFFORT`、`MERRY_SERVICE_TIER`、`MERRY_CONTEXT_WINDOW_TOKENS`
- **Named 模式**（指定已配置的 provider alias，与 Inline 变量互斥）：`MERRY_PROVIDER`
- **Inline 模式**（无磁盘配置构造临时提供商）：`MERRY_API_KEY` 或 `MERRY_API_KEY_FILE`、`MERRY_BASE_URL`、`MERRY_PROVIDER_TYPE`（`openai-compatible` | `anthropic`）、`MERRY_PROVIDER_PROTOCOL`（`responses` | `chat_completions`）、`MERRY_ANTHROPIC_API_VERSION`、`MERRY_ANTHROPIC_MAX_OUTPUT_TOKENS`

</details>

## TUI 快捷键

可在 `[tui.keymap]` 中自定义按键绑定（同时支持 `alt+` 与 `option+`）。在 macOS 标准 ABC 键盘布局下 `Option` 组合键开箱即用；若使用非 ABC 布局或 `Option+U` 等死键组合，请在终端中开启 **“Use Option as Meta Key”**。

| Linux / Windows | macOS | 功能 |
| --- | --- | --- |
| `Alt+X` | `Option+X` | 命令面板与设置（模型、主题、透明背景） |
| `Alt+P` | `Option+P` | 切换 Plan 模式 |
| `Alt+C` | `Option+C` | 引用时间线文本并附加行内评审批注 |
| `Alt+T` | `Option+T` | 查看已执行命令的完整输出 |
| `Alt+G` | `Option+G` | 打开本地 Web 轨迹查看器（需 `--features web`） |
| `Ctrl+V` | `Ctrl+V` / `⌘+V` | 粘贴剪贴板图片 |
| `Esc` | `Esc` | 中断当前轮次 |

## 沙箱与权限

Linux 与 macOS 默认启用 `--sandbox workspace`：所有命令执行被限制在工作区内，默认关闭网络访问并剥离继承的 `MERRY_*` 环境变量，同时 Merry 自身的模型与 MCP 连接仍运行在宿主机侧。Windows 当前默认使用主机模式（`--sandbox off`），通过 `pwsh` / `powershell.exe`（可用 `MERRY_SHELL` 覆盖）运行并借助 Job Object 清理进程树；显式传入 `--sandbox workspace` 会以 fail-closed 报错，因为原生 Windows 内核沙箱尚未实现。权限审查默认为 `--permission-mode auto`（另支持 `ask`、`always-approve` 与 `deny`）。

关于 Landlock/seccomp、Seatbelt、Windows 主机模式、工作区信任、环境变量隔离及宿主机 socket 集成，详见 [SANDBOX.md](SANDBOX.md)。

## SDKs

### Rust（[`merry`](https://crates.io/crates/merry)）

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
```

支持使用 `#[merry::tool]` 声明强类型异步工具、在 provider 或 `AgentBuilder` 上配置上下文窗口与自动压缩、跨进程会话锁保护并发访问，以及通过 `HookRegistry` 拦截模型或工具轮次。详见 [docs.rs/merry](https://docs.rs/merry) 与 [`crates/merry/src/lib.rs`](crates/merry/src/lib.rs)。

### Python（[`merry-agent`](https://pypi.org/project/merry-agent/)）

```bash
pip install merry-agent   # 导入名仍为 `merry`（当前为 sdist，需要 Rust 1.95+）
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


agent = merry.Agent(
    session_id="example",
    provider=merry.Anthropic(api_key="sk-ant-...", model="claude-sonnet-4-5"),
    system_prompt="You are a concise assistant.",
    tools=[lookup_order],
)

async with agent.stream("Check order A123.") as run:
    async for message in run:
        if isinstance(message, merry.ToolCallBatch):
            await agent.execute_tool_batch(message)
        elif isinstance(message.payload, events.AssistantMessageDeltaPayload):
            print(message.payload.delta, end="")
    result = await run.result()
```

支持 `Agent(...)` / `await Agent.resume(...)`（含跨进程会话锁与显式关闭生命周期）、`@merry.tool` 装饰器、上下文窗口与压缩配置、生命周期钩子（`merry.Hooks`）、结构化输出以及交互式会话（`agent.interactive()`）。详见 [`sdks/python/README.md`](sdks/python/README.md) 与 [`sdks/python/CAPABILITY_MATRIX.md`](sdks/python/CAPABILITY_MATRIX.md)。

## 文档与开发

- [`examples/config.toml`](examples/config.toml) — 带注释的配置参考
- [SANDBOX.md](SANDBOX.md) — 沙箱隔离与权限模型说明
- [AGENTS.md](AGENTS.md) — 工作区架构、crate 边界与贡献规范

```bash
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all
```

## 许可证

采用 [Apache License, Version 2.0](LICENSE-APACHE) 或 [MIT License](LICENSE-MIT) 双协议授权，可任选其一。

除非另有明确说明，向 Merry 提交的任何贡献（依 Apache-2.0 定义）均默认按上述双协议授权，不附带其他额外条款。
