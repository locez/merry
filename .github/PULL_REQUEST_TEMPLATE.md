## Linked Issue

<!-- Required for new features, TUI/Web UI changes, new commands/settings, or config schema changes. -->
<!-- For small bug fixes or doc fixes, explain briefly if no issue exists. -->
Refs: #

## Summary

<!-- Briefly describe what changed and why. -->

## Screenshots / Recording

<!-- REQUIRED for any TUI or Web UI change. Attach real screenshots or a short recording of the running app (including overlays, settings, or narrow terminal widths when relevant). Write "N/A" only for non-UI changes. -->

## Verification

### Automated checks
- [ ] `cargo fmt --all --check`
- [ ] `cargo clippy --locked --all-targets --all-features -- -D warnings`
- [ ] `cargo build --locked -p merry-process --bin merry-sandbox-helper && cargo test --locked --workspace --features merry-cli/web` (or list exact test commands run)

### Manual end-to-end testing
<!-- Describe what you personally ran and verified in the actual binary (not just unit tests). -->

## Checklist

- [ ] I have read [CONTRIBUTING.md](https://github.com/locez/merry/blob/main/CONTRIBUTING.md) and [AGENTS.md](https://github.com/locez/merry/blob/main/AGENTS.md)
- [ ] For new features, UI changes, or config changes, the design was discussed in an issue first
- [ ] I have verified that the change respects Merry's boundaries and overall UX consistency, and tested it end-to-end in the running app
- [ ] For any TUI or Web UI change, real screenshots or recordings are attached above
- [ ] If `config.toml` options changed, `examples/config.toml` (and `nix/home-manager.nix` if applicable) were updated
