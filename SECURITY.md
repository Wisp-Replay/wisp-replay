# Security Policy

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for security vulnerabilities, code-signing concerns, IPC authentication bypasses, or privilege escalation bugs.

Instead, report vulnerabilities privately via GitHub Security Advisories on [`Wisp-Replay/wisp-replay`](https://github.com/Wisp-Replay/wisp-replay/security/advisories/new).

Please include:

- Affected Wisp version, install type (Installed vs Portable), and Windows build (`winver`).
- Clear reproduction steps or a minimal proof of concept.
- Potential impact (for example: loopback IPC bypass, path traversal during update/uninstall, VST3 sandbox escape, or accidental data exposure).

We aim to acknowledge reports within 72 hours and coordinate a fix before public disclosure.

## Supported Versions

Security fixes are released on the latest `Stable` and `Public Preview` tracks.

## Security & Anti-Cheat Invariants

Wisp is built for competitive PC gaming and enforces the following invariants in CI:

1. **Zero game-process injection or memory reading:** Wisp never injects DLLs, hooks DirectX/Vulkan in target processes, installs kernel drivers, or reads game memory. Any pull request introducing APIs such as `CreateRemoteThread`, `ReadProcessMemory`, `WriteProcessMemory`, `SetWindowsHookEx`, or `SendInput` will fail CI and be rejected.
2. **Authenticated local IPC:** Both the internal app-window IPC and the `wisp-ipc` v1 companion socket bind strictly to `127.0.0.1` and require a per-session 128-bit random token stored in a user-profile-only endpoint file (`daemon.ipc`).
3. **Verified in-place updates:** Updates download only from trusted `Wisp-Replay/wisp-replay` GitHub release endpoints, verify SHA-256 digests before staging, and apply atomically via `wisp-maintenance` with rollback recovery.
4. **Sandboxed audio plugins:** Third-party VST3 plugins execute in an isolated worker process so plugin crashes or hangs never take down the capture daemon.
