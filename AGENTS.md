# AGENTS.md

Root working contract for Merry. Applies repository-wide unless a nested `AGENTS.md` governs a subtree.

## Scope, Authority & Subtree Guides

- Keep this file limited to stable, repeatable repo rules (regular UTF-8 file, never a symlink — `merry-coding` denies symlinked `AGENTS.md`). Put plans, debt inventories, and drafts in tracked issues or ignored local dirs (`docs/`, `local_docs/`, `merry-raw-docs/`).
- **Authoritative sources** (verify against these before acting; report stale rules instead of broadening scope):
  - `Cargo.toml` — workspace members, `default-members`, Rust edition (`2024`), resolver (`3`), MSRV, features, lints.
  - Current source, tests, `.github/workflows/` — implemented behavior and CI gates.
  - `sdks/python/pyproject.toml`, `sdks/swift/Package.swift`, `web/package.json` — SDK and Web packaging/tooling.
- **Nested subtree guides** (read the matching guide whenever touching either the subtree OR its paired Rust crate):
  - Python SDK & `crates/merry-py` → `sdks/python/AGENTS.md`
  - Swift SDK & `crates/merry-uniffi` → `sdks/swift/AGENTS.md`
  - Web trajectory viewer & `crates/merry-web` → `web/AGENTS.md`
- **Workflow**: Check `git status --short --branch` first and preserve dirty changes. State the target gap and observable proof before substantial edits; inspect sibling paths before adding helpers; implement the smallest slice; verify touched scope then required repo checks; report changed files, verification results, and any unrun/blocked checks honestly.

## Architecture & Layer Boundaries

Merry is **runtime-first**. Ownership constrains new work without requiring unrelated mechanical moves.

| Layer | Crates | Owns | Must NOT Own / Depend On |
|---|---|---|---|
| **Contract** | `merry-core` | Shared IDs, errors, schemas, artifacts, journal/trajectory/event contracts | `merry-llm`, runtime, providers, composition, CLI, bindings |
| **Model Boundary** | `merry-llm` | Provider traits, normalized requests/responses/events, capabilities, tool continuations | Runtime or concrete providers |
| **Runtime** | `merry-runtime` | Source of truth for sessions, task ledger, artifacts, context compilation, durable memory, checkpoints, permission admission, tool execution, cancellation, lifecycle | Production deps on providers, CLI, facade, bindings, or wire types (test-only fixtures OK in dev-deps) |
| **Host / Resource Adapters** | `merry-process`, `merry-tools`, `merry-tools-macros`, `merry-mcp` | Platform process runners, workspace/MCP tool adapters, proc-macro boilerplate (re-exported via `merry`) | Session, ledger, artifact, or coding/permission policy state |
| **Provider Adapters** | `merry-provider-openai`, `merry-provider-anthropic`, `merry-provider-gemini` | External protocol translation at `merry-llm` boundary; wire structs stay private | Runtime, CLI, facade, bindings, or another provider's protocol |
| **Coding Composition** | `merry-coding` | Coding prompts, project rules, tool catalog, permission policy, validation, retry/recovery, final reporting | Parallel policy in facade/surfaces |
| **Rust Facade** | `merry` | Application-facing builders, construction, and event surfaces | Provider wire types or CLI details |
| **Shared App Layer** | `merry-app` | `config.toml`/`providers.toml`/`MERRY_*` loading, XDG paths, TUI prefs/session metadata, workspace trust, provider mgmt, coding host wiring, permission review formatting, OSC 7501 / OSC 7577 | `clap` or terminal rendering deps (`ratatui`, `crossterm`, `arboard`, `image`, `syntect`, `merry-web`) |
| **Interactive TUI** | `merry-tui` | Reusable `ratatui` UI, stdio/virtual VT `TerminalSession`, `TuiSession` lifecycle; consumes `merry` + `merry-app` (+ optional `merry-web`) | `clap`, Windows ACL FFI (`windows-sys`), second runtime state or coding policy |
| **Web Viewer Backend** | `merry-web` | Local HTTP trajectory viewer backend & embedded `web/dist` assets (depends on `merry-core`) | Runtime execution, CLI, or provider state |
| **CLI Product** | `merry-cli` | `clap` CLI, completions, headless `run`/`cmd`, observability, desktop wiring on top of `merry`, `merry-app`, `merry-tui` | Bypassing directly to lower crates; second runtime state or coding policy |
| **Foreign Bindings** | `merry-py`, `merry-uniffi` | Thin FFI/PyO3 conversion, Tokio hosting, lifecycle bridging (consumes `merry`, plus optional `merry-tui` in `merry-uniffi`) | Runtime state, ledger, artifacts, permissions, retries, process supervision, or policy |

- **Dependency direction**: Dependencies point from surfaces/adapters toward contracts and runtime. Put cross-layer contracts in the lower owning layer and translation/orchestration in the higher layer—never bypass via raw JSON, provider structs, PyO3 objects, or string dispatch.
- **No evaluation code in workspace**: Benchmarks, eval harnesses, and eval models are never workspace members, runtime state, or provider wire types.
- **Workspace rules**:
  - Keep Cargo features **additive** (never mutually exclusive). Provider integrations live in provider crates, not runtime feature flags.
  - Note `Cargo.toml` `default-members` excludes `merry-web` and `merry-uniffi`; use `--workspace` (or `-p <crate>`) when verifying them.
  - Add a new crate only for a genuinely distinct ownership, dependency, or compatibility boundary; state the rationale first.

## Runtime, Context & Prompt-Cache Contracts

- **Structured state**: Runtime state is the source of truth, not raw chat history. Summaries are navigation; exact evidence lives in artifacts/source reads. Tool output becomes artifacts and compact ledger updates, not permanent prompt text.
- **Deterministic context**: Durable cross-session memory (`DurableMemory`) injects a session-frozen index (`frozen_context`) without mutating the cacheable prefix mid-session; context compilation is deterministic and reproducible from stored state.
- **Prompt / KV cache reuse**: Any change to provider-visible request composition (system/developer text, segment order, tool names/descriptions/input schemas/order, output schemas) must assess prefix cache reuse:
  - Keep the request prefix and tool list/order stable throughout a session; place dynamic state after stable instructions and tool definitions.
  - **Never** dynamically add, remove, rename, rewrite, or reorder tools merely to reflect phase, role, permission, or UI state—enforce those via runtime admission or typed execution validation unless a genuinely different model contract requires a separate surface.
  - Cache reuse is an optimization, never a correctness requirement; when a cache-breaking change is necessary, explain why in the summary and add deterministic request/schema/order tests.
- **Provider boundary**: Merry owns provider traits, normalized types, and tool schemas in `merry-llm`; provider crates render wire payloads. Keep direct `reqwest` in provider crates (no competing multiprovider wrapper). Provider conversation state is not Merry state (Responses adapters default `store = false` and never use `previous_response_id` as the task ledger).
- **Parallel tool calls**: Stay enabled when supported. Parallel-safe calls in one response run concurrently; calls depending on an earlier result stay sequential.

## Cross-File Sync & Serialization Contracts

Update paired artifacts in the **same change** whenever their source schema/surface changes:

- **`config.toml` / `providers.toml` schema** (`merry-app` / `merry-cli`) → update `examples/config.toml` (no secrets, private endpoints, or local paths) AND `nix/home-manager.nix`; CLI config tests must continue parsing `examples/config.toml`.
- **`TrajectoryEvent` / `crates/merry-core/schema/trajectory-event.json`** → keep `merry-core` schema/fixture contract tests passing and regenerate & check `web/src/trajectory-contract.generated.ts` (see `web/AGENTS.md`).
- **`crates/merry-uniffi` public FFI surface** → regenerate & check Swift bindings via `bash sdks/swift/scripts/generate-bindings.sh` (see `sdks/swift/AGENTS.md`).
- **Serialization**: Keep serialized fields explicit and versionable (treat renames as breaking changes). Use `#[serde(deny_unknown_fields)]` on strict external input unless forward compatibility is required. Never serialize internal-only state. Cover stabilized schema-generating types with snapshot-style tests.

## Rust Engineering & Concurrency Guardrails

- **Dead code & lint hygiene**: Dead code is forbidden—delete unused code, imports, and obsolete helpers immediately. Never silence warnings with `#[allow(dead_code)]`, `#[allow(unused*)]`, or broad `#[allow(clippy::...)]`. Narrow item-scoped `#[allow(...)]` is permitted only with a brief comment for compiler-invisible constraints (`#[cfg]`, feature gates, reviewed FFI).
- **Lean internal changes**: For private/`pub(crate)` APIs, modify existing signatures and callers directly instead of adding sibling methods or transitional wrappers. Every compatibility shim or fallback must name its removal condition and tracking issue in a `TODO`. Avoid adding temporary config keys or UI workarounds that bypass existing conventions.
- **Types & boundaries**: Normalize external JSON, provider payloads, config, and FFI values at their boundary—never let `serde_json::Value`, `HashMap<String, Value>`, `Box<dyn Any>`, or wire structs become domain state. No reflection, string dispatch, `Any` downcasts, or global mutable state. Use newtypes for validated IDs/protocol names (`SessionId`, `ArtifactId`, `ToolName`, etc.), start visibility at `pub(crate)`, and validate invariants in constructors/builders.
- **Errors**: Library crates use typed `thiserror` errors preserving `#[source]` and failure categories (`anyhow` is fine in binaries/examples/tests). Never use `unwrap`, `expect`, panic, or unchecked casts to hide missing validation on external input in library production paths.
- **Async, concurrency & durability**:
  - Tokio is the runtime (no executor abstraction). Event APIs are stream-first (`BoxFuture`/`BoxStream` at public dyn boundaries) over bounded `tokio::sync::mpsc` channels; dropping a stream or cancelling its token stops producers and side effects.
  - **Durability ordering**: No observable `RuntimeEvent` may claim an artifact, ledger update, or checkpoint before that state is durably written.
  - **Task ownership**: No fire-and-forget `tokio::spawn`—every task needs an owner, retained handle, cancellation path, await path, and result inspection.
  - **No blocking in async**: Never perform blocking IO or hold `std::sync` lock guards across `.await`. Use `spawn_blocking` only for bounded work. Add cancellation checkpoints in long loops, release resources on cancel, and keep start/stop/retry/shutdown idempotent.
- **Structure, `#[cfg]`, `unsafe`, docs & macros**:
  - Keep Rust source files under **1000 lines** (move large inline tests with extracted modules; explain any temporary exception and follow-up split).
  - Isolate cohesive feature-gated or platform-specific code (and its unit tests) behind a single `#[cfg(...)] mod ...;` boundary instead of scattering predicates. Pair optional features with disabled-feature behavior tests (fail-closed or typed unsupported error).
  - Workspace enforces `unsafe_code = "deny"` (existing reviewed exceptions are confined to isolated OS/Tokio FFI wrappers). Any new `unsafe` requires strong justification, isolation, a `SAFETY:` comment, safe API wrapper, and boundary tests.
  - Add concise Rustdoc on public items and non-obvious invariants. Macros remove boilerplate only—never register global state or alter runtime policy.

## Security & External Input

- Never expose secrets, API keys, tokens, private keys, sessions, private endpoints, or local machine paths in logs, errors, tests, fixtures, configs, artifacts, issues, or commits.
- Never bypass auth, TLS, validation, sandbox, or permission checks for convenience.
- Validate URLs, file paths (prevent traversal/symlink escape), redirects, content types, env vars, and subprocess arguments at their owning boundary.
- Pass subprocess arguments as explicit argument lists—never assemble shell strings unless the boundary is deliberate, validated, minimum-scoped, and documented.
- Enforce timeouts, response-size limits, path scopes, and cancellation on network, file, process, and tool ops, with positive and negative automated tests.

## Testing & Verification

- **High-signal tests only**: Every test must protect an observable behavior, invariant, boundary, or regression. Reject and delete tautological tests (testing derived `Debug`/`Clone`/`Default`, plain constructors that only echo inputs, duplicated production formulas, testing mocks instead of Merry, or brittle assertions on source text/private fields/private call order).
- **Async & setup discipline**: Cover normal, failure, cancellation, timeout, repeated-call, and exceptional-shutdown paths. Synchronize async tests with events, futures, cancellation tokens, paused Tokio time, or task handles—never arbitrary sleeps (except explicit timeout contracts). Extract shared test helpers once setup exceeds ~15 lines and repeats. Isolate live-provider tests behind mocks/fixtures/opt-in env.
- **No test weakening**: Never fix a failing test by deleting coverage, weakening assertions, expanding lint exclusions, or swallowing errors.
- **Interactive UI changes**: Unit tests alone are insufficient for TUI/Web UX changes—verify interactively when runnable, or state exact environment limits if unavailable.
- **Verification commands** (run smallest touched checks while iterating, then full applicable gates before reporting; unrun = unverified). When `cargo-nextest` is available, prefer `cargo nextest run` over `cargo test` (and run `cargo test --doc` separately for doctests):

```bash
git diff --check
cargo fmt --all --check

# Prerequisites when `web/dist` is missing (`--all-features` / `merry-cli/web` embeds it):
#   (cd web && npm ci && npm run build)
cargo clippy --locked --all-targets --all-features -- -D warnings

# Sandbox tests require the helper binary built first:
cargo build --locked -p merry-process --bin merry-sandbox-helper
cargo test --locked --workspace --features merry-cli/web
# Or, when `cargo-nextest` is installed:
#   cargo nextest run --locked --workspace --features merry-cli/web
#   cargo test --locked --workspace --features merry-cli/web --doc
```

- When changing optional features or `Cargo.toml` flags, also run CI's slim feature gates:
  - `cargo check --locked -p merry --no-default-features --features openai-compatible`
  - `cargo test --locked -p merry-runtime -p merry-process -p merry-tools --no-default-features --lib`
  - `cargo test --locked -p merry-cli --no-default-features --bins`
  - `cargo clippy --locked -p merry-cli --no-default-features --all-targets -- -D warnings`
- For Python, Swift/UniFFI, or Web changes, run the verification commands in `sdks/python/AGENTS.md`, `sdks/swift/AGENTS.md`, or `web/AGENTS.md`. Re-run acceptance checks after branch integration.

## Git & Change Safety

- Branch naming: `<type>/<short-description>` (e.g., `feat/add-runtime-stream`, `fix/handle-timeout`). One logical task per branch; do not develop directly on `main`.
- Integrate via fast-forward only (`git merge --ff-only <source>` after fetching). Never use `--no-ff`, squash, rebase-and-merge, force-push, or automatic history rewrites unless explicitly requested; if fast-forward fails, stop and report why.
- Never reset, restore, clean, amend, rebase, or rewrite another author's commits or overwrite existing changes destructively without explicit approval.
- Preserve GPG/SSH commit-signing configuration; if signing fails, report it instead of changing signing policy.
- Use Conventional Commit subjects (`feat(runtime): ...`, `fix(tui): ...`) with why, behavior changes, and verification in the body (`Refs: #<n>` ongoing, `Closes #<n>` only when complete).
- Review staged diffs before committing; never commit secrets, caches, build artifacts, or ignored local docs (`docs/`, `local_docs/`, `merry-raw-docs/`).
