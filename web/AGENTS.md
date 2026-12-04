# Web Trajectory Viewer Subtree Rules

Scope: `web/**` and `crates/merry-web/**`. Extends the root `AGENTS.md`.

## Contract & Build Rules

- `web/src/trajectory-contract.generated.ts` is generated from `crates/merry-core/schema/trajectory-event.json` (which is validated against `TrajectoryEvent` by `crates/merry-core/tests/trajectory_contract.rs`). Never hand-edit it; regenerate it whenever `TrajectoryEvent` or the schema changes.
- Keep TypeScript strictly typed (Node 22 + `tsc` via `web/tsconfig.json`); do not bypass the generated trajectory contract types.
- `crates/merry-web/build.rs` embeds compiled assets from `web/dist/` (or `crates/merry-web/dist/` in packaged builds). Always build `web/dist/` before compiling or testing `merry-web` or `merry-cli --features web`.
- Never commit `web/node_modules/`, `web/dist/`, or `crates/merry-web/dist/`.
- Keep `crates/merry-web` scoped to the local HTTP viewer backend and asset embedding (depends on `merry-core` only among workspace crates).

## Verification

Matching `.github/workflows/reliability-gate.yml`:

```bash
(cd web && npm ci && npm run check:trajectory-contract && npm test)
git diff --exit-code -- web/src/trajectory-contract.generated.ts
cargo test --locked -p merry-web
```

If `crates/merry-core/schema/trajectory-event.json` changed, run `(cd web && npm run generate:trajectory-contract)` first and commit the updated `web/src/trajectory-contract.generated.ts`.
