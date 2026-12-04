# Python SDK & PyO3 Subtree Rules

Scope: `sdks/python/**` and `crates/merry-py/**`. Extends the root `AGENTS.md` (do not duplicate root rules here).

## Binding Architecture (`merry-py` ↔ `sdks/python`)

- Use PyO3 + maturin; keep `pyo3` and `pyo3-async-runtimes` dependencies strictly inside `crates/merry-py`.
- The mixed maturin layout exposes Rust as `merry._merry` with ergonomic wrappers in `sdks/python/merry`, exposing async event iteration as the primary API.
- Keep wrappers thin (conversion and lifecycle bridging only); runtime state, ledger, artifacts, permissions, retry, and policy remain in Rust.
- Never let PyO3 types (`Python<'py>`, `Py<PyAny>`) cross into `merry-core`, `merry-llm`, `merry-runtime`, or providers.
- **GIL discipline**: Rust must never hold the GIL while awaiting, performing blocking work, or locking Rust mutexes.
- Prefer event bridging over invoking arbitrary Python callbacks deep inside Rust runtime loops (Rust emits tool call → Python executes → Python returns result).

## Python Quality & Typing

- Treat all first-party Python under `sdks/python` (public APIs, internal helpers, tests, examples, probes) as strongly typed with complete parameter and return annotations.
- Model runtime state, events, config, errors, and callbacks with dataclasses, enums, Pydantic models, `TypedDict`, `Literal`, `Protocol`, or explicit aliases—never expose unbounded `dict[str, Any]`.
- **`Any` is forbidden** outside a minimal native/PyO3 compatibility boundary, where values must be normalized immediately into named types.
- Do not use `cast`, `# type: ignore`, `# ty: ignore`, or broad lint suppressions to hide missing contracts; any narrow third-party suppression must document reason and scope.
- Do not use `getattr`/`hasattr`/`setattr`/`__dict__`/`globals`/`locals` reflection for runtime state, `value or default` when `False`/`0`/`""`/`None` differ (use `is None`), or `assert` for input validation.
- Constructors build in-memory config only—no network IO, background tasks, subprocesses, or global hooks; expose explicit start/stop/close lifecycles.
- No blocking IO or `time.sleep` on event-loop/UI threads; treat `asyncio.CancelledError` as control flow, retain task handles, and never blanket-catch exceptions or use `print()` for production diagnostics.
- Keep Python files within **500 lines** (split files >800 lines by responsibility or explain why; generated/third-party exempt).

## Verification

`ruff` and `ty` must pass with zero diagnostics (never weaken config or exclude first-party code). Run from `sdks/python` (matching `.github/workflows/python-sdk.yml`):

```bash
(cd sdks/python && uv sync --locked --no-install-project)
(cd sdks/python && uv run --no-sync --with ruff ruff format --check .)
(cd sdks/python && uv run --no-sync --with ruff ruff check .)
(cd sdks/python && uv run --no-sync --with ty ty check)
(cd sdks/python && uv run --no-sync python -m compileall -q examples probes)
(cd sdks/python && uv run --no-sync --with maturin maturin develop --uv --features test-utils)
(cd sdks/python && uv run --no-sync --with pytest python -m pytest tests -q)
(cd sdks/python && uv build)
```
