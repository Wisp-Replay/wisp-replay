# Contributing to Wisp Replay

Thank you for your interest in Wisp Replay! We want this repository to stay fast, reliable, and reviewable as community contributions grow. Please read this guide before opening an issue or pull request.

## What We Accept Right Now

We operate **bug-fix-first**:

- **Welcome anytime:** Crash fixes, GPU/driver capture & NVENC/AMF/QSV encoder fixes, WASAPI/audio routing bug fixes, HDR tone-mapping fixes, installer/updater reliability fixes, performance/RAM improvements, and clear documentation fixes.
- **Discuss before coding:** New features, UI redesigns, new config knobs, or changes to `crates/wisp-ipc`. Open an issue or discussion first so you don't spend time on work that won't merge.

### Out of Scope (Closed Without Review)

To keep maintenance sustainable, pull requests in the following categories are closed immediately:

1. **Game-process injection, memory reading, or kernel drivers** (anything violating our zero-injection anti-cheat invariant in [docs/architecture.md](docs/architecture.md)).
2. **macOS, mobile, or console ports, and uncoordinated Linux backend PRs** (initial v1 releases target native Windows 10/11 Direct3D 11 / DXGI / WASAPI; Linux support for the open-source core clipper and recorder is planned for the future — please open a GitHub Discussion before starting cross-platform work).
3. **Unsolicited drive-by feature PRs** without a linked, approved issue.
4. **Bulk formatting / cosmetic churn** or speculative refactors not tied to a real bug.
5. **Proprietary game replay file parsers** (keep `wisp-replay` free of game-specific binary replay format parsers; build companions over `crates/wisp-ipc` instead).

## Evidence & Review Rules

Every bug report and pull request must include real evidence:

- **Windows version + GPU model + driver version** (for capture/encode/UI changes).
- **Clear reproduction steps** (and a diagnostics `.zip` from *Settings → Diagnostics → Export zip* or `wisp.exe export-diagnostics` for bug reports). You can also send a scrubbed report straight from *Settings → Diagnostics → Report bug* or the tray menu.
- **Proof that your change works on Windows** (test output, targeted benchmark, or before/after screenshot/video for UI changes).
- **Coding agents are welcome.** The same evidence rules apply. If an agent did the work, end the PR description with the model and harness that did it. Agents read [`AGENTS.md`](AGENTS.md).
- **Update `CHANGELOG.md`** under `## [Unreleased]` (`### Added`, `### Changed`, or `### Fixed`) for any user-visible change. The `Docs Check` workflow fails `feat` / `fix` / `perf` PRs without an entry (label `skip-changelog` if nothing user-visible changed).
- **Update the docs your change affects** in the same PR (see [Keeping the Docs Current](#keeping-the-docs-current)).

## Keeping the Docs Current

Update the docs in the same PR as the code. The `Docs Check` workflow fails `feat` / `fix` / `perf` PRs without a CHANGELOG entry and warns about the other files below.

| If you change | Update |
|---|---|
| Anything user-visible (`feat`, `fix`, `perf`) | `CHANGELOG.md` under `## [Unreleased]`. Rewrite existing Unreleased entries that your change makes wrong instead of adding a contradicting line. |
| A headline feature, or removing one | `README.md` *Highlights*, and `description` / `topics` in `.github/repo-about.json` (this file sets the GitHub About description and topics) |
| CLI subcommands or flags (`crates/replay-app/src/main.rs`) | `README.md` *Command-Line Tools* |
| Network calls, telemetry, bug reports, accounts, updater, scrubbing, or stored files | `PRIVACY.md` |
| Crates, the process model, clip/sidecar paths, or the capture pipeline | `README.md` crate table and `docs/architecture.md` |
| `crates/wisp-ipc` | `crates/wisp-ipc/README.md` and `docs/architecture.md` |
| Settings locations or menu names mentioned in docs | Every doc that names the old location |
| Toolchain, build requirements, or local checks | `README.md`, this file, and `AGENTS.md` |

Use plain, literal wording, and only describe features that have shipped. Use Conventional Commit PR titles (`feat:`, `fix:`, `perf:`, `docs:`, `ci:`, `chore:`, `refactor:`, `test:`); the title type decides whether a CHANGELOG entry is required.

## Testing Keep Bar ("Proof Is Not a Permanent Test")

Fast CI is a feature. Keep our test suite high-signal and lean:

- **Do not commit temporary proof tests** that only verify a refactor compiled or mirror implementation trivia (getters, default values, trivial enum formatting, brittle UI pixel layouts).
- **Do keep tests** that guard high-consequence regressions: ring-buffer GOP/audio sync invariants, lossless MP4 trim boundaries, `wisp-ipc` protocol compatibility, installer/rollback safety, and security/URL allowlists.
- **Never add flaky timing sleeps** or tests that require live network access or a specific local GPU unless marked `#[ignore = "..."]`.

## Local Development Setup

### Prerequisites

- Windows 10 (1903+) or Windows 11 (x64)
- Rust toolchain pinned in [`rust-toolchain.toml`](rust-toolchain.toml)
- Windows 10/11 SDK (installed with Visual Studio Build Tools — *Desktop development with C++*)

### Running Checks Locally

Use the helper script for fast crate-scoped iteration:

```powershell
# Check only crates touched by your branch (lowest CPU impact)
.\scripts\check.ps1 -ChangedOnly -LowPriority

# Check a single crate
.\scripts\check.ps1 -Package replay-ui

# Full workspace verification before opening a PR
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

### Pull Request Hygiene

- Keep PRs focused and small (`size:XS`–`size:M` review fastest; automated `pr-size` labels exclude test files, inline `#[cfg(test)]` modules, and `Cargo.lock`).
- Unvouched contributors may have up to **3 open PRs** at a time (trusted contributors are listed in `.github/VOUCHED.td` and labeled `vouch:trusted`).
- PRs with merge conflicts idle for 7 days are labeled `needs-rebase`, then receive a `triage:closing` 72-hour grace window before auto-closing unless rebased or marked `triage:keep-open`.
- If you are building an external companion or overlay, integrate through [`crates/wisp-ipc`](crates/wisp-ipc/README.md) (`Apache-2.0`) rather than coupling directly into `replay-app` or `replay-ui`.

## Licensing

By submitting a pull request, you agree that your contribution is licensed under the crate's license:

- `crates/wisp-ipc` and `crates/wisp-install-common`: **Apache-2.0**
- All other crates and repository files: **GPL-3.0-only**
