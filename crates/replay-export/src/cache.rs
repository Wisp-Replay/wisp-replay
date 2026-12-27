//! Bounded local cache for Discord-ready `.mp4` exports (`%LOCALAPPDATA%\Wisp\discord_cache`).
//!
//! Layout: `<cache_root>/<short_hash>/<clean_clip_stem>.mp4` so:
//! - Discord displays the clean clip filename (no ugly hash or `_discord` spam).
//! - Identical clip + range + cap requests hit warm cache in `~5 ms` (zero re-encode).
//! - Atomic `.partial` -> final rename prevents corrupt files on cancel/crash.
//! - Currently-clipboarded file path is pinned and NEVER evicted while sitting on the clipboard.
//! - Auto-prunes to <= 250 MiB, <= 20 cached files, and <= 7 days old so disk never bloats.

use std::ffi::OsStr;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use windows::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};
use windows_core::PCWSTR;

/// Bump whenever encoder/ladder/audio pipeline output changes so stale cached files auto-invalidate.
pub const DISCORD_CACHE_PIPELINE_VERSION: u32 = 5;
/// Hard ceiling on total cached Discord share bytes (`250 MiB`).
pub const DISCORD_CACHE_MAX_BYTES: u64 = 250 * 1024 * 1024;
/// Maximum number of cached Discord share entries kept simultaneously.
pub const DISCORD_CACHE_MAX_FILES: usize = 20;
/// Maximum age of an unused cache entry before automatic eviction (`7 days`).
pub const DISCORD_CACHE_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Maximum age of an abandoned `.partial` file before automatic cleanup (`1 hour`).
pub const STALE_PARTIAL_MAX_AGE: Duration = Duration::from_secs(60 * 60);
/// Cross-process marker file inside `cache_root` storing the last clipboard-pinned cache file path.
const PINNED_MARKER_FILE: &str = ".pinned";

static PINNED_CLIPBOARD_PATH: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static PARTIAL_SEQ: AtomicU64 = AtomicU64::new(0);

fn pinned_slot() -> &'static Mutex<Option<PathBuf>> {
    PINNED_CLIPBOARD_PATH.get_or_init(|| Mutex::new(None))
}

/// Pin `path` as the clip currently residing on the Windows clipboard so LRU pruning skips it,
/// both in-process and across short-lived `--app-window` / CLI processes via `<cache_root>/.pinned`.
pub fn pin_clipboard_cache_path(path: &Path) {
    {
        let mut g = pinned_slot()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *g = Some(path.to_path_buf());
    }
    // Persist the pin next to the cache buckets (`<cache_root>/<hash>/<stem>.mp4` -> `<cache_root>/.pinned`).
    if let Some(cache_root) = path.parent().and_then(Path::parent) {
        let marker = cache_root.join(PINNED_MARKER_FILE);
        let _ = fs::write(marker, path.to_string_lossy().as_bytes());
    }
}

/// Return the currently pinned clipboard cache path in memory, if any.
#[must_use]
pub fn pinned_clipboard_cache_path() -> Option<PathBuf> {
    pinned_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

fn read_persisted_pinned_path(cache_root: &Path) -> Option<PathBuf> {
    let raw = fs::read_to_string(cache_root.join(PINNED_MARKER_FILE)).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(PathBuf::from(trimmed))
    }
}

/// Refresh `mtime` on a cached file when reused so eviction behaves as true LRU rather than FIFO.
pub fn touch_cache_file(path: &Path) {
    if let Ok(f) = fs::OpenOptions::new().write(true).open(path) {
        let _ = f.set_modified(SystemTime::now());
    }
}

/// Default bounded Discord share cache root (`%LOCALAPPDATA%\Wisp\discord_cache`, falling back to
/// `%TEMP%\WispDiscordShare`).
#[must_use]
pub fn default_discord_cache_dir() -> PathBuf {
    dirs::data_local_dir()
        .map(|d| d.join("Wisp").join("discord_cache"))
        .unwrap_or_else(|| std::env::temp_dir().join("WispDiscordShare"))
}

/// Compute a deterministic cache path `<cache_root>/<short_hash>/<clean_stem>.mp4` for the given
/// clip identity, exact media timestamp range (`100 ns` HNS precision), cap, and pipeline parameters.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn discord_cache_entry_path(
    cache_root: &Path,
    src_path: &Path,
    src_size: u64,
    src_mtime_ns: u128,
    start_hns: u64,
    end_hns: u64,
    max_mb: u32,
    extra_tag: &str,
) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(DISCORD_CACHE_PIPELINE_VERSION.to_le_bytes());
    hasher.update(src_path.to_string_lossy().as_bytes());
    hasher.update(b"|");
    hasher.update(src_size.to_le_bytes());
    hasher.update(src_mtime_ns.to_le_bytes());
    hasher.update(start_hns.to_le_bytes());
    hasher.update(end_hns.to_le_bytes());
    hasher.update(max_mb.to_le_bytes());
    hasher.update(b"|");
    hasher.update(extra_tag.as_bytes());
    let digest = hasher.finalize();
    let short_hash: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();

    let raw_stem = src_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("wisp_clip");
    let clean_stem: String = raw_stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ' ' | '.') {
                c
            } else {
                '_'
            }
        })
        .take(80)
        .collect();
    let leaf_stem = clean_stem.trim();
    let leaf = if leaf_stem.is_empty() {
        "wisp_clip.mp4".to_string()
    } else {
        format!("{leaf_stem}.mp4")
    };
    cache_root.join(short_hash).join(leaf)
}

/// Read `(file_size_bytes, mtime_unix_ns)` for cache keying.
#[must_use]
pub fn file_fingerprint(path: &Path) -> (u64, u128) {
    let Ok(meta) = fs::metadata(path) else {
        return (0, 0);
    };
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    (meta.len(), mtime_ns)
}

/// Build a unique in-flight `.partial` sibling path next to `final_path` (unique across both
/// processes and concurrent jobs within the same process).
#[must_use]
pub fn partial_cache_path(final_path: &Path) -> PathBuf {
    let name = final_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("clip.mp4");
    let seq = PARTIAL_SEQ.fetch_add(1, Ordering::Relaxed);
    final_path.with_file_name(format!(".{name}.{}.{seq}.partial", std::process::id()))
}

/// Atomically publish `src` to `dst` via `MoveFileExW`. When `replace_existing` is `false`, fails
/// with `ERROR_ALREADY_EXISTS` without overwriting an existing sibling file.
fn move_file_atomic(
    src: &Path,
    dst: &Path,
    replace_existing: bool,
) -> Result<(), windows_core::Error> {
    let src_w: Vec<u16> = OsStr::new(src)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let dst_w: Vec<u16> = OsStr::new(dst)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let flags = if replace_existing {
        MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH
    } else {
        MOVEFILE_WRITE_THROUGH
    };
    // SAFETY: Both `src_w` and `dst_w` are NUL-terminated UTF-16 Win32 paths.
    unsafe { MoveFileExW(PCWSTR(src_w.as_ptr()), PCWSTR(dst_w.as_ptr()), flags) }
}

/// Atomically publish `partial_path` to `final_path` via `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`.
///
/// If another process (e.g. Discord actively uploading or the in-app player) holds `final_path`
/// open with a sharing lock, publishes under a genuinely unused sibling `<stem>-<n>.mp4` WITHOUT
/// `MOVEFILE_REPLACE_EXISTING` so existing sibling files are never clobbered, and returns the
/// actual published path.
pub fn publish_partial_cache_file(
    partial_path: &Path,
    final_path: &Path,
) -> Result<PathBuf, String> {
    if let Some(parent) = final_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create cache dir {}: {e}", parent.display()))?;
    }
    if move_file_atomic(partial_path, final_path, true).is_ok() {
        return Ok(final_path.to_path_buf());
    }

    // Destination is likely locked open by Discord/player; pick a genuinely unique sibling name
    // (never replacing an existing `<stem>-<n>.mp4` file).
    let stem = final_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("wisp_clip");
    let ext = final_path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("mp4");
    let mut last_err = String::new();
    for n in 1..=128_u32 {
        let alt = final_path.with_file_name(format!("{stem}-{n}.{ext}"));
        match move_file_atomic(partial_path, &alt, false) {
            Ok(()) => return Ok(alt),
            Err(err) => last_err = err.to_string(),
        }
    }
    let unique_seq = PARTIAL_SEQ.fetch_add(1, Ordering::Relaxed);
    let unique_alt =
        final_path.with_file_name(format!("{stem}-{}-{unique_seq}.{ext}", std::process::id()));
    if move_file_atomic(partial_path, &unique_alt, false).is_ok() {
        return Ok(unique_alt);
    }
    Err(format!(
        "publish {} -> {} failed (destination locked): {last_err}",
        partial_path.display(),
        final_path.display()
    ))
}

/// Publish a degraded/non-cacheable output (e.g. an incomplete multi-track audio mix where a
/// secondary track failed to decode) to a unique sibling path WITHOUT writing to the canonical
/// cache slot, so subsequent runs never serve a silent `CacheHit` hiding the audio warning.
pub fn publish_unique_non_cached_file(
    partial_path: &Path,
    canonical_path: &Path,
) -> Result<PathBuf, String> {
    if let Some(parent) = canonical_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create cache dir {}: {e}", parent.display()))?;
    }
    let stem = canonical_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("wisp_clip");
    let ext = canonical_path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("mp4");
    let seq = PARTIAL_SEQ.fetch_add(1, Ordering::Relaxed);
    let alt =
        canonical_path.with_file_name(format!("{stem}-partial-{}-{seq}.{ext}", std::process::id()));
    move_file_atomic(partial_path, &alt, false)
        .map(|()| alt)
        .map_err(|err| {
            format!(
                "publish degraded output {} failed: {err}",
                partial_path.display()
            )
        })
}

/// Prune `cache_root` to respect `max_bytes`, `max_files`, and `max_age`, skipping `protected`
/// (the newly produced file), any pinned clipboard file (in-memory or `.pinned` marker), and any
/// active in-flight `.partial` files (while cleaning up stale `.partial` files older than 1 hour).
pub fn prune_discord_cache(
    cache_root: &Path,
    protected: Option<&Path>,
    max_bytes: u64,
    max_files: usize,
    max_age: Duration,
) {
    let Ok(read_dir) = fs::read_dir(cache_root) else {
        return;
    };
    let pinned_mem = pinned_clipboard_cache_path();
    let pinned_disk = read_persisted_pinned_path(cache_root);
    let now = SystemTime::now();

    struct Entry {
        dir: PathBuf,
        file: PathBuf,
        bytes: u64,
        mtime: SystemTime,
        is_protected: bool,
    }

    let mut entries: Vec<Entry> = Vec::new();
    for bucket_res in read_dir.flatten() {
        let bucket_path = bucket_res.path();
        if !bucket_path.is_dir() {
            continue;
        }
        let Ok(files) = fs::read_dir(&bucket_path) else {
            continue;
        };
        let mut has_active_partial = false;
        let mut bucket_mp4s: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
        for f_res in files.flatten() {
            let fp = f_res.path();
            if !fp.is_file() {
                continue;
            }
            let fname = fp.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if fname.ends_with(".partial") {
                let stale = fs::metadata(&fp)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|mt| now.duration_since(mt).ok())
                    .is_some_and(|age| age > STALE_PARTIAL_MAX_AGE);
                if stale {
                    let _ = fs::remove_file(&fp);
                } else {
                    has_active_partial = true;
                }
                continue;
            }
            if let Ok(meta) = fs::metadata(&fp) {
                let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
                bucket_mp4s.push((fp, meta.len(), mtime));
            }
        }
        if has_active_partial {
            // Never disturb an active in-flight export bucket.
            continue;
        }
        if bucket_mp4s.is_empty() {
            let _ = fs::remove_dir(&bucket_path);
            continue;
        }
        for (file, bytes, mtime) in bucket_mp4s {
            let is_protected = protected.is_some_and(|p| p == file)
                || pinned_mem.as_deref().is_some_and(|p| p == file)
                || pinned_disk.as_deref().is_some_and(|p| p == file);
            entries.push(Entry {
                dir: bucket_path.clone(),
                file,
                bytes,
                mtime,
                is_protected,
            });
        }
    }

    // 1. Evict expired unprotected entries first.
    entries.retain(|e| {
        if !e.is_protected && now.duration_since(e.mtime).is_ok_and(|age| age > max_age) {
            let _ = fs::remove_file(&e.file);
            let _ = fs::remove_dir(&e.dir);
            return false;
        }
        true
    });

    // 2. Sort oldest-first (true LRU since cache hits refresh mtime) and evict unprotected entries.
    entries.sort_by_key(|e| e.mtime);
    let mut total_bytes: u64 = entries.iter().map(|e| e.bytes).sum();
    let mut total_files: usize = entries.len();

    for e in &entries {
        if total_bytes <= max_bytes && total_files <= max_files {
            break;
        }
        if e.is_protected {
            continue;
        }
        let _ = fs::remove_file(&e.file);
        let _ = fs::remove_dir(&e.dir);
        total_bytes = total_bytes.saturating_sub(e.bytes);
        total_files = total_files.saturating_sub(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_path_preserves_clean_stem_and_prunes_oldest_except_pinned() {
        let root =
            std::env::temp_dir().join(format!("wisp-discord-cache-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let p1 = discord_cache_entry_path(
            &root,
            Path::new("C:/Clips/valorant_ace.mp4"),
            100,
            1,
            0,
            10_000,
            10,
            "auto",
        );
        assert_eq!(p1.file_name().unwrap(), "valorant_ace.mp4");
        let p2 = discord_cache_entry_path(
            &root,
            Path::new("C:/Clips/valorant_clutch.mp4"),
            200,
            2,
            0,
            10_000,
            10,
            "auto",
        );
        let p3 = discord_cache_entry_path(
            &root,
            Path::new("C:/Clips/valorant_3k.mp4"),
            300,
            3,
            0,
            10_000,
            10,
            "auto",
        );

        for (i, p) in [&p1, &p2, &p3].iter().enumerate() {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, vec![i as u8; 1024]).unwrap();
            std::thread::sleep(Duration::from_millis(15));
        }

        // Pin oldest file `p1` as currently on clipboard and protect `p3`: `p2` must be evicted!
        pin_clipboard_cache_path(&p1);
        prune_discord_cache(&root, Some(&p3), 2048, 2, DISCORD_CACHE_MAX_AGE);

        assert!(p1.exists(), "pinned clipboard file must never be evicted");
        assert!(!p2.exists(), "unprotected entry should be evicted");
        assert!(p3.exists(), "newly written protected file must remain");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn publish_falls_back_to_unique_sibling_when_destination_is_locked() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = std::env::temp_dir().join(format!(
            "wisp-discord-cache-lock-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let bucket = root.join("abcd1234");
        fs::create_dir_all(&bucket).unwrap();

        let target = bucket.join("ace.mp4");
        fs::write(&target, b"old-data").unwrap();
        // Hold exclusive Win32 share_mode(0) lock simulating Discord uploading the file.
        let _lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&target)
            .expect("open exclusive lock");

        let partial = partial_cache_path(&target);
        fs::write(&partial, b"new-encoded-data").unwrap();

        let published =
            publish_partial_cache_file(&partial, &target).expect("fallback sibling publish");
        assert_ne!(published, target);
        assert_eq!(published.file_name().unwrap(), "ace-1.mp4");
        assert_eq!(fs::read(&published).unwrap(), b"new-encoded-data");
        assert!(!partial.exists());

        // A second locked publish MUST NOT overwrite the existing unlocked `ace-1.mp4` — it must
        // advance cleanly to `ace-2.mp4`!
        let partial2 = partial_cache_path(&target);
        fs::write(&partial2, b"second-encoded-data").unwrap();
        let published2 =
            publish_partial_cache_file(&partial2, &target).expect("second fallback sibling");
        assert_eq!(published2.file_name().unwrap(), "ace-2.mp4");
        assert_eq!(
            fs::read(&published).unwrap(),
            b"new-encoded-data",
            "existing ace-1.mp4 sibling must never be overwritten"
        );
        assert_eq!(fs::read(&published2).unwrap(), b"second-encoded-data");
        assert!(!partial2.exists());

        drop(_lock);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cache_keys_distinguish_sub_millisecond_idr_boundary_timestamps() {
        let root = Path::new("C:/Temp/wisp-cache");
        let clip = Path::new("C:/Clips/valorant.mp4");
        // 1.9999 s vs 2.0001 s previously rounded to the same 2000 ms bucket!
        let a = discord_cache_entry_path(root, clip, 12345, 999, 19_999_000, 100_000_000, 10, "v");
        let b = discord_cache_entry_path(root, clip, 12345, 999, 20_001_000, 100_000_000, 10, "v");
        assert_ne!(a, b);
    }

    #[test]
    fn persisted_pin_survives_in_memory_clear_and_stale_partials_are_cleaned() {
        let root = std::env::temp_dir().join(format!(
            "wisp-discord-cache-pin-stale-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let p1 = discord_cache_entry_path(
            &root,
            Path::new("C:/Clips/pinned_cross_proc.mp4"),
            10,
            1,
            0,
            5_000,
            10,
            "auto",
        );
        let p2 = discord_cache_entry_path(
            &root,
            Path::new("C:/Clips/other_clip.mp4"),
            20,
            2,
            0,
            5_000,
            10,
            "auto",
        );
        for p in [&p1, &p2] {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, vec![1_u8; 1024]).unwrap();
            std::thread::sleep(Duration::from_millis(15));
        }

        // Write `.pinned` marker and wipe in-memory pin to simulate a separate process.
        pin_clipboard_cache_path(&p1);
        *pinned_slot().lock().unwrap() = None;

        // Drop a stale `.partial` (> 2h old) into an empty bucket.
        let stale_bucket = root.join("deadbeef");
        fs::create_dir_all(&stale_bucket).unwrap();
        let stale_partial = stale_bucket.join(".old.123.0.partial");
        fs::write(&stale_partial, b"abandoned").unwrap();
        let old_time = SystemTime::now() - Duration::from_secs(2 * 60 * 60);
        fs::OpenOptions::new()
            .write(true)
            .open(&stale_partial)
            .unwrap()
            .set_modified(old_time)
            .unwrap();

        prune_discord_cache(&root, None, 1024, 1, DISCORD_CACHE_MAX_AGE);

        assert!(
            p1.exists(),
            "persisted .pinned marker must protect clipboard file across processes"
        );
        assert!(!p2.exists(), "unpinned entry should be evicted");
        assert!(
            !stale_partial.exists(),
            "stale .partial older than 1h must be cleaned up"
        );
        assert!(
            !stale_bucket.exists(),
            "empty stale bucket dir must be removed"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
