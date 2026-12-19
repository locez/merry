# Contributing to Merry

Merry is a personal project that I build primarily for myself because it's fun—not to satisfy every external use case. Even when parts of it are built fast or vibe-coded and the implementation isn't always spotless, I take Merry's **features, product direction, and interaction design** very seriously.

You are welcome to open issues and PRs. I genuinely read and think through good ideas, and I'm happy to bring them into Merry when they fit cleanly. That said, please do not submit drive-by PRs without understanding Merry's positioning or UX—I may close them directly. In the AI era, everyone's time and tokens are precious. You are always free to fork Merry and adapt it however you like; I build this for fun, and I don't want to spend time on contributions that don't treat Merry with care.

To keep reviews focused and respectful of everyone's time, please follow these guidelines before opening a pull request.

## 1. Discuss Before Building

- **Small bug fixes and doc fixes** can go directly to a pull request.
- **New features, TUI layout/UX changes, slash commands, settings, and `config.toml` schema changes must start with an [Issue](https://github.com/locez/merry/issues) first.**
- Alignment on scope, placement, and design consistency happens before code is written. Unsolicited feature or UI pull requests that conflict with Merry's design direction or roadmap may be closed without extended back-and-forth review.

## 2. Design & Consistency

- Merry prioritizes a consistent terminal experience, clean settings/configuration taxonomy, and strict crate boundaries (see [AGENTS.md](AGENTS.md)).
- Avoid adding temporary configuration keys, preference toggles, or layout workarounds just to bypass existing conventions.
- The maintainer retains final judgment on UI/UX, configuration schema, and overall product consistency.

## 3. Run It Yourself & Attach Visual Proof

Unit tests alone are not sufficient for user-facing changes.

- **Manual end-to-end verification is required**: build and run the actual binary and exercise the full lifecycle (fresh session, interactive flows, settings, `/save`, exit, `/resume`, and edge cases).
- **TUI and Web UI changes require real screenshots or a short recording** in the PR description showing the actual rendered output (including affected overlays, settings screens, narrow widths, or empty/populated states).
- UI pull requests without real screenshots or recordings will not be reviewed.

## 4. AI-Assisted Contributions

Using AI coding tools is fine, provided you take ownership of the design and behavior:

- Make sure the change respects Merry's architectural boundaries (see [AGENTS.md](AGENTS.md)) and overall UX consistency.
- Run and verify the feature interactively yourself—do not rely solely on unit tests or an agent's summary.
- Remove leftover code, stale comments, or obsolete tests from earlier drafts.
- Low-effort or unverified AI-generated PRs will be closed directly.

## 5. Development & Verification

Keep pull requests small, focused on one logical change, and aligned with [AGENTS.md](AGENTS.md) (crate boundaries, config sync with [`examples/config.toml`](examples/config.toml) and [`nix/home-manager.nix`](nix/home-manager.nix) when applicable, and Conventional Commit subjects).

Run these checks locally before opening a PR:

```bash
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo build --locked -p merry-process --bin merry-sandbox-helper
cargo test --locked --workspace --features merry-cli/web
```

Note: `--all-features` and `merry-cli/web` embed `web/dist/` — run `(cd web && npm ci && npm run build)` first on a clean checkout.

If you modify `sdks/python` / `crates/merry-py`, `sdks/swift` / `crates/merry-uniffi`, or `web` / `crates/merry-web`, also run the subtree checks documented in [`sdks/python/AGENTS.md`](sdks/python/AGENTS.md), [`sdks/swift/AGENTS.md`](sdks/swift/AGENTS.md), or [`web/AGENTS.md`](web/AGENTS.md).

## License

Unless explicitly stated otherwise, any contribution intentionally submitted for inclusion in Merry, as defined in the Apache-2.0 license, is dual-licensed under [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT) without additional terms or conditions.
