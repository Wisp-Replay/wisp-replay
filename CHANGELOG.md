# Changelog

All notable changes to **Wisp Replay** will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Open-source release of **Wisp Replay** (`Wisp-Replay/wisp-replay`) under `GPL-3.0-only`, with `crates/wisp-ipc` and `crates/wisp-install-common` licensed under `Apache-2.0`.
- `crates/wisp-ipc` (`protocol_version = 1`): authenticated local loopback companion IPC protocol, atomic `<clip>.wisp.json` sidecar metadata (including QPC capture timing metadata), and `%LOCALAPPDATA%\Wisp\extensions\*.json` discovery.
- `crates/replay-triggers`: zero-injection auto-clip triggers (CS2 Game State Integration local HTTP receiver and passive captured-frame highlight detection).
- Modular `crates/replay-ui/src/views/` layout and *Settings → Extensions* panel for discovering and launching registered companion tools, plus generic capability-driven companion launch buttons in *Home* and the *Clip Player* when compatible extensions are installed.
- Strictly opt-in Wisp Account sign-in (RFC 8252 PKCE browser flow with user-scoped Windows DPAPI token storage) and SHA-256-verified standalone Closed Beta add-on installer inside *Settings → Extensions* (zero network traffic while signed out).
- [PRIVACY.md](PRIVACY.md) documenting first-party telemetry tiers, GitHub Releases update checks, manual bug reports, and opt-in account/extension behavior.
- Transparent first-party telemetry (`Off` / `Minimal` default / `Full`) sent only to `api.wispreplay.com`, with `DO_NOT_TRACK=1` and `WISP_TELEMETRY*` overrides, automatic Off in CI, an in-app *Inspect payload* viewer, and an **Automatic update checks** toggle in *Settings → App* for fully offline use.
- Privacy-first manual bug reports and feedback (`POST /v1/feedback`) from *Settings → Diagnostics*, *Settings → App → Privacy and telemetry*, and the tray menu: works signed out, never auto-sends, shows the exact scrubbed JSON before sending, and keeps scrubbed logs and config behind an opt-in toggle. Crashes, encoder errors, and clip-export failures show a dismissible local banner that invites a report.
- DAW-style multi-track **Audio Studio** for saved clips: per-track waveforms, zoom and pan, range Silence / Duck / Loop edits, fade handles, undo/redo, A/B `Original | Remix` auditioning, per-track pan, mono fold, high-pass filter, noise gate, 3-band EQ and A/V sync delay, master trim, voice auto-ducking, `-14 LUFS` / `-1 dBTP` normalization, live VU meters, WAV stem export, and remixed MP4 export (including trim ranges).
- Automatic game detection for 33 well-known games from the foreground executable or clip filename, with persisted `game` / `game_exe` metadata, Library game filters and grouping, and embedded game logos.
- Capture pipeline diagnostics (capture pacing, conversion, encoder and frame-step percentiles) and backend-neutral hardware capability reporting, plus `wisp.exe capability-probe --json`.
- `wisp.exe organize-clips [--clips-dir <PATH>] [--dry-run] [--json]` to move legacy clip sidecars into the hidden `.wisp/` folder on demand.
- Native Win32 + DirectComposition system tray command menu with a `LIVE | OFF` Instant Replay toggle, live buffer readout, update and capture banners, continuous recording bar, quick-capture tiles (`Short Clip`, `Long Clip`, `Screenshot`, `Bookmark`), and a section that lists installed compatible extensions.
- `INPUT CHANNELS` control (`Mono` / `Left` / `Right` / `Stereo`) in the Microphone panel.
- Native Windows installer and journaled in-place updater (`wisp-setup`, `wisp-maintenance`, `wisp-install-common`) with SHA-256 verification, atomic swap, and fail-closed rollback.
- Modular `t3code`-inspired GitHub Actions workflows with SHA-pinned actions and native Node unit tests (`.github/scripts/*.test.cjs`): `pr-size.yml` + Rust-aware `test-delta.cjs` (excluding test code and `Cargo.lock` from PR size labels), `pr-vouch.yml`, `issue-vouch.yml`, `pr-limits.yml`, and a 3-channel (`preview` / `nightly` / `stable`) `release.yml` with `PAUSE_NIGHTLY` support and latest-nightly promotion to `stable`.
- GitHub Releases auto-updater supporting `Stable` and `Nightly` tracks (with true SemVer 2.0.0 numeric prerelease ordering and `-preview.` test build exclusion).
- In-app update indicators across the App Window sidebar, Minimal Overlay HUD, and Windows system tray (menu action + live tooltip) for both `Stable` and `Nightly` releases.
- Discord release announcements (`.github/scripts/notify-discord-release.cjs`) and per-nightly git commit highlight extraction (`.github/scripts/extract-release-notes.cjs`) posting formatted Nightly summaries and Stable release embeds directly from `.github/workflows/release.yml`.
- Windows 10/11 hardware-accelerated Instant Replay (WGC/DXGI + NVENC/AMF/QSV + HDR-to-SDR), 7-track per-app WASAPI audio mixer with sandboxed VST3 effects, native DXVA clip player, lossless MP4 trimmer, and 1-click Discord `<10 MB` export.

### Changed

- Buffered MP4 audio extraction and lossless trim sample I/O in `crates/replay-mux` using tracked offset skipping, single-pass interleaved multi-track reads, and contiguous track payload buffers, eliminating per-sample `seek`/`read_exact` syscalls when exporting or trimming clips.
- Accelerated live H.264/HEVC keyframe detection and MP4 clip saving/streaming muxing: `contains_idr_nal` and `contains_hevc_keyframe` now run zero-allocation and exit on the first VCL slice NAL instead of scanning full P-frame payloads, Annex-B NAL scanning uses runtime-dispatched AVX2 with a safe portable `u64` SWAR fallback, and MP4 muxing streams length-prefixed NALs directly to the buffered writer without intermediate per-frame copies.
- Redesigned *Settings → Extensions* into a single unified extension list with a compact account strip: removed duplicate `Wisp Analytics` cards, duplicate `Open` and `Refresh` buttons, and internal IPC/manifest jargon, promoted `Open` (or `Update` when a newer build is published) to the single primary action with a quiet secondary `Reinstall` control, and surfaced `Admin` / `Closed Beta` account status cleanly.
- Updated desktop app icon (`crates/replay-app/assets/wisp_icon.ico`) and in-app brand mark (`crates/replay-ui/assets/wisp_logo.png`) to match the `wispreplay.com` dark-background rounded icon across the executable, taskbar, system tray, and installers.
- Moved the Replay Buffer status, `CPU | RAM | VRAM` metrics, and live System/Mic meters into a compact dock in the left sidebar and removed the 268 px right sidebar (and its collapse controls and the `Telemetry rail auto-hide` setting), giving the main view the full window width.
- Redesigned *Home*: unified Replay Buffer card and hardware strip without truncated specs, real-data `When you clip` heatmap and `Clip size distribution` charts, full clickable `Recent clips` rows with game icons, and no duplicated titlebar/sidebar actions.
- Clip metadata now lives in a hidden `<clips_dir>/.wisp/` folder (`library.toml`, `bookmarks/`, `sidecars/`, `audio/`) so the clips folder only shows `.mp4` clips and `Screenshots/`. Legacy root files stay readable and are migrated automatically on startup or when the clips folder changes; sidecars are written atomically and removed together with their clip.
- Delivered true high-refresh capture up to 160 FPS (WGC `MinUpdateInterval` 1 ms, deeper frame pool, triple-buffered GPU frame slots, real QPC timestamps), higher-quality NVENC presets and default bitrates, and zero-copy in-app playback.
- Renamed *Capture Hotkeys* to *Keybinds*: any of the 9 global keybinds can now be disabled, with click-to-bind capture, per-row switches, and `Reset defaults`. *Auto-clips* now uses game icon tiles (Valorant, Counter-Strike 2) that show only the selected game's settings.
- Microphone input now defaults to `Mono`, centering one-sided inputs (for example, 2-channel XLR interfaces) into both ears at unity gain in monitoring, recordings, and submixes.
- Cleaned up *Settings → Diagnostics* copy and actions (`Export zip`, `Copy summary`).
- Faster, cheaper CI and release builds: native `cargo-deny`, sccache, cached sparse Cargo index, Linux clippy, `rust-lld`, parallel release codegen, and fork-safe Blacksmith runners.
- Set explicit Wisp branding (`username: "Wisp Releases"` and `avatar_url: "https://wispreplay.com/icon-512.png"`, overridable via `DISCORD_WEBHOOK_USERNAME` / `DISCORD_WEBHOOK_AVATAR_URL`) on Discord release webhook announcements.
- Aligned *Library → Cloud*, *Clip Editor*, *Montages*, *Settings → Games*, and *Settings → Auto-Clips* copy and badges (`NOT INTEGRATED` / `PLANNED` / `BETA`) with currently shipped features — clarifying that Wisp Cloud is not integrated yet while 1-click Copy for Discord (`< 10 / 25 / 50 / 100 MB`), lossless trimming, and 7-track audio remixing are live today in *Library → Clips* with direct jump buttons.
- Renamed the prerelease updater track from `Beta` / `Public Preview` to `Nightly` (`UpdateTrack::Nightly`, keeping backwards-compatible serde aliases for `beta` and `preview` in existing `config.toml` files).
- Standardized Windows PE `ProductName` (`Wisp Replay`) and `WISP_SETUP_VERSION`-aware `ProductVersion` across `wisp.exe`, `wisp-maintenance.exe`, and `wisp-setup.exe`.
- Documented planned future Linux support for the open-source core clipper and recorder in `README.md` and `CONTRIBUTING.md`.

### Fixed

- Fixed Clip Player and Audio Studio keyboard shortcuts (`F`, frame-step, `B`/`D`/`L`/`Del`, undo/redo, and `Space`) firing behind open modal overlays such as the Bug Report / Feedback and What's New modals.
- Fixed window capture after the target app or Wisp restarts: Wisp now detects closed capture targets, re-attaches automatically when the app reopens, and remembers windows by executable name instead of only the window title.
- Fixed a Direct NVENC crash when a game switches to a stretched resolution mid-recording.
- Fixed in-place updates being blocked when an updater child process had already exited.
- Fixed Closed Beta companion add-on installation across all channels (`Stable`, `Nightly`, `Preview`, and Portable ZIP) by installing `wisp-analytics.exe` into `%LOCALAPPDATA%\Wisp\addons\wisp-analytics` via `--dir`, preventing ownership/directory-marker conflicts with `%LOCALAPPDATA%\Wisp` runtime files (`auth.dpapi`, `downloads`, `logs`) and surviving in-place `wisp.exe` updates; also dispatch `wisp-nightly-published` from `.github/workflows/release.yml` so `wispreplay.com/download` refreshes automatically on new Nightly builds.
- Fixed Nightly/release version embedding (`replay_core::APP_VERSION` via `WISP_SETUP_VERSION`, verified in `.github/workflows/release.yml` via `wisp.exe --version`) so Nightly builds report their exact version (e.g., `0.1.0-nightly.YYYYMMDD.N`), default to the `Nightly` track, and detect newer Nightly releases cleanly.
- Fixed in-app updater download and in-place apply flow: `SHA256SUMS.txt` now follows allowlisted GitHub Releases CDN redirects, downloads verify `Wisp-v<version>-win64.zip` and hand off atomically to `wisp-maintenance.exe --handoff-pipe` (supporting `nightly` transitions, prerelease-to-stable switches, and safe `ReadyToRestart` retries without re-downloading or running a setup `.exe`), and switching tracks triggers an immediate update check.
- Fixed opt-in desktop account session refresh in `crates/replay-app/src/account_addon.rs` (omitted unexpected `device_name` on `grant_type: "refresh_token"`, added 1-shot silent refresh retry on early `401`, and stopped signing users out on transient network/5xx errors) and auto-checked Closed Beta access once when signed-in users open *Settings → Extensions* (eliminating the false `NO CLOSED BETA ACCESS` pill before status loads).
- Fixed `.github/workflows/release.yml` Windows release packaging and publishing: added explicit `shell: bash` for `publish-release.cjs`, staged exact `PAYLOAD_INVENTORY_V1` files (`LICENSE`, `README.txt`, `run-encoder-check.bat`), compiled `wisp-setup` after portable ZIP creation with `WISP_SETUP_PAYLOAD_ZIP` / `WISP_SETUP_VERSION` and `--verify-payload-sha256` verification, extracted structured release notes from `CHANGELOG.md` via `.github/scripts/extract-release-notes.cjs` for automatic changelog tagging, added GPL-3.0 `Wisp-v<version>-source.zip`, 3-entry `SHA256SUMS.txt`, `release-manifest.v1.json`, and automatic `wisp-stable-promoted` dispatch to `Wisp-Replay/wisp-web`.
