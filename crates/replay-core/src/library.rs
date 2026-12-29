//! Clip library metadata (Favourites + Custom Folders) and automatic storage retention cleanup.
//!
//! Persisted as `<clips_dir>/.wisp-library.toml` with atomic writes (automatically reading
//! legacy `.replay-library.toml` if present). Clips starred as Favourites are always protected
//! from automatic size/age retention deletion.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

/// Sidecar metadata filename stored inside the configured clips directory.
pub const LIBRARY_META_FILENAME: &str = ".wisp-library.toml";
const LEGACY_LIBRARY_META_FILENAME: &str = ".replay-library.toml";

/// Build a unique non-destructive `<stem>_<suffix>[<idx_sep><n>].mp4` path beside `src`.
#[must_use]
pub fn unique_derived_clip_path(src: &Path, suffix: &str, idx_sep: &str) -> PathBuf {
    let parent = src.parent().unwrap_or_else(|| Path::new("."));
    let stem = src
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "clip".to_string());
    let first = parent.join(format!("{stem}_{suffix}.mp4"));
    if !first.exists() {
        return first;
    }
    for idx in 2..=9999_u32 {
        let candidate = parent.join(format!("{stem}_{suffix}{idx_sep}{idx}.mp4"));
        if !candidate.exists() {
            return candidate;
        }
    }
    parent.join(format!("{stem}_{suffix}_copy.mp4"))
}

/// User-created clip folder grouping saved clips by filename (non-destructive: moving clips
/// between folders never renames or moves the underlying `.mp4` on disk).
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct CustomFolder {
    pub id: String,
    pub name: String,
    pub clips: Vec<String>,
}

/// Optional per-clip game-event tags and `.vrf` COPE synchronization calibration persisted
/// inside `<clips_dir>/.wisp-library.toml`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct ClipEventMeta {
    /// Captured foreground process executable used for automatic game identification.
    pub game_exe: Option<String>,
    /// Game title (e.g. `"Valorant"`, `"CS2"`).
    pub game: Option<String>,
    /// Optional game mode label (e.g. `"Deathmatch"`, `"Swiftplay"`, `"Competitive"`).
    pub game_mode: Option<String>,
    /// Optional human-readable map name (e.g. `"Lotus"`, `"Bind"`).
    pub map_name: Option<String>,
    /// Auto-detected highlight tags (e.g. `["3K", "KNIFE"]`, `["ACE"]`, `["DEATH"]`).
    pub tags: Vec<String>,
    /// Exact match UUID from `ShooterGame.log` (or `.vrf`) for deterministic replay linking.
    pub match_id: Option<String>,
    /// 1-based match round number when the clip occurred.
    pub round: Option<u32>,
    /// Persisted user fine-offset adjustment (ms) aligning MP4 playback to `.vrf` COPE timeline.
    pub vrf_offset_ms: Option<i32>,
    /// Preferred 1-based `.vrf` player slot (`1..=10`) when inspecting this clip's COPE timeline.
    pub vrf_player_slot: Option<u8>,
    /// Exact UTC Unix timestamp (ms) of the first video frame (`t = 0.0 s`) in this MP4 clip,
    /// captured from QPC before disk muxing so `flush_ms`, copies, and lossless trims never shift
    /// `.vrf` COPE synchronization.
    pub clip_start_unix_ms: Option<i64>,
    /// Local player's agent name during the clip (e.g. `"Hush"`, `"Jett"`) for automatic POV lock.
    pub local_agent: Option<String>,
}

/// Persistent library metadata for a clips folder (favourites + custom folders + clip event tags).
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct LibraryMetadata {
    /// Clip filenames starred as Favourites (strictly protected from auto-cleanup retention).
    pub favourites: Vec<String>,
    /// User-created custom folders.
    pub folders: Vec<CustomFolder>,
    /// Per-clip game-event metadata & `.vrf` COPE timeline calibration keyed by clip filename.
    pub clips: BTreeMap<String, ClipEventMeta>,
}

impl LibraryMetadata {
    /// Load metadata from `<clips_dir>/.wisp-library.toml` (falling back to legacy
    /// `.replay-library.toml` if present), returning `Ok(Self::default())` ONLY when absent
    /// (`ErrorKind::NotFound`) and returning an `Err` on transient I/O or TOML parse failures
    /// so callers do not silently overwrite favourites/folders with empty defaults.
    pub fn try_load(clips_dir: &Path) -> io::Result<Self> {
        let primary = clips_dir.join(LIBRARY_META_FILENAME);
        let text = match fs::read_to_string(&primary) {
            Ok(t) => t,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let legacy = clips_dir.join(LEGACY_LIBRARY_META_FILENAME);
                match fs::read_to_string(&legacy) {
                    Ok(t) => t,
                    Err(e2) if e2.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
                    Err(e2) => return Err(e2),
                }
            }
            Err(err) => return Err(err),
        };
        toml::from_str::<Self>(&text).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("parse library metadata: {e}"),
            )
        })
    }

    /// Load metadata from `<clips_dir>/.wisp-library.toml`, returning empty defaults if absent
    /// or unreadable. Prefer [`Self::try_load`] before mutating and calling [`Self::save`].
    #[must_use]
    pub fn load(clips_dir: &Path) -> Self {
        Self::try_load(clips_dir).unwrap_or_default()
    }

    /// Persist metadata atomically to `<clips_dir>/.wisp-library.toml`.
    pub fn save(&self, clips_dir: &Path) -> io::Result<()> {
        let text = toml::to_string_pretty(self)
            .map_err(|e| io::Error::other(format!("serialize library metadata: {e}")))?;
        let target = clips_dir.join(LIBRARY_META_FILENAME);
        crate::write_bytes_atomic(&target, "tmp", text.as_bytes())
    }

    /// True if `filename` is currently starred as a Favourite.
    #[must_use]
    pub fn is_favourite(&self, filename: &str) -> bool {
        self.favourites
            .iter()
            .any(|f| f.eq_ignore_ascii_case(filename))
    }

    /// Toggle Favourite status for `filename` and return the new starred state.
    pub fn toggle_favourite(&mut self, filename: &str) -> bool {
        if let Some(pos) = self
            .favourites
            .iter()
            .position(|f| f.eq_ignore_ascii_case(filename))
        {
            self.favourites.remove(pos);
            false
        } else {
            self.favourites.push(filename.to_string());
            true
        }
    }

    /// Create a new custom folder (rejecting blank or duplicate names) and return its `id`.
    pub fn create_folder(&mut self, raw_name: &str) -> Option<String> {
        let name = raw_name.trim();
        if name.is_empty() {
            return None;
        }
        if self
            .folders
            .iter()
            .any(|f| f.name.eq_ignore_ascii_case(name))
        {
            return None;
        }
        let base_slug: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect::<String>()
            .trim_matches('-')
            .to_string();
        let base = if base_slug.is_empty() {
            "folder".to_string()
        } else {
            base_slug
        };
        let mut id = base.clone();
        let mut suffix = 2_u32;
        while self.folders.iter().any(|f| f.id == id) {
            id = format!("{base}-{suffix}");
            suffix += 1;
        }
        self.folders.push(CustomFolder {
            id: id.clone(),
            name: name.to_string(),
            clips: Vec::new(),
        });
        Some(id)
    }

    /// Rename an existing folder by `folder_id` (rejects empty or colliding names).
    pub fn rename_folder(&mut self, folder_id: &str, new_name: &str) -> bool {
        let trimmed = new_name.trim();
        if trimmed.is_empty() {
            return false;
        }
        if self
            .folders
            .iter()
            .any(|f| f.id != folder_id && f.name.eq_ignore_ascii_case(trimmed))
        {
            return false;
        }
        if let Some(folder) = self.folders.iter_mut().find(|f| f.id == folder_id) {
            folder.name = trimmed.to_string();
            true
        } else {
            false
        }
    }

    /// Delete a custom folder by `folder_id` (leaves all `.mp4` files intact on disk).
    pub fn delete_folder(&mut self, folder_id: &str) -> bool {
        let before = self.folders.len();
        self.folders.retain(|f| f.id != folder_id);
        self.folders.len() != before
    }

    /// Assign `filename` to `folder_id` (or unassign from all folders when `None`).
    pub fn set_clip_folder(&mut self, filename: &str, folder_id: Option<&str>) {
        for folder in &mut self.folders {
            folder.clips.retain(|c| !c.eq_ignore_ascii_case(filename));
        }
        if let Some(target_id) = folder_id
            && let Some(folder) = self.folders.iter_mut().find(|f| f.id == target_id)
        {
            folder.clips.push(filename.to_string());
        }
    }

    /// Return the custom folder `id` containing `filename`, if any.
    #[must_use]
    pub fn folder_id_for_clip(&self, filename: &str) -> Option<&str> {
        self.folders
            .iter()
            .find(|f| f.clips.iter().any(|c| c.eq_ignore_ascii_case(filename)))
            .map(|f| f.id.as_str())
    }

    /// True if `filename` belongs to the folder `folder_id`.
    #[must_use]
    pub fn clip_in_folder(&self, folder_id: &str, filename: &str) -> bool {
        self.folders
            .iter()
            .find(|f| f.id == folder_id)
            .is_some_and(|f| f.clips.iter().any(|c| c.eq_ignore_ascii_case(filename)))
    }

    /// Look up stored game-event metadata & `.vrf` calibration for `filename`.
    #[must_use]
    pub fn clip_meta(&self, filename: &str) -> Option<&ClipEventMeta> {
        self.clips
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(filename))
            .map(|(_, v)| v)
    }

    /// Insert or update game-event metadata for `filename`.
    pub fn set_clip_meta(&mut self, filename: &str, meta: ClipEventMeta) {
        let key = self
            .clips
            .keys()
            .find(|k| k.eq_ignore_ascii_case(filename))
            .cloned()
            .unwrap_or_else(|| filename.to_string());
        self.clips.insert(key, meta);
    }

    /// Update only the `.vrf` COPE offset / POV slot calibration for `filename`, preserving tags.
    pub fn set_clip_vrf_calibration(
        &mut self,
        filename: &str,
        match_id: Option<String>,
        vrf_offset_ms: Option<i32>,
        vrf_player_slot: Option<u8>,
    ) {
        let key = self
            .clips
            .keys()
            .find(|k| k.eq_ignore_ascii_case(filename))
            .cloned()
            .unwrap_or_else(|| filename.to_string());
        let entry = self.clips.entry(key).or_default();
        if match_id.is_some() {
            entry.match_id = match_id;
        }
        entry.vrf_offset_ms = vrf_offset_ms;
        entry.vrf_player_slot = vrf_player_slot;
    }

    /// Remove all favourite, folder, & clip metadata references for a deleted clip filename.
    pub fn remove_clip(&mut self, filename: &str) {
        self.favourites
            .retain(|f| !f.eq_ignore_ascii_case(filename));
        for folder in &mut self.folders {
            folder.clips.retain(|c| !c.eq_ignore_ascii_case(filename));
        }
        let stale: Vec<String> = self
            .clips
            .keys()
            .filter(|k| k.eq_ignore_ascii_case(filename))
            .cloned()
            .collect();
        for k in stale {
            self.clips.remove(&k);
        }
    }
}

/// Summary of an actual or dry-run storage retention cleanup pass.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RetentionReport {
    pub scanned_clips: usize,
    pub protected_favourites: usize,
    pub deleted_by_age: usize,
    pub deleted_by_size: usize,
    pub freed_bytes: u64,
    pub remaining_bytes: u64,
}

impl RetentionReport {
    #[must_use]
    pub const fn total_deleted(self) -> usize {
        self.deleted_by_age + self.deleted_by_size
    }
}

struct ScannedClip {
    path: PathBuf,
    filename: String,
    size_bytes: u64,
    modified: SystemTime,
    is_favourite: bool,
}

fn scan_clips_for_retention(clips_dir: &Path, meta: &LibraryMetadata) -> Vec<ScannedClip> {
    let Ok(entries) = fs::read_dir(clips_dir) else {
        return Vec::new();
    };
    let mut clips: Vec<ScannedClip> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            let is_mp4 = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4"));
            if !is_mp4 {
                return None;
            }
            let file_meta = entry.metadata().ok()?;
            if !file_meta.is_file() {
                return None;
            }
            let filename = path.file_name()?.to_string_lossy().to_string();
            let is_favourite = meta.is_favourite(&filename);
            Some(ScannedClip {
                path,
                filename,
                size_bytes: file_meta.len(),
                modified: file_meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                is_favourite,
            })
        })
        .collect();
    // Oldest clips first so retention always deletes the oldest non-favourite clips first.
    clips.sort_by_key(|c| c.modified);
    clips
}

/// Compute `(clip_count, total_bytes, favourite_count)` across all `.mp4` files in `clips_dir`.
#[must_use]
pub fn compute_clips_folder_usage(clips_dir: &Path, meta: &LibraryMetadata) -> (usize, u64, usize) {
    let clips = scan_clips_for_retention(clips_dir, meta);
    let total_bytes = clips.iter().map(|c| c.size_bytes).sum();
    let fav_count = clips.iter().filter(|c| c.is_favourite).count();
    (clips.len(), total_bytes, fav_count)
}

fn plan_retention(
    clips: &[ScannedClip],
    max_gb: u32,
    max_days: u32,
    now: SystemTime,
) -> (Vec<usize>, RetentionReport) {
    let mut report = RetentionReport {
        scanned_clips: clips.len(),
        protected_favourites: clips.iter().filter(|c| c.is_favourite).count(),
        ..Default::default()
    };
    let mut marked = vec![false; clips.len()];
    let mut remaining_bytes: u64 = clips.iter().map(|c| c.size_bytes).sum();

    // Pass 1: age retention (delete oldest non-favourite clips older than `max_days`).
    if max_days > 0 {
        let max_age = Duration::from_secs(u64::from(max_days) * 86_400);
        for (idx, clip) in clips.iter().enumerate() {
            if clip.is_favourite {
                continue;
            }
            let age = now.duration_since(clip.modified).unwrap_or_default();
            if age > max_age {
                marked[idx] = true;
                report.deleted_by_age += 1;
                report.freed_bytes += clip.size_bytes;
                remaining_bytes = remaining_bytes.saturating_sub(clip.size_bytes);
            }
        }
    }

    // Pass 2: folder size cap (delete oldest remaining non-favourite clips until <= `max_gb`).
    if max_gb > 0 {
        let limit_bytes = u64::from(max_gb) * 1024 * 1024 * 1024;
        if remaining_bytes > limit_bytes {
            for (idx, clip) in clips.iter().enumerate() {
                if remaining_bytes <= limit_bytes {
                    break;
                }
                if marked[idx] || clip.is_favourite {
                    continue;
                }
                marked[idx] = true;
                report.deleted_by_size += 1;
                report.freed_bytes += clip.size_bytes;
                remaining_bytes = remaining_bytes.saturating_sub(clip.size_bytes);
            }
        }
    }

    report.remaining_bytes = remaining_bytes;
    let indices: Vec<usize> = marked
        .iter()
        .enumerate()
        .filter_map(|(i, &del)| del.then_some(i))
        .collect();
    (indices, report)
}

/// Preview what automatic retention cleanup would delete without removing any files.
#[must_use]
pub fn preview_storage_retention(
    clips_dir: &Path,
    meta: &LibraryMetadata,
    max_gb: u32,
    max_days: u32,
    now: SystemTime,
) -> RetentionReport {
    let clips = scan_clips_for_retention(clips_dir, meta);
    let (_, report) = plan_retention(&clips, max_gb, max_days, now);
    report
}

/// Execute automatic storage retention cleanup on `clips_dir`, deleting oldest non-favourite
/// `.mp4` clips (and matching `.bookmarks.toml` / `.audio.json` sidecars) that exceed `max_days`
/// or `max_gb`. Clips starred as Favourites in `meta` are **never** deleted.
pub fn run_storage_retention(
    clips_dir: &Path,
    meta: &mut LibraryMetadata,
    max_gb: u32,
    max_days: u32,
    now: SystemTime,
) -> RetentionReport {
    let clips = scan_clips_for_retention(clips_dir, meta);
    let (to_delete, mut report) = plan_retention(&clips, max_gb, max_days, now);
    if to_delete.is_empty() {
        return report;
    }

    let mut actual_freed = 0_u64;
    let mut any_removed = false;
    for idx in to_delete {
        let clip = &clips[idx];
        if fs::remove_file(&clip.path).is_ok() {
            let _ = fs::remove_file(clip.path.with_extension("bookmarks.toml"));
            let _ = fs::remove_file(crate::audio_manifest_sidecar_path(&clip.path));
            meta.remove_clip(&clip.filename);
            actual_freed += clip.size_bytes;
            any_removed = true;
        }
    }
    report.freed_bytes = actual_freed;
    if any_removed {
        let _ = meta.save(clips_dir);
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "clipping_vid_app_libtest_{label}_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).expect("create temp test dir");
        p
    }

    #[test]
    fn favourites_and_custom_folders_persist_cleanly() {
        let dir = temp_dir("meta_roundtrip");
        let mut meta = LibraryMetadata::default();
        assert!(meta.toggle_favourite("clip_a.mp4"));
        assert!(meta.is_favourite("clip_a.mp4"));

        let fid = meta
            .create_folder("Valorant Clutches")
            .expect("folder created");
        assert!(meta.create_folder("valorant clutches").is_none());
        meta.set_clip_folder("clip_a.mp4", Some(&fid));
        assert_eq!(meta.folder_id_for_clip("clip_a.mp4"), Some(fid.as_str()));

        meta.save(&dir).expect("save library metadata");
        let loaded = LibraryMetadata::load(&dir);
        assert_eq!(loaded, meta);
        assert!(loaded.is_favourite("clip_a.mp4"));
        assert!(loaded.clip_in_folder(&fid, "clip_a.mp4"));

        let mut edited = loaded;
        assert!(edited.rename_folder(&fid, "Best Clutches"));
        assert_eq!(
            edited
                .folders
                .iter()
                .find(|f| f.id == fid)
                .map(|f| f.name.as_str()),
            Some("Best Clutches")
        );
        assert!(!edited.toggle_favourite("clip_a.mp4"));
        edited
            .save(&dir)
            .expect("overwrite existing library metadata");
        let reloaded = LibraryMetadata::try_load(&dir).expect("reload overwritten metadata");
        assert!(!reloaded.is_favourite("clip_a.mp4"));
        assert_eq!(
            reloaded
                .folders
                .iter()
                .find(|f| f.id == fid)
                .map(|f| f.name.as_str()),
            Some("Best Clutches")
        );
        assert!(!edited.is_favourite("clip_a.mp4"));
        assert!(edited.delete_folder(&fid));
        assert_eq!(edited.folder_id_for_clip("clip_a.mp4"), None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn retention_deletes_oldest_non_favourites_and_protects_starred_clips() {
        let dir = temp_dir("retention");
        let fav_path = dir.join("01_old_fav.mp4");
        let old_path = dir.join("02_old_norm.mp4");
        let new_path = dir.join("03_new_norm.mp4");

        fs::write(&fav_path, vec![1_u8; 4096]).expect("write fav");
        fs::write(fav_path.with_extension("bookmarks.toml"), "bookmark = []").expect("bm");
        fs::write(crate::audio_manifest_sidecar_path(&fav_path), "{}").expect("audio meta");
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&old_path, vec![2_u8; 4096]).expect("write old");
        fs::write(old_path.with_extension("bookmarks.toml"), "bookmark = []").expect("bm");
        fs::write(crate::audio_manifest_sidecar_path(&old_path), "{}").expect("audio meta");
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&new_path, vec![3_u8; 4096]).expect("write new");

        let mut meta = LibraryMetadata::default();
        meta.toggle_favourite("01_old_fav.mp4");
        let fid = meta.create_folder("Highlights").expect("folder");
        meta.set_clip_folder("02_old_norm.mp4", Some(&fid));
        meta.save(&dir).expect("save meta");

        // Simulate "now" being 40 days in the future with 30-day max age:
        // All clips are > 30 days old, so non-favourites delete while the favourite stays safe!
        let future_now = SystemTime::now() + Duration::from_secs(40 * 86_400);
        let preview = preview_storage_retention(&dir, &meta, 0, 30, future_now);
        assert_eq!(preview.scanned_clips, 3);
        assert_eq!(preview.protected_favourites, 1);
        assert_eq!(preview.deleted_by_age, 2);
        assert_eq!(preview.freed_bytes, 8192);

        let report = run_storage_retention(&dir, &mut meta, 0, 30, future_now);
        assert_eq!(report.deleted_by_age, 2);
        assert_eq!(report.freed_bytes, 8192);
        assert!(fav_path.exists(), "favourited clip MUST survive retention");
        assert!(
            crate::audio_manifest_sidecar_path(&fav_path).exists(),
            "favourited clip audio manifest sidecar MUST survive retention"
        );
        assert!(!old_path.exists(), "old non-favourite must be removed");
        assert!(!old_path.with_extension("bookmarks.toml").exists());
        assert!(!crate::audio_manifest_sidecar_path(&old_path).exists());
        assert!(!new_path.exists());
        assert!(!meta.clip_in_folder(&fid, "02_old_norm.mp4"));

        let _ = fs::remove_dir_all(&dir);
    }
}
