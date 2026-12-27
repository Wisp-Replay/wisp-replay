//! Steam & Counter-Strike 2 installation discovery, managed Valve Game State Integration
//! (`gamestate_integration_wisp.cfg`) file lifecycle, and Windows CSPRNG token generation.
//!
//! Strictly follows Wisp's zero-injection anti-cheat policy: only reads standard Steam registry
//! paths & `libraryfolders.vdf`, and writes/removes Valve's officially documented GSI `.cfg` file.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Official Valve GSI filename managed by Wisp inside `<cs2>/game/csgo/cfg/`.
pub const GSI_CFG_FILENAME: &str = "gamestate_integration_wisp.cfg";

/// Result of syncing `gamestate_integration_wisp.cfg` inside CS2's `cfg` directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GsiCfgSyncOutcome {
    /// Existing file already matched the active port and auth token (no restart needed).
    AlreadyCurrent(PathBuf),
    /// Config file was created or updated on disk (restart CS2 once if it is already running).
    Written(PathBuf),
}

impl GsiCfgSyncOutcome {
    #[must_use]
    pub fn path(&self) -> &Path {
        match self {
            Self::AlreadyCurrent(p) | Self::Written(p) => p,
        }
    }

    #[must_use]
    pub const fn needs_restart(&self) -> bool {
        matches!(self, Self::Written(_))
    }
}

/// Generate a cryptographically strong 128-bit lowercase hex secret (`32` hex characters) using
/// Windows `BCryptGenRandom` (`BCRYPT_USE_SYSTEM_PREFERRED_RNG`), so local processes cannot spoof
/// Counter-Strike 2 GSI events.
#[must_use]
pub fn generate_csprng_token() -> String {
    let mut bytes = [0_u8; 16];
    let ok = fill_os_random(&mut bytes);
    if !ok {
        // Defensive fallback (should never happen on Windows 10/11): mix high-res wall time,
        // process ID, and stdlib HashMap SipHash seeds.
        use std::collections::hash_map::RandomState;
        use std::hash::{BuildHasher, Hasher};
        let mut a = RandomState::new().build_hasher();
        a.write_u128(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        );
        let mut b = RandomState::new().build_hasher();
        b.write_u32(std::process::id());
        bytes[..8].copy_from_slice(&a.finish().to_le_bytes());
        bytes[8..].copy_from_slice(&b.finish().to_le_bytes());
    }
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(windows)]
fn fill_os_random(dst: &mut [u8]) -> bool {
    use windows::Win32::Security::Cryptography::{
        BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
    };
    // SAFETY: `dst` is a valid mutable byte slice; `None` selects the OS system-preferred CSPRNG.
    unsafe { BCryptGenRandom(None, dst, BCRYPT_USE_SYSTEM_PREFERRED_RNG).is_ok() }
}

#[cfg(not(windows))]
fn fill_os_random(_dst: &mut [u8]) -> bool {
    false
}

/// Discover Steam root directories installed on this PC via Windows Registry (`HKCU` + `HKLM`)
/// and standard fallback install paths.
#[must_use]
pub fn discover_steam_roots() -> Vec<PathBuf> {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut candidates: Vec<PathBuf> = Vec::new();
    #[cfg(windows)]
    {
        use windows::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
        if let Some(p) = read_reg_string(HKEY_CURRENT_USER, r"Software\Valve\Steam", "SteamPath") {
            candidates.push(PathBuf::from(p));
        }
        if let Some(p) = read_reg_string(
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\WOW6432Node\Valve\Steam",
            "InstallPath",
        ) {
            candidates.push(PathBuf::from(p));
        }
        if let Some(p) = read_reg_string(HKEY_LOCAL_MACHINE, r"SOFTWARE\Valve\Steam", "InstallPath")
        {
            candidates.push(PathBuf::from(p));
        }
        candidates.push(PathBuf::from(r"C:\Program Files (x86)\Steam"));
        candidates.push(PathBuf::from(r"C:\Program Files\Steam"));
    }

    let mut out: Vec<PathBuf> = Vec::new();
    for cand in candidates {
        if !cand.join("steamapps").is_dir() {
            continue;
        }
        let norm = normalize_existing_dir(&cand);
        push_unique_path(&mut out, norm);
    }
    out
}

#[cfg(windows)]
fn read_reg_string(
    root: windows::Win32::System::Registry::HKEY,
    subkey: &str,
    value_name: &str,
) -> Option<String> {
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{RRF_RT_REG_SZ, RegGetValueW};
    use windows_core::PCWSTR;

    let subkey_w: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
    let value_w: Vec<u16> = value_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut buf = [0_u16; 1024];
    let mut byte_len = (buf.len() * 2) as u32;
    // SAFETY: Null-terminated UTF-16 key & value strings stay alive across the call; `byte_len`
    // matches `buf`'s exact byte capacity and receives the written byte count including NUL.
    let status = unsafe {
        RegGetValueW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            PCWSTR(value_w.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut byte_len),
        )
    };
    if status != ERROR_SUCCESS || byte_len < 2 {
        return None;
    }
    let units = (byte_len as usize / 2).saturating_sub(1);
    let raw = String::from_utf16_lossy(&buf[..units]);
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Parse Steam's `steamapps/libraryfolders.vdf` text and extract all library root paths.
#[must_use]
pub fn parse_library_folders_vdf(vdf_text: &str) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    for line in vdf_text.lines() {
        let mut tokens = parse_vdf_quoted_tokens(line);
        if tokens.len() >= 2 && tokens[0].eq_ignore_ascii_case("path") {
            let val = tokens.swap_remove(1);
            if !val.is_empty() {
                push_unique_path(&mut paths, PathBuf::from(val));
            }
        }
    }
    paths
}

fn parse_vdf_quoted_tokens(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '/' && chars.peek() == Some(&'/') {
            break;
        }
        if c != '"' {
            continue;
        }
        let mut token = String::new();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                if let Some(next) = chars.next() {
                    match next {
                        '\\' => token.push('\\'),
                        '"' => token.push('"'),
                        't' => token.push('\t'),
                        'n' => token.push('\n'),
                        other => {
                            token.push('\\');
                            token.push(other);
                        }
                    }
                }
            } else if ch == '"' {
                break;
            } else {
                token.push(ch);
            }
        }
        out.push(token);
    }
    out
}

/// Locate the Counter-Strike 2 installation directory (`Counter-Strike Global Offensive`) containing
/// `game/csgo/cfg`. Accepts an optional user override (either the game root, `game/csgo`, or
/// `game/csgo/cfg` directly).
#[must_use]
pub fn discover_cs2_install_dir(custom_override: Option<&Path>) -> Option<PathBuf> {
    if let Some(custom) = custom_override
        && let Some(root) = resolve_cs2_root_from_hint(custom)
    {
        return Some(root);
    }

    let mut steamapps_dirs: Vec<PathBuf> = Vec::new();
    for root in discover_steam_roots() {
        let main_apps = root.join("steamapps");
        if main_apps.is_dir() {
            push_unique_path(&mut steamapps_dirs, main_apps.clone());
        }
        if let Ok(vdf) = fs::read_to_string(main_apps.join("libraryfolders.vdf")) {
            for lib in parse_library_folders_vdf(&vdf) {
                let lib_apps = lib.join("steamapps");
                if lib_apps.is_dir() {
                    push_unique_path(&mut steamapps_dirs, lib_apps);
                }
            }
        }
    }

    for apps in steamapps_dirs {
        let cs2 = apps.join("common").join("Counter-Strike Global Offensive");
        if cs2.join("game").join("csgo").join("cfg").is_dir() {
            return Some(cs2);
        }
    }
    None
}

/// Resolve a user-picked folder (game root, `game`, `game/csgo`, or `game/csgo/cfg`) back to the
/// canonical CS2 root directory whose `game/csgo/cfg` exists.
#[must_use]
pub fn resolve_cs2_root_from_hint(hint: &Path) -> Option<PathBuf> {
    if hint.join("game").join("csgo").join("cfg").is_dir() {
        return Some(hint.to_path_buf());
    }
    if hint.join("csgo").join("cfg").is_dir()
        && let Some(parent) = hint.parent()
        && parent.join("game").join("csgo").join("cfg").is_dir()
    {
        return Some(parent.to_path_buf());
    }
    if hint.join("cfg").is_dir()
        && let Some(game_dir) = hint.parent()
        && let Some(root) = game_dir.parent()
        && root.join("game").join("csgo").join("cfg").is_dir()
    {
        return Some(root.to_path_buf());
    }
    if hint
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("cfg"))
        && hint.is_dir()
        && let Some(csgo_dir) = hint.parent()
        && let Some(game_dir) = csgo_dir.parent()
        && let Some(root) = game_dir.parent()
        && root.join("game").join("csgo").join("cfg").is_dir()
    {
        return Some(root.to_path_buf());
    }
    None
}

/// Path to Wisp's managed Valve GSI configuration file for `cs2_root`.
#[must_use]
pub fn cs2_cfg_path(cs2_root: &Path) -> PathBuf {
    cs2_root
        .join("game")
        .join("csgo")
        .join("cfg")
        .join(GSI_CFG_FILENAME)
}

/// Render Valve's official Counter-Strike 2 Game State Integration KeyValues configuration file.
#[must_use]
pub fn render_gsi_cfg(port: u16, auth_token: &str) -> String {
    format!(
        "\"Wisp Instant Replay Auto-Clipper\"\n\
{{\n\
  \"uri\" \"http://127.0.0.1:{port}/\"\n\
  \"timeout\" \"5.0\"\n\
  \"buffer\" \"0.1\"\n\
  \"throttle\" \"0.1\"\n\
  \"heartbeat\" \"15.0\"\n\
  \"auth\"\n\
  {{\n\
    \"token\" \"{auth_token}\"\n\
  }}\n\
  \"data\"\n\
  {{\n\
    \"provider\" \"1\"\n\
    \"map\" \"1\"\n\
    \"map_round_wins\" \"1\"\n\
    \"round\" \"1\"\n\
    \"player_id\" \"1\"\n\
    \"player_state\" \"1\"\n\
    \"player_weapons\" \"1\"\n\
    \"player_match_stats\" \"1\"\n\
  }}\n\
}}\n"
    )
}

/// Ensure `gamestate_integration_wisp.cfg` exists in `cs2_root/game/csgo/cfg` with the exact
/// `port` and `auth_token`. Skips rewriting when the file is already up to date.
pub fn ensure_gsi_cfg(
    cs2_root: &Path,
    port: u16,
    auth_token: &str,
) -> io::Result<GsiCfgSyncOutcome> {
    let target = cs2_cfg_path(cs2_root);
    let desired = render_gsi_cfg(port, auth_token);
    if fs::read_to_string(&target).is_ok_and(|existing| existing == desired) {
        return Ok(GsiCfgSyncOutcome::AlreadyCurrent(target));
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = target.with_extension("cfg.tmp");
    fs::write(&tmp, &desired)?;
    if fs::rename(&tmp, &target).is_err() {
        let _ = fs::remove_file(&tmp);
        fs::write(&target, &desired)?;
    }
    Ok(GsiCfgSyncOutcome::Written(target))
}

/// Cleanly delete Wisp's `gamestate_integration_wisp.cfg` when CS2 auto-clipping is turned off.
/// Returns `Ok(true)` if a file was removed, `Ok(false)` if it was already absent.
pub fn remove_gsi_cfg(cs2_root: &Path) -> io::Result<bool> {
    let target = cs2_cfg_path(cs2_root);
    match fs::remove_file(&target) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

fn normalize_existing_dir(p: &Path) -> PathBuf {
    // Prefer standard paths without `\\?\` UNC prefix for clean UI display.
    let s = p.to_string_lossy();
    PathBuf::from(s.replace('/', "\\"))
}

fn paths_eq_windows(a: &Path, b: &Path) -> bool {
    a.to_string_lossy()
        .replace('/', "\\")
        .eq_ignore_ascii_case(&b.to_string_lossy().replace('/', "\\"))
}

fn push_unique_path(list: &mut Vec<PathBuf>, p: PathBuf) {
    if !list.iter().any(|existing| paths_eq_windows(existing, &p)) {
        list.push(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("wisp_cs2_steam_{label}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn parses_steam_libraryfolders_vdf_and_deduplicates() {
        let vdf = r#"
"libraryfolders"
{
	"0"
	{
		"path"		"C:\\Program Files (x86)\\Steam"
		"label"		""
	}
	"1"
	{
		"path"		"F:\\SteamLibrary"
		// "path" "Z:\\IgnoredComment"
	}
	"2"
	{
		"path"		"f:\\steamlibrary"
	}
}
"#;
        let libs = parse_library_folders_vdf(vdf);
        assert_eq!(
            libs,
            vec![
                PathBuf::from(r"C:\Program Files (x86)\Steam"),
                PathBuf::from(r"F:\SteamLibrary"),
            ]
        );
    }

    #[test]
    fn generates_distinct_32_char_hex_csprng_tokens() {
        let a = generate_csprng_token();
        let b = generate_csprng_token();
        assert_eq!(a.len(), 32);
        assert_eq!(b.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn gsi_cfg_write_idempotent_verify_and_remove_lifecycle() {
        let root = temp_dir("cfg_lifecycle");
        let cfg_dir = root.join("game").join("csgo").join("cfg");
        fs::create_dir_all(&cfg_dir).expect("create cfg dir");

        // Hint resolution works from root, game/csgo, or game/csgo/cfg directly.
        assert_eq!(resolve_cs2_root_from_hint(&root), Some(root.clone()));
        assert_eq!(
            resolve_cs2_root_from_hint(&root.join("game").join("csgo")),
            Some(root.clone())
        );
        assert_eq!(resolve_cs2_root_from_hint(&cfg_dir), Some(root.clone()));

        let first = ensure_gsi_cfg(&root, 47392, "tok123").expect("write cfg");
        assert!(matches!(first, GsiCfgSyncOutcome::Written(_)));
        assert!(first.needs_restart());
        let body = fs::read_to_string(first.path()).expect("read written cfg");
        assert!(body.contains("http://127.0.0.1:47392/"));
        assert!(body.contains("\"token\" \"tok123\""));
        assert!(body.contains("\"player_match_stats\" \"1\""));

        let second = ensure_gsi_cfg(&root, 47392, "tok123").expect("re-check cfg");
        assert!(matches!(second, GsiCfgSyncOutcome::AlreadyCurrent(_)));
        assert!(!second.needs_restart());

        // Changing port rewrites the file.
        let third = ensure_gsi_cfg(&root, 48000, "tok123").expect("update port");
        assert!(matches!(third, GsiCfgSyncOutcome::Written(_)));
        assert!(
            fs::read_to_string(third.path())
                .unwrap()
                .contains("127.0.0.1:48000")
        );

        assert!(remove_gsi_cfg(&root).expect("remove cfg"));
        assert!(!remove_gsi_cfg(&root).expect("remove missing cfg"));

        let _ = fs::remove_dir_all(&root);
    }
}
