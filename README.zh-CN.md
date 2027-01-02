<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/banner-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset="assets/banner-light.svg" />
  <img alt="Merry — 基于统一 Rust 运行时的轻量级终端编程 Agent" src="assets/banner-dark.svg" width="100%" />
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
  <a href="README.md">English</a> · <strong>简体中文</strong>
</p>

<p>
  <a href="#为什么用-merry">亮点</a> ·
  <a href="#快速开始">快速开始</a> ·
  <a href="#交互式-tui">TUI</a> ·
  <a href="#安全与沙箱">沙箱</a> ·
  <a href="#性能与架构">性能与架构</a> ·
  <a href="#命令行与-ci">CI</a> ·
  <a href="#sdk">SDK</a>
</p>

</div>

https://github.com/user-attachments/assets/f7272d03-d4b8-4ae4-9ba7-547e3bc726f2

> *「说实话，并没有什么特别宏大的理由。只是想拥有一个属于自己的 Agent——听起来很有趣，于是就写了。」*

**Merry** 是一个用 Rust 写的终端编程 Agent。只有一个可执行文件，闲置内存不到 27 MiB——平时在终端里用、放进 CI 里跑、按快捷键在本地浏览器查执行记录，或者用 Rust / Python / Swift 6 SDK 集成到自己的程序里，用的都是同一套内核。支持 **OpenAI**、**Anthropic**、**Google Gemini** 和 **ChatGPT** 账号登录。

---

## 为什么用 Merry

- **⚡ 26.8 MiB 单个可执行文件，自带全套 SDK**
  不依赖 Node.js，也不在后台起常驻服务。命令行终端、CI 脚本，以及 Rust / Python / Swift 6 SDK 共用同一套 Rust 代码；Swift SDK 还提供虚拟终端 `TuiSession`，可以把完整的终端界面直接嵌进原生 iOS、macOS 和 visionOS 应用里。

- **🛡️ 默认开系统级沙箱 + AI 辅助审批**
  不用再在「狂点确认」和 `--dangerously-skip-permissions` 之间二选一。Linux 用 **Landlock + seccomp**、macOS 用 **Seatbelt** 默认把每条命令关在沙箱里（默认断网、拿不到 API 密钥）。配合 Bash 语法分析与一个轻量 AI 审查自动放行安全操作，只在真正有风险时弹窗问你；审批时写的备注会直接传给模型，沙箱和联网权限也能在 `/permissions` 里随时开关。

- **🌸 多层子代理（`/swarm`）+ 本地浏览器查全过程（`Alt+G`）**
  大任务里子代理可以继续派发下一级子代理（`explore`、`coder`、`review` 或自定义角色），各自用不同模型、互不干扰可写目录。在 `/tasks` 里能随时切进任意正在跑的子代理看实时进展；按 `Alt+G` 直接在本地浏览器看完整 Prompt、Diff、子代理层级和代理间消息，不依赖任何外部服务。

- **🎀 长对话也能顺手用下去**
  复杂需求先开 **Plan 模式**（`Alt+P`）把方案对齐，再用 `/handoff` 把关键结论带进新会话，不用拖着越聊越糊的旧对话硬撑。看到哪段输出不对劲，直接在时间线上划选加批注（`Alt+C`），跑着的时候也能随时插话或改排队消息。

- **🖼️ 原生多模态，模型随便换**
  **OpenAI**、**Anthropic**、**Google Gemini** 和 **ChatGPT** 账号（`chatgpt-plan`）随时切换。终端里直接粘贴或拖入图片、PDF、音频、视频就能发给模型，内置纯 Rust PDF 解析、各家 Files API、沙箱浏览器、`SKILL.md` 技能和 HTTP MCP，也支持保存模型生成的图片等文件。

---

## 快速开始

支持 **Linux**（5.13+ 启用 Landlock）、**macOS**（Seatbelt）与 **Windows**（PowerShell 主机模式）。

### 安装

**预编译二进制** *（推荐 —— 无需 Rust 或 Node.js，内置 `Alt+G` Web 查看器）*：

```bash
# Linux (静态 musl, x86_64 / arm64) & macOS (Apple Silicon / Intel)
curl -fsSL https://github.com/locez/merry/releases/latest/download/install.sh | sh
```

```powershell
# Windows (x86_64)
irm https://github.com/locez/merry/releases/latest/download/install.ps1 | iex
```

**其他安装方式**：

```bash
cargo binstall merry-cli                        # 通过 cargo-binstall 安装预编译包
cargo install --locked merry-cli --features web # 从 crates.io 编译（Rust 1.95+，无需 Node.js）
nix run github:locez/merry                      # Nix flake（内置 Home Manager 模块）
```

<details>
<summary>从 git <code>main</code> 分支源码构建（含 Web 查看器）</summary>

```bash
cargo install --locked --git https://github.com/locez/merry merry-cli

# 如需内置本地 Web 查看器（需要 Node.js 22+）：
git clone https://github.com/locez/merry.git && cd merry
(cd web && npm ci && npm run build)
cargo install --locked --path crates/merry-cli --features web
```

</details>

### 启动

在任意项目目录直接运行 `merry`。首次启动会引导完成模型配置，之后随时按 `Alt+X → Settings` 切换提供商、模型、主题、权限或快捷键：

```bash
merry                                   # 启动交互式 TUI
merry resume                            # 浏览并继续历史会话
merry run "修复失败的单元测试"           # 命令行单次运行（适合脚本和 CI）
merry cmd "查找体积最大的 Rust 文件"     # 只生成命令方案，不自动执行
merry auth login chatgpt                # 登录 ChatGPT（`chatgpt-plan`）
merry mcp add context7 https://...      # 管理 HTTP MCP 服务
merry update                            # 检查并更新预编译二进制
```

- **可选配置文件**：复制 [`examples/config.toml`](examples/config.toml) 到 `~/.config/merry/config.toml`（Linux/macOS）或 `%APPDATA%\merry\config.toml`（Windows）。
- **全局规则与密钥隔离**：跨项目通用指令可写入 `~/.config/merry/AGENTS.md`（或 `[global].instructions`）；API 密钥单独存放在 `$XDG_DATA_HOME/merry/providers/providers.toml`，不会混进 `config.toml`。

---

## 交互式 TUI

支持流式 Markdown 与语法高亮 Diff、一键复制按钮、向上滚动懒加载历史归档，内置 **8 套主题**（`Sakura`、`Tokyo Night`、`Catppuccin Mocha`、`Nord`、`Paper Light`、`Everforest`、`Starlight Ink`、`Terminal`）并支持实时透明背景。

随时按 `Alt+G` 打开内置本地 **Web 查看器**，查看完整 Prompt、代码 Diff、多级子代理树与代理间消息。

### 常用快捷键

可在 `[tui.keymap]` 自定义按键（`alt+` 与 `option+` 等价）。在 macOS 上如果使用非 ABC 键盘布局或 `Option+U` 等死键组合，请在终端中开启 **「Use Option as Meta Key」**。

| Linux / Windows | macOS | 功能 |
| --- | --- | --- |
| `Alt+X` | `Option+X` | 命令面板与设置 |
| `Alt+P` | `Option+P` | 切换 Plan 模式 / 查看已保存计划 |
| `Alt+C` | `Option+C` | 引用时间线内容并添加行内批注 |
| `Alt+T` | `Option+T` | 查看已执行命令的完整输出 |
| `Alt+G` | `Option+G` | 打开本地 Web 查看器（需 `--features web`） |
| `Alt+U` / `Alt+R` | `Option+U` / `Option+R` | 跳到上一条用户输入 / 最新一条回复 |
| `Alt+Up` | `Option+Up` | 编辑、重排或清空排队消息 |
| `Ctrl+V` / 拖拽文件 | `Ctrl+V` / `⌘+V` / 拖拽 | 粘贴或拖入图片、PDF、音频、视频附件 |
| `!` *（行首输入）* | `!` *（行首输入）* | 顺手跑一条本地 Shell 命令（`Tab` 补全路径）并把结果带入下轮 |
| `Esc` | `Esc` | 中断当前轮次 |

<details>
<summary>内置斜杠命令（<code>/plan</code>、<code>/handoff</code>、<code>/swarm</code>、<code>/code-review</code>、<code>/tasks</code>、<code>/permissions</code> 等）</summary>

<br />

| 命令 | 别名 | 说明 |
| --- | --- | --- |
| `/plan [prompt]` · `/plans` | — | 切换只读 Plan 模式，或查看计划历史并一键 Approve & Handoff |
| `/handoff [focus]` | — | 提炼当前会话结论，干净切入新会话继续 |
| `/expand [idea]` | `/prompt-expand` | 把粗略想法整理成贴合代码库上下文的可执行提示词 |
| `/orchestrate [goal]` | `/swarm` | 拆分并协调多代理并行编码与评审 |
| `/code-review [scope]` | `/review` | 多视角代码审查 |
| `/security-review [scope]` | `/sec-review` | 高置信度安全审计 |
| `/tasks` | — | 查看后台命令日志，并切进去看正在运行的子代理 |
| `/permissions` | `/perms` | 查看或开关当前会话授权与工作区权限 |
| `/skills` | `/skill` | 浏览并插入按需加载的 `SKILL.md` 技能（`$skill-name`） |
| `/compact [focus]` | — | 手动压缩对话历史 |
| `/resume` · `/rename <title>` · `/new` | `/clear` | 切换历史会话、重命名或新建会话 |
| `/model` · `/reasoning` · `/tier` | `/effort`, `/thinking`, `/service-tier` | 切换模型、推理深度或服务档位 / fast 模式 |
| `/providers` · `/settings` · `/tips` | `/provider`, `/config` | 管理提供商、打开设置或开关提示条 |
| `/copy` · `/save` · `/status` · `/web` | — | 复制最新回复、保存检查点、查看状态、打开 Web 查看器 |

</details>

---

## 安全与沙箱

所有 Shell 命令默认运行在沙箱内，Merry 自身的模型请求与 MCP 连接保持在宿主机侧：

| 平台 | 默认模式 | 隔离机制 | 网络与进程清理 |
| --- | --- | --- | --- |
| **Linux** (5.13+) | `--sandbox workspace` | **Landlock** 路径白名单 + **seccomp** | 未经批准默认禁止出网 |
| **macOS** | `--sandbox workspace` | **Seatbelt** 工作区白名单 | 未经批准默认禁止出网，私有目录不可见 |
| **Windows** | `--sandbox off`（主机模式） | 权限审查与工作区策略 | PowerShell + **Job Object** 进程树回收 |

- **智能审批** — 默认 `--permission-mode auto`（Bash 语法风险识别 + 轻量 AI 审查，也支持 `ask` / `always-approve` / `deny`）。审批时填写的备注会直接传给模型，`sandbox`、`network`、`ssh_agent`、`gpg_agent`、`dbus` 均可在 `/permissions` 实时开关，无需重启。
- **密钥隔离** — API 密钥独立存在工作区与沙箱之外，子进程自动剥离所有 `MERRY_*` 环境变量。
- **防 SSRF 与原生兼容 worktree** — 内置网页抓取、沙箱浏览器与 MCP 会拦截内网和云元数据地址，并隔离外部不可信内容；`git worktree` 仓库开箱即用。

完整威胁模型、默认路径白名单与信任规则详见 [SANDBOX.md](SANDBOX.md)。

---

## 性能与架构

### 内存占用

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/memory-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset="assets/memory-light.svg" />
  <img alt="主流终端编程 Agent 冷启动空闲内存对比" src="assets/memory-dark.svg" width="100%" />
</picture>

<details>
<summary>查看完整测试数据表（空闲 RSS 与峰值 <code>VmHWM</code>）及测试方法</summary>

<br />

| Agent | 版本 | 空闲 RSS | 峰值 RSS (`VmHWM`) | 相对 Merry |
| --- | --- | ---: | ---: | ---: |
| **Merry** | `0.2.0` | **26.8 MiB** | **26.8 MiB** | **1.0×** |
| Pi | `1.10.0` | 113.6 MiB | 116.7 MiB | 4.2× |
| Grok CLI | `1.0.89` | 114.1 MiB | 114.1 MiB | 4.3× |
| Codex CLI | `0.171.0` | 125.9 MiB | 125.9 MiB | 4.7× |
| Claude Code | `2.1.330` | 126.5 MiB | 137.2 MiB | 4.7× |
| Antigravity CLI (`agy`) | `1.5.13` | 224.9 MiB | 224.9 MiB | 8.4× |
| DeepSeek Harness（仅服务端） | `0.2.2-rc.5` | 416.5 MiB | 416.5 MiB | 15.5× |
| OpenCode CLI | `2.6.4` | 503.5 MiB | 740.7 MiB | 18.8× |
| DeepSeek Harness（服务端 + Chrome） | `0.2.2-rc.5` | 789.9 MiB* | — | 29.5× |

<sub>测试环境为 Linux `x86_64`：在同一仓库目录、120×40 PTY 中冷启动各 Agent 且不发送任何提示词，静置 8 秒后从 `/proc` 统计整个进程树的 `VmRSS` / `VmHWM`。实际数值会随操作系统、版本、插件与活跃会话而变化。Claude Code 测得于初始工作区信任界面；Pi 使用 `--approve` 跳过首次目录信任提示以进入完整交互式 TUI；OpenCode CLI 使用 `--standalone` 启动以便将私有服务端一并计入进程树。DeepSeek Harness（`dsh web`）排除了 `npx` 包装进程；`*` 为连接中的 `dsh` 服务端（455.9 MiB `VmRSS`）加上无头 Chrome 去重后的 `PSS`（浏览器全部进程共 334.0 MiB，其中渲染进程 178.3 MiB `PSS`），避免重复计算共享内存页。</sub>

</details>

### 架构设计

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/architecture-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset="assets/architecture-light.svg" />
  <img alt="Merry 运行时优先架构图" src="assets/architecture-dark.svg" width="100%" />
</picture>

- **本地保存会话** — 对话记录、任务进度、附件和历史压缩归档都保存在本地，随时中断、随时 `merry resume` 续上。
- **Prompt Cache 友好** — 会话中保持系统提示与工具列表稳定不变，尽量命中厂商缓存，长对话更省 Token 也更快。
- **长任务不容易跑崩** — 输出被截断时自动续写、快超上下文上限时自动压缩重试、连续报错时自动跳出死循环，并原生保留 OpenAI、Anthropic、Gemini 各自的思考过程（详见 [AGENTS.md](AGENTS.md)）。

---

## 命令行与 CI

`merry run` 与 `merry cmd` 共用同一套引擎。在 CI 中加上 `--no-preferences` 可忽略本机 TUI 偏好，也可以只靠环境变量指定模型，不需要提前写配置文件：

```bash
# 只用环境变量直接在 CI 中运行，无需配置文件
MERRY_BASE_URL="https://api.openai.com/v1" \
MERRY_API_KEY="sk-..." \
MERRY_MODEL="gpt-5.4" \
merry run --no-preferences --events-jsonl --max-turns 20 -C /path/to/repo "修复失败的单元测试"

# 强制结构化 JSON 输出，按需切换已配置提供商（openai / anthropic / gemini 等）
merry run --provider gemini --model gemini-2.5-pro --output-schema ./schema.json "生成本次变更摘要"
```

<details>
<summary>支持的 <code>MERRY_*</code> 环境变量</summary>

- **常用覆盖**：`MERRY_MODEL`、`MERRY_REASONING_EFFORT`、`MERRY_SERVICE_TIER`、`MERRY_CONTEXT_WINDOW_TOKENS`
- **选择已配置提供商** *（与环境变量直连互斥）*：`MERRY_PROVIDER`
- **只用环境变量配置** *（无需配置文件）*：`MERRY_API_KEY`（或 `MERRY_API_KEY_FILE`；当 `MERRY_PROVIDER_TYPE=gemini` 时也支持回退读取 `GEMINI_API_KEY`）、`MERRY_BASE_URL`、`MERRY_PROVIDER_TYPE`（`openai-compatible` | `anthropic` | `gemini`）、`MERRY_PROVIDER_PROTOCOL`（`responses` | `chat_completions`）、`MERRY_ANTHROPIC_API_VERSION`、`MERRY_ANTHROPIC_MAX_OUTPUT_TOKENS`

</details>

---

## SDK

在同一套 Rust 核心上构建自定义 Agent、自动化流水线或原生应用，全端支持 OpenAI、Anthropic、Google Gemini 与多模态附件：

| SDK | 安装 | 核心特性 | 文档 |
| --- | --- | --- | --- |
| **Rust**（[`merry`](https://crates.io/crates/merry)） | `cargo add merry --features anthropic,gemini` | `#[merry::tool]` 宏、流式与长会话、多模态附件、生命周期钩子、自定义持久化存储 | [docs.rs/merry](https://docs.rs/merry) |
| **Python**（[`merry-agent`](https://pypi.org/project/merry-agent/)） | `pip install merry-agent` *（sdist，需 Rust 1.95+）* | 原生异步、`@merry.tool` 与 Pydantic Schema、多模态附件、钩子与异步存储扩展 | [`sdks/python/README.md`](sdks/python/README.md) |
| **Swift 6**（[`Merry`](sdks/swift/README.md)） | SwiftPM / Apple XCFramework | iOS 17+ / macOS 14+ / visionOS 1+、`@Schemable` 宏、多模态附件、可嵌入虚拟终端 `TuiSession` | [`sdks/swift/README.md`](sdks/swift/README.md) |

<details>
<summary><strong>Rust 快速示例</strong></summary>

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

支持 `#[merry::tool]`、长会话（`start_session` + `steer`/`queue`）、多模态 `TaskInput` 与 `agent.media`、`StructuredOutputConfig`、`EphemeralTurnContext`、`HookRegistry` 及可插拔 `SessionStore`。详见 [`crates/merry/src/lib.rs`](crates/merry/src/lib.rs)。

</details>

<details>
<summary><strong>Python 快速示例</strong></summary>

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

支持 `OpenAICompatible`、`Anthropic` 与 `Gemini` 提供商、`MediaInput` 附件与 `agent.media`、`Agent.resume(...)`、`merry.Hooks`、`StructuredOutputOptions` 及自定义异步 `SessionStore`。详见 [`sdks/python/README.md`](sdks/python/README.md) 与 [`CAPABILITY_MATRIX.md`](sdks/python/CAPABILITY_MATRIX.md)。

</details>

<details>
<summary><strong>Swift 6 快速示例</strong></summary>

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

支持 `.openAI`、`.anthropic`、`.gemini` 与 `.chatGPTPlan` 提供商、多模态 `MediaAttachment` 与 `agent.media`、统一 `AgentRun` 会话，以及将完整 `ratatui` 界面嵌入原生 SwiftUI/UIKit/AppKit 应用的 **`TuiSession`**。详见 [`sdks/swift/README.md`](sdks/swift/README.md)。

</details>

---

## 文档与开发

| 文档 | 内容 |
| --- | --- |
| [`examples/config.toml`](examples/config.toml) | 带完整注释的配置参考（提供商、沙箱、权限、子代理、MCP、主题与快捷键） |
| [SANDBOX.md](SANDBOX.md) | 操作系统沙箱威胁模型、路径白名单与权限规则 |
| [CONTRIBUTING.md](CONTRIBUTING.md) | 个人项目理念、先开 Issue 讨论与评审标准 |
| [AGENTS.md](AGENTS.md) | 代码结构、模块边界与本地测试命令 |
| [`sdks/python/README.md`](sdks/python/README.md) · [`sdks/swift/README.md`](sdks/swift/README.md) | Python 与 Swift 6 SDK 使用指南 |

在仓库根目录运行本地验证 *（全新克隆请先运行 `(cd web && npm ci && npm run build)` 构建 Web 资源）*：

```bash
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo build --locked -p merry-process --bin merry-sandbox-helper
cargo test --locked --workspace --features merry-cli/web
```

---

## 许可证

采用 [Apache License, Version 2.0](LICENSE-APACHE) 或 [MIT License](LICENSE-MIT) 双协议授权，可任选其一。

除非另有明确说明，向 Merry 提交的任何贡献（依 Apache-2.0 定义）均默认按上述双协议授权，不附带其他额外条款。
