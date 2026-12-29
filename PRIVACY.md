# Privacy Policy (Wisp Replay Open-Source Desktop App)

**Wisp Replay** (`Wisp-Replay/wisp-replay`) runs locally on your Windows PC with **no account required** for Instant Replay recording, 7-track per-app audio mixing, VST3 effects, lossless trimming, or plain Discord clip sharing, and **zero third-party ad or analytics trackers**.

## Network Activity

Network connections from `wisp.exe` occur only in three clearly separated, user-controllable cases:

1. **First-Party Product Usage Data & Diagnostics (*Settings → App → Privacy and telemetry*):**
   - Choose **Off**, **Minimal** *(default)*, or **Full** in *Settings → App → Privacy and telemetry*, or override telemetry with `DO_NOT_TRACK=1`, `WISP_TELEMETRY_ENABLED=false`, `WISP_TELEMETRY=off|minimal|full`, or `WISP_TELEMETRY_TIER=off|minimal|full` (CI environments such as `CI` and `GITHUB_ACTIONS` default to **Off** automatically).
   - Events are sent compressed over HTTPS directly to `https://api.wispreplay.com/v1/telemetry/events` with **zero third-party processors**. You can inspect or copy the exact JSON payload directly inside *Settings → App*.
   - **Minimal (default):**
     - A SHA-256 hash of a random local install ID (`%LOCALAPPDATA%\Wisp\telemetry.id`, separate from account `device.id` and re-hashed with a server-side key on ingest).
     - App version, release track (`stable` / `nightly`), install kind (`installed` / `portable`), coarse Windows build bucket, CPU architecture, GPU vendor (`nvidia` / `amd` / `intel`), active encoder backend (`nvenc` / `amf` / `qsv` / `software`), video codec, signed-in boolean (never your account/user ID), in-place updater outcome (`succeeded` / `rolled_back` / `failed`), and coarse per-session feature counts (uptime/recording buckets, clips saved/trimmed, Discord shares, and multi-track/VST3/auto-clip/companion booleans).
   - **Full (opt-in):**
     - Adds coarse GPU model name, display resolution/refresh bucket, scrubbed encode timing and dropped-frame/audio-underrun summaries, and stripped error codes with crate-relative source file and line numbers (never error messages or stack values).
   - **Off:**
     - Immediately drops all queued events, deletes `%LOCALAPPDATA%\Wisp\telemetry.id`, and sends zero telemetry traffic (not even an opt-out event).
   - **Never collected at any level:**
     - Video clips, screenshots, audio tracks, raw audio/display device names, file paths, window titles, running process lists, Riot PUUIDs or Riot IDs, Steam or Discord IDs, other applications' auth/config files, or stored IP addresses (IPs are read strictly in memory for rate limiting). Raw daily install presence and Full-tier error rows expire automatically after **90 days**.
2. **In-App Update Checks (GitHub Releases):**
   - When checking for updates (or on the scheduled updater check, which can be toggled on/off via **Automatic update checks** in *Settings → App*), `wisp.exe` makes read-only HTTPS `GET` requests to `api.github.com` and `github.com/Wisp-Replay/wisp-replay/releases` (and GitHub's release asset CDN) to fetch public release metadata, `SHA256SUMS.txt`, and verified release binaries. No user identifiers are sent to GitHub.
   - Setting **Telemetry level** to **Off** and **Automatic update checks** to **Off** makes standalone `wisp.exe` 100% offline.
3. **Optional Wisp Account Sign-In & Companion Extensions (*Settings → Extensions*):**
   - **Disabled / zero account traffic while signed out.**
   - Only if you explicitly click **Sign in**, `wisp.exe` opens your default browser to `https://app.wispreplay.com/auth/desktop` (RFC 8252 PKCE `S256` loopback sign-in), exchanges the authorization code with `https://api.wispreplay.com/v1`, stores tokens encrypted locally using user-scoped Windows DPAPI (`%LOCALAPPDATA%\Wisp\auth.dpapi`), and checks whether your account has approved access to optional closed-beta companion add-ons.
   - If you click **Install**, `wisp.exe` downloads the SHA-256-verified standalone add-on installer over HTTPS from Cloudflare R2 (`*.r2.cloudflarestorage.com`) and installs it into `%LOCALAPPDATA%\Wisp\` without altering `wisp.exe`.
   - Clicking **Sign out** revokes the session and deletes `%LOCALAPPDATA%\Wisp\auth.dpapi` and `%LOCALAPPDATA%\Wisp\license.token`.

## Local Data

- Recorded clips, screenshots, `<clip>.audio.json` remix manifests, `<clip>.wisp.json` sidecars, configuration (`%APPDATA%\Wisp\config.toml`), and redacted local logs (`%APPDATA%\Wisp\logs\`) remain strictly on your PC.
- Diagnostics export (*Settings → Diagnostics*) is strictly manual and privacy-filtered before creating a local `.zip` file.

For web account, Closed Beta, and optional cloud service privacy terms, see [https://wispreplay.com/privacy](https://wispreplay.com/privacy).
