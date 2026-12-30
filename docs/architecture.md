# Wisp Replay Architecture

This document describes the runtime architecture, crate boundaries, anti-cheat invariants, and companion extension protocol of **Wisp Replay**.

---

## 1. Process Model

Wisp splits long-lived background capture from heavy desktop UI so idle memory and CPU usage stay minimal while gaming:

1. **Resident Tray Daemon (`wisp.exe`)**
   - Owns the system tray, global hotkeys, lightweight HUD/toast overlay, capture/encode/ring-buffer engine, 7-track WASAPI audio router, lightweight auto-clip triggers, local updater scheduler, and authenticated loopback IPC servers.
   - Zero `egui` / OpenGL UI memory is allocated while minimized to the tray.
2. **On-Demand App Window (`wisp.exe --app-window`)**
   - Spawned when the user opens Settings or the Clips Library, and exits completely when closed — returning 100% of UI textures, video thumbnails, and DXVA decoder memory to Windows.
   - Communicates with the resident daemon over the internal loopback IPC socket (`port` in `daemon.ipc`).
3. **Sandboxed VST3 Worker (`wisp.exe --vst3-worker` / `--vst3-scan`)**
   - Isolates third-party VST3 plugins out-of-process with a real-time watchdog so plugin crashes or hangs fall back cleanly to dry audio without interrupting capture.
4. **In-Place Maintenance Helper (`wisp-maintenance.exe`)**
   - Coordinates graceful shutdown leases over IPC, swaps verified binaries atomically with rollback journaling, and handles clean uninstallation.

---

## 2. Capture, Ring Buffer, and Export Pipeline

```
Windows Graphics Capture (D3D11 texture, zero CPU readback)
        │
        ├──► GPU HDR-to-SDR / NV12 color conversion (D3D11 compute / video processor)
        ├──► Media Foundation HW Encoder (NVENC / AMF / QuickSync → H.264 / HEVC)
        └──► Lock-free GOP Ring Buffer (RAM-backed, optional disk spill)
                    │
   WASAPI 7-Track ──┼──► Atomic MP4 Mux (`replay-mux`)
   + Sandboxed VST3 │        ├──► `<clip>.mp4`
                    │        ├──► `.wisp/bookmarks/<clip>.bookmarks.toml` (timeline bookmarks)
                    │        ├──► `.wisp/audio/<clip>.audio.json` (7-track manifest for post-save remix)
                    │        ├──► `.wisp/sidecars/<clip>.wisp.json` (wisp-ipc sidecar + QPC clock metadata)
                    │        └──► `.wisp/library.toml` (favourites, folders, and clip metadata)
                    └──► Companion Event Bus (`ClipSaved` push over `wisp-ipc`)
```

- **Lossless Trim:** Re-muxes existing keyframe-aligned packets directly without re-encoding video, preserving the multi-track audio manifest.
- **Discord Share:** Fast-path copies or trims when already under the size budget; otherwise invokes a hardware-accelerated bitrate-targeted pass (`replay-export`) and copies the output file directly to the Windows clipboard.

---

## 3. Companion Extension Protocol (`crates/wisp-ipc`, Apache-2.0)

Wisp decouples optional overlays, analytics tools, and third-party integrations behind a strict out-of-process local protocol:

- **Discovery:** The daemon writes `%APPDATA%\Wisp\daemon.ipc` (user-profile-only ACLs) containing `port`, `companion_port`, `token`, `pid`, `protocol_version`, `app_version`, and `install_flavor`.
- **Wire Format:** Length-prefixed (`u32` little-endian, max 2 MiB) UTF-8 JSON frames over `127.0.0.1:<companion_port>` (`TCP_NODELAY`), authenticated on every request by the 128-bit hex `token` using constant-time comparison. Connections support persistent sequential RPCs (`CompanionSession`) alongside legacy one-request-per-connection clients, and event fanout uses per-subscriber bounded queues and dedicated writer threads so a stalled companion never blocks capture or healthy subscribers.
- **Capabilities:**
  - Request/response (`Hello`, `Ping`, `ReportReady`, `ListClips`, `GetClipMeta`, `OpenClipAt`, `TriggerManualClip`, `PublishPlayhead`, `LaunchCompanion`).
  - Push event stream (`SubscribeEvents` → `ClipSaved`, `GameSessionStarted`, `GameSessionEnded`, `PlayheadChanged`, `CompanionAction`, `PrepareUpdate`, `ShutdownRequested`).
- **Extension Manifests:** Companion apps drop a JSON manifest in `%LOCALAPPDATA%\Wisp\extensions\<id>.json` declaring their executable path, minimum/maximum `wisp-ipc` protocol version, and capabilities (e.g., `"overlay"`, `"clip-review"`, `"analytics"`). Wisp validates manifest paths (no relative traversal) and surfaces installed companions generically in *Settings → Extensions*, *Home*, and the *Clip Player* (spawning with `--ipc-action <action>` plus optional `--clip-path` / `--clip-id` / `--time-ms`).
- **Opt-In Account & Beta Add-On Installer (`crates/replay-app/src/account_addon.rs`):** Runs strictly inside the on-demand `--app-window` process (`0 B` added to the background tray daemon and `0` network calls while signed out). If a user signs in via browser PKCE (`app.wispreplay.com/auth/desktop`, DPAPI-encrypted `%LOCALAPPDATA%\Wisp\auth.dpapi`), Wisp queries `/v1/beta/status` and `/v1/beta/download/files`, verifies the standalone add-on installer's exact SHA-256 over HTTPS from Cloudflare R2 (`*.r2.cloudflarestorage.com`), and runs `--addon-only --silent` without modifying `wisp.exe`.
- **Graceful Update Coordination:** Before `wisp-maintenance` applies an update, the daemon broadcasts `PrepareUpdate` and waits for tracked companions to drain and exit cleanly on `ShutdownRequested`.

---

## 4. Zero-Injection Anti-Cheat Invariant

Wisp is designed to coexist safely with kernel-level anti-cheats (Vanguard, VAC, Easy Anti-Cheat, BattlEye):

- **Allowed:** Official Windows capture APIs (WGC / DXGI), Media Foundation hardware encoders, WASAPI audio loopback, read-only standard game log/GSI files, and independent uninjected desktop windows.
- **Forbidden (enforced by `clippy.toml` and CI grep checks):** DLL injection, `CreateRemoteThread`, `ReadProcessMemory`, `WriteProcessMemory`, `OpenProcess` with `PROCESS_VM_READ`/`PROCESS_VM_WRITE`, `SetWindowsHookEx`, `SendInput`, DirectX/Vulkan hooking, and custom kernel drivers.

---

## 5. Performance Targets

- **Idle resident daemon RAM:** `< 150 MB` working set (excluding configured GOP replay buffer).
- **Capture overhead:** Zero CPU frame copies on the main video encode path (GPU texture → hardware encoder).
- **Clip save latency:** Sub-second flush from RAM GOP ring buffer to MP4 + sidecars without pausing capture.
- **UI exit footprint:** `0 B` resident UI RAM once `--app-window` closes.
