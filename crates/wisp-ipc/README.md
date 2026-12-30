# `wisp-ipc`

Versioned, pure-Rust companion IPC protocol (`protocol_version = 1`), clip sidecar schema (`<clip>.wisp.json`), and extension manifest discovery for **Wisp Replay**.

Licensed under **Apache-2.0** so both open-source and proprietary companion applications can interoperate cleanly with `wisp.exe` over authenticated `127.0.0.1` loopback TCP without linking against GPL-3.0 code.

## Quick Overview

- **Endpoint Discovery:** Reads `%APPDATA%\Wisp\daemon.ipc` (`DaemonEndpointFile`) to locate `companion_port`, `token`, `protocol_version`, `app_version`, and `install_flavor`.
- **Wire Framing:** Length-prefixed (`u32` little-endian, max 2 MiB) UTF-8 JSON envelopes (`CompanionEnvelopeReq` / `CompanionResponse` / `CompanionEvent`), written in a single contiguous buffer (`encode_json_frame` / `write_json_frame`) over `TCP_NODELAY` loopback sockets.
- **Persistent RPC Sessions:** `CompanionClient::connect_session()` opens a `CompanionSession` that reuses a single authenticated loopback TCP stream across sequential RPCs. Idempotent RPCs transparently reconnect after EOF or daemon restart, while non-idempotent mutating RPCs (`TriggerManualClip`, `OpenClipAt`, `LaunchCompanion`, `ReportReady`) only reconnect before writing if the cached stream is already known-closed and never re-send after bytes have been written; one-shot `CompanionClient::request()` calls remain fully compatible.
- **Sidecar Schema:** `.wisp/sidecars/<clip>.wisp.json` (`ClipSidecar`, with transparent read fallback for legacy root `<clip>.wisp.json`) stores clip summary metadata, audio track info, bookmarks, and flattened capture clock metadata (`clip_start_qpc`, `qpc_freq`, `clip_start_unix_ms`, `fps_nom`, `vfr_drop_flag`, `resolution`).
- **Extension Manifests:** Companions drop `<id>.json` (`ExtensionManifest`) into `%LOCALAPPDATA%\Wisp\extensions\` with validated absolute executable paths and capability tags (e.g., `"overlay"`, `"clip-review"`).
