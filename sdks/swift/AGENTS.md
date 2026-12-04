# Swift SDK & UniFFI Subtree Rules

Scope: `sdks/swift/**` and `crates/merry-uniffi/**`. Extends the root `AGENTS.md`.

## Binding Architecture (`merry-uniffi` ↔ `sdks/swift`)

- `crates/merry-uniffi` consumes lower capabilities strictly through `merry` (plus optional `merry-tui` behind the `tui` feature) and owns only FFI conversion, Tokio hosting, and lifecycle bridging.
- Keep all runtime state, ledger persistence, compaction, tool admission, retry policy, and background process supervision in Rust.
- Preserve `unsafe_code = "deny"` with **zero** hand-written `unsafe` in `crates/merry-uniffi`.
- Respect feature composition:
  - `tui` enables `openai-compatible`, `anthropic`, and `mcp`.
  - Keep headless `--no-default-features --features openai-compatible` building and passing tests.
  - On Apple targets, `bundled-sqlite` is disabled so builds link system `libsqlite3` (see `.github/workflows/swift-xcframework.yml`).
- Keep Swift 6 strict concurrency clean (`Sendable`, structured cancellation, explicit `shutdown()` + `await wait()` teardown on `TuiSession`).

## Generated Binding Sync

Whenever `crates/merry-uniffi` changes any exported UniFFI type, function, error, or callback interface, regenerate and verify committed Swift bindings in the same change:

```bash
bash sdks/swift/scripts/generate-bindings.sh
git diff --exit-code sdks/swift/Sources/MerryFFI sdks/swift/Sources/CMerryFFI/include
```

## Verification

Matching `.github/workflows/swift-xcframework.yml`:

```bash
# Linux / macOS (Rust + binding freshness):
cargo clippy --locked -p merry-uniffi --all-targets --all-features -- -D warnings
cargo clippy --locked -p merry-uniffi --no-default-features --features openai-compatible --all-targets -- -D warnings
cargo test --locked -p merry-uniffi
cargo test --locked -p merry-uniffi --no-default-features --features openai-compatible
bash sdks/swift/scripts/generate-bindings.sh
git diff --exit-code sdks/swift/Sources/MerryFFI sdks/swift/Sources/CMerryFFI/include

# macOS (Swift 6 SDK tests):
MACOSX_DEPLOYMENT_TARGET=14.0 cargo build --locked -p merry-uniffi --lib --no-default-features --features tui,syntax-highlight,bash-ast
(cd sdks/swift && swift test)
```
