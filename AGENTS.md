# Wisp Replay

Wisp Replay is a Windows 10/11 Instant Replay recorder written in Rust. A resident tray daemon (`wisp.exe`) captures the screen with Windows Graphics Capture, encodes on the GPU into a RAM ring buffer, records up to 7 per-app audio tracks, and saves clips on a hotkey. The UI (`wisp.exe --app-window`) is a separate process that only runs while open.

We use coding agents to help build Wisp, and we expect contributors to use them too. This file tells agents (and people) how to work in this repo. [CLAUDE.md](CLAUDE.md) imports it.

## What we never compromise on

### 1. Anti-cheat safe

Players run Wisp next to Vanguard, VAC, Easy Anti-Cheat and BattlEye. Wisp only uses official Windows capture, encode and audio APIs. Never add DLL injection, process memory reads or writes, `SetWindowsHookEx`, `SendInput`, DirectX/Vulkan hooks or kernel drivers. `clippy.toml` and CI enforce this. See [docs/architecture.md](docs/architecture.md#4-zero-injection-anti-cheat-invariant).

### 2. Zero bloat

Wisp runs while people play games, so every MB and every CPU spike matters. Keep the idle daemon under 150 MB (excluding the replay buffer), keep frames on the GPU from capture to encoder, never pause capture to save a clip, and leave no UI memory behind once the window closes. Measure before and after any change that could affect these.

### 3. Local and private by default

Recording, audio, trimming and sharing work with no account and no network. Anything that sends data (telemetry, update checks, bug reports, sign-in) must be visible, scrubbed and possible to turn off. [PRIVACY.md](PRIVACY.md) is a promise to users: keep it true.

### 4. Open core

The app is GPL-3.0-only. `crates/wisp-ipc` and `crates/wisp-install-common` are Apache-2.0 so companion apps can integrate without linking GPL code. Keep game-specific replay file parsers out of this repo; build them as companions over `wisp-ipc`.

## Working in the repo

- Read [CONTRIBUTING.md](CONTRIBUTING.md) first. It covers what we accept, the evidence a PR needs and the test keep bar.
- The workspace is 13 crates; the [README](README.md#architecture-overview) lists what each one owns. Put code in the crate that owns the concern instead of reaching across crates.
- `wisp-ipc` wire changes must stay backward compatible (`#[serde(default)]` on new fields).
- Use plain, literal wording in UI text and docs. Only describe features that have shipped.

## Verifying

```powershell
.\scripts\check.ps1 -ChangedOnly -LowPriority   # crates touched by your branch
.\scripts\check.ps1 -Package replay-ui          # one crate
node --test .github/scripts/                    # CI script tests
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

- Prove every fix on Windows: test output, a targeted benchmark, or before/after screenshots for UI changes.
- Do not commit temporary proof tests, timing sleeps or tests that need network access or a specific GPU.

## Docs

Update the docs in the same PR as the code. The `Docs Check` workflow fails `feat` / `fix` / `perf` PRs that skip `CHANGELOG.md` and warns about the other docs. [Keeping the Docs Current](CONTRIBUTING.md#keeping-the-docs-current) maps each area of the code to the docs it affects, including `.github/repo-about.json`, which sets the GitHub About description and topics.

## Pull requests

- Use a Conventional Commit title (`feat:`, `fix:`, `perf:`, `docs:`, `ci:`, `chore:`, `refactor:`, `test:`). The type decides whether a CHANGELOG entry is required.
- Fill in the [PR template](.github/PULL_REQUEST_TEMPLATE.md). If an agent did the work, end the PR description with the model and harness that did it.
