# Merry Python SDK

The Python package is an async-first ergonomic wrapper over the Rust-owned
Merry facade. Python owns typed conversion and host-side callable execution;
Rust owns sessions, events, tool outputs, ledger state, permissions, retries,
tool admission, and run lifecycle.

## Install

From PyPI (currently published as a source distribution; requires **Rust 1.95+**):

```bash
pip install merry-agent
# or
uv add merry-agent
```

Or build from the repository root:

```bash
cd sdks/python
uv sync
uv build
```

The package exposes the native extension as `merry._merry`. Application code
should use the typed `merry` package and its focused submodules (`merry.config`,
`merry.errors`, `merry.events`, `merry.hooks`, `merry.session_store`,
`merry.tools`) instead of constructing native objects directly.

## Examples

The examples use the live OpenAI-compatible provider configured through
`MERRY_OPENAI_API_KEY`, `MERRY_OPENAI_MODEL`, and the optional
`MERRY_OPENAI_BASE_URL`:

```bash
uv run examples/basic_agent.py                # streaming with async with
uv run examples/tool_decorator.py             # @merry.tool host execution
uv run examples/lifecycle_hooks.py            # context window + lifecycle hooks
uv run examples/compaction_customization.py   # custom compaction policy, prompt & provider
uv run examples/structured_output.py          # two-field typed JSON output
uv run examples/interactive_session.py        # long-lived interactive loop
uv run examples/multi_runtime_orchestration.py  # compose independent runtimes
```

## Build An Agent

Construct an `Agent` directly with keyword arguments (or use `Agent.builder()`
for fluent step-by-step configuration). Provider, prompt, generation, and
workspace validation remain owned by the Rust facade:

```python
from pathlib import Path
import merry

agent = merry.Agent(
    session_id="demo",
    provider=merry.OpenAICompatible(
        api_key="...",
        model="gpt-4.1-mini",
        base_url="https://api.example.test/v1",
        service_tier=merry.OpenAIServiceTier.PRIORITY,
        headers={"X-Request-Source": "sdk-demo"},
        extra_body={"user": "demo-user"},
    ),
    system_prompt=merry.PromptProfile(
        base_instructions="You are a concise engineering assistant.",
        stable_blocks=[
            merry.PromptBlock("style", "Prefer direct answers with exact paths."),
        ],
        reasoning_visibility=merry.ReasoningVisibility.USER_FACING,
    ),
    generation=merry.GenerationConfig(
        max_output_tokens=2048,
        parallel_tool_calls=merry.ParallelToolCalls.AUTO,
    ),
    workspace=merry.WorkspaceConfig(
        root=Path("."),
        patch=merry.PatchConfig(write_scope=["src"]),
    ),
    session_store=Path("sessions"),
    max_model_turns=32,
)
```

Passing a plain string to `system_prompt="..."` is shorthand for
`PromptProfile(base_instructions="...")`.

`WorkspaceConfig` maps to the Rust coding profile. `WorkspaceLimits` fields
default to `None`, inheriting Rust defaults; set only the bounds you want to
override.

Anthropic Messages uses the same constructor:

```python
agent = merry.Agent(
    session_id="anthropic-session",
    provider=merry.Anthropic(
        api_key="...",
        model="claude-sonnet-4-5",
        context_window_tokens=200_000,
        speed=merry.AnthropicSpeed.FAST,
    ),
)
```

## Context Window And Compaction

The Rust runtime resolves the effective context window in deterministic order:

1. **Session-level explicit override** (`Agent(..., context_window_tokens=...)` or
   `await session.update_settings(context_window_tokens=...)`) -> `"explicit_config"`
2. **Provider capability** (`OpenAICompatible(..., context_window_tokens=...)` or
   `Anthropic(..., context_window_tokens=...)`) -> `"provider_capabilities"`
3. **Bundled catalog** (conservative built-in windows for common official models) -> `"bundled_catalog"`
4. **Fallback** (`272_000` tokens when no metadata is supplied) -> `"fallback"`

You can inspect the active window and source on `result.session_usage.context`
(`resolved_model_window_tokens`, `effective_window_tokens`, `source`), and
customize compaction policy, trigger threshold, summary prompt, dedicated
compaction provider, or structured-output retries on `Agent` / `AgentBuilder`:

```python
agent = merry.Agent(
    provider=merry.OpenAICompatible(
        api_key="...",
        model="deepseek-chat",
        context_window_tokens=128_000,
    ),
    # Optional dedicated model/provider for compaction (RuntimeModelRole::ContextCompaction):
    compaction_provider=merry.OpenAICompatible(
        api_key="...",
        model="gpt-4.1-mini",
        context_window_tokens=128_000,
    ),
    # Optional session-level override (takes precedence over provider):
    # context_window_tokens=96_000,
    compaction=merry.CompactionConfig(
        enabled=True,
        retained_model_turns=3,
        target_output_tokens=2048,
        max_accepted_output_bytes=32_768,
        one_shot_retained_tool_exchanges=3,
        trigger_threshold_percent=75,  # default: 85 (range: 1..=100)
        reasoning_effort="low",
        # Optional: pass a plain string, or use CompactionPrompt for structured control.
        prompt=merry.CompactionPrompt.custom(
            "Summarize confirmed decisions, modified files, and open blockers."
        ).with_user_context("Always preserve auth invariants."),
    ),  # or CompactionConfig.disabled(...)
    structured_output_retry_policy=merry.StructuredOutputRetryPolicy(max_retries=2),
)

# Manual compaction is also available directly on Agent (outside an active run)
# or on AgentRun (e.g. from agent.start_session()), with optional focus text and per-call CompactionPolicy:
outcome = await agent.compact(
    focus="Preserve auth invariants",
    policy=merry.CompactionPolicy(retained_model_turns=2),
)
```

Compaction configuration options:

- `CompactionConfig` / `CompactionPolicy`:
  - `enabled`: enable or disable automatic compaction when usage crosses the threshold (`CompactionConfig.disabled(...)` disables auto-compaction while keeping manual compaction defaults).
  - `trigger_threshold_percent`: percentage (`1..=100`, default `85`) of the dynamic-body budget that triggers automatic compaction.
  - `retained_model_turns`: preferred number of most-recent model turns kept verbatim after compaction (default `5`).
  - `target_output_tokens`: soft summary token target given to the compaction model (`None` derives from the window).
  - `max_accepted_output_bytes`: hard UTF-8 byte ceiling accepted for the summary (`None` uses Rust defaults).
  - `one_shot_retained_tool_exchanges`: raw tool exchanges retained during one-shot fallback compaction (default `5`).
  - `reasoning_effort`: optional reasoning effort override applied only to compaction requests.
- `CompactionPrompt` (all fields optional; `prompt=None` uses Merry's built-in summary prompt):
  - Plain string shorthand: `CompactionConfig(prompt="Summarize decisions and blockers.")` replaces the summary instructions directly. Plain text or Markdown works — `<summary>...</summary>` tags are **not** required (if a model emits `<analysis>...</analysis>` or `<summary>...</summary>`, Merry strips `<analysis>` and extracts `<summary>`; otherwise non-empty output is kept verbatim).
  - `CompactionPrompt.default().with_user_context("...")`: keeps Merry's built-in summary instructions and attaches persistent focus guidance to both automatic and manual compactions.
  - `CompactionPrompt.custom("...").with_user_context("...")`: replaces the summary instructions and attaches persistent focus guidance.
  - Manual `compact(focus="...")`: merges per-call `focus` automatically after any persistent `user_context` — no manual template placeholders are needed.

In interactive sessions, `await session.update_settings(compaction=..., compaction_provider=...)`
applies updated compaction settings or swaps/clears (`compaction_provider=None`)
the dedicated compaction provider at the next model-request boundary.

## Lifecycle Hooks And Turn Control (`merry.hooks`)

Use `merry.Hooks` to intercept model steps and tool executions with typed
decisions while keeping runtime state and journal settlement in Rust:

- `@hooks.before_model_step` -> `BeforeModelDecision.continue_normally(...)` (with
  optional `generation_override`, `dynamic_steering_note` injected after the
  cached prefix, and `force_compact=True`) or `BeforeModelDecision.stop_turn(...)`
- `@hooks.after_model_step` -> `AfterModelDecision.accept()`,
  `AfterModelDecision.continue_with(text)` (force another model turn even when
  the model did not call tools), or `AfterModelDecision.stop_turn(...)`
- `@hooks.before_tool_call(tools=[...])` -> `BeforeToolDecision.allow()`,
  `.modify_input(arguments)` (re-validated against the tool schema),
  `.deny(message)`, `.short_circuit(output)`, or `.stop_turn(...)`
- `@hooks.after_tool_call(tools=[...])` -> `AfterToolDecision.continue_normally()`,
  `.modify_output(output)`, or `.stop_turn(...)`

Unregistered hook points and non-matching `tools=[...]` filters emit **zero**
hook bridge messages from Rust. Built-in strategy helpers are also exported:
`max_token_budget_hook`, `deny_tools_hook`, and
`require_condition_before_stop_hook`.

```python
hooks = merry.Hooks()
hooks.before_model_step(merry.max_token_budget_hook(100_000))


@hooks.before_tool_call(tools=["lookup_order"])
async def rewrite_order(ctx: merry.BeforeToolCallContext) -> merry.BeforeToolDecision:
    if ctx.arguments.get("order_id") == "blocked":
        return merry.BeforeToolDecision.deny("Order lookup blocked by policy.")
    return merry.BeforeToolDecision.allow()


agent = merry.Agent(
    provider=merry.OpenAICompatible(api_key="...", model="gpt-4.1-mini"),
    tools=[lookup_order],
    hooks=hooks,
)
result = await agent.run("Check order A123.")
if result.status is merry.RunStatus.STOPPED_BY_HOOK and result.hook_stop is not None:
    print(result.hook_stop.hook_point, result.hook_stop.reason)
```

- `agent.stream(..., auto_hooks=True, auto_tools=False)` (default): runs
  registered Python hooks automatically on the caller's asyncio loop and yields
  only `Event | ToolCallBatch`. Pass `auto_tools=True` to also execute host
  tools automatically while streaming events.
- `agent.stream(..., auto_hooks=False)`: yields `HookInvocation` messages
  directly so external workflows or approval UIs can resolve them manually via
  `await invocation.submit(decision)` or `await invocation.fail(message)`.
- Hook exceptions are fail-closed: Python reports the failure to Rust so
  pending tool calls settle cleanly and re-raises the original exception.

## Tools (`@merry.tool`)

Define standalone async tools with `@merry.tool` and pass them via `tools=[...]`
(or register them on `AgentBuilder` with `@builder.tool`).

Two input styles are supported:
- **Multi-parameter function signatures** using `Annotated[..., Field(description=...)]`
- **Single Pydantic `BaseModel` input** with `ConfigDict(extra="forbid")` and
  `Field(description=...)` on every field

Outputs may be any Pydantic `BaseModel` (no input-only schema constraints
required), `str`, `TextContent`, `JsonContent`, or bounded JSON values.
Set `parallel_safe=True` to opt a tool into concurrent wave execution when the
model requests multiple calls in one batch:

```python
from typing import Annotated
from pydantic import BaseModel, Field
import merry


class LookupOutput(BaseModel):
    order_id: str
    status: str


@merry.tool(parallel_safe=True)
async def lookup_order(
    order_id: Annotated[str, Field(description="Stable order identifier.")],
) -> LookupOutput:
    """Look up an order by id."""
    return LookupOutput(order_id=order_id, status="shipped")


agent = merry.Agent(
    session_id="tool-session",
    provider=merry.OpenAICompatible(api_key="...", model="gpt-4.1-mini"),
    tools=[lookup_order],
)
```

Expected business failures should raise `ToolDomainError`; they become failed
tool results so the model can recover. Unexpected handler exceptions are logged
by exception type only (never exposing sensitive messages), mapped to
`MerryToolError`, and cancel the run.

## Streaming And Running

`Agent.run()` executes registered host tools automatically and returns the
durable `RunResult`. `Agent.stream()` returns the unified `AgentRun` async
context manager (`auto_tools=False` yields `ToolCallBatch` for explicit control;
pass `auto_tools=True` to execute registered tools automatically). Both `run()`
and `stream()` also accept turn-scoped `ephemeral_context` blocks appended
after the cacheable prompt prefix (never persisted to the session journal):

```python
import merry
from merry import events

ephemeral = merry.EphemeralContext(
    [merry.PromptBlock("ide_state", "Active file: src/app.py")],
    scope=merry.EphemeralContextScope.FIRST_STEP,
)

async with agent.stream(
    "Inspect the repository and summarize the result.",
    ephemeral_context=ephemeral,
    auto_tools=True,
) as run:
    async for message in run:
        if isinstance(message, merry.Event) and isinstance(
            message.payload, events.AssistantMessageDeltaPayload
        ):
            print(message.payload.delta, end="")
    result = await run.result()

assert result.status is merry.RunStatus.COMPLETED
```

Leaving the `async with` block cancels any unfinished run and awaits durable
Rust shutdown cleanly.

## Unified Long-Lived Sessions (`AgentRun`)

Use `agent.start_session()` for long-lived multi-turn sessions returning the
same unified `AgentRun` handle with `session.send(..., ephemeral_context=...)`,
`session.steer(...)` (inject at next safe step boundary), `session.queue(...)`
(run after active turn completes), `session.input_queue` controls (`pause`,
`resume`, `flush`, `snapshot`, `update`, `remove`), mid-turn
`session.interrupt()`, hot settings updates (`session.update_settings(...)`),
and manual compaction (`session.compact(...)`):

```python
import merry
from merry import events

async with agent.start_session(auto_tools=True) as session:
    # Apply runtime settings at the next model-request boundary
    await session.update_settings(context_window_tokens=128_000)
    await session.send(
        "Hello!",
        ephemeral_context=merry.EphemeralContext(
            [merry.PromptBlock("context", "Current branch: main")]
        ),
    )
    await session.steer("Keep your reply to one sentence.")
    await session.queue("Then list two follow-up checks.")

    async for message in session:
        if not isinstance(message, merry.Event):
            continue
        if isinstance(message.payload, events.AgentRunStateChangedPayload):
            # AgentRunState: WAITING_FOR_INPUT / RUNNING_MODEL / RUNNING_TOOL / INTERRUPTING / CLOSED
            pass
        elif isinstance(message.payload, events.AssistantMessagePayload):
            print(message.payload.text)
            break

    # Clear explicit override (returns to provider/catalog window) or compact while idle
    await session.update_settings(context_window_tokens=None)
    outcome = await session.compact(focus="Keep key decisions")
```

## Structured Final Output

Pass a strict Pydantic model to `run()` or `stream()` to install the Rust-owned
final output contract. Optionally pass `structured_output_options` to select
transport mode (`TOOL` default, `AUTO`, `NATIVE_SCHEMA`, or `JSON_OBJECT`),
strictness, or markdown-fence handling:

```python
from pydantic import BaseModel, ConfigDict, Field


class Answer(BaseModel):
    model_config = ConfigDict(extra="forbid")

    summary: str = Field(description="Concise answer summary.")
    next_step: str = Field(description="One practical next step for the reader.")


result = await agent.run(
    "Summarize the repository and give one practical next step.",
    final_output_model=Answer,
    structured_output_options=merry.StructuredOutputOptions(
        mode=merry.StructuredOutputMode.AUTO,
        strict=True,
    ),
)
assert result.structured_output is not None
```

## Save And Resume

Session persistence supports Rust-native built-in backends (`FileSessionStore`,
`InMemorySessionStore`), `str | Path` shorthand for `FileSessionStore`, and
custom async Python backends subclassing `merry.SessionStore` (grouped under
`merry.session_store`):

- **`FileSessionStore(path)`** (or passing a `str | Path` shorthand): zero-GIL
  filesystem store persisting `<store_root>/<session_id>/journal.jsonl` with
  OS-level exclusive locking (`session_lock=True` by default) and sync `Agent(...)`
  fast-path construction.
- **`InMemorySessionStore()`**: zero-GIL, zero-disk Rust in-memory store with
  full blob and exclusive lock support for tests and ephemeral hosts.
- **Custom `merry.SessionStore` subclasses**: implement 4 required async journal
  methods (`read_journal`, `append_journal`, `replace_journal`, `delete_session`),
  plus optional binary blob methods (`put_blob`, `get_blob`, `list_blobs`,
  `delete_blob`), distributed locking (`acquire_lock`, `is_locked`),
  `store_identity()`, and `subagents_store()`.
- **`Agent.open(...)` / `AgentBuilder.open()`**: asynchronously create a new
  session (required when `session_lock=True` on an async custom `SessionStore`;
  sync `Agent(...)` fails closed with `MerryConfigError`
  `code="session_async_lock_required"` unless `session_lock=False`).
- **Cross-store export**: `await agent.save_session(store=...)` and
  `await run.save_session(store=...)` persist to the configured store (default)
  or export to another backend (for example from Redis to
  `FileSessionStore("./backup")` or `InMemorySessionStore()`).

```python
from pathlib import Path
import merry

store = merry.FileSessionStore(Path("sessions"))  # or Path("sessions") shorthand
provider = merry.OpenAICompatible(api_key="...", model="gpt-4.1-mini")

async with merry.Agent.open(
    session_id="demo",
    provider=provider,
    session_store=store,
) as agent:
    await agent.save_session()
    # Export a snapshot to another store backend:
    await agent.save_session(merry.InMemorySessionStore())

assert await store.contains_session("demo")

async with merry.Agent.resume(
    "demo",
    provider=provider,
    session_store=store,
) as resumed:
    result = await resumed.run("Continue from saved state.")
```

Both `Agent.open(...)` and `Agent.resume(...)` return `PendingAgent` and can be
used with `async with` or directly awaited (`agent = await merry.Agent.open(...)`)
when managing `await agent.close()` manually. Opening a session already locked by
another handle or process raises `MerrySessionLockedError`
(`code="session_already_reserved"`). Pass `session_lock=False` to opt out.

### Custom Async `SessionStore` (Redis Reference Recipe)

Merry intentionally ships with **zero** third-party storage driver dependencies
in `pyproject.toml`. Custom async backends only need to subclass
`merry.SessionStore`. Notes for production backends:

1. For Redis, configure `redis.asyncio.Redis` with **`decode_responses=False`**
   (the default binary bytes mode); journal and blob payloads are opaque bytes.
2. Hash tags (`{sid}`) keep each session's journal, blobs, and lock keys in the
   same Redis Cluster hash slot for atomic multi-key Lua scripts.
3. If a single model or tool turn may exceed `lock_ttl_ms`, start a background
   lock-renewal task inside `_RedisSessionLock` and cancel it in `release()`.
4. Raise `merry.MerrySessionLockedError.for_session(session_id)` on lock
   contention and `merry.SessionStoreBackendError(message, retryable=True)` for
   transient transport errors.
5. `SessionStore.supports_blobs()` auto-detects subclasses overriding all 4 blob
   methods; proxy/wrapper subclasses that override the 4 blob methods to forward
   calls must also override `supports_blobs()` to return
   `self._inner.supports_blobs()`.
6. `delete_session` removes the current namespace's journal and blobs; child
   namespaces returned by `subagents_store()` rely on `ttl_ms` or explicit
   cleanup.

```python
from __future__ import annotations

from collections.abc import Sequence
from uuid import uuid4

import redis.asyncio as redis  # install separately: pip install redis

import merry

_APPEND_LUA = """
if redis.call('STRLEN', KEYS[1]) == 0 then
    redis.call('SET', KEYS[1], ARGV[1] .. ARGV[2])
else
    redis.call('APPEND', KEYS[1], ARGV[2])
end
local ttl = tonumber(ARGV[3])
if ttl > 0 then
    redis.call('PEXPIRE', KEYS[1], ttl)
    if redis.call('EXISTS', KEYS[2]) == 1 then
        redis.call('PEXPIRE', KEYS[2], ttl)
    end
end
return 1
"""

_DELETE_LUA = """
if redis.call('EXISTS', KEYS[3]) == 1 then
    return 0
end
redis.call('DEL', KEYS[1], KEYS[2])
return 1
"""

_UNLOCK_LUA = """
if redis.call('GET', KEYS[1]) == ARGV[1] then
    return redis.call('DEL', KEYS[1])
end
return 0
"""


class _RedisSessionLock:
    def __init__(self, client: redis.Redis, key: str, token: str) -> None:
        self._client = client
        self._key = key
        self._token = token
        self._released = False

    async def release(self) -> None:
        if self._released:
            return
        self._released = True
        await self._client.eval(_UNLOCK_LUA, 1, self._key, self._token)


class RedisSessionStore(merry.SessionStore):
    """Reference Redis backend (requires `decode_responses=False`; add lock renewal for long turns)."""

    def __init__(
        self,
        client: redis.Redis,
        *,
        prefix: str = "merry:sessions",
        ttl_ms: int = 0,
        lock_ttl_ms: int = 120_000,
    ) -> None:
        self._client = client
        self._prefix = prefix
        self._ttl_ms = ttl_ms
        self._lock_ttl_ms = lock_ttl_ms

    def _journal_key(self, sid: str) -> str:
        # Hash tag `{sid}` keeps journal/blobs/lock in the same slot for Redis Cluster multi-key Lua.
        return f"{self._prefix}:{{{sid}}}:journal"

    def _blobs_key(self, sid: str) -> str:
        return f"{self._prefix}:{{{sid}}}:blobs"

    def _lock_key(self, sid: str) -> str:
        return f"{self._prefix}:{{{sid}}}:lock"

    def store_identity(self) -> str:
        return f"redis:{self._prefix}"

    def subagents_store(self, parent_session_id: str) -> merry.SessionStore:
        return RedisSessionStore(
            self._client,
            prefix=f"{self._prefix}:{parent_session_id}:subagents",
            ttl_ms=self._ttl_ms,
            lock_ttl_ms=self._lock_ttl_ms,
        )

    async def read_journal(self, session_id: str) -> bytes | None:
        return await self._client.get(self._journal_key(session_id))

    async def append_journal(
        self, session_id: str, header: bytes, commit: bytes
    ) -> None:
        await self._client.eval(
            _APPEND_LUA,
            2,
            self._journal_key(session_id),
            self._blobs_key(session_id),
            header,
            commit,
            self._ttl_ms,
        )

    async def replace_journal(self, session_id: str, data: bytes) -> None:
        jkey = self._journal_key(session_id)
        bkey = self._blobs_key(session_id)
        if self._ttl_ms > 0:
            pipe = self._client.pipeline()
            pipe.set(jkey, data, px=self._ttl_ms)
            pipe.pexpire(bkey, self._ttl_ms)
            await pipe.execute()
        else:
            await self._client.set(jkey, data)

    async def contains_session(self, session_id: str) -> bool:
        return bool(await self._client.exists(self._journal_key(session_id)))

    async def delete_session(self, session_id: str) -> None:
        deleted = await self._client.eval(
            _DELETE_LUA,
            3,
            self._journal_key(session_id),
            self._blobs_key(session_id),
            self._lock_key(session_id),
        )
        if not deleted:
            raise merry.MerrySessionLockedError.for_session(session_id)

    async def put_blob(self, session_id: str, key: str, data: bytes) -> None:
        hkey = self._blobs_key(session_id)
        await self._client.hset(hkey, key, data)
        if self._ttl_ms > 0:
            await self._client.pexpire(hkey, self._ttl_ms)

    async def get_blob(self, session_id: str, key: str) -> bytes | None:
        return await self._client.hget(self._blobs_key(session_id), key)

    async def list_blobs(
        self, session_id: str, prefix: str = ""
    ) -> Sequence[merry.SessionBlobEntry]:
        hkey = self._blobs_key(session_id)
        raw_fields: list[bytes] = await self._client.hkeys(hkey)
        matched = [
            name
            for raw in raw_fields
            if (name := raw.decode("utf-8")).startswith(prefix)
        ]
        if not matched:
            return ()
        pipe = self._client.pipeline()
        for field in matched:
            pipe.hstrlen(hkey, field)
        sizes: list[int] = await pipe.execute()
        return [
            merry.SessionBlobEntry(key=field, size_bytes=size)
            for field, size in zip(matched, sizes, strict=True)
        ]

    async def delete_blob(self, session_id: str, key: str) -> None:
        await self._client.hdel(self._blobs_key(session_id), key)

    async def acquire_lock(self, session_id: str) -> merry.SessionLock:
        token = uuid4().hex
        ok = await self._client.set(
            self._lock_key(session_id), token, nx=True, px=self._lock_ttl_ms
        )
        if not ok:
            raise merry.MerrySessionLockedError.for_session(session_id)
        return _RedisSessionLock(self._client, self._lock_key(session_id), token)

    async def is_locked(self, session_id: str) -> bool:
        return bool(await self._client.exists(self._lock_key(session_id)))
```

## Errors And Tests

All native failures map to `MerryError` subclasses (also grouped under
`merry.errors`) carrying `MerryErrorInfo`.

Deterministic tests use a feature-gated Rust fake provider:

```bash
cd sdks/python
maturin develop --uv --features test-utils
uv run --with ruff ruff format --check .
uv run --with ruff ruff check .
uv run --with ty ty check
uv run --with pytest python -m pytest tests -q
uv build
```

See [`CAPABILITY_MATRIX.md`](CAPABILITY_MATRIX.md) for the Rust owner and test
evidence for each public capability.
