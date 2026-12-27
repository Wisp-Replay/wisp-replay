## Summary

<!-- Briefly describe what this PR fixes or changes and link the related issue (e.g. Fixes #123). -->

## Evidence (Required)

- **Windows Build:**
- **GPU & Driver (if capture/encode/UI):**
- **Verification run:** (`cargo clippy --workspace --all-targets -- -D warnings`, targeted `cargo test`, before/after screenshot or log)

## Checklist

- [ ] No game-process injection, memory reading, hooking, or kernel APIs introduced (`docs/architecture.md`)
- [ ] `CHANGELOG.md` updated under `## [Unreleased]` (if user-visible)
- [ ] Tests follow the `CONTRIBUTING.md` keep bar (no temporary proof tests or flaky sleeps)
- [ ] `wisp-ipc` wire changes (if any) are strictly backward-compatible (`#[serde(default)]`)
