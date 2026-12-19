<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/banner-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset="assets/banner-light.svg" />
  <img alt="Merry — 基于统一 Rust 运行时的轻量级终端编程 Agent" src="assets/banner-dark.svg" width="100%" />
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
  <a href="README.md">English</a> · <strong>简体中文</strong>
</p>

<p>
  <a href="#核心亮点">核心亮点</a> ·
  <a href="#内存占用">内存占用</a> ·
  <a href="#架构设计">架构设计</a> ·
  <a href="#快速开始">快速开始</a> ·
  <a href="#交互式-tui-与工作流">TUI 与工作流</a> ·
  <a href="#安全与沙箱">安全与沙箱</a> ·
  <a href="#无头与-ci-自动化">CI 自动化</a> ·
  <a href="#sdk">SDK</a>
</p>

</div>

https://github.com/user-attachments/assets/f7272d03-d4b8-4ae4-9ba7-547e3bc726f2

> *「说实话，并没有什么特别宏大的理由。只是想拥有一个属于自己的 Agent——听起来很有趣，于是就写了。」*

最初只是写给自己玩的终端 Agent，如今演进成了一套**以运行时为核心（Runtime-First）的 Rust 引擎**：由同一个核心统一负责会话、上下文编译、Prompt Cache 复用、工具准入、操作系统级沙箱、权限审查与生命周期，同时驱动交互式 TUI、无头 CI CLI、本地 Web 轨迹查看器，以及原生 **Rust**、**Python** 和 **Swift 6** SDK，零重复策略。

---

## 核心亮点

<table>
  <tr>
    <td width="50%" valign="top">
      <h3>极致轻量的原生内核</h3>
      单个静态 Rust 二进制，无 JS 运行时、无后台守护进程，完整交互式 TUI 冷启动空闲内存仅 <strong>20.7 MiB RSS</strong>（<a href="#内存占用">横向对比</a>）。面向 Prompt Cache 设计的上下文编译、保留完整轮次的自动压缩与懒加载归档，以及跨进程会话锁。
    </td>
    <td width="50%" valign="top">
      <h3>打磨细致的流式 TUI</h3>
      响应式居中排版、语法高亮 Markdown 与 Diff、<strong>Plan 模式</strong>（<code>Alt+P</code>）与 <code>/plans</code> / <code>/handoff</code> 会话衔接、时间线行内评审批注（<code>Alt+C</code>）、内置 <code>/expand</code> / <code>/orchestrate</code> / <code>/code-review</code> / <code>/security-review</code>、自动展开 TodoDock 与弹性底部审批坞、响应式 <code>resume</code> 会话工作台、剪贴板图片粘贴、本地 <strong>Web 轨迹查看器</strong>（<code>Alt+G</code>），以及 7 套内置主题与分层透明背景。
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <h3>默认开启操作系统级沙箱</h3>
      在 Linux 通过 <strong>Landlock + seccomp</strong>、在 macOS 通过 <strong>Seatbelt</strong> 约束所有命令执行（未经批准默认断网）；Windows 采用主机模式并结合 Job Object 清理进程树。统一三态能力策略（<code>deny</code> / <code>ask</code> / <code>allow</code>）、Tree-sitter Bash AST 风险检测、AI + 人工权限审查、实时 <code>/permissions</code> 面板，以及自动剥离 <code>MERRY_*</code> 凭据。
    </td>
    <td width="50%" valign="top">
      <h3>并行子代理与独立工作目录</h3>
      内置 <code>explore</code>、<code>coder</code>、<code>review</code> 专家角色并支持自定义角色（<code>.merry/roles/&lt;name&gt;.toml</code>）、VCS 无关的按任务 <code>working_dir</code> 目录范围约束、按角色独立配置提供商/模型/预算，以及在 <code>/tasks</code> 面板中通过 Crew Card 与分页接管视图实时观测。
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <h3>多模态工具、浏览器与 MCP</h3>
      纯 Rust <code>read_file</code>（代码、图片、PDF、Office 文档、Jupyter Notebook）与局部 <code>apply_patch</code>、带强 SSRF 防护的沙箱化无头浏览器（<code>browser_tab</code>、<code>browser_network</code>）与 <code>web_fetch</code>、流式 HTTP MCP 服务、按需加载 <code>SKILL.md</code> 技能，以及持久化记忆。
    </td>
    <td width="50%" valign="top">
      <h3>多模型提供商与多语言 SDK</h3>
      支持 OpenAI Responses / Chat Completions、Anthropic Messages 与 ChatGPT 登录（<code>merry auth login chatgpt</code>）、按角色覆写模型、面向 CI 的零磁盘 <code>MERRY_*</code> 环境变量配置，以及原生 <strong>Rust</strong>、<strong>Python</strong> 与 <strong>Swift 6</strong> SDK（含支持 iOS / macOS / Mac Catalyst / visionOS 虚拟终端 TUI 嵌入的 Apple XCFramework）。
    </td>
  </tr>
</table>

---

## 内存占用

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
| **Merry** | `0.2.0` | **20.7 MiB** | **20.7 MiB** | **1.0×** |
| Pi | `1.10.0` | 113.6 MiB | 116.7 MiB | 5.5× |
| Grok CLI | `1.0.89` | 114.1 MiB | 114.1 MiB | 5.5× |
| Codex CLI | `0.171.0` | 125.9 MiB | 125.9 MiB | 6.1× |
| Claude Code | `2.1.330` | 126.5 MiB | 137.2 MiB | 6.1× |
| Antigravity CLI (`agy`) | `1.5.13` | 224.9 MiB | 224.9 MiB | 10.9× |
| DeepSeek Harness（仅服务端） | `0.2.2-rc.5` | 416.5 MiB | 416.5 MiB | 20.1× |
| OpenCode CLI | `2.6.4` | 503.5 MiB | 740.7 MiB | 24.3× |
| DeepSeek Harness（服务端 + Chrome） | `0.2.2-rc.5` | 789.9 MiB* | — | 38.2× |

<sub>测试环境为 Linux `x86_64`：在同一仓库目录、120×40 PTY 中冷启动各 Agent 且不发送任何提示词，静置 8 秒后从 `/proc` 统计整个进程树的 `VmRSS` / `VmHWM`。实际数值会随操作系统、版本、插件与活跃会话而变化。Claude Code 测得于初始工作区信任界面；Pi 使用 `--approve` 跳过首次目录信任提示以进入完整交互式 TUI；OpenCode CLI 使用 `--standalone` 启动以便将私有服务端一并计入进程树。DeepSeek Harness（`dsh web`）排除了 `npx` 包装进程；`*` 为连接中的 `dsh` 服务端（455.9 MiB `VmRSS`）加上无头 Chrome 去重后的 `PSS`（浏览器全部进程共 334.0 MiB，其中渲染进程 178.3 MiB `PSS`），避免重复计算共享内存页。</sub>

</details>

---

## 架构设计

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/architecture-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset="assets/architecture-light.svg" />
  <img alt="Merry 运行时优先架构图" src="assets/architecture-dark.svg" width="100%" />
</picture>

- **结构化状态而非裸聊天记录** — 会话、任务账本、工具产物与压缩归档均作为持久化 Rust 契约落盘，而非无限膨胀的提示词缓冲区。
- **原生面向 Prompt Cache 复用** — 请求前缀与工具定义在会话周期内保持冻结稳定（不会因阶段、角色或权限变化动态增删或重排工具），动态状态始终位于可缓存前缀之后。
- **零重复策略** — 交互式 TUI、无头 CI 与 Rust / Python / Swift 绑定全部共用同一套沙箱、权限准入、重试与上下文压缩引擎。完整 crate 边界详见 [AGENTS.md](AGENTS.md)。

---

## 快速开始

支持 **Linux**（5.13+ 启用 Landlock）、**macOS**（Seatbelt）与 **Windows**（主机模式，使用 PowerShell 7 / Windows PowerShell）。

### 1. 安装

**预编译二进制** *（推荐 —— 无需 Rust 或 Node.js，内置 `Alt+G` Web 轨迹查看器）*：

```bash
# Linux (静态 musl, x86_64 / arm64) & macOS (Apple Silicon / Intel)
curl -fsSL https://github.com/locez/merry/releases/latest/download/install.sh | sh
```

```powershell
# Windows (x86_64)
irm https://github.com/locez/merry/releases/latest/download/install.ps1 | iex
```

也可以直接前往 [GitHub Releases](https://github.com/locez/merry/releases) 下载压缩包，或通过 `cargo binstall merry-cli` 安装。

**从 crates.io 安装** *（需要 Rust 1.95+）*：

```bash
cargo install --locked merry-cli
# 或启用内置本地 Web 轨迹查看器（Alt+G），同样无需 Node.js：
cargo install --locked merry-cli --features web
```

**Nix 与 Home Manager**：

```bash
nix run github:locez/merry
# 或在 Home Manager flake 中引入 `inputs.merry.homeManagerModules.default`
```

<details>
<summary>可选：从 git <code>main</code> 分支或源码构建（含 Web 查看器）</summary>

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

### 2. 启动

在任意项目目录直接运行 `merry`。首次启动时 TUI 会引导完成模型提供商配置，之后随时可通过 `Alt+X → Settings` 调整提供商、模型、主题、权限或快捷键：

```bash
merry                                   # 启动交互式 TUI
merry resume                            # 打开响应式历史会话工作台
merry run "修复失败的单元测试"           # 无头执行编程任务（默认继承 TUI 设置）
merry cmd "查找体积最大的 Rust 文件"     # 仅生成命令计划而不自动执行
merry auth login chatgpt                # 登录 ChatGPT（`chatgpt-plan`）
merry update                            # 检查并安装预编译 CLI 更新
merry completions fish                  # 输出 Shell 补全脚本（bash, zsh, fish, powershell, elvish）
```

如需使用文件配置（全局指令、子代理角色、MCP 服务、技能目录、主题、顶栏项与快捷键），可将 [`examples/config.toml`](examples/config.toml) 复制到 `~/.config/merry/config.toml`（Linux/macOS）或 `%APPDATA%\merry\config.toml`（Windows）。用户信任的全局指令可放在 `~/.config/merry/AGENTS.md` 或 `[global].instructions`（Home Manager 中为 `programs.merry.instructions`），会自动注入跨工作区的可缓存稳定前缀。模型凭据不会写入 `config.toml`，而是独立隔离保存在 `$XDG_DATA_HOME/merry/providers/providers.toml` 中。

---

## 交互式 TUI 与工作流

Merry 的 `ratatui` 界面专为长时间编码会话打造：流式 Markdown 与语法高亮 Diff、可点击的回复/代码复制按钮、向上滚动懒加载压缩归档，以及 **7 套内置主题**（`Sakura`、`Tokyo Night`、`Catppuccin Mocha`、`Nord`、`Paper Light`、`Everforest`、`Terminal`），支持实时切换透明背景与逐槽位自定义配色。

### 快捷键

可在 `[tui.keymap]` 中自定义绑定（配置同时接受 `alt+` 与 `option+`）。在 macOS 标准 ABC 键盘布局下 `Option` 组合键开箱即用；若使用非 ABC 布局或 `Option+U` 等死键组合，请在终端中开启 **「Use Option as Meta Key」**。

| Linux / Windows | macOS | 功能 |
| --- | --- | --- |
| `Alt+X` | `Option+X` | 命令面板与设置（模型、提供商、主题、透明背景） |
| `Alt+P` | `Option+P` | 切换 Plan 模式 / 审阅计划历史 |
| `Alt+C` | `Option+C` | 引用时间线文本并附加行内评审批注 |
| `Alt+T` | `Option+T` | 查看已执行命令的完整捕获输出 |
| `Alt+G` | `Option+G` | 打开本地 Web 轨迹查看器（需 `--features web`） |
| `Alt+U` / `Alt+R` | `Option+U` / `Option+R` | 跳转到上一条用户输入 / 最新一条助手回复 |
| `Ctrl+V` | `Ctrl+V` / `⌘+V` | 粘贴剪贴板图片 |
| `Esc` | `Esc` | 中断当前轮次 |

<details>
<summary>内置斜杠命令（<code>/plan</code>、<code>/handoff</code>、<code>/orchestrate</code>、<code>/code-review</code>、<code>/permissions</code>、<code>/tasks</code> 等）</summary>

<br />

| 命令 | 别名 | 说明 |
| --- | --- | --- |
| `/plan [prompt]` | — | 切换只读 Plan 模式，或直接为指定任务开始规划 |
| `/plans` | — | 打开计划审阅与历史视图（支持批准并 Handoff 到新会话） |
| `/handoff [focus]` | — | 提炼当前会话并在干净的新会话中无缝衔接 |
| `/expand [idea or task]` | `/prompt-expand` | 将粗略想法编译为贴合上下文的可执行提示词 |
| `/orchestrate [task or goal]` | — | 以 Tech Lead 模式编排并行子代理切片与结对评审 |
| `/code-review [scope]` | `/review` | 多视角批判性代码审查（默认审查未提交变更或指定范围） |
| `/security-review [scope]` | `/sec-review` | 高置信度安全审计（带误报过滤） |
| `/permissions` | `/perms` | 查看与撤销当前会话临时授权及已保存的工作区权限 |
| `/tasks` | — | 实时监控后台进程与并行子代理（Crew Card 与分页接管） |
| `/skills` | `/skill` | 浏览并插入按需加载的 `SKILL.md` 技能（`$skill-name`） |
| `/compact [focus]` | — | 手动将对话历史压缩为检查点 |
| `/resume` · `/rename <title>` · `/new` | `/clear` | 切换历史会话、重命名当前主题或新建会话 |
| `/copy` · `/save` · `/status` · `/web` | — | 复制最新回复、保存检查点、查看状态、打开 Web 查看器 |
| `/model` · `/reasoning [effort]` · `/tier [tier]` | `/effort`, `/thinking`, `/service-tier` | 切换模型、推理深度或服务档位 / fast 模式 |
| `/providers` · `/settings` | `/provider`, `/config` | 管理提供商或打开设置 |

</details>

---

## 安全与沙箱

所有命令操作默认运行在沙箱约束之下，而 Merry 自身的模型请求与 MCP 连接保持在宿主机侧：

| 平台 | 默认模式 | 进程与文件系统隔离 | 网络与进程树控制 |
| --- | --- | --- | --- |
| **Linux** (5.13+) | `--sandbox workspace` | **Landlock** 白名单（6.12+ 启用 ABI V6 socket/信号隔离）+ **seccomp** | 未经批准默认拒绝出网（同时禁止 `io_uring` 与原始 socket） |
| **macOS** | `--sandbox workspace` | **Seatbelt**（`/usr/bin/sandbox-exec`）同口径工作区白名单 | 未经批准默认拒绝出网，私有目录保持拒绝访问 |
| **Windows** | `--sandbox off`（主机模式） | 权限审查 + `WorkspaceAccessPolicy`；显式 `--sandbox workspace` 以 fail-closed 拒绝 | PowerShell（`pwsh` / `powershell.exe` / `MERRY_SHELL`）+ **Job Object** 进程树清理 |

- **三态能力策略** — `network`、`ssh_agent`、`gpg_agent` 与 `dbus` 统一支持 `deny`、`ask`（默认）或 `allow`，可在 `/permissions` 或设置中实时切换，无需重启。
- **分层权限审查** — 默认启用 `--permission-mode auto`（轻量 AI 审查模型先行判定，可配 `--auto-fallback ask|deny`），亦支持 `ask`、`always-approve` 与 `deny`，结合 Tree-sitter Bash AST 危险命令识别及 `Once` / `Session` 粒度授权。
- **凭据隔离** — 提供商密钥独立存于 `$XDG_DATA_HOME/merry/providers/`（对沙箱与内置文件工具均不可见）；`merry-process` 会自动从所有子进程环境中剥离 `MERRY_*` 变量，并将 `MERRY_API_KEY_FILE` 加入禁止读取路径。
- **强 SSRF 防护** — 内置 `web_fetch` 与沙箱化浏览器工具无条件拦截云元数据地址、链路本地地址、`file://` 及回环 DNS 重绑定。

完整威胁模型、默认路径基线、工作区信任机制与宿主机 socket 集成详见 [SANDBOX.md](SANDBOX.md)。

---

## 无头与 CI 自动化

`merry run` 与 `merry cmd` 共用同一套编程运行时、托管提供商与配置优先级（`defaults < config.toml < tui-preferences.toml < MERRY_* 环境变量 < CLI 参数`）。在 CI 中可传入 `--no-preferences` 忽略本机 TUI 偏好，确保执行结果可复现。

```bash
# 零磁盘配置，直接通过 MERRY_* 环境变量在 CI 中运行
MERRY_BASE_URL="https://api.openai.com/v1" \
MERRY_API_KEY="sk-..." \
MERRY_MODEL="gpt-5.4" \
merry run --no-preferences --events-jsonl --max-turns 20 -C /path/to/repo "修复失败的单元测试"

# 强制结构化 JSON 输出，并通过 CLI 覆盖提供商与模型
merry run --provider anthropic --model claude-sonnet-4-5 --output-schema ./schema.json "生成本次变更摘要"
```

<details>
<summary>支持的 <code>MERRY_*</code> 提供商环境变量</summary>

- **通用覆盖**：`MERRY_MODEL`、`MERRY_REASONING_EFFORT`、`MERRY_SERVICE_TIER`、`MERRY_CONTEXT_WINDOW_TOKENS`
- **Named 模式** *（选择已配置的 provider alias，与 Inline 变量互斥）*：`MERRY_PROVIDER`
- **Inline 模式** *（零磁盘配置构造临时提供商）*：`MERRY_API_KEY` 或 `MERRY_API_KEY_FILE`、`MERRY_BASE_URL`、`MERRY_PROVIDER_TYPE`（`openai-compatible` | `anthropic`）、`MERRY_PROVIDER_PROTOCOL`（`responses` | `chat_completions`）、`MERRY_ANTHROPIC_API_VERSION`、`MERRY_ANTHROPIC_MAX_OUTPUT_TOKENS`

</details>

---

## SDK

在同一套 Rust 运行时之上构建自定义 Agent、自动化流水线或原生客户端应用。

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
agent.close().await?;
```

支持使用 `#[merry::tool]` 声明强类型异步工具、通过 `agent.start_session()` 运行统一长会话（`steer`、`queue`、热更新设置与手动压缩）、注入轮次级 `EphemeralTurnContext`、配置结构化输出模式（`StructuredOutputConfig`）、通过跨进程会话锁保护并发访问，以及借助 `HookRegistry` 拦截模型或工具轮次。详见 [docs.rs/merry](https://docs.rs/merry) 与 [`crates/merry/src/lib.rs`](crates/merry/src/lib.rs)。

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

支持 `async with Agent(...)` / `Agent.resume(...)`、`@merry.tool` 装饰器、上下文压缩配置、生命周期钩子（`merry.Hooks`）、`EphemeralContext`、`StructuredOutputOptions`，以及通过 `agent.stream(...)` 和 `agent.start_session()` 统一返回的 `AgentRun` 长会话控制（`send`、`steer`、`queue`、`update_settings`、`compact`）。详见 [`sdks/python/README.md`](sdks/python/README.md) 与 [`sdks/python/CAPABILITY_MATRIX.md`](sdks/python/CAPABILITY_MATRIX.md)。

### Swift 6（[`sdks/swift`](sdks/swift/README.md)）

基于 UniFFI（`crates/merry-uniffi`）封装的原生 Swift 6 包，面向 **iOS 17+**、**Mac Catalyst 17+**、**macOS 14+** 与 **visionOS 1+**，并提供可复现的 Apple XCFramework 打包流水线：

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

支持跨 `agent.stream(...)` 与 `agent.startSession()` 统一的 `AgentRun` 句柄（`send`、`steer`、`queue`、`updateSettings`、`compact`）、`StructuredOutputOptions`、`EphemeralContext`、`.chatGPTPlan` 鉴权（`BearerTokenProvider`），同时提供 **`TuiSession`**，可将 Merry 完整的交互式 `ratatui` 终端界面通过虚拟 VT/ANSI 字节流（`AsyncStream<Data>`）直接嵌入原生 SwiftUI / UIKit / AppKit 终端视图，并可选接入宿主侧 `ProcessRunner` 执行回调。详见 [`sdks/swift/README.md`](sdks/swift/README.md)。

---

## 文档与开发

| 文档 | 内容 |
| --- | --- |
| [`examples/config.toml`](examples/config.toml) | 带完整注释的配置参考（沙箱、权限、压缩、子代理、MCP、主题与快捷键） |
| [SANDBOX.md](SANDBOX.md) | 操作系统沙箱隔离（Landlock/seccomp、Seatbelt、Windows 主机模式）与权限模型 |
| [CONTRIBUTING.md](CONTRIBUTING.md) | 个人项目理念、先开 Issue 讨论、UI 实拍截图要求与评审规范 |
| [AGENTS.md](AGENTS.md) | 工作区架构、crate 分层边界、运行时/缓存契约与贡献门禁 |
| [`sdks/python/README.md`](sdks/python/README.md) | Python SDK 使用指南、示例与[能力矩阵](sdks/python/CAPABILITY_MATRIX.md) |
| [`sdks/swift/README.md`](sdks/swift/README.md) | Swift 6 SDK 指南、虚拟终端 `TuiSession` 与 Apple XCFramework 构建 |

在仓库根目录运行本地验证门禁：

```bash
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo build --locked -p merry-process --bin merry-sandbox-helper
cargo test --locked --workspace --features merry-cli/web
```

<sub>提示：`--all-features` 与 `merry-cli/web` 会嵌入 `web/dist/`，全新克隆的仓库请先执行 <code>(cd web &amp;&amp; npm ci &amp;&amp; npm run build)</code>。</sub>

---

## 许可证

采用 [Apache License, Version 2.0](LICENSE-APACHE) 或 [MIT License](LICENSE-MIT) 双协议授权，可任选其一。

除非另有明确说明，向 Merry 提交的任何贡献（依 Apache-2.0 定义）均默认按上述双协议授权，不附带其他额外条款。
