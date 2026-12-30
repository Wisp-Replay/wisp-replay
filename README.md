# Wisp Replay

**Zero-bloat, anti-cheat-safe Windows 10/11 Instant Replay recorder, multi-track per-app audio mixer, and clip trimmer — written in native Rust.**

Wisp Replay runs quietly in the Windows system tray, records GPU-accelerated instant replays (up to 160 FPS) directly into a RAM-backed GOP ring buffer, isolates up to 7 per-application audio tracks with optional sandboxed VST3 effects, and exports lossless trimmed clips, remixed audio, or instant Discord-ready shares without injecting into your games.

- **Website:** [wispreplay.com](https://wispreplay.com)
- **Download:** [GitHub Releases](https://github.com/Wisp-Replay/wisp-replay/releases) (`Stable` and `Nightly` tracks; each release ships a `wisp-setup` installer, a portable `Wisp-v<version>-win64.zip`, GPL-3.0 source, and `SHA256SUMS.txt`)
- **Changes:** [CHANGELOG.md](CHANGELOG.md)

---

## Highlights

- **Zero-injection, anti-cheat safe:** Uses official Windows Graphics Capture (WGC), DXGI, Media Foundation hardware encoders (NVENC / AMF / QuickSync), and WASAPI loopback. Never injects DLLs, hooks DirectX/Vulkan, installs kernel drivers, or reads game memory.
- **ShadowPlay-style Instant Replay + Continuous Recording:** RAM-backed (with optional disk spill) H.264/HEVC GOP ring buffer with hardware encoding, true high-refresh capture up to 160 FPS, HDR-to-SDR tone mapping, instant hotkey save, short-clip save, bookmarks, and screenshots. Window capture re-attaches automatically when the target app or Wisp restarts.
- **Per-App 7-Track Audio Capture & Sandboxed VST3 Rack:** Route Game, Voice/Discord, Music, Browser, System, and Microphone audio onto independent tracks and apply real-time DSP / sandboxed VST3 effects. One-sided microphone inputs (for example, XLR interfaces) are centered to mono by default.
- **Audio Studio for Saved Clips:** Multi-track timeline editor with per-track waveforms, range silence/duck/loop edits, fades, undo/redo, per-track EQ/gate/pan/sync delay, master loudness normalization (`-14 LUFS`), and WAV stem or remixed MP4 export.
- **Fast Native Clips Library & Lossless Trimmer:** Hardware-accelerated clip player, keyframe-accurate lossless MP4 trimmer, automatic game detection with game logos and filters, and 1-click GPU-accelerated Discord shares (`10 / 25 / 50 / 100 MB` targets). Clip metadata stays in a hidden `.wisp/` folder so the clips folder only shows your videos and screenshots.
- **Lightweight Auto-Clip Triggers:** Optional Valve CS2 Game State Integration (local HTTP) and passive captured-frame killfeed highlight triggers.
- **Tray Command Menu & Configurable Keybinds:** Native system tray menu with Instant Replay toggle, live buffer readout, quick-capture tiles, and installed extensions. Any global keybind can be rebound or disabled.
- **Built-In Diagnostics & Bug Reports:** Capture pipeline and hardware capability diagnostics, a privacy-filtered local diagnostics `.zip` export, and a manual, inspect-before-send bug report dialog (no account required).
- **Open Companion Extension Protocol (`wisp-ipc`):** Clean, versioned local loopback protocol (`Apache-2.0`) allowing external tools, overlays, or post-match companions to subscribe to saved clips, game sessions, and playhead events without modifying `wisp.exe`.
- **Native Rust Installer & In-Place Updater:** Atomic, journaled updates (`wisp-setup` / `wisp-maintenance`) with SHA-256 verification and automatic rollback on failure.

---

## Architecture Overview

Wisp is structured as a modular Cargo workspace of 13 focused crates. See [docs/architecture.md](docs/architecture.md) for full details.

| Crate | License | Role |
|---|---|---|
| `crates/replay-app` (`wisp.exe`) | GPL-3.0-only | Resident tray daemon, on-demand UI process (`--app-window`), IPC server, diagnostics, updater |
| `crates/replay-ui` | GPL-3.0-only | Native `egui` / Direct3D 11 interface (Home, Library, Clip Player, Audio Studio, Settings, Diagnostics, bug reports) |
| `crates/replay-core` | GPL-3.0-only | Shared configuration, ring buffer metadata, status snapshots, bookmarks, updater state |
| `crates/replay-capture` | GPL-3.0-only | Windows Graphics Capture (WGC) / DXGI capture & HDR pipeline |
| `crates/replay-encode` | GPL-3.0-only | Hardware Media Foundation (NVENC / AMF / QSV) video + AAC audio encoding |
| `crates/replay-mux` | GPL-3.0-only | Fast MP4 muxing, multi-track audio manifest, lossless MP4 trimmer & duration probing |
| `crates/replay-audio` | GPL-3.0-only | WASAPI process-loopback 7-track capture, DSP mixer, and isolated VST3 plugin host |
| `crates/replay-export` | GPL-3.0-only | Hardware Discord `<10 MB` share encoder & clipboard file-drop export |
| `crates/replay-triggers` | GPL-3.0-only | Zero-injection auto-clip triggers (CS2 GSI receiver + passive captured-frame highlight tap) |
| `crates/wisp-ipc` | **Apache-2.0** | Versioned companion IPC protocol (`protocol_version = 1`), sidecar schema, extension discovery |
| `crates/wisp-install-common` | **Apache-2.0** | Atomic update journal, rollback quarantine, uninstall inventory, release manifest verification |
| `crates/wisp-maintenance` | GPL-3.0-only | In-place update swap & uninstall helper |
| `crates/wisp-setup` | GPL-3.0-only | Native Windows installer executable |

---

## Building From Source (Windows 10/11 x64)

*Initial v1 releases target 64-bit Windows 10 (22H2+) and Windows 11. Linux support for the open-source core clipper and recorder is planned for the future.*

### Requirements

- Windows 10 (1903+) or Windows 11 (x64)
- Rust toolchain (automatically selected by [`rust-toolchain.toml`](rust-toolchain.toml))
- Visual Studio Build Tools with *Desktop development with C++* and Windows 10/11 SDK

### Build & Run

```powershell
# Build release binary
cargo build --release -p replay-app

# Run Wisp (starts in system tray)
.\target\release\wisp.exe

# Run workspace checks
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

### Command-Line Tools

```powershell
# Print the embedded version
.\target\release\wisp.exe --version

# Read-only hardware and capture capability report (useful for bug reports)
.\target\release\wisp.exe capability-probe --json

# Probe GPUs, HDR displays, and NVENC / AMF / QSV encoders
.\target\release\wisp.exe encoder-probe

# Write a privacy-filtered diagnostics .zip (same as Settings → Diagnostics → Export zip)
.\target\release\wisp.exe export-diagnostics

# Move legacy clip sidecars into the hidden .wisp/ folder (preview first with --dry-run)
.\target\release\wisp.exe organize-clips --dry-run
```

---

## Companion Extensions (`wisp-ipc`) & Optional Closed Beta Add-Ons

External companion applications can discover the running Wisp daemon via `%APPDATA%\Wisp\daemon.ipc`, authenticate with the local per-session token, subscribe to `ClipSaved` / `GameSessionStarted` / `PlayheadTick` events, and register themselves in `%LOCALAPPDATA%\Wisp\extensions\<id>.json` so they appear automatically in *Settings → Extensions*, *Home*, and the *Clip Player*.

Because `crates/wisp-ipc` is licensed under **Apache-2.0**, both open-source and proprietary companion apps can integrate cleanly over localhost TCP without linking against GPL-3.0 code.

- **Pure Open-Source Standalone Default:** Core recording, 7-track per-app audio + sandboxed VST3 effects, lossless trimming, and Discord sharing work 100% locally with **no account required**. Transparent first-party telemetry (`Off` / `Minimal` / `Full`, respecting `DO_NOT_TRACK=1`) and scheduled GitHub update checks can both be disabled in *Settings → App* for fully offline operation — see [PRIVACY.md](PRIVACY.md).
- **Optional Closed Beta Companion Install:** Users with Closed Beta access on [app.wispreplay.com/beta](https://app.wispreplay.com/beta) can optionally sign in from *Settings → Extensions* (RFC 8252 PKCE browser login, DPAPI-encrypted local token storage) to download, SHA-256-verify, and install the separate closed-source **Wisp Analytics** add-on alongside `wisp.exe`.

---

## Privacy & Release Verification

- Read [PRIVACY.md](PRIVACY.md) for the exact network and local-storage guarantees of `wisp.exe`.
- Every release ships with `SHA256SUMS.txt` and matching GPL-3.0 Corresponding Source (`Wisp-vX.Y.Z-source.zip`), built transparently via GitHub Actions on `windows-latest`.
- **Maintainer Roles:** Project owner, reviewer, and release approver: `Wisp-Replay` organization owners (`https://github.com/orgs/Wisp-Replay/people?query=role%3Aowner`).

---

## Contributing & Governance

- Read [CONTRIBUTING.md](CONTRIBUTING.md) before opening a pull request.
- Report security issues privately per [SECURITY.md](SECURITY.md).
- Review [TRADEMARK.md](TRADEMARK.md) before distributing modified binaries.

## License

- Core application and crates: **GNU General Public License v3.0 only** ([`LICENSE`](LICENSE)).
- Protocol and install-common boundary crates (`crates/wisp-ipc`, `crates/wisp-install-common`): **Apache License 2.0** ([`crates/wisp-ipc/LICENSE`](crates/wisp-ipc/LICENSE), [`crates/wisp-install-common/LICENSE`](crates/wisp-install-common/LICENSE)).
