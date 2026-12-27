# Privacy Policy (Wisp Replay Open-Source Desktop App)

**Wisp Replay** (`Wisp-Replay/wisp-replay`) runs locally on your Windows PC with **zero telemetry, zero analytics tracking, and no account required** for Instant Replay recording, 7-track per-app audio mixing, VST3 effects, lossless trimming, or plain Discord clip sharing.

## Network Activity

When installed and used standalone, `wisp.exe` makes **zero network requests during normal recording or idle background operation**. Network connections happen strictly in two user-controlled cases:

1. **In-App Update Checks (GitHub Releases):**
   - When checking for updates (or on the scheduled updater check, which can be configured in *Settings → App*), `wisp.exe` makes read-only HTTPS `GET` requests to `api.github.com` and `github.com/Wisp-Replay/wisp-replay/releases` (and GitHub's release asset CDN) to fetch public release metadata, `SHA256SUMS.txt`, and verified release binaries. No user identifiers or system telemetry are uploaded.
2. **Optional Wisp Account Sign-In & Companion Extensions (*Settings → Extensions*):**
   - **Disabled / zero traffic while signed out.**
   - Only if you explicitly click **Sign In with Wisp**, `wisp.exe` opens your default browser to `https://app.wispreplay.com/auth/desktop` (RFC 8252 PKCE `S256` loopback sign-in), exchanges the authorization code with `https://api.wispreplay.com/v1`, stores tokens encrypted locally using user-scoped Windows DPAPI (`%LOCALAPPDATA%\Wisp\auth.dpapi`), and checks whether your account has approved access to optional closed-beta companion add-ons.
   - If you click **Install**, `wisp.exe` downloads the SHA-256-verified standalone add-on installer over HTTPS from Cloudflare R2 (`*.r2.cloudflarestorage.com`) and installs it into `%LOCALAPPDATA%\Wisp\` without altering `wisp.exe`.
   - Clicking **Sign Out** revokes the session and deletes `%LOCALAPPDATA%\Wisp\auth.dpapi` and `%LOCALAPPDATA%\Wisp\license.token`.

## Local Data

- Recorded clips, screenshots, `<clip>.audio.json` remix manifests, `<clip>.wisp.json` sidecars, configuration (`%APPDATA%\Wisp\config.toml`), and redacted local logs (`%APPDATA%\Wisp\logs\`) remain strictly on your PC.
- Diagnostics export (*Settings → Diagnostics*) is strictly manual and privacy-filtered before creating a local `.zip` file.

For web account, Closed Beta, and optional cloud service privacy terms, see [https://wispreplay.com/privacy](https://wispreplay.com/privacy).
